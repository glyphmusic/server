//! Shared search results for a musical theme and per-listener theme mixes.

use super::catalog::{cached_or_builtin_tags, fetch_artist_top_tracks, DzTopTracksResp};
use super::misfits::{self, genre_place, place_key, Misfits};
use super::mixes::{mix_subtitle, spread_mix_artists};
use super::onboarding::STARTER_ARTISTS;
use super::{
    canonical_artist_key, canonical_song_key, daily_jitter, fnv1a, primary_artist_display,
    soft_tag_vector_affinity, voter_hash, MAX_NEGATIVE_SIGNALS, MAX_POSITIVE_SIGNALS,
};
use crate::cache::{self, HOUR};
use crate::error::ApiErr;
use crate::merge::plain_words;
use crate::providers::{build_url, deezer, fetch_json};
use crate::traits::{with_timeout, HttpRequest, Services};
use glyph_protocol::taste::{
    genre_default_moods, genre_parent, genre_similarity, mix_genre_fit, mood_energy_valence,
    mood_similarity, ArtistTags, DailyMix, MixTheme, TasteRecommendRequest, TasteThemeRequest,
    TasteThemeResponse, MIX_GENRE_FIT_THRESHOLD,
};
use glyph_protocol::Track;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Shared theme songs stay this long for everyone.
const THEME_POOL_TTL_S: u64 = 12 * HOUR;
/// A theme nobody has songs for is asked again after this.
const THEME_POOL_MISS_TTL_S: u64 = HOUR;
/// A user's personal theme mix stays this long (and only the same day).
const THEME_MIX_TTL_S: u64 = 6 * HOUR;
const THEME_POOL_MAX: usize = 120;
const THEME_TAGGED_ARTISTS: usize = 100;

/// The cached songs of one theme, with the genres of their artists.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ThemePool {
    #[serde(default)]
    tracks: Vec<Track>,
    #[serde(default)]
    artist_tags: Vec<ArtistTags>,
}

#[derive(Deserialize)]
struct DzPlaylistSearchResp {
    #[serde(default)]
    data: Vec<DzPlaylistEntry>,
}
#[derive(Deserialize)]
struct DzPlaylistEntry {
    #[serde(default, deserialize_with = "crate::providers::de_u64_lenient")]
    id: Option<u64>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    nb_tracks: Option<u32>,
    #[serde(default)]
    user: Option<DzPlaylistUser>,
}
#[derive(Deserialize)]
struct DzPlaylistUser {
    #[serde(default)]
    name: String,
}

/// Official Deezer mood radio for a canonical mood (`/radio/{id}/tracks`).
fn deezer_mood_radio_id(mood: &str) -> Option<u64> {
    Some(match mood.to_ascii_lowercase().as_str() {
        "chill" => 37675,
        "melancholic" => 39051,
        "energetic" => 36901,
        "warm" => 39031,
        "upbeat" => 37665,
        _ => return None,
    })
}

fn is_low_energy_theme(theme: &MixTheme) -> bool {
    !theme.moods.is_empty()
        && theme.moods.iter().map(|m| mood_energy_valence(m).0).sum::<f32>() / theme.moods.len() as f32 <= 0.35
}

fn title_contradicts_theme(theme: &MixTheme, title: &str) -> bool {
    if !is_low_energy_theme(theme) {
        return false;
    }
    let tl = title.to_ascii_lowercase();
    ["electro", "hardstyle", "sped up", "nightcore", "montagem", "phonk", "club mix", "remix"]
        .iter()
        .any(|w| tl.contains(w))
}

