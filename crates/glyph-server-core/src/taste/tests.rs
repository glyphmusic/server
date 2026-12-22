use super::collaborative::{cooccur_key, CoOccurNode};
use super::{canonical_artist_key, collab, recommend, tags_batch};
use crate::cache::{self, DAY, HOUR};
use crate::error::ApiErr;
use crate::testutil::*;
use futures::executor::block_on;
use glyph_protocol::taste::{
    ListeningMode, MisfitKind, MisfitSignal, MixTheme, SessionEventContext, SessionEventOutcome, SessionEventSignal,
    TasteArtistSignal, TasteCollabRequest, TastePurpose, TasteRecommendRequest, TasteSeedTrack,
    TasteSessionContext, TasteTagSignal, TasteTagsRequest, TasteThemeRequest, TasteThemeResponse,
};
use glyph_protocol::{ProviderId, SimilarResponse, Track};

fn sig(artist: &str, weight: f32) -> TasteArtistSignal {
    TasteArtistSignal {
        artist: artist.into(),
        weight,
        recent_weight: None,
    }
}

fn mk_track(title: &str, artist: &str) -> Track {
    Track {
        id: format!("{artist}:{title}"),
        source: ProviderId::Deezer,
        title: title.into(),
        artist: artist.into(),
        album: None,
        duration_ms: Some(210_000),
        cover_url: Some("https://img.example/c.jpg".into()),
        isrc: None,
        permalink: None,
        external_ids: Default::default(),
        explicit: false,
        explicit_rating: None,
        popularity: None,
    }
}

