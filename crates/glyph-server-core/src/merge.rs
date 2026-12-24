//! Title/artist normalisation, duplicate detection and merging.
//!
//! Two tracks are the same song when they share an ISRC, or when the
//! normalised title and artist match and the durations differ by at most 3 s
//! (a missing duration is not a mismatch).

use glyph_protocol::{ProviderId, Track};
use std::collections::BTreeSet;

pub const DURATION_TOLERANCE_MS: u64 = 3000;

const NOISE: &[&str] = &[
    "official", "audio", "video", "lyric", "lyrics", "remaster", "remastered", "feat", "ft",
    "featuring", "visualizer", "hd", "hq", "explicit", "mono", "stereo", "version", "radio edit",
    "topic",
];

/// True when `s` contains a noise term as a whole word (or phrase).
fn has_noise(s: &str) -> bool {
    let words = alnum_words(s);
    NOISE.iter().any(|n| contains_words(&words, n))
}

fn fold_char(c: char, out: &mut String) {
    match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' => out.push('a'),
        'ç' | 'ć' | 'č' => out.push('c'),
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ě' => out.push('e'),
        'ì' | 'í' | 'î' | 'ï' | 'ī' => out.push('i'),
        'ñ' | 'ń' => out.push('n'),
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' => out.push('o'),
        'ù' | 'ú' | 'û' | 'ü' | 'ū' => out.push('u'),
        'ý' | 'ÿ' => out.push('y'),
        'š' | 'ś' => out.push('s'),
        'ž' | 'ź' | 'ż' => out.push('z'),
        'ß' => out.push_str("ss"),
        'æ' => out.push_str("ae"),
        'œ' => out.push_str("oe"),
        _ => out.push(c),
    }
}

/// Lowercase diacritic-folded alphanumeric words separated by single spaces.
pub fn plain_words(s: &str) -> String {
    alnum_words(s)
}