/// Deezer's genre chart for a canonical genre (`/chart/{id}/tracks`).
fn deezer_genre_id(genre: &str) -> Option<u64> {
    let g = genre.to_ascii_lowercase();
    Some(match g.as_str() {
        "hip-hop" | "rap" | "trap" | "trap & cloud rap" | "drill" | "grime" | "phonk" => 116,
        "pop" | "electropop" | "synthpop" | "art pop" | "indie pop" | "hyperpop" => 132,
        "rock" | "indie rock" | "punk" | "grunge" | "post-punk" | "psychedelic" => 152,
        "alternative" | "indie" | "emo" | "shoegaze" | "dream pop" | "post-rock" => 85,
        "electronic" | "house" | "techno" | "trance" | "drum & bass" | "dubstep" | "uk garage"
        | "idm" | "downtempo" | "synthwave" | "chillwave" | "ambient" | "lo-fi" | "breakcore" => 106,
        "dance" | "disco" | "hardstyle" => 113,
        "jazz" | "bossa nova" => 129,
        "classical" | "instrumental" => 98,
        "soundtrack" => 173,
        "r&b" => 165,
        "soul" | "funk" => 169,
        "reggae" | "dancehall" => 144,
        "metal" | "metalcore" => 464,
        "latin" => 197,
        "folk & acoustic" | "indie folk" => 466,
        "country" => 84,
        "blues" => 153,
        "afrobeats" => 2,
        _ => return genre_parent(genre).and_then(deezer_genre_id),
    })
}

/// Whether an artist with `tags` fits `theme`: `None` when its genres (or,
/// for a mood theme, its moods) are not known.
fn tags_fit_theme(theme: &MixTheme, tags: Option<&ArtistTags>) -> Option<bool> {
    let at = tags?;
    if at.genres.is_empty() && at.moods.is_empty() {
        return None;
    }
    if !theme.genres.is_empty() {
        if at.genres.is_empty() {
            return None;
        }
        let g = theme
            .genres
            .iter()
            .map(|q| mix_genre_fit(&at.genres, q).0)
            .fold(0.0f32, f32::max);
        if g < MIX_GENRE_FIT_THRESHOLD {
            return Some(false);
        }
    }
    if !theme.moods.is_empty() {
        let mut all_moods: Vec<&str> = at.moods.iter().map(String::as_str).collect();
        for g in &at.genres {
            for &gm in genre_default_moods(g) {
                if !all_moods.iter().any(|x| x.eq_ignore_ascii_case(gm)) {
                    all_moods.push(gm);
                }
            }
        }
        if all_moods.is_empty() {
            return if theme.genres.is_empty() { None } else { Some(true) };
        }
        let m = theme
            .moods
            .iter()
            .flat_map(|q| all_moods.iter().map(move |md| mood_similarity(q, md)))
            .fold(0.0f32, f32::max);
        let target_e = theme.moods.iter().map(|q| mood_energy_valence(q).0).sum::<f32>()
            / theme.moods.len() as f32;
        let avg_e = all_moods.iter().map(|md| mood_energy_valence(md).0).sum::<f32>()
            / all_moods.len() as f32;
        let has_intense = all_moods.iter().any(|md| mood_energy_valence(md).0 >= 0.90);
        let has_energetic = all_moods.iter().any(|md| mood_energy_valence(md).0 >= 0.75);
        if target_e <= 0.35 && (has_intense || (has_energetic && m < 0.99) || avg_e > target_e + 0.30) {
            return Some(false);
        }
        if target_e >= 0.75 && avg_e < target_e - 0.32 {
            return Some(false);
        }
        if theme.genres.is_empty() {
            return Some(m >= 0.78);
        }
    }
    Some(true)
}