#[test]
fn tags_batch_merges_lastfm_and_deezer_with_eras_and_single_objects() {
    let h = harness(all_secrets());
    h.http.on(
        "ws.audioscrobbler.com",
        200,
        r#"{"toptags":{"tag":[{"name":"psychedelic rock","count":100},{"name":"2010s","count":85},{"name":"seen live","count":90},{"name":"dream pop","count":60}]},"similarartists":{"artist":[{"name":"Pond"},{"name":"MGMT"}]}}"#,
    );
    h.http.on("api.deezer.com/search/artist", 200, r#"{"data":[{"id":42,"name":"Tame Impala","nb_fan":3000000}]}"#);
    h.http.on("api.deezer.com/artist/42/albums", 200, r#"{"data":[{"genre_id":85}]}"#);
    h.http.on("api.deezer.com/artist/42/related", 200, r#"{"data":[{"name":"Unknown Mortal Orchestra"}]}"#);

    let resp = block_on(tags_batch(&h.svc, TasteTagsRequest { artists: vec!["Tame Impala".into(), "tame impala".into(), "".into()] })).unwrap();
    assert_eq!(resp.items.len(), 1);
    let item = &resp.items[0];
    assert!(item.genres.contains(&"Psychedelic".to_string()) && item.genres.contains(&"Dream Pop".to_string()) && item.genres.contains(&"Alternative".to_string()));
    assert_eq!(item.eras, vec!["2010s"]);
    assert!(item.similar.contains(&"Pond".to_string()) && item.similar.contains(&"Unknown Mortal Orchestra".to_string()));

    let legacy = glyph_protocol::taste::ArtistTags {
        artist: "Example".into(),
        genres: vec!["Electronic".into(), "Techno".into()],
        tags: vec!["electronic".into(), "melodic techno".into()],
        ..Default::default()
    };
    block_on(cache::put_json(&*h.svc.cache, "tastetag:v1:example", &legacy, DAY));
    let cached = block_on(tags_batch(&h.svc, TasteTagsRequest { artists: vec!["Example".into()] })).unwrap();
    assert_eq!(cached.items[0].genres, ["Melodic Techno"]);

    let h2 = harness(all_secrets());
    h2.http.on("ws.audioscrobbler.com", 200, r#"{"toptags":{"tag":{"name":"shoegaze","count":"50"}},"similarartists":{"artist":{"name":"Slowdive"}}}"#);
    let resp2 = block_on(tags_batch(&h2.svc, TasteTagsRequest { artists: vec!["My Bloody Valentine".into()] })).unwrap();
    assert_eq!((resp2.items[0].genres.clone(), resp2.items[0].similar.clone()), (vec!["Shoegaze".into()], vec!["Slowdive".into()]));
}

#[test]
fn collaborative_filtering_hub_demotes_contrasts_negatives_and_dedupes() {
    let h = harness(Default::default());
    let _ = block_on(collab(&h.svc, Some("acc:user_a"), TasteCollabRequest {
        positive: vec![sig("Tame Impala", 0.9), sig("Men I Trust", 0.85), sig("Crumb", 0.8)],
        session_pairs: vec![("Tame Impala".into(), "Crumb".into())],
        limit: Some(10),
        contribute: true,
        ..Default::default()
    })).unwrap();
    let _ = block_on(collab(&h.svc, Some("acc:user_b"), TasteCollabRequest {
        positive: vec![sig("Tame Impala", 1.0), sig("Men I Trust", 0.7), sig("Khruangbin", 0.9)],
        limit: Some(10),
        contribute: true,
        ..Default::default()
    })).unwrap();
    let rec = block_on(collab(&h.svc, Some("acc:user_c"), TasteCollabRequest {
        positive: vec![sig("Tame Impala", 0.9), sig("Men I Trust", 0.8)],
        negative: vec!["Khruangbin".into()],
        limit: Some(10),
        contribute: false,
        ..Default::default()
    })).unwrap();
    assert!(rec.model_ready && rec.contributors >= 2 && rec.recommendations.len() == 1);
    assert_eq!(rec.recommendations[0].artist, "Crumb");
    assert!(rec.recommendations[0].collaborative && !rec.recommendations[0].because_of.is_empty());

    // Same voter stuffing is deduped.
    let h2 = harness(Default::default());
    let req = TasteCollabRequest { positive: vec![sig("Artist A", 1.0), sig("Artist B", 1.0)], contribute: true, ..Default::default() };
    let _ = block_on(collab(&h2.svc, Some("acc:spammer"), req.clone())).unwrap();
    h2.rt.advance(2 * HOUR * 1000);
    let _ = block_on(collab(&h2.svc, Some("acc:spammer"), req)).unwrap();
    let node: CoOccurNode = block_on(cache::get_json(&*h2.svc.cache, &cooccur_key("artist a"))).unwrap();
    assert_eq!((node.total_voters, node.neighbors["artist b"].co_voters), (1, 1));
}

#[test]
fn server_recommend_infers_vibe_reset_pivots_away_from_skipped_genre_and_builds_mixes() {
    let h = harness(Default::default());
    // Pre-populate cached artist top tracks so the test exercises full server ranking & mixes offline.
    block_on(cache::put_json(
        &*h.svc.cache,
        "tastetop:v1:men i trust",
        &SimilarResponse {
            tracks: vec![
                mk_track("Show Me How", "Men I Trust"),
                mk_track("Lauren", "Men I Trust"),
                mk_track("Numb", "Men I Trust"),
            ],
        },
        DAY,
    ));
    block_on(cache::put_json(
        &*h.svc.cache,
        "tastetop:v1:beach house",
        &SimilarResponse {
            tracks: vec![
                mk_track("Space Song", "Beach House"),
                mk_track("Myth", "Beach House"),
            ],
        },
        DAY,
    ));
    block_on(cache::put_json(
        &*h.svc.cache,
        "tastetop:v1:metallica",
        &SimilarResponse {
            tracks: vec![
                mk_track("Enter Sandman", "Metallica"),
                mk_track("Master of Puppets", "Metallica"),
            ],
        },
        DAY,
    ));
    block_on(cache::put_json(
        &*h.svc.cache,
        "tastetop:v1:crumb",
        &SimilarResponse {
            tracks: vec![
                mk_track("Locket", "Crumb"),
                mk_track("Ghostride", "Crumb"),
            ],
        },
        DAY,
    ));

    // Seed community CF: Men I Trust -> Beach House & Crumb.
    let _ = block_on(collab(
        &h.svc,
        Some("acc:community1"),
        TasteCollabRequest {
            positive: vec![sig("Men I Trust", 0.9), sig("Beach House", 0.9), sig("Crumb", 0.85)],
            contribute: true,
            ..Default::default()
        },
    ))
    .unwrap();

    // User likes both Metallica & Men I Trust long-term, BUT just skipped 2 Metallica songs in a row!
    let req = TasteRecommendRequest {
        purpose: TastePurpose::Home,
        positive_artists: vec![sig("Metallica", 0.95), sig("Men I Trust", 0.85)],
        seed_tracks: vec![
            TasteSeedTrack { title: "Enter Sandman".into(), artist: "Metallica".into(), album: None, weight: 1.0, is_session: true },
            TasteSeedTrack { title: "Show Me How".into(), artist: "Men I Trust".into(), album: None, weight: 0.9, is_session: false },
        ],
        familiar_tracks: vec![
            mk_track("Show Me How", "Men I Trust"),
            mk_track("Let It Happen", "Tame Impala"),
            mk_track("Enter Sandman", "Metallica"),
        ],
        known_track_keys: vec!["show me how|men i trust".into()],
        genre_scores: vec![
            TasteTagSignal { tag: "Metal".into(), score: 0.9 },
            TasteTagSignal { tag: "Dream Pop".into(), score: 0.85 },
        ],
        mood_scores: vec![
            TasteTagSignal { tag: "Intense".into(), score: 0.8 },
            TasteTagSignal { tag: "Dreamy".into(), score: 0.85 },
        ],
        session: TasteSessionContext {
            recent_events: vec![
                SessionEventSignal {
                    title: "Enter Sandman".into(),
                    artist: "Metallica".into(),
                    album: None,
                    outcome: SessionEventOutcome::SkippedEarly,
                    context: SessionEventContext::Radio,
                    age_mins: 1,
                },
                SessionEventSignal {
                    title: "Master of Puppets".into(),
                    artist: "Metallica".into(),
                    album: None,
                    outcome: SessionEventOutcome::SkippedEarly,
                    context: SessionEventContext::Radio,
                    age_mins: 2,
                },
            ],
            recent_skip_streak: 2,
            hour: 23,
            is_weekend: false,
            ..Default::default()
        },
        variety_preference: 0.6,
        date_key: "2026-11-23".into(),
        limit: Some(10),
        contribute: false,
        ..Default::default()
    };

    let resp = block_on(recommend(&h.svc, Some("acc:tester"), req)).unwrap();
    assert_eq!(resp.engine, "server");
    assert_eq!(resp.intent.mode, ListeningMode::VibeReset);
    assert!(resp.intent.vibe_pivot);
    assert!(!resp.recommendations.is_empty());
    // Top recommendation should pivot to Dream Pop / Psychedelic (Beach House / Crumb / Men I Trust), NOT Metallica!
    assert_ne!(canonical_artist_key(&resp.recommendations[0].track.artist), "metallica");
    // Known track must not appear in fresh recommendations.
    assert!(!resp.recommendations.iter().any(|r| r.track.title == "Show Me How"));
    // Server built Daily Mixes including an intent/pivot mix!
    assert!(resp.mixes.iter().any(|m| m.kind == "intent"));

    // Broad Electronic/Pop artists must not leak into a Dance mix on the server either.
    let h_dance = harness(Default::default());
    for (artist, genres) in [
        ("DJ UNIVXRSEL", vec!["Dance"]),
        ("Aloboi", vec!["Electronic"]),
        ("Kryd", vec!["Electronic", "Alternative"]),
        ("Kali Uchis", vec!["Pop", "Latin", "R&B"]),
        ("BoyWithUke", vec!["Pop", "Alternative", "Rock"]),
        ("The Living Tombstone", vec!["Alternative", "Soundtrack", "Electronic", "Rock"]),
    ] {
        let k = format!("tastetag:v1:{}", canonical_artist_key(artist));
        block_on(cache::put_json(
            &*h_dance.svc.cache,
            &k,
            &glyph_protocol::taste::ArtistTags {
                artist: artist.into(),
                genres: genres.into_iter().map(String::from).collect(),
                ..Default::default()
            },
            DAY,
        ));
    }
    let dance_req = TasteRecommendRequest {
        purpose: TastePurpose::Home,
        positive_artists: vec![
            sig("DJ UNIVXRSEL", 1.0),
            sig("Aloboi", 0.9),
            sig("Kali Uchis", 0.9),
            sig("BoyWithUke", 0.85),
            sig("The Living Tombstone", 0.85),
            sig("Kryd", 0.8),
        ],
        familiar_tracks: vec![
            mk_track("THE GREATEST", "DJ UNIVXRSEL"),
            mk_track("Want To Love", "Aloboi"),
            mk_track("Give Me More", "Aloboi"),
            mk_track("Dark Horse", "Kryd"),
            mk_track("fue mejor", "Kali Uchis"),
            mk_track("telepatia", "Kali Uchis"),
            mk_track("Migraine", "BoyWithUke"),
            mk_track("Sick of U", "BoyWithUke"),
            mk_track("Five Nights at Freddy's", "The Living Tombstone"),
            mk_track("Discord", "The Living Tombstone"),
        ],
        genre_scores: vec![
            TasteTagSignal { tag: "Dance".into(), score: 1.0 },
            TasteTagSignal { tag: "Electronic".into(), score: 0.9 },
            TasteTagSignal { tag: "Pop".into(), score: 0.85 },
            TasteTagSignal { tag: "Alternative".into(), score: 0.8 },
        ],
        date_key: "2026-12-20".into(),
        limit: Some(10),
        contribute: false,
        ..Default::default()
    };
    let dance_resp = block_on(recommend(&h_dance.svc, Some("acc:tester"), dance_req)).unwrap();
    assert!(
        !dance_resp.mixes.iter().any(|m| m.kind == "genre" && m.tags.iter().any(|g| g == "Dance")),
        "expected no phantom Dance mix from 1 Dance artist + Pop/Electronic artists"
    );
    let elec_mix = dance_resp.mixes.iter().find(|m| m.kind == "genre" && m.tags.iter().any(|g| g == "Electronic"));
    assert!(elec_mix.is_some(), "expected Electronic mix from Aloboi + Kryd + DJ UNIVXRSEL");
    if let Some(em) = elec_mix {
        assert!(!em.tracks.iter().any(|t| t.artist == "Kali Uchis" || t.artist == "BoyWithUke"));
    }
}

#[test]
fn theme_songs_are_cached_for_everyone_and_mixes_per_user() {
    let h = harness(Default::default());
    h.http.on(
        "api.deezer.com/chart/116",
        200,
        r#"{"data":[
                {"id":1,"title":"DNA.","duration":185,"artist":{"name":"Kendrick Lamar"},"album":{"title":"DAMN."}},
                {"id":2,"title":"HUMBLE.","duration":177,"artist":{"name":"Kendrick Lamar"},"album":{"title":"DAMN."}},
                {"id":3,"title":"SICKO MODE","duration":312,"artist":{"name":"Travis Scott"},"album":{"title":"ASTROWORLD"}},
                {"id":4,"title":"EARFQUAKE","duration":190,"artist":{"name":"Tyler, The Creator"},"album":{"title":"IGOR"}},
                {"id":5,"title":"Feel Good Inc.","duration":221,"artist":{"name":"Gorillaz"},"album":{"title":"Demon Days"}},
                {"id":6,"title":"Aruarian Dance","duration":200,"artist":{"name":"Nujabes"},"album":{"title":"Samurai Champloo"}},
                {"id":7,"title":"Enter Sandman","duration":331,"artist":{"name":"Metallica"},"album":{"title":"Metallica"}},
                {"id":8,"title":"Christmas Song","duration":200,"artist":{"name":"Some Unknown Singer"},"album":{"title":"Xmas"}}
            ]}"#,
    );
    h.http.on("api.deezer.com/search/playlist", 200, r#"{"data":[]}"#);
    h.http.on("api.deezer.com/search/artist", 200, r#"{"data":[]}"#);

    let theme = MixTheme::from_query("hip hop").unwrap();
    let shared = block_on(theme_req(&h, None, &theme, None)).unwrap();
    // Chart songs of another genre (Metallica) or of an unknown artist are dropped.
    assert_eq!(shared.tracks.len(), 6);
    assert!(!shared.tracks.iter().any(|t| t.artist == "Metallica" || t.artist == "Some Unknown Singer"));
    assert!(shared.mix.is_none());
    assert!(shared.artist_tags.iter().any(|t| t.genres.iter().any(|g| g == "Hip-Hop")));

    let taste = TasteRecommendRequest {
        positive_artists: vec![sig("Kendrick Lamar", 1.0)],
        negative_artists: vec!["Gorillaz".into()],
        date_key: "2026-11-29".into(),
        ..Default::default()
    };
    let mine = block_on(theme_req(&h, Some("acc:user_a"), &theme, Some(taste.clone()))).unwrap();
    let mix = mine.mix.expect("personal mix");
    assert_eq!(mix.kind, "theme");
    assert_eq!(mix.title, "Hip-Hop Mix");
    assert!(mix.tracks.iter().any(|t| t.artist == "Kendrick Lamar"));
    assert!(!mix.tracks.iter().any(|t| t.artist == "Gorillaz"));
    let again = block_on(theme_req(&h, Some("acc:user_a"), &theme, Some(taste))).unwrap();
    assert_eq!(again.mix, Some(mix));
    // Only the first search for the theme asked Deezer.
    assert_eq!(h.http.call_count("api.deezer.com/chart/116"), 1);

    // The web player sends the search text; an artist name is no theme.
    let by_text = TasteThemeRequest { query: Some("Hip-Hop".into()), ..Default::default() };
    assert_eq!(block_on(super::theme(&h.svc, None, by_text)).unwrap().tracks.len(), 6);
    let artist = TasteThemeRequest { query: Some("Daft Punk".into()), ..Default::default() };
    assert!(block_on(super::theme(&h.svc, None, artist)).unwrap().tracks.is_empty());

    // "Does not fit here": one person removing a song takes it out only for
    // them; once a second person skips it early, it is out for everyone.
    let has_feel_good = |r: &TasteThemeResponse| r.tracks.iter().any(|t| t.title == "Feel Good Inc.");
    let misfit = |kind| MisfitSignal {
        title: "Feel Good Inc.".into(),
        artist: "Gorillaz".into(),
        context: format!("theme:{}", theme.key()),
        context_genres: vec!["Hip-Hop".into()],
        kind,
        age_days: 0,
    };
    let with = |kind| TasteRecommendRequest { misfits: vec![misfit(kind)], contribute: true, date_key: "2026-11-29".into(), ..Default::default() };
    let b = block_on(theme_req(&h, Some("acc:user_b"), &theme, Some(with(MisfitKind::Removed)))).unwrap();
    assert!(!has_feel_good(&b));
    assert!(has_feel_good(&block_on(theme_req(&h, None, &theme, None)).unwrap()));
    // The same person again does not count twice.
    block_on(theme_req(&h, Some("acc:user_b"), &theme, Some(with(MisfitKind::SkippedEarly)))).unwrap();
    assert!(has_feel_good(&block_on(theme_req(&h, None, &theme, None)).unwrap()));
    block_on(theme_req(&h, Some("acc:user_c"), &theme, Some(with(MisfitKind::SkippedEarly)))).unwrap();
    assert!(!has_feel_good(&block_on(theme_req(&h, None, &theme, None)).unwrap()));
}

async fn theme_req(
    h: &Harness,
    voter: Option<&str>,
    theme: &MixTheme,
    taste: Option<TasteRecommendRequest>,
) -> Result<TasteThemeResponse, ApiErr> {
    super::theme(&h.svc, voter, TasteThemeRequest { theme: theme.clone(), hide_explicit: false, taste, query: None }).await
}

/// The listener also loves phonk: a radio of a pop song must not get it, even
/// though both artists are tagged "Electronic".
#[test]
fn radio_leaves_out_favourites_that_are_not_related_to_the_seed() {
    let h = harness(Default::default());
    for (artist, top) in [("Pop Friend", "Pop Song"), ("Phonk Act", "Phonk Song")] {
        let tracks = vec![mk_track(top, artist)];
        block_on(cache::put_json(&*h.svc.cache, &format!("tastetop:v1:{}", canonical_artist_key(artist)), &SimilarResponse { tracks }, DAY));
    }
    for (artist, genre, similar) in [
        ("Pop Seed", "Pop", vec!["Pop Friend".to_string()]),
        ("Phonk Fan Pick", "Dance", vec!["Phonk Act".to_string()]),
        ("Phonk Act", "Electronic", vec![]),
    ] {
        let tags = glyph_protocol::taste::ArtistTags {
            artist: artist.into(),
            genres: vec![genre.into(), "Electronic".into()],
            similar,
            ..Default::default()
        };
        block_on(cache::put_json(&*h.svc.cache, &format!("tastetag:v1:{}", canonical_artist_key(artist)), &tags, DAY));
    }
    let community = TasteCollabRequest {
        positive: vec![sig("Phonk Fan Pick", 0.9), sig("Phonk Act", 0.9)],
        contribute: true,
        ..Default::default()
    };
    block_on(collab(&h.svc, Some("acc:community1"), community)).unwrap();

    let req = TasteRecommendRequest {
        purpose: TastePurpose::Radio,
        positive_artists: vec![sig("Phonk Fan Pick", 1.0)],
        seed_tracks: vec![TasteSeedTrack { title: "Seed Song".into(), artist: "Pop Seed".into(), album: None, weight: 1.0, is_session: true }],
        genre_scores: vec![TasteTagSignal { tag: "Electronic".into(), score: 1.0 }],
        ..Default::default()
    };
    let resp = block_on(recommend(&h.svc, Some("acc:tester"), req)).unwrap();
    assert!(resp.collab.recommendations.iter().any(|r| r.artist == "Phonk Act"));
    let artists: Vec<&str> = resp.recommendations.iter().map(|r| r.track.artist.as_str()).collect();
    assert_eq!(artists, ["Pop Friend"]);
}

/// Without Last.fm, Deezer only says "electronic" or "pop". Song titles and
/// Glyph's own list must fill in, also for answers older servers cached.
#[test]
fn rough_genres_are_refined_when_lastfm_refuses() {
    let h = harness(all_secrets());
    h.http.on("ws.audioscrobbler.com", 403, r#"{"error":26,"message":"suspended"}"#);
    h.http.on("search/artist?q=Phonk", 200, r#"{"data":[{"id":1,"name":"Phonk Maker"}]}"#);
    h.http.on("search/artist?q=Pop", 200, r#"{"data":[{"id":2,"name":"Pop Singer"}]}"#);
    h.http.on("/albums", 200, r#"{"data":[{"genre_id":106}]}"#);
    h.http.on("/related", 200, r#"{"data":[]}"#);
    let top = |titles: &[&str], artist: &str| SimilarResponse { tracks: titles.iter().map(|t| mk_track(t, artist)).collect() };
    let phonk = top(&["MONTAGEM X (Slowed)", "RED FUNK (Ultra Slowed)", "BREGA Y", "Veneno"], "Phonk Maker");
    let pop = top(&["Love", "Love (Phonk)", "Winter", "Home", "Star"], "Pop Singer");
    block_on(cache::put_json(&*h.svc.cache, "tastetop:v1:phonk maker", &phonk, DAY));
    block_on(cache::put_json(&*h.svc.cache, "tastetop:v1:pop singer", &pop, DAY));
    for (name, genre) in [("Phonk Maker", "Electronic"), ("NewJeans", "Soundtrack")] {
        let old = glyph_protocol::taste::ArtistTags {
            artist: name.into(),
            genres: vec![genre.into()],
            tags: vec![genre.to_lowercase()],
            ..Default::default()
        };
        block_on(cache::put_json(&*h.svc.cache, &format!("tastetag:v1:{}", canonical_artist_key(name)), &old, DAY));
    }

    let ask = || {
        let artists = vec!["Phonk Maker".into(), "Pop Singer".into(), "NewJeans".into()];
        block_on(tags_batch(&h.svc, TasteTagsRequest { artists })).unwrap().items
    };
    let items = ask();
    assert_eq!(items[0].genres, ["Brazilian Phonk"]);
    assert_eq!(items[1].genres, ["Electronic"]);
    assert_eq!(items[2].genres[0], "K-Pop");
    // The refreshed answers are kept: no new requests for the same artists.
    let calls = h.http.call_count("");
    ask();
    assert_eq!(h.http.call_count(""), calls);
}