fn alnum_words(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_space = true;
    for c in s.chars() {
        if c == '&' {
            if !last_space {
                out.push(' ');
            }
            out.push_str("and ");
            last_space = true;
        } else if c.is_alphanumeric() {
            for lc in c.to_lowercase() {
                fold_char(lc, &mut out);
            }
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    out.trim_end().to_string()
}

/// Strips all bracketed segments `(...)`, `[...]`, `{...}` from a string.
pub fn strip_all_brackets(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0usize;
    for c in s.chars() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// Loose title normalization (strips all bracketed tags like `(Remix)`, `(with X)`, `(Deluxe)`).
pub fn loose_title(title: &str) -> String {
    let stripped = strip_all_brackets(title);
    let candidate = normalize_title(&stripped);
    if candidate.is_empty() {
        normalize_title(title)
    } else {
        candidate
    }
}

/// Canonical form of a single artist name for exact/near-exact cross-service matching:
/// drops `" - Topic"`, folds diacritics, normalizes `&`/`+` to `and`, and drops leading `"the "`.
fn canonical_artist_name(s: &str) -> String {
    let trimmed = s.trim();
    let no_topic = trimmed
        .strip_suffix(" - Topic")
        .or_else(|| trimmed.strip_suffix(" - topic"))
        .unwrap_or(trimmed);
    let replaced = no_topic.replace(" & ", " and ").replace(" + ", " and ");
    let w = alnum_words(&replaced);
    w.strip_prefix("the ").map(str::to_string).unwrap_or(w)
}

/// `true` when two single artist names refer to the same artist across services
/// (handles diacritics, `&`/`and`, leading `The `, `" - Topic"`, and dot/space
/// differences like `R.E.M.` vs `REM` or `Daft Punk` vs `DaftPunk`).
pub fn artist_names_match(a: &str, b: &str) -> bool {
    let ca = canonical_artist_name(a);
    let cb = canonical_artist_name(b);
    if ca.is_empty() || cb.is_empty() {
        return false;
    }
    if ca == cb {
        return true;
    }
    let pa = plain_words(a);
    let pb = plain_words(b);
    if !pa.is_empty() && pa == pb {
        return true;
    }
    let compact_a: String = ca.chars().filter(|c| !c.is_whitespace()).collect();
    let compact_b: String = cb.chars().filter(|c| !c.is_whitespace()).collect();
    compact_a.len() >= 3 && compact_a == compact_b
}

/// Splits a multi-artist credit string into individual normalized artist names.
fn split_artist_credits(s: &str) -> Vec<String> {
    let trimmed = s.trim();
    let no_topic = trimmed
        .strip_suffix(" - Topic")
        .or_else(|| trimmed.strip_suffix(" - topic"))
        .unwrap_or(trimmed);
    let mut parts = vec![no_topic];
    for sep in [",", " feat.", " feat ", " ft.", " ft ", " featuring ", " & ", " x ", " X ", " × ", " / ", " with ", ";", " и "] {
        parts = parts.into_iter().flat_map(|p| p.split(sep)).collect();
    }
    parts.into_iter().map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect()
}

/// Lowercase, drop bracketed noise like "(Official Audio)" / "[Remastered 2011]",
/// cut ` feat. X` tails and ` - Remastered` suffixes, strip punctuation.
pub fn normalize_title(title: &str) -> String {
    let mut kept = String::new();
    let mut depth = 0usize;
    let mut inner = String::new();
    for c in title.chars() {
        match c {
            '(' | '[' => {
                if depth == 0 {
                    inner.clear();
                }
                depth += 1;
            }
            ')' | ']' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    // Keep meaningful brackets such as "(Part 2)"; drop noise.
                    if !has_noise(&inner) {
                        kept.push(' ');
                        kept.push_str(&inner);
                        kept.push(' ');
                    }
                }
            }
            _ if depth > 0 => inner.push(c),
            _ => kept.push(c),
        }
    }
    let mut low = kept.to_lowercase();
    for marker in [" feat.", " feat ", " ft.", " ft ", " featuring "] {
        if let Some(i) = low.find(marker) {
            low.truncate(i);
        }
    }
    if let Some(i) = low.find(" - ") {
        if has_noise(&low[i + 3..]) {
            low.truncate(i);
        }
    }
    alnum_words(&low)
}

/// Primary artist only: drops " - Topic", `feat.` tails and trailing collaborators.
pub fn normalize_artist(artist: &str) -> String {
    let mut low = artist.to_lowercase();
    if let Some(stripped) = low.strip_suffix(" - topic") {
        low = stripped.to_string();
    }
    for marker in [" feat.", " feat ", " ft.", " ft ", " featuring ", ",", " & ", " x ", ";"] {
        if let Some(i) = low.find(marker) {
            low.truncate(i);
        }
    }
    alnum_words(&low)
}

fn contains_words(hay: &str, needle: &str) -> bool {
    if needle.is_empty() || needle.len() > hay.len() {
        return false;
    }
    let hb = hay.as_bytes();
    for (i, _) in hay.match_indices(needle) {
        let left_ok = i == 0 || hb[i - 1] == b' ';
        let right_ok = i + needle.len() == hb.len() || hb[i + needle.len()] == b' ';
        if left_ok && right_ok {
            return true;
        }
    }
    false
}

pub fn artists_match(a: &str, b: &str) -> bool {
    if artist_names_match(a, b) {
        return true;
    }
    let (na, nb) = (normalize_artist(a), normalize_artist(b));
    if !na.is_empty() && !nb.is_empty() && (na == nb || contains_words(&na, &nb) || contains_words(&nb, &na)) {
        return true;
    }
    let ca = split_artist_credits(a);
    let cb = split_artist_credits(b);
    ca.iter().any(|pa| cb.iter().any(|pb| artist_names_match(pa, pb)))
}

pub fn durations_match(a: Option<u64>, b: Option<u64>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.abs_diff(b) <= DURATION_TOLERANCE_MS,
        _ => true,
    }
}

fn isrc_eq(a: &Option<String>, b: &Option<String>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => !a.is_empty() && a.eq_ignore_ascii_case(b),
        _ => false,
    }
}

pub fn is_same_track(a: &Track, b: &Track) -> bool {
    if isrc_eq(&a.isrc, &b.isrc) {
        return true;
    }
    let (ta, tb) = (normalize_title(&a.title), normalize_title(&b.title));
    !ta.is_empty()
        && ta == tb
        && artists_match(&a.artist, &b.artist)
        && durations_match(a.duration_ms, b.duration_ms)
}