/// Songs for `theme`, the same for every user: the top playlist named like
/// it, starter artists of the genre and Deezer's chart of its genre. Songs
/// whose artist is known to be of another genre are dropped; chart songs
/// (Deezer's genre charts are mostly the general chart) stay only when their
/// artist is known to fit. Cached for everyone, so only the first search for
/// a theme asks Deezer.
async fn theme_pool(svc: &Services, theme: &MixTheme) -> ThemePool {
    let key = format!("tastetheme:v4:{}", theme.key());
    if let Some(hit) = cache::get_json::<ThemePool>(&*svc.cache, &key).await {
        return hit;
    }
    let timeout = svc.config.provider_timeout_ms.min(3_000);
    // (song, from the chart)
    let mut found: Vec<(Track, bool)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut add = |list: Vec<Track>, chart: bool, found: &mut Vec<(Track, bool)>| {
        for t in list {
            if seen.insert(canonical_song_key(&t.title, &t.artist)) {
                found.push((t, chart));
            }
        }
    };

    // 1. Curated playlists named like the theme ("Chill", "90s Hip-Hop"),
    //    strongly preferring Deezer editorial playlists over random user lists.
    let name = theme.name();
    if !name.is_empty() {
        let url = build_url("https://api.deezer.com/search/playlist", &[("q", name.as_str()), ("limit", "25")]);
        let hits = with_timeout(&*svc.rt, timeout, fetch_json::<DzPlaylistSearchResp>(svc, HttpRequest::get(url)))
            .await
            .and_then(Result::ok);
        let name_l = name.to_ascii_lowercase();
        let want_xmas = ["christmas", "weihnacht", "xmas", "noel"].iter().any(|w| name_l.contains(w));
        let low_e = is_low_energy_theme(theme);
        let mut ranked: Vec<(i32, u64)> = hits
            .map(|r| {
                r.data
                    .into_iter()
                    .filter_map(|p| {
                        let id = p.id?;
                        let n = p.nb_tracks.unwrap_or(0);
                        if n < 15 {
                            return None;
                        }
                        let tl = p.title.to_ascii_lowercase();
                        if !want_xmas && ["christmas", "weihnacht", "xmas", "noel"].iter().any(|w| tl.contains(w)) {
                            return None;
                        }
                        let uname = p.user.map(|u| u.name.to_ascii_lowercase()).unwrap_or_default();
                        let editorial = uname.contains("deezer");
                        let mut score = if editorial { 100 } else { 0 };
                        if n >= 30 && n <= 300 {
                            score += 15;
                        }
                        if low_e && (uname.contains("edm") || uname.contains("dance") || tl.contains("party") || tl.contains("club") || tl.contains("house")) {
                            score -= 40;
                        }
                        Some((score, id))
                    })
                    .collect()
            })
            .unwrap_or_default();
        ranked.sort_by(|a, b| b.0.cmp(&a.0));
        let has_editorial = ranked.first().is_some_and(|(s, _)| *s >= 50);
        let picks: Vec<u64> = ranked
            .into_iter()
            .filter(|(s, _)| !has_editorial || *s >= 50)
            .map(|(_, id)| id)
            .take(2)
            .collect();
        for id in picks {
            let url = build_url(&format!("https://api.deezer.com/playlist/{id}/tracks"), &[("limit", "40")]);
            let list: Vec<Track> = with_timeout(&*svc.rt, timeout, fetch_json::<DzTopTracksResp>(svc, HttpRequest::get(url)))
                .await
                .and_then(Result::ok)
                .map(|r| r.data.into_iter().map(|t| deezer::to_candidate(t).track).collect())
                .unwrap_or_default();
            add(list, false, &mut found);
        }
    }

    // 1b. Official Deezer mood radio for mood-only themes (e.g. Chill Out, Workout).
    if theme.genres.is_empty() {
        if let Some(radio_id) = theme.moods.iter().find_map(|m| deezer_mood_radio_id(m)) {
            let url = build_url(&format!("https://api.deezer.com/radio/{radio_id}/tracks"), &[("limit", "25")]);
            let list: Vec<Track> = with_timeout(&*svc.rt, timeout, fetch_json::<DzTopTracksResp>(svc, HttpRequest::get(url)))
                .await
                .and_then(Result::ok)
                .map(|r| r.data.into_iter().map(|t| deezer::to_candidate(t).track).collect())
                .unwrap_or_default();
            add(list, false, &mut found);
        }
    }

    // 2. Starter artists of the genre or mood (their top songs are cached for a week).
    let starters: Vec<&str> = if !theme.genres.is_empty() {
        STARTER_ARTISTS
            .iter()
            .filter(|(_, g)| theme.genres.iter().any(|q| genre_similarity(q, g) >= 0.8))
            .map(|(a, _)| *a)
            .take(2)
            .collect()
    } else if !theme.moods.is_empty() {
        STARTER_ARTISTS
            .iter()
            .filter(|(_, g)| {
                let at = ArtistTags {
                    genres: vec![(*g).to_string()],
                    moods: genre_default_moods(g).iter().map(|m| (*m).to_string()).collect(),
                    ..Default::default()
                };
                tags_fit_theme(theme, Some(&at)) == Some(true)
            })
            .map(|(a, _)| *a)
            .take(3)
            .collect()
    } else {
        Vec::new()
    };
    for a in starters {
        let top = fetch_artist_top_tracks(svc, a, 8).await;
        add(top, false, &mut found);
    }

    // 3. The genre's chart.
    if let Some(id) = theme.genres.iter().find_map(|g| deezer_genre_id(g)) {
        let url = build_url(&format!("https://api.deezer.com/chart/{id}/tracks"), &[("limit", "40")]);
        let chart: Vec<Track> = with_timeout(&*svc.rt, timeout, fetch_json::<DzTopTracksResp>(svc, HttpRequest::get(url)))
            .await
            .and_then(Result::ok)
            .map(|r| r.data.into_iter().map(|t| deezer::to_candidate(t).track).collect())
            .unwrap_or_default();
        add(chart, true, &mut found);
    }

    // Genres of the songs' artists (cache and built-ins only, no lookups).
    let mut artists: Vec<String> = Vec::new();
    let mut seen_a: HashSet<String> = HashSet::new();
    for (t, _) in &found {
        let a = primary_artist_display(&t.artist);
        if seen_a.insert(canonical_artist_key(&a)) {
            artists.push(a);
        }
        if artists.len() >= THEME_TAGGED_ARTISTS {
            break;
        }
    }
    let tagged = futures::future::join_all(artists.iter().map(|a| cached_or_builtin_tags(svc, a))).await;
    let artist_tags: Vec<ArtistTags> = tagged.into_iter().flatten().filter(|t| !t.genres.is_empty() || !t.moods.is_empty()).collect();
    let by_artist: HashMap<String, &ArtistTags> = artist_tags.iter().map(|t| (canonical_artist_key(&t.artist), t)).collect();

    let tracks: Vec<Track> = found
        .into_iter()
        .filter(|(t, chart)| {
            if title_contradicts_theme(theme, &t.title) {
                return false;
            }
            let fit = tags_fit_theme(theme, by_artist.get(&canonical_artist_key(&primary_artist_display(&t.artist))).copied());
            if *chart { fit == Some(true) } else { fit != Some(false) }
        })
        .map(|(t, _)| t)
        .take(THEME_POOL_MAX)
        .collect();

    let pool = ThemePool { tracks, artist_tags };
    let ttl = if pool.tracks.is_empty() { THEME_POOL_MISS_TTL_S } else { THEME_POOL_TTL_S };
    cache::put_json(&*svc.cache, &key, &pool, ttl).await;
    pool
}

