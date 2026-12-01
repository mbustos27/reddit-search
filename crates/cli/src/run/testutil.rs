//! Recorded responses and argument builders shared by the command tests.

use super::{Ctx, SearchArgs, SubsArgs, ThreadArgs};
use reddit_core::store::Store;
use reddit_sources::arctic::Arctic;
use reddit_sources::transport::{FakeClock, Fixtures};

pub(crate) const POSTS_IDS: &str = include_str!("../../../../fixtures/arctic/posts_ids.json");
pub(crate) const TREE: &str = include_str!("../../../../fixtures/arctic/tree.json");
pub(crate) const TREE_MORE: &str = include_str!("../../../../fixtures/arctic/tree_more.json");
pub(crate) const POSTS_SEARCH: &str = include_str!("../../../../fixtures/arctic/posts_search.json");
pub(crate) const COMMENTS_SEARCH: &str = include_str!("../../../../fixtures/arctic/comments_search.json");
pub(crate) const SUBS: &str = include_str!("../../../../fixtures/arctic/subs_prefix.json");
pub(crate) const NOW: i64 = 1_794_547_000;
pub(crate) const TIMEOUT: &str = r#"{"data":null,"error":"Timeout. Maybe slow down a bit"}"#;

pub(crate) fn arctic(f: Fixtures) -> Arctic<Fixtures, FakeClock> {
    Arctic::new(f, FakeClock::default())
}

pub(crate) fn ctx<'a>(a: &'a Arctic<Fixtures, FakeClock>) -> Ctx<'a, Fixtures, FakeClock> {
    Ctx { store: Store::memory().unwrap(), arctic: a, now: NOW, nonce: "ab12cd" }
}

pub(crate) fn args(reference: &str) -> ThreadArgs {
    ThreadArgs {
        reference: reference.into(),
        budget: 5000,
        focus: None,
        comment: None,
        expand: None,
        limit: 500,
        refresh: false,
        offline: false,
        full: false,
        json: false,
    }
}

pub(crate) fn sargs(query: &str, subs: &[&str]) -> SearchArgs {
    SearchArgs {
        query: query.into(),
        subs: subs.iter().map(|s| (*s).to_owned()).collect(),
        after: None,
        before: None,
        limit: 10,
        comments: false,
        pace: "normal".into(),
        offline: false,
        nsfw: false,
        explain: false,
        json: false,
        max_time_s: crate::run::DEFAULT_MAX_TIME_S,
    }
}

pub(crate) fn subargs(topic: &str, urls: &[&str]) -> SubsArgs {
    SubsArgs { topic: topic.into(), urls: urls.iter().map(|u| (*u).to_owned()).collect(), offline: false, nsfw: false, json: false }
}

pub(crate) fn online() -> Fixtures {
    Fixtures::default().route("posts/ids", 200, &[], POSTS_IDS).route("comments/tree", 200, &[], TREE)
}