/// Jaccard similarity over words, 0.0..=1.0.
pub fn word_similarity(a: &str, b: &str) -> f32 {
    let wa: BTreeSet<&str> = a.split_whitespace().collect();
    let wb: BTreeSet<&str> = b.split_whitespace().collect();
    if wa.is_empty() || wb.is_empty() {
        return 0.0;
    }
    let inter = wa.intersection(&wb).count() as f32;
    let union = wa.union(&wb).count() as f32;
    inter / union
}

/// Dice + containment similarity over normalized titles (also comparing bracket-stripped forms).
pub fn title_similarity(a: &str, b: &str) -> f32 {
    fn score_words(x: &str, y: &str) -> f32 {
        if x.is_empty() || y.is_empty() {
            return 0.0;
        }
        if x == y {
            return 1.0;
        }
        let wx: BTreeSet<&str> = x.split_whitespace().collect();
        let wy: BTreeSet<&str> = y.split_whitespace().collect();
        if wx.is_empty() || wy.is_empty() {
            return 0.0;
        }
        let inter = wx.intersection(&wy).count() as f32;
        let dice = 2.0 * inter / (wx.len() + wy.len()) as f32;
        let contain = inter / wx.len().min(wy.len()) as f32;
        dice.max(contain * 0.85).min(0.99)
    }
    let na = normalize_title(a);
    let nb = normalize_title(b);
    let base = score_words(&na, &nb);
    let la = loose_title(a);
    let lb = loose_title(b);
    base.max(score_words(&la, &lb) * 0.96)
}

/// Preference when choosing which copy of a song is the "primary" one.
pub fn provider_rank(p: ProviderId) -> u8 {
    match p {
        ProviderId::Audius => 0,
        ProviderId::Jamendo => 1,
        ProviderId::SoundCloud => 2,
        ProviderId::YouTube => 3,
        ProviderId::Archive => 4,
        ProviderId::Deezer => 5,
        ProviderId::Spotify => 6,
        _ => 7,
    }
}

/// `true` when `url` points to a YouTube image host (`ytimg.com`, `youtube.com`, `ggpht.com`).
pub fn is_youtube_cover(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let h = host.to_ascii_lowercase();
    ["ytimg.com", "youtube.com", "ggpht.com"]
        .iter()
        .any(|s| h == *s || h.ends_with(&format!(".{s}")))
}

/// Keeps `primary` unless it is missing or a YouTube thumbnail and `other` is
/// a non-YouTube cover.
pub fn prefer_cover(primary: &mut Option<String>, other: &Option<String>) {
    let Some(next) = other.as_deref() else { return };
    if primary.as_deref().is_none_or(|cur| is_youtube_cover(cur) && !is_youtube_cover(next)) {
        *primary = Some(next.to_string());
    }
}

/// Fold `other` into `primary`: record its id under `external_ids` and fill gaps.
pub fn merge_into(primary: &mut Track, other: &Track) {
    // A later catalog result can supply collaborators omitted by a list row.
    if other.artist.len() > primary.artist.len()
        && other.artist.to_lowercase().starts_with(&(primary.artist.to_lowercase() + ", "))
    {
        primary.artist.clone_from(&other.artist);
    }
    let merged_rating = primary.rating().merge(other.rating());
    let keep_rating = primary.explicit_rating.is_some() || other.explicit_rating.is_some();
    if other.source != primary.source {
        primary.external_ids.entry(other.source).or_insert_with(|| other.id.clone());
    }
    for (p, id) in &other.external_ids {
        if *p != primary.source {
            primary.external_ids.entry(*p).or_insert_with(|| id.clone());
        }
    }
    if merged_rating != primary.rating() || keep_rating || merged_rating == glyph_protocol::ExplicitRating::Explicit {
        primary.set_rating(merged_rating);
    }
    macro_rules! fill {
        ($f:ident) => {
            if primary.$f.is_none() {
                primary.$f = other.$f.clone();
            }
        };
    }
    fill!(album);
    fill!(duration_ms);
    prefer_cover(&mut primary.cover_url, &other.cover_url);
    fill!(isrc);
    fill!(permalink);
    primary.popularity = match (primary.popularity, other.popularity) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
}

/// Merge duplicates in one list; the best-ranked provider's copy stays primary.
pub fn dedupe(mut tracks: Vec<Track>) -> Vec<Track> {
    tracks.sort_by_key(|t| provider_rank(t.source));
    let mut merger = Merger::default();
    merger.absorb(tracks);
    merger.seen
}