/// Fetches top tracks for up to 3 of the user's positive artists (and 2 of
/// their similar artists) whose tags fit `theme`, so the personal mix reflects
/// the user's actual taste instead of only generic editorial tracks.
async fn taste_theme_tracks(svc: &Services, theme: &MixTheme, taste: &TasteRecommendRequest) -> (Vec<Track>, Vec<ArtistTags>) {
    let mut seed_names: Vec<String> = Vec::new();
    let mut seed_seen: HashSet<String> = HashSet::new();
    for sig in taste.positive_artists.iter().take(18) {
        if !sig.weight.is_finite() || sig.weight < 0.25 {
            continue;
        }
        let a = primary_artist_display(&sig.artist);
        let k = canonical_artist_key(&a);
        if !k.is_empty() && seed_seen.insert(k) {
            seed_names.push(a);
        }
    }
    let tagged = futures::future::join_all(seed_names.iter().map(|a| cached_or_builtin_tags(svc, a))).await;
    let mut fitting_artists: Vec<String> = Vec::new();
    let mut similar_candidates: Vec<String> = Vec::new();
    let mut extra_tags: Vec<ArtistTags> = Vec::new();
    for (name, at_opt) in seed_names.into_iter().zip(tagged) {
        if let Some(at) = at_opt {
            if tags_fit_theme(theme, Some(&at)) == Some(true) {
                if fitting_artists.len() < 3 {
                    fitting_artists.push(name);
                }
                for sim in &at.similar {
                    let sk = canonical_artist_key(sim);
                    if !sk.is_empty() && seed_seen.insert(sk) {
                        similar_candidates.push(sim.clone());
                    }
                }
                extra_tags.push(at);
            }
        }
    }
    let sim_tagged = futures::future::join_all(similar_candidates.iter().take(6).map(|a| cached_or_builtin_tags(svc, a))).await;
    for (name, at_opt) in similar_candidates.into_iter().take(6).zip(sim_tagged) {
        if let Some(at) = at_opt {
            if tags_fit_theme(theme, Some(&at)) == Some(true) {
                fitting_artists.push(name);
                extra_tags.push(at);
                if fitting_artists.len() >= 5 {
                    break;
                }
            }
        }
    }
    let top_lists = futures::future::join_all(fitting_artists.iter().map(|a| fetch_artist_top_tracks(svc, a, 5))).await;
    let mut out: Vec<Track> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for list in top_lists {
        for t in list {
            if !title_contradicts_theme(theme, &t.title) && seen.insert(canonical_song_key(&t.title, &t.artist)) {
                out.push(t);
            }
        }
    }
    (out, extra_tags)
}

