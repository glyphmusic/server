//! "This song does not fit here": songs listeners removed from, or skipped
//! early in, server-made mixes, playlists and radio queues.
//!
//! - The listener's own signals (sent with every request) take the song out of
//!   that place for them at once (a removal) or push it down (an early skip).
//! - Signals are also stored as votes per place (hashed voter, like the
//!   co-occurrence graph). Once two different people agree, the song leaves
//!   that place for everyone.
//! - When two songs of one artist are out of a place, the artist is too.

use super::{canonical_artist_key, canonical_song_key, primary_artist_display, voter_hash};
use crate::cache::{self, DAY};
use crate::merge::plain_words;
use crate::traits::{RateDecision, Services};
use glyph_protocol::taste::{MisfitKind, MisfitSignal, MAX_MISFITS, MISFIT_CONTEXT_MAX};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

const BOOK_TTL_S: u64 = 120 * DAY;
const VOTE_MAX_AGE_MS: u64 = 120 * DAY * 1000;
/// Oldest own signal that still counts.
const MAX_SIGNAL_AGE_DAYS: u16 = 60;
const MAX_SONGS_PER_BOOK: usize = 400;
const MAX_VOTES_PER_SONG: usize = 24;
/// Places one request may add votes to.
const MAX_WRITE_PLACES: usize = 12;
const WRITES_PER_HOUR: u32 = 6;

/// Vote weight of a removal and of an early skip.
const W_REMOVED: f32 = 1.0;
const W_SKIPPED: f32 = 0.75;
/// Needed for "out for everyone": distinct people and summed weight.
const MIN_VOTERS: usize = 2;
const MIN_WEIGHT: f32 = 1.5;
/// Songs of one artist that must be out before the artist is.
const ARTIST_OUT_SONGS: usize = 2;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Vote {
    voter: String,
    weight: f32,
    ts_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SongVotes {
    artist: String,
    #[serde(default)]
    votes: Vec<Vote>,
}

/// All votes of one place.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct MisfitBook {
    /// Song key -> votes.
    #[serde(default)]
    songs: BTreeMap<String, SongVotes>,
}

fn book_key(place: &str) -> String {
    format!("tastemisfit:v1:{place}")
}

/// A place key in plain words (`genre:hip hop`, `radio:pashanim`), or `None`.
pub(super) fn place_key(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > MISFIT_CONTEXT_MAX {
        return None;
    }
    let (kind, rest) = raw.split_once(':')?;
    let kind = kind.trim().to_ascii_lowercase();
    if !matches!(kind.as_str(), "genre" | "theme" | "radio" | "mix") {
        return None;
    }
    let rest = if kind == "radio" { canonical_artist_key(rest) } else { plain_words(rest) };
    (!rest.is_empty()).then(|| format!("{kind}:{rest}"))
}

/// The place key of a genre.
pub(super) fn genre_place(genre: &str) -> Option<String> {
    place_key(&format!("genre:{genre}"))
}

/// Songs and artists that do not fit one place.
#[derive(Debug, Default)]
struct PlaceMisfits {
    /// Song keys out for good (crowd, or removed by this listener).
    songs_out: HashSet<String>,
    /// Artist keys out for good.
    artists_out: HashSet<String>,
    /// Song keys this listener skipped early here (pushed down, not removed).
    songs_down: HashSet<String>,
}

/// What does not fit, per place.
#[derive(Debug, Default)]
pub(super) struct Misfits {
    by_place: HashMap<String, PlaceMisfits>,
}

impl Misfits {
    /// Whether the song is out of any of `places`.
    pub(super) fn is_out(&self, places: &[String], song_key: &str, artist_key: &str) -> bool {
        places.iter().filter_map(|p| self.by_place.get(p)).any(|m| {
            m.songs_out.contains(song_key) || (!artist_key.is_empty() && m.artists_out.contains(artist_key))
        })
    }
    /// Score penalty for a song that stays in `places`.
    pub(super) fn penalty(&self, places: &[String], song_key: &str) -> f32 {
        if places.iter().filter_map(|p| self.by_place.get(p)).any(|m| m.songs_down.contains(song_key)) {
            1.2
        } else {
            0.0
        }
    }
}

/// The listener's own signals, cleaned up (fresh, valid place, deduped).
struct OwnSignal<'a> {
    sig: &'a MisfitSignal,
    places: Vec<String>,
    song_key: String,
}

fn own_signals(sigs: &[MisfitSignal]) -> Vec<OwnSignal<'_>> {
    let mut out = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for sig in sigs.iter().take(MAX_MISFITS) {
        if sig.age_days > MAX_SIGNAL_AGE_DAYS || sig.title.trim().is_empty() || sig.artist.trim().is_empty() {
            continue;
        }
        let Some(main) = place_key(&sig.context) else { continue };
        let mut places = vec![main];
        for g in sig.context_genres.iter().take(3) {
            if let Some(p) = genre_place(g) {
                if !places.contains(&p) {
                    places.push(p);
                }
            }
        }
        let song_key = canonical_song_key(&sig.title, &primary_artist_display(&sig.artist));
        if seen.insert((song_key.clone(), places[0].clone())) {
            out.push(OwnSignal { sig, places, song_key });
        }
    }
    out
}

fn weight(kind: MisfitKind) -> f32 {
    match kind {
        MisfitKind::Removed => W_REMOVED,
        MisfitKind::SkippedEarly => W_SKIPPED,
    }
}

