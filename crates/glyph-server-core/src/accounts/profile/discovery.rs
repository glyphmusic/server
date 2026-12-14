//! Match public profile sections only. Anonymous chart votes are never joined to users.
use super::{can_match, profile_top, Profile};
use crate::accounts::store::DiscoveryCandidate;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
pub(super) struct Target {
    artist: String,
    title: Option<String>,
}

impl Target {
    pub(super) fn valid(&self) -> bool {
        let valid = |s: &str| !s.trim().is_empty() && s.chars().count() <= 200;
        valid(&self.artist) && self.title.as_deref().is_none_or(valid)
    }
}

#[derive(Serialize)]
pub(super) struct Person {
    handle: String,
    avatar: Option<String>,
    follows: bool,
    mutual: bool,
    match_percent: Option<u8>,
    // Positions in the caller's chart, never a list of the owner's saved songs.
    fans: Vec<usize>,
    artists: Vec<String>,
}

fn key(s: &str) -> String {
    s.trim().to_lowercase()
}

pub(super) fn people(me: &Profile, rows: Vec<DiscoveryCandidate>, targets: &[Target]) -> Vec<Person> {
    let (mine, summary) = if me.public && me.show_top { profile_top(me) } else { (vec![], None) };
    let mut people = Vec::new();
    for row in rows {
        let p = Profile {
            public: true,
            show_top: row.top.is_some(),
            top: row.top,
            taste_match: row.taste_match,
            ..Profile::default()
        };
        let (top, taste) = profile_top(&p);
        let artists: Vec<String> = row.artists.as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok()).unwrap_or_default();
        if top.is_empty() && artists.is_empty() { continue; }
        let follows = row.follows != 0;
        let back = row.follows_back != 0;
        let mutual = follows && back;
        let match_percent = if can_match(&p, follows, back) && can_match(me, back, follows) {
            summary.as_ref().zip(taste.as_ref()).and_then(|(a, b)| a.percent(b, &mine, &top))
        } else { None };
        let fans = targets.iter().enumerate().filter_map(|(i, target)| {
            let artist = key(&target.artist);
            let found = match &target.title {
                None => artists.iter().any(|name| key(name) == artist),
                Some(title) => top.iter().any(|t| {
                    t["artist"].as_str().is_some_and(|s| key(s) == artist)
                        && t["title"].as_str().is_some_and(|s| key(s) == key(title))
                }),
            };
            found.then_some(i)
        }).collect();
        people.push(Person {
            handle: row.handle, avatar: row.avatar, follows, mutual, match_percent, fans,
            artists: artists.into_iter().take(2).collect(),
        });
    }
    people.sort_by_key(|p| std::cmp::Reverse(p.match_percent));
    people
}