/// The user's personal mix of `pool` + taste-matched `extra`, ranked by `taste`.
fn personal_theme_mix(
    pool: &ThemePool,
    extra_tracks: &[Track],
    extra_tags: &[ArtistTags],
    theme: &MixTheme,
    taste: &TasteRecommendRequest,
    hide_explicit: bool,
    places: &[String],
    misfits: &Misfits,
) -> Option<DailyMix> {
    let mut artist_aff: HashMap<String, f32> = HashMap::new();
    for sig in taste.positive_artists.iter().take(MAX_POSITIVE_SIGNALS) {
        let k = canonical_artist_key(&sig.artist);
        if !k.is_empty() && sig.weight.is_finite() {
            artist_aff.insert(k, sig.weight.clamp(0.0, 1.0));
        }
    }
    let negative: HashSet<String> = taste.negative_artists.iter().take(MAX_NEGATIVE_SIGNALS).map(|a| canonical_artist_key(a)).collect();
    let disliked: HashSet<&String> = taste.disliked_track_keys.iter().collect();
    let known: HashSet<&String> = taste.known_track_keys.iter().collect();
    let user_genres: HashMap<String, f32> =
        taste.genre_scores.iter().filter(|s| s.score.is_finite()).map(|s| (s.tag.clone(), s.score.clamp(-1.0, 1.0))).collect();
    let user_moods: HashMap<String, f32> =
        taste.mood_scores.iter().filter(|s| s.score.is_finite()).map(|s| (s.tag.clone(), s.score.clamp(-1.0, 1.0))).collect();
    let mut tags: HashMap<String, &ArtistTags> = pool.artist_tags.iter().map(|t| (canonical_artist_key(&t.artist), t)).collect();
    for t in extra_tags {
        tags.entry(canonical_artist_key(&t.artist)).or_insert(t);
    }
    let key = theme.key();

    let mut scored: Vec<(Track, f32)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (t, is_taste_extra) in extra_tracks.iter().map(|t| (t, true)).chain(pool.tracks.iter().map(|t| (t, false))) {
        if hide_explicit && t.maybe_explicit() {
            continue;
        }
        let ak = canonical_artist_key(&primary_artist_display(&t.artist));
        let sk = canonical_song_key(&t.title, &t.artist);
        if ak.is_empty() || negative.contains(&ak) || disliked.contains(&sk) || misfits.is_out(places, &sk, &ak) || !seen.insert(sk.clone()) {
            continue;
        }
        let tag_aff = tags
            .get(&ak)
            .map(|at| soft_tag_vector_affinity(&at.genres, &at.moods, &user_genres, &user_moods))
            .unwrap_or(0.0);
        let known_pen = if known.contains(&sk) { -0.45 } else { 0.0 };
        let taste_boost = if is_taste_extra { 0.25 } else { 0.0 };
        let s = artist_aff.get(&ak).copied().unwrap_or(0.0) * 1.1 + tag_aff * 0.8 + taste_boost + known_pen + daily_jitter(&taste.date_key, &key, &t.id)
            - misfits.penalty(places, &sk);
        if s.is_finite() && s > -0.3 {
            scored.push((t.clone(), s));
        }
    }
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.id.cmp(&b.0.id)));
    let tracks = spread_mix_artists(scored.into_iter().map(|(t, _)| t).collect(), 2, 25);
    if tracks.len() < 5 {
        return None;
    }
    Some(DailyMix {
        id: format!("search-{key}"),
        kind: "theme".into(),
        title: theme.title(),
        subtitle: mix_subtitle(&tracks, None),
        tags: theme.tags(),
        accent_hue: (fnv1a(&key) % 360) as u16,
        tracks,
    })
}