fn is_catalog(t: &Track) -> bool {
    t.sources().iter().any(|p| matches!(p, ProviderId::Deezer | ProviderId::Spotify))
}

/// Incremental merger for the streaming search. A track keeps its identity
/// (`source`, `id`) once emitted; later duplicates are folded into it and the
/// updated copy is re-emitted so clients can replace it by (`source`, `id`).
#[derive(Default)]
pub struct Merger {
    pub seen: Vec<Track>,
    norm: Vec<(String, String)>,
}

impl Merger {
    /// Returns new tracks plus previously-seen tracks that gained a source, in
    /// the order of `batch`: apps read the provider's own ranking from it.
    pub fn absorb(&mut self, batch: Vec<Track>) -> Vec<Track> {
        let mut touched: Vec<usize> = Vec::new();
        for t in batch {
            let nt = normalize_title(&t.title);
            let na = normalize_artist(&t.artist);
            let matched = self.seen.iter().enumerate().position(|(idx, s)| {
                if isrc_eq(&s.isrc, &t.isrc) {
                    return true;
                }
                let (st, sa) = &self.norm[idx];
                !nt.is_empty()
                    && *st == nt
                    && !sa.is_empty()
                    && (sa == &na || contains_words(sa, &na) || contains_words(&na, sa))
                    && durations_match(s.duration_ms, t.duration_ms)
            });
            if let Some(i) = matched {
                let before = self.seen[i].clone();
                // "Believer (Lyrics)" is a video name: the catalog knows the song's.
                if is_catalog(&t) && !is_catalog(&before) {
                    self.seen[i].title.clone_from(&t.title);
                    self.seen[i].artist.clone_from(&t.artist);
                }
                merge_into(&mut self.seen[i], &t);
                if self.seen[i] != before && !touched.contains(&i) {
                    touched.push(i);
                }
            } else {
                self.seen.push(t);
                self.norm.push((nt, na));
                touched.push(self.seen.len() - 1);
            }
        }
        touched.into_iter().map(|i| self.seen[i].clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::track;
    use ProviderId::*;

    #[test]
    fn normalizes_and_matches_artists_and_titles() {
        assert_eq!(normalize_title("Get Lucky (Official Audio)"), "get lucky");
        assert_eq!(normalize_title("Get Lucky [Remastered 2011]"), "get lucky");
        assert_eq!(normalize_title("Song - Remastered 2009"), "song");
        assert_eq!(normalize_title("Hello (feat. Someone)"), "hello");
        assert_eq!(normalize_title("Hello feat. Someone"), "hello");
        assert_eq!(normalize_title("Track (Part 2)"), "track part 2");
        assert_eq!(normalize_title("  Don't  Stop!! "), "don t stop");
        assert_eq!(normalize_artist("Daft Punk - Topic"), "daft punk");
        assert_eq!(normalize_artist("Daft Punk feat. Pharrell"), "daft punk");
        assert_eq!(normalize_artist("A, B"), "a");
        assert!(artist_names_match("Beyoncé", "Beyonce"));
        assert!(artist_names_match("Måneskin", "Maneskin"));
        assert!(artist_names_match("R.E.M.", "REM"));
        assert!(artist_names_match("Daft Punk", "DaftPunk"));
        assert!(artist_names_match("Simon & Garfunkel", "Simon and Garfunkel"));
        assert!(artist_names_match("The Weeknd", "Weeknd"));
        assert!(artists_match("Artist A, Artist B", "Artist B"));
        assert!(title_similarity("Bad Guy (with Justin Bieber)", "Bad Guy") >= 0.8);
        assert!(title_similarity("Déjà Vu (Deluxe)", "Deja Vu") >= 0.8);
        assert_eq!(word_similarity("a b c", "a b c"), 1.0);
        assert_eq!(word_similarity("a b", "c d"), 0.0);
    }

    #[test]
    fn same_track_and_isrc_rules() {
        let a = track("1", Audius, "Get Lucky", "Daft Punk", 369);
        let b = track("2", YouTube, "Get Lucky (Official Audio)", "Daft Punk - Topic", 371);
        assert!(is_same_track(&a, &b));
        let edge = track("3", Deezer, "Get Lucky", "Daft Punk", 372);
        assert!(is_same_track(&a, &edge));
        let far = track("4", Deezer, "Get Lucky", "Daft Punk", 373);
        assert!(!is_same_track(&a, &far));
        assert!(!is_same_track(&a, &track("5", Deezer, "Get Lucky", "Someone Else", 369)));
        let mut nod = track("6", Archive, "Get Lucky", "Daft Punk", 0);
        nod.duration_ms = None;
        assert!(is_same_track(&a, &nod));

        let mut i1 = track("1", Spotify, "Totally Different", "X", 100);
        let mut i2 = track("2", Deezer, "Another Name", "Y", 300);
        i1.isrc = Some("GBAYE0601498".into());
        i2.isrc = Some("gbaye0601498".into());
        assert!(is_same_track(&i1, &i2));
    }

    #[test]
    fn dedupe_prefers_best_source_and_merges_ids() {
        let yt = track("yt1", YouTube, "Song", "Artist", 200);
        let mut sp = track("sp1", Spotify, "Song", "Artist", 201);
        sp.cover_url = Some("http://cover".into());
        sp.isrc = Some("ISRC1".into());
        let au = track("au1", Audius, "Song", "Artist", 200);
        let other = track("x", Audius, "Other", "Artist", 100);
        let out = dedupe(vec![yt, sp, other, au]);
        assert_eq!(out.len(), 2);
        let song = out.iter().find(|t| t.title == "Song").unwrap();
        assert_eq!(song.source, Audius);
        assert_eq!(song.external_ids.get(&YouTube).unwrap(), "yt1");
        assert_eq!(song.external_ids.get(&Spotify).unwrap(), "sp1");
        assert_eq!(song.cover_url.as_deref(), Some("http://cover"));
        assert_eq!(song.isrc.as_deref(), Some("ISRC1"));
        assert_eq!(song.sources(), vec![Audius, YouTube, Spotify]);
    }

    #[test]
    fn merger_reemits_updated_tracks_only() {
        let mut m = Merger::default();
        let first = m.absorb(vec![track("a", Audius, "S", "A", 100), track("b", Audius, "T", "A", 100)]);
        assert_eq!(first.len(), 2);
        let second = m.absorb(vec![track("y", YouTube, "S", "A", 101), track("z", YouTube, "U", "A", 90)]);
        assert_eq!(second.len(), 2);
        assert_eq!(second[0].id, "a");
        assert_eq!(second[0].external_ids.get(&YouTube).unwrap(), "y");
        assert_eq!(second[1].id, "z");
        // Exact repeat changes nothing -> nothing re-emitted.
        assert!(m.absorb(vec![track("y", YouTube, "S", "A", 101)]).is_empty());
        assert_eq!(m.seen.len(), 3);
    }

    #[test]
    fn merge_prefers_non_youtube_cover_and_preserves_ratings() {
        use glyph_protocol::ExplicitRating;
        let mut yt = track("yt1", YouTube, "Song", "Artist", 200);
        yt.cover_url = Some("https://i.ytimg.com/vi/yt1/hqdefault.jpg".into());
        let mut dz = track("dz1", Deezer, "Song", "Artist", 200);
        dz.cover_url = Some("https://e-cdns-images.dzcdn.net/images/cover/x/500x500.jpg".into());

        let out = dedupe(vec![yt.clone(), dz.clone()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].cover_url, dz.cover_url);

        let mut sp = track("sp1", Spotify, "Song", "Artist", 200);
        sp.cover_url = Some("https://i.scdn.co/image/abc".into());
        let mut merged = sp.clone();
        merge_into(&mut merged, &yt);
        assert_eq!(merged.cover_url, sp.cover_url);

        let mut yt_r = track("yt1", YouTube, "Song", "Artist", 200);
        let mut dz_exp = track("dz1", Deezer, "Song", "Artist", 200);
        dz_exp.set_rating(ExplicitRating::Explicit);
        merge_into(&mut yt_r, &dz_exp);
        assert!(yt_r.explicit && yt_r.rating() == ExplicitRating::Explicit);

        // Deezer "no advice" (Unknown) must not turn a YouTube track into Clean.
        let mut yt2 = track("yt2", YouTube, "Song", "Artist", 200);
        let mut dz_unk = track("dz2", Deezer, "Song", "Artist", 200);
        dz_unk.set_rating(ExplicitRating::Unknown);
        merge_into(&mut yt2, &dz_unk);
        assert!(!yt2.explicit && yt2.rating() == ExplicitRating::Unknown && yt2.explicit_unknown());
    }
}