/// Stores the listener's signals as votes (only with `contribute` and a
/// known listener; rate limited, and only places with something new).
pub(super) async fn record(svc: &Services, voter: Option<&str>, contribute: bool, sigs: &[MisfitSignal]) {
    let Some(voter) = voter.filter(|_| contribute) else { return };
    let own = own_signals(sigs);
    if own.is_empty() {
        return;
    }
    let vh = voter_hash(voter);
    // place -> [(song key, artist key, weight)]
    let mut by_place: BTreeMap<String, Vec<(String, String, f32)>> = BTreeMap::new();
    for o in &own {
        let ak = canonical_artist_key(&primary_artist_display(&o.sig.artist));
        for p in &o.places {
            by_place.entry(p.clone()).or_default().push((o.song_key.clone(), ak.clone(), weight(o.sig.kind)));
        }
    }
    let places: Vec<(String, Vec<(String, String, f32)>)> = by_place.into_iter().take(MAX_WRITE_PLACES).collect();
    let books = futures::future::join_all(places.iter().map(|(p, _)| {
        let key = book_key(p);
        async move { cache::get_json::<MisfitBook>(&*svc.cache, &key).await }
    }))
    .await;
    let now_ms = svc.rt.now_ms();
    let mut changed: Vec<(String, MisfitBook)> = Vec::new();
    for ((place, votes), book) in places.into_iter().zip(books) {
        let mut book = book.unwrap_or_default();
        let mut dirty = false;
        for (song, artist, w) in votes {
            let entry = book.songs.entry(song).or_insert_with(|| SongVotes { artist, votes: Vec::new() });
            match entry.votes.iter_mut().find(|v| v.voter == vh) {
                Some(v) if v.weight >= w => {}
                Some(v) => {
                    v.weight = w;
                    v.ts_ms = now_ms;
                    dirty = true;
                }
                None => {
                    entry.votes.push(Vote { voter: vh.clone(), weight: w, ts_ms: now_ms });
                    if entry.votes.len() > MAX_VOTES_PER_SONG {
                        entry.votes.sort_by(|a, b| b.ts_ms.cmp(&a.ts_ms));
                        entry.votes.truncate(MAX_VOTES_PER_SONG);
                    }
                    dirty = true;
                }
            }
        }
        if dirty {
            prune(&mut book, now_ms);
            changed.push((place, book));
        }
    }
    if changed.is_empty() {
        return;
    }
    let allowed = svc.limiter.check_often(&format!("misfit:{vh}"), WRITES_PER_HOUR, 3_600).await == RateDecision::Allowed;
    if !allowed {
        return;
    }
    futures::future::join_all(changed.iter().map(|(p, b)| {
        let key = book_key(p);
        async move { cache::put_json(&*svc.cache, &key, b, BOOK_TTL_S).await }
    }))
    .await;
}

fn prune(book: &mut MisfitBook, now_ms: u64) {
    for s in book.songs.values_mut() {
        s.votes.retain(|v| now_ms.saturating_sub(v.ts_ms) <= VOTE_MAX_AGE_MS);
    }
    book.songs.retain(|_, s| !s.votes.is_empty());
    if book.songs.len() > MAX_SONGS_PER_BOOK {
        let mut all: Vec<(String, SongVotes)> = std::mem::take(&mut book.songs).into_iter().collect();
        all.sort_by(|a, b| {
            let wa: f32 = a.1.votes.iter().map(|v| v.weight).sum();
            let wb: f32 = b.1.votes.iter().map(|v| v.weight).sum();
            wb.total_cmp(&wa)
        });
        all.truncate(MAX_SONGS_PER_BOOK);
        book.songs = all.into_iter().collect();
    }
}

/// What does not fit each of `places`: the crowd's votes plus this
/// listener's own signals.
pub(super) async fn for_places(
    svc: &Services,
    places: &[String],
    own: &[MisfitSignal],
) -> Misfits {
    let mut out = Misfits::default();
    let mut wanted: Vec<String> = Vec::new();
    for p in places {
        if !wanted.contains(p) {
            wanted.push(p.clone());
        }
    }
    wanted.truncate(12);
    if wanted.is_empty() {
        return out;
    }
    for o in own_signals(own) {
        for p in o.places.iter().filter(|p| wanted.contains(p)) {
            let m = out.by_place.entry(p.clone()).or_default();
            match o.sig.kind {
                MisfitKind::Removed => {
                    m.songs_out.insert(o.song_key.clone());
                }
                MisfitKind::SkippedEarly => {
                    m.songs_down.insert(o.song_key.clone());
                }
            }
        }
    }
    let books = futures::future::join_all(wanted.iter().map(|p| {
        let key = book_key(p);
        async move { cache::get_json::<MisfitBook>(&*svc.cache, &key).await }
    }))
    .await;
    let now_ms = svc.rt.now_ms();
    for (place, book) in wanted.iter().zip(books) {
        let Some(book) = book else { continue };
        let m = out.by_place.entry(place.clone()).or_default();
        let mut out_per_artist: HashMap<&str, usize> = HashMap::new();
        for (song, sv) in &book.songs {
            let live: Vec<&Vote> = sv.votes.iter().filter(|v| now_ms.saturating_sub(v.ts_ms) <= VOTE_MAX_AGE_MS).collect();
            let voters = live.iter().map(|v| v.voter.as_str()).collect::<HashSet<_>>().len();
            let total: f32 = live.iter().map(|v| v.weight).sum();
            if voters >= MIN_VOTERS && total >= MIN_WEIGHT {
                m.songs_out.insert(song.clone());
                *out_per_artist.entry(sv.artist.as_str()).or_default() += 1;
            }
        }
        for (artist, n) in out_per_artist {
            if n >= ARTIST_OUT_SONGS && !artist.is_empty() {
                m.artists_out.insert(artist.to_string());
            }
        }
    }
    out
}
