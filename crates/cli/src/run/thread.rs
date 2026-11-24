//! `rdt thread` and `rdt resolve`.

use super::{Ctx, FRESH_SECS, Fail, KEEP_DAYS, bare};
use reddit_core::ids::{self, Ref};
use reddit_core::rank;
use reddit_core::render::{self, ThreadView};
use reddit_core::select::{self, Options};
use reddit_core::text;
use reddit_sources::arctic::{self, Error};
use reddit_sources::transport::{Clock, Transport};
use std::collections::HashSet;
use std::fmt::Write;

pub struct ThreadArgs {
    pub reference: String,
    pub budget: usize,
    pub focus: Option<String>,
    pub comment: Option<String>,
    pub expand: Option<String>,
    pub limit: usize,
    pub refresh: bool,
    pub offline: bool,
    pub full: bool,
    pub json: bool,
}

pub fn thread<T: Transport, C: Clock>(ctx: &mut Ctx<T, C>, a: &ThreadArgs) -> Result<String, Fail> {
    let (id, linked_comment) = match ids::parse_ref(&a.reference) {
        Ref::Thread { post, comment } => (post, comment),
        Ref::ShareLink(_) => {
            return Err(Fail::new(
                2,
                "this is a share link (/s/...), which only Reddit can resolve and this tool does not ask Reddit; open it in a browser and pass the full thread URL",
            ));
        }
        Ref::NotThread => return Err(Fail::new(2, format!("not a Reddit thread URL or id: {}", a.reference))),
    };
    if !a.offline {
        ctx.store.purge_before(ctx.now - KEEP_DAYS * 86_400)?;
    }
    let cached = ctx.store.thread(&id)?;
    let have_comments = cached.as_ref().is_some_and(|c| c.comments_fetched_at.is_some());
    let fresh = cached.as_ref().and_then(|c| c.comments_fetched_at).is_some_and(|at| ctx.now - at < FRESH_SECS);
    let mut note = None;

    if a.offline {
        if !have_comments {
            return Err(Fail::new(4, format!("t3_{id} is not in the cache and --offline was given")));
        }
    } else if a.refresh || !fresh {
        match ctx.arctic.thread(&id, a.limit) {
            Ok(t) => ctx.store.save_thread(&t, arctic::NAME, ctx.now)?,
            Err(Error::NotFound(_)) if cached.is_some() => {
                ctx.store.tombstone_thread(&id)?;
                return Err(Fail::new(3, format!("the archive no longer has t3_{id}; its cached text has been blanked")));
            }
            Err(e) if have_comments => {
                let at = cached.as_ref().and_then(|c| c.comments_fetched_at).unwrap_or(0);
                note = Some(format!("served from the cache as fetched {}; {e}", text::datetime(at)));
            }
            Err(e) => return Err(e.into()),
        }
    }
    if let Some(parent) = a.expand.as_deref().map(|c| bare(c, "t1_")) {
        if a.offline {
            return Err(Fail::new(4, "--expand needs the archive and --offline was given"));
        }
        let (comments, more) = ctx.arctic.tree(&id, Some(parent), a.limit)?;
        ctx.store.save_expansion(&id, parent, &comments, &more, ctx.now)?;
    }

    let c = ctx.store.thread(&id)?.ok_or_else(|| Fail::new(6, "the thread was saved but could not be read back"))?;
    // Ids from non-Reddit hosts are taken on trust; when the URL named another subreddit, the id may be someone else's.
    if let Some(named) = ids::subreddit_of(&a.reference).filter(|n| a.reference.contains('/') && !n.eq_ignore_ascii_case(&c.thread.post.subreddit)) {
        let warn =
            format!("the address named r/{named} but this id is a thread in r/{}; check it is the one you meant", render::attr(&c.thread.post.subreddit));
        note = Some(match note {
            Some(n) => format!("{n}; {warn}"),
            None => warn,
        });
    }
    let focus = a.comment.as_deref().map(|c| bare(c, "t1_").to_owned()).or(linked_comment);
    // Unquoted focus words are also tried as one phrase, so "memory context restore" favours comments that say exactly that.
    let mut terms = a.focus.as_deref().map(text::terms).unwrap_or_default();
    if let Some(f) = a.focus.as_deref().filter(|f| !f.contains('"'))
        && terms.len() > 1
    {
        terms.insert(0, text::collapse_ws(f).to_lowercase());
    }
    let options = Options { budget: a.budget, terms, focus, full: a.full };
    let selection = select::select(&c.thread, &options);
    let view = ThreadView {
        thread: &c.thread,
        selection: &selection,
        source: &c.source,
        fetched_at: c.comments_fetched_at.unwrap_or(c.fetched_at),
        now: ctx.now,
        nonce: ctx.nonce,
        note,
        resolved_by: rank::resolved_by(&c.thread),
    };
    Ok(if a.json { format!("{}\n", render::thread_json(&view)) } else { render::thread_text(&view) })
}