/// `POST /v1/taste/theme`: songs for a searched theme ("hip hop", "chill"),
/// shared by everyone and cached; with `taste`, also the user's personal
/// theme mix, cached for this user (by hashed id) for the day.
pub async fn theme(svc: &Services, voter: Option<&str>, req: TasteThemeRequest) -> Result<TasteThemeResponse, ApiErr> {
    let theme = if req.theme.is_empty() {
        req.query.as_deref().filter(|q| q.len() <= 120).and_then(MixTheme::from_query).unwrap_or_default()
    } else {
        req.theme.clone()
    }
    .cleaned();
    // Not a theme ("Daft Punk"): nothing to look up.
    if theme.is_empty() {
        return Ok(TasteThemeResponse::default());
    }
    let mut pool = theme_pool(svc, &theme).await;
    // Songs listeners said do not fit this theme (or its genres) leave it.
    let mut places: Vec<String> = place_key(&format!("theme:{}", theme.key())).into_iter().collect();
    places.extend(theme.genres.iter().filter_map(|g| genre_place(g)));
    let own: &[glyph_protocol::taste::MisfitSignal] = req.taste.as_ref().map_or(&[], |t| t.misfits.as_slice());
    let (misfit_book, ()) = futures::join!(
        misfits::for_places(svc, &places, own),
        misfits::record(svc, voter, req.taste.as_ref().is_some_and(|t| t.contribute), own),
    );
    pool.tracks.retain(|t| {
        !misfit_book.is_out(&places, &canonical_song_key(&t.title, &t.artist), &canonical_artist_key(&primary_artist_display(&t.artist)))
    });
    let mix = match (&req.taste, voter) {
        (Some(taste), Some(v)) => {
            // A new own removal or skip makes the mix again.
            let own_fp = fnv1a(&own.iter().map(|m| format!("{}|{}|{}", m.title, m.artist, m.context)).collect::<Vec<_>>().join(";"));
            let mix_key = format!(
                "tastetheme:mix:v5:{}:{}:{}:{}:{:x}",
                voter_hash(v),
                theme.key(),
                plain_words(&taste.date_key),
                u8::from(req.hide_explicit),
                own_fp
            );
            match cache::get_json::<Option<DailyMix>>(&*svc.cache, &mix_key).await {
                Some(hit) => hit,
                None => {
                    let (extra_tracks, extra_tags) = taste_theme_tracks(svc, &theme, taste).await;
                    let m = personal_theme_mix(&pool, &extra_tracks, &extra_tags, &theme, taste, req.hide_explicit, &places, &misfit_book);
                    cache::put_json(&*svc.cache, &mix_key, &m, THEME_MIX_TTL_S).await;
                    m
                }
            }
        }
        (Some(taste), None) => {
            let (extra_tracks, extra_tags) = taste_theme_tracks(svc, &theme, taste).await;
            personal_theme_mix(&pool, &extra_tracks, &extra_tags, &theme, taste, req.hide_explicit, &places, &misfit_book)
        }
        _ => None,
    };
    let tracks: Vec<Track> = if req.hide_explicit {
        pool.tracks.into_iter().filter(|t| !t.maybe_explicit()).collect()
    } else {
        pool.tracks
    };
    Ok(TasteThemeResponse { tracks, artist_tags: pool.artist_tags, mix })
}
