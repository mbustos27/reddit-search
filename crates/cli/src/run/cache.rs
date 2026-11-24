//! `rdt cache stats|check|purge|forget`.

use super::{Ctx, Fail, KEEP_DAYS};
use reddit_core::ids::{self, Ref};
use reddit_core::model::State;
use reddit_core::text;
use reddit_sources::transport::{Clock, Transport};
use std::collections::HashMap;
use std::fmt::Write;

pub fn cache_stats<T: Transport, C: Clock>(ctx: &Ctx<T, C>) -> Result<String, Fail> {
    let s = ctx.store.stats()?;
    let when = |t: Option<i64>| t.map_or("-".to_owned(), text::datetime);
    Ok(format!(
        "posts {}  (with comments {})\ncomments {}\noldest fetch {}\nnewest fetch {}\narchive requests in the last hour {}\nthreads not fetched for {KEEP_DAYS} days are deleted automatically\n",
        s.posts,
        s.threads_with_comments,
        s.comments,
        when(s.oldest_fetch),
        when(s.newest_fetch),
        ctx.store.requests_since(ctx.now - 3600)?
    ))
}

/// Blanks cached text the archive no longer has or now marks as removed or deleted.
pub fn cache_check<T: Transport, C: Clock>(ctx: &mut Ctx<T, C>) -> Result<String, Fail> {
    let (posts, comments) = ctx.store.live_ids()?;
    let (mut blanked, mut unsure) = (0, 0);
    let now_posts = ctx.arctic.posts_by_ids(&posts)?;
    let states: HashMap<&str, State> = now_posts.iter().map(|p| (p.id.as_str(), p.state)).collect();
    // Absence from an answer means "gone" only when the answer is otherwise nearly whole. A short or empty answer is
    // more likely a fault at the archive, and blanking the cache on it could not be undone.
    let whole = |asked: &[String], states: &HashMap<&str, State>| asked.iter().filter(|id| states.contains_key(id.as_str())).count() * 10 >= asked.len() * 9;
    let trust_absence = whole(&posts, &states);
    for id in &posts {
        match states.get(id.as_str()) {
            Some(State::Live) => {}
            Some(s) => blanked += ctx.store.tombstone_post(id, *s)?,
            None if trust_absence => blanked += ctx.store.tombstone_post(id, State::Removed)?,
            None => unsure += 1,
        }
    }
    let now_comments = ctx.arctic.comments_by_ids(&comments)?;
    let states: HashMap<&str, State> = now_comments.iter().map(|c| (c.id.as_str(), c.state)).collect();
    let trust_absence = whole(&comments, &states);
    for id in &comments {
        match states.get(id.as_str()) {
            Some(State::Live) => {}
            Some(s) => blanked += ctx.store.tombstone_comment(id, *s)?,
            None if trust_absence => blanked += ctx.store.tombstone_comment(id, State::Removed)?,
            None => unsure += 1,
        }
    }
    let mut out =
        format!("checked {} posts and {} comments against the archive; blanked {blanked} that are now removed, deleted or gone\n", posts.len(), comments.len());
    if unsure > 0 {
        let _ = writeln!(
            out,
            "{unsure} items were missing from an incomplete answer and were left as they are; run the check again later, or refetch a thread with rdt thread <id> --refresh"
        );
    }
    Ok(out)
}

pub fn cache_purge<T: Transport, C: Clock>(ctx: &mut Ctx<T, C>, days: u32) -> Result<String, Fail> {
    let n = ctx.store.purge_before(ctx.now - i64::from(days) * 86_400)?;
    Ok(format!("deleted {n} threads not fetched in the last {days} days\n"))
}

pub fn cache_forget<T: Transport, C: Clock>(ctx: &mut Ctx<T, C>, id: &str) -> Result<String, Fail> {
    let Ref::Thread { post, .. } = ids::parse_ref(id) else { return Err(Fail::new(2, format!("not a thread id or URL: {id}"))) };
    match ctx.store.forget(&post)? {
        0 => Err(Fail::new(3, format!("t3_{post} is not in the cache"))),
        _ => Ok(format!("deleted t3_{post} and its comments from the cache\n")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::testutil::*;
    use crate::run::{search, thread};
    use reddit_sources::transport::Fixtures;

    #[test]
    fn cache_check_blanks_what_is_gone_and_distrusts_a_short_answer() {
        let a = arctic(online());
        let mut c = ctx(&a);
        thread(&mut c, &args("1xsjnud")).unwrap();
        let cached = c.store.thread("1xsjnud").unwrap().unwrap().thread.comments;
        // The archive answers for all four comments: one is now removed by a moderator, one is missing, two are unchanged.
        let rows: Vec<serde_json::Value> = cached
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != 3)
            .map(|(i, k)| serde_json::json!({"id": k.id, "link_id": "t3_1xsjnud", "parent_id": "t3_1xsjnud", "author": "x", "body": if i == 0 { "[removed]" } else { "still here" }}))
            .collect();
        let whole = serde_json::json!({"data": rows}).to_string();
        let short = arctic(Fixtures::default().route("posts/ids", 200, &[], POSTS_IDS).route("comments/ids", 200, &[], &whole));
        let mut later = Ctx { store: c.store, arctic: &short, now: NOW, nonce: "ab12cd" };
        // Three of four answered is not "nearly whole": the missing one is left alone and reported.
        let out = cache_check(&mut later).unwrap();
        assert!(out.starts_with("checked 1 posts and 4 comments against the archive; blanked 1 that"), "{out}");
        assert!(out.contains("1 items were missing from an incomplete answer and were left as they are"));
        let t = later.store.thread("1xsjnud").unwrap().unwrap().thread;
        let gone = t.comments.iter().find(|k| k.id == cached[0].id).unwrap();
        assert_eq!((gone.state, gone.body.as_str(), gone.author.clone()), (State::Removed, "", None));
        assert_eq!(t.comments.iter().filter(|k| k.state == State::Live).count(), 3);

        // An empty answer blanks nothing at all.
        let empty = arctic(Fixtures::default().route("posts/ids", 200, &[], r#"{"data":[]}"#).route("comments/ids", 200, &[], r#"{"data":[]}"#));
        let mut later = Ctx { store: later.store, arctic: &empty, now: NOW, nonce: "ab12cd" };
        let out = cache_check(&mut later).unwrap();
        assert!(out.contains("blanked 0 that") && out.contains("4 items were missing"), "{out}");
        assert_eq!(later.store.thread("1xsjnud").unwrap().unwrap().thread.post.state, State::Live);
    }

    #[test]
    fn old_threads_are_purged_on_use_and_forget_works() {
        let a = arctic(online());
        let mut c = ctx(&a);
        thread(&mut c, &args("1xsjnud")).unwrap();
        assert!(cache_stats(&c).unwrap().starts_with("posts 1  (with comments 1)\ncomments 4\n"));
        assert_eq!(cache_forget(&mut c, "t3_1xsjnud").unwrap(), "deleted t3_1xsjnud and its comments from the cache\n");
        assert_eq!(cache_forget(&mut c, "t3_1xsjnud").unwrap_err().code, 3);
        thread(&mut c, &args("1xsjnud")).unwrap();
        let mut later = Ctx { store: c.store, arctic: &a, now: NOW + (KEEP_DAYS + 1) * 86_400, nonce: "ab12cd" };
        assert_eq!(search(&mut later, &sargs("coil whine", &[])).unwrap_err().code, 3, "an online run deletes threads older than the keep window");
    }
}