pub fn resolve<T: Transport, C: Clock>(ctx: &Ctx<T, C>, refs: &[String], json: bool) -> Result<String, Fail> {
    if refs.is_empty() {
        return Err(Fail::new(2, "give one or more URLs or ids, or - to read them from stdin"));
    }
    let mut seen = HashSet::new();
    let (mut threads, mut share, mut other) = (Vec::new(), Vec::new(), Vec::new());
    for r in refs {
        match ids::parse_ref(r) {
            Ref::Thread { post, comment } => {
                if seen.insert(post.clone()) {
                    let cached = ctx.store.post(&post)?.is_some_and(|p| p.3.is_some());
                    threads.push((post, comment, cached));
                }
            }
            Ref::ShareLink(_) => share.push(r.clone()),
            Ref::NotThread => other.push(r.clone()),
        }
    }
    if json {
        let rows: Vec<_> = threads
            .iter()
            .map(|(p, c, cached)| serde_json::json!({"id": format!("t3_{p}"), "comment": c.as_ref().map(|c| format!("t1_{c}")), "cached": cached}))
            .collect();
        return Ok(format!("{}\n", serde_json::json!({"ok": true, "threads": rows, "unresolved_share_links": share, "not_threads": other})));
    }
    let mut out = String::new();
    for (p, c, cached) in &threads {
        let _ =
            writeln!(out, "t3_{p}{}  {}", c.as_ref().map(|c| format!("  comment t1_{c}")).unwrap_or_default(), if *cached { "cached" } else { "not cached" });
    }
    for s in &share {
        let _ = writeln!(out, "unresolved share link (open it in a browser for the full URL): {s}");
    }
    for o in &other {
        let _ = writeln!(out, "not a thread: {o}");
    }
    let _ = writeln!(out, "{} threads, {} duplicates dropped", threads.len(), refs.len() - threads.len() - share.len() - other.len());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::testutil::*;
    use crate::run::{SearchArgs, search};
    use reddit_sources::transport::Fixtures;

    #[test]
    fn thread_is_fetched_once_then_served_from_cache() {
        let a = arctic(online());
        let mut c = ctx(&a);
        let url = "https://old.reddit.com/r/AMDHelp/comments/1xsjnud/about_sapphire_pulse_9060xt_16g_coil_whine/";
        let first = thread(&mut c, &args(url)).unwrap();
        assert!(first.starts_with("<reddit_thread_ab12cd id=\"t3_1xsjnud\" sub=\"r/AMDHelp\""), "{first}");
        assert!(first.contains("<comments_ab12cd shown=\"4\" loaded=\"4\""));
        assert!(first.contains("u/user_"), "fixtures carry scrubbed names");
        let second = thread(&mut c, &args("t3_1xsjnud")).unwrap();
        assert_eq!(first, second);
        assert_eq!(a.log.borrow().len(), 2, "the second call made no request");
        c.flush_log();
        assert_eq!(c.store.requests_since(0).unwrap(), 2);
        let offline = thread(&mut c, &ThreadArgs { offline: true, ..args("1xsjnud") }).unwrap();
        assert_eq!(first, offline);
    }

    #[test]
    fn stale_cache_is_served_with_a_note_when_the_archive_fails() {
        let a = arctic(online());
        let mut c = ctx(&a);
        thread(&mut c, &args("1xsjnud")).unwrap();
        let down = arctic(Fixtures::default().route("posts/ids", 429, &[("x-ratelimit-reset", "40")], "{}"));
        let mut later = Ctx { store: c.store, arctic: &down, now: NOW + FRESH_SECS + 1, nonce: "ab12cd" };
        let out = thread(&mut later, &args("1xsjnud")).unwrap();
        assert!(out.contains("note: served from the cache as fetched 2026-11-13T05:16Z; the archive is rate limiting; try again in 40 s"), "{out}");
    }

    #[test]
    fn failures_carry_the_right_exit_codes() {
        let a = arctic(Fixtures::default().route("posts/ids", 429, &[("x-ratelimit-reset", "40")], "{}"));
        let mut c = ctx(&a);
        assert_eq!(
            thread(&mut c, &args("1xsjnud")).unwrap_err(),
            Fail { code: 5, message: "the archive is rate limiting; try again in 40 s".into(), retry_after_s: Some(40), coverage: None }
        );
        assert_eq!(thread(&mut c, &ThreadArgs { offline: true, ..args("1xsjnud") }).unwrap_err().code, 4);
        assert_eq!(thread(&mut c, &args("https://www.reddit.com/r/x/s/AbCdEf")).unwrap_err().code, 2);
        assert_eq!(thread(&mut c, &args("https://example.com/")).unwrap_err().code, 2);
        let missing = arctic(Fixtures::default().route("posts/ids", 200, &[], r#"{"data":[]}"#));
        assert_eq!(thread(&mut ctx(&missing), &args("zzzzzzz")).unwrap_err().code, 3);
        let refused = arctic(Fixtures::default().route("posts/ids", 403, &[], "no"));
        assert_eq!(thread(&mut ctx(&refused), &args("1xsjnud")).unwrap_err().code, 6);
        assert_eq!(refused.log.borrow().len(), 1, "a refusal is not retried");
    }

    #[test]
    fn expand_loads_a_collapsed_branch() {
        let a = arctic(Fixtures::default().route("posts/ids", 200, &[], POSTS_IDS).route("parent_id=19sgled0apypv", 200, &[], TREE).route(
            "comments/tree",
            200,
            &[],
            TREE_MORE,
        ));
        let mut c = ctx(&a);
        let before = thread(&mut c, &args("1xsjnud")).unwrap();
        assert!(before.contains("shown=\"2\" loaded=\"2\""));
        assert!(before.contains("[+2 top-level comments not loaded; rdt thread t3_1xsjnud --refresh --limit 5000]"));
        let after = thread(&mut c, &ThreadArgs { expand: Some("t1_19sgled0apypv".into()), ..args("1xsjnud") }).unwrap();
        assert!(after.contains("loaded=\"4\""), "{after}");
    }

    #[test]
    fn linked_comment_and_focus_words_are_honoured() {
        let a = arctic(online());
        let mut c = ctx(&a);
        let out = thread(
            &mut c,
            &ThreadArgs { focus: Some("undervolt".into()), budget: 300, ..args("https://www.reddit.com/r/AMDHelp/comments/1xsjnud/slug/19sfqopne46x0/") },
        )
        .unwrap();
        assert!(out.contains("t1_19sfqopne46x0"), "the linked comment is always shown: {out}");
        let json = thread(&mut c, &ThreadArgs { json: true, ..args("1xsjnud") }).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!((v["ok"].as_bool(), v["id"].as_str(), v["comments"].as_array().map(Vec::len)), (Some(true), Some("t3_1xsjnud"), Some(4)));
    }

    #[test]
    fn an_address_naming_another_subreddit_gets_a_warning() {
        let a = arctic(online());
        let mut c = ctx(&a);
        let wrong = thread(&mut c, &args("https://mirror.example/r/buildapc/comments/1xsjnud/whatever/")).unwrap();
        assert!(wrong.contains("note: the address named r/buildapc but this id is a thread in r/AMDHelp; check it is the one you meant"), "{wrong}");
        let right = thread(&mut c, &args("https://mirror.example/r/amdhelp/comments/1xsjnud/whatever/")).unwrap();
        assert!(!right.contains("note:"));
        assert!(!thread(&mut c, &args("1xsjnud")).unwrap().contains("note:"));
    }

    #[test]
    fn resolve_dedupes_and_reports() {
        let a = arctic(online());
        let mut c = ctx(&a);
        thread(&mut c, &args("1xsjnud")).unwrap();
        let refs: Vec<String> = [
            "https://redd.it/1xsjnud",
            "https://np.reddit.com/r/AMDHelp/comments/1xsjnud/x/",
            "https://www.reddit.com/r/b/comments/1abc2de/y/k3x9z1a",
            "https://www.reddit.com/r/b/s/Code",
            "https://www.reddit.com/r/b/",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let out = resolve(&c, &refs, false).unwrap();
        assert_eq!(
            out.lines().collect::<Vec<_>>(),
            [
                "t3_1xsjnud  cached",
                "t3_1abc2de  comment t1_k3x9z1a  not cached",
                "unresolved share link (open it in a browser for the full URL): https://www.reddit.com/r/b/s/Code",
                "not a thread: https://www.reddit.com/r/b/",
                "2 threads, 1 duplicates dropped"
            ]
        );
        assert_eq!(resolve(&c, &[], false).unwrap_err().code, 2);
    }

    #[test]
    fn a_thread_the_archive_dropped_is_blanked_not_served() {
        let a = arctic(online());
        let mut c = ctx(&a);
        thread(&mut c, &args("1xsjnud")).unwrap();
        let dropped = arctic(Fixtures::default().route("posts/ids", 200, &[], r#"{"data":[]}"#));
        let mut later = Ctx { store: c.store, arctic: &dropped, now: NOW + FRESH_SECS + 1, nonce: "ab12cd" };
        let f = thread(&mut later, &args("1xsjnud")).unwrap_err();
        assert_eq!((f.code, f.message.as_str()), (3, "the archive no longer has t3_1xsjnud; its cached text has been blanked"));
        let offline = thread(&mut later, &ThreadArgs { offline: true, ..args("1xsjnud") }).unwrap();
        assert!(offline.contains("title=\"[removed]\"") && !offline.contains("u/user_") && !offline.contains("coil"), "{offline}");
        assert_eq!(search(&mut later, &SearchArgs { offline: true, ..sargs("coil whine", &[]) }).unwrap_err().code, 3);
    }

    #[test]
    fn offline_use_never_purges() {
        let a = arctic(online());
        let mut c = ctx(&a);
        thread(&mut c, &args("1xsjnud")).unwrap();
        let mut later = Ctx { store: c.store, arctic: &a, now: NOW + (KEEP_DAYS + 5) * 86_400, nonce: "ab12cd" };
        assert!(thread(&mut later, &ThreadArgs { offline: true, ..args("1xsjnud") }).is_ok());
        assert!(search(&mut later, &SearchArgs { offline: true, ..sargs("coil whine", &[]) }).is_ok());
    }
}
