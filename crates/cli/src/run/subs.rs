//! `rdt subs`: which subreddits to search for a topic.

use super::{Ctx, Fail, KEEP_DAYS, MAX_SUBS, compact};
use reddit_core::ids;
use reddit_core::rank;
use reddit_core::render;
use reddit_core::text;
use reddit_sources::arctic::Error;
use reddit_sources::transport::{Clock, Transport};
use std::collections::{HashMap, HashSet};
use std::fmt::Write;

pub struct SubsArgs {
    pub topic: String,
    pub urls: Vec<String>,
    pub offline: bool,
    pub nsfw: bool,
    pub json: bool,
}

/// Name lookups for words of the topic, and checks of the leading candidates: the archive's allowance is small.
const MAX_NAME_LOOKUPS: usize = 2;
const MAX_CHECKS: usize = 4;
/// How many subreddits the built-in starter list may propose for one topic.
const MAX_STARTERS: usize = 6;
/// Names are matched by prefix, largest first; a full page with no exact match proves nothing about a small namesake.
const LOOKUP_PAGE: usize = 100;
/// Above this many archived posts a text search usually needs a date range; far above it, it usually times out.
const BUSY_POSTS: i64 = 100_000;
const VERY_BUSY_POSTS: i64 = 1_000_000;

#[derive(Default)]
struct SubCandidate {
    name: String,
    urls: usize,
    cached: usize,
    name_match: bool,
    info: Option<reddit_core::model::Subreddit>,
    /// The archive answered about this exact name (present or not). False when unknown.
    checked: bool,
    /// A cached thread in it is marked over-18, known even when the archive was not asked.
    over_18: bool,
    /// Proposed by the built-in starter list: its rank there and the topic word that brought it in.
    starter: Option<(usize, &'static str)>,
}

impl SubCandidate {
    /// URLs and cached threads are evidence; a starter-list entry alone is only a guess and costs no lookups.
    fn evidence(&self) -> usize {
        self.urls + self.cached
    }
}

/// Where a topic is discussed: subreddits named by the URLs a web search found, by matching cached threads,
/// and by name. The archive knows subreddits by name only, so the URLs are the signal that matters.
pub fn subs<T: Transport, C: Clock>(ctx: &mut Ctx<T, C>, a: &SubsArgs) -> Result<String, Fail> {
    let terms = text::terms(&a.topic);
    if terms.is_empty() {
        return Err(Fail::new(2, "the topic has no searchable words"));
    }
    let mut found: HashMap<String, SubCandidate> = HashMap::new();
    let mut sources = Vec::new();
    // Names reach the output and a suggested command line, so every one must pass the same rule, whatever its source.
    fn candidate<'a>(found: &'a mut HashMap<String, SubCandidate>, name: &str) -> Option<&'a mut SubCandidate> {
        ids::is_subreddit_name(name)
            .then(|| found.entry(name.to_lowercase()).or_insert_with(|| SubCandidate { name: name.to_owned(), ..SubCandidate::default() }))
    }

    let mut named = 0;
    for u in &a.urls {
        if let Some(c) = ids::subreddit_of(u).and_then(|name| candidate(&mut found, &name)) {
            c.urls += 1;
            named += 1;
        }
    }
    if !a.urls.is_empty() {
        sources.push(format!("urls: {named} of {} name a subreddit", a.urls.len()));
    }

    // A cached thread speaks for its subreddit only if it is about the topic: it must contain most of the topic's
    // terms (two thirds, rounded up), not just one common word.
    // Filler words do not count towards "most", and plurals are matched on a crude stem (see `rank::key_terms`).
    let key = rank::key_terms(&terms);
    let mut terms_in_post: HashMap<String, HashSet<usize>> = HashMap::new();
    for m in ctx.store.matches(&terms, 100)? {
        terms_in_post.entry(m.post_id).or_default().extend(rank::covered(&m.text, &key));
    }
    let needed = rank::needed(&key);
    let mut on_topic = 0;
    for (post_id, hit) in &terms_in_post {
        if hit.len() >= needed
            && let Some((p, ..)) = ctx.store.post(post_id)?
            && let Some(c) = candidate(&mut found, &p.subreddit)
        {
            c.cached += 1;
            c.over_18 |= p.over_18;
            on_topic += 1;
        }
    }
    sources.push(format!("cache: {on_topic} threads on the topic"));

    // Web searches often find no Reddit URLs at all: when the caller gave none, the built-in list proposes subreddits
    // from the topic words. They rank below anything the cache found, but they are offered even then, because cached
    // threads come from whatever earlier runs read and can sit in a subreddit beside the point (a field test got
    // r/ACCA and a university's subreddit, and no r/Accounting, for "intermediate accounting exam").
    let starters = if named == 0 { reddit_core::starter::for_topic(&a.topic, MAX_STARTERS) } else { Vec::new() };
    for (i, s) in starters.iter().enumerate() {
        if let Some(c) = candidate(&mut found, s.name) {
            c.starter.get_or_insert((i, s.because));
        }
    }
    if !starters.is_empty() {
        sources.push(format!("starter list: {} subreddits from the topic words (not checked against the archive)", starters.len()));
    }

    // What earlier runs learned costs nothing and is used offline too. A "no such subreddit" answer is trusted
    // for a day only: the archive's list lags, and a wrong "no" should not stick.
    let (fresh, fresh_missing) = (ctx.now - KEEP_DAYS * 86_400, ctx.now - 86_400);
    let mut remembered = 0;
    for (key, c) in found.iter_mut() {
        if let Some(known) = ctx.store.subreddit(key, fresh, fresh_missing)? {
            (c.info, c.checked) = (known, true);
            remembered += 1;
        }
    }
    let mut stopped: Option<String> = None;
    let mut timeouts = 0;
    let requests_before = ctx.arctic.log.borrow().len();
    if !a.offline {
        // A timeout on one lookup is that lookup's problem; a rate limit, refusal or outage ends the asking.
        // The flag says whether the archive sent a full page, in which case a missing name proves nothing.
        let mut ask = |prefix: &str, stopped: &mut Option<String>| -> Option<(Vec<reddit_core::model::Subreddit>, bool)> {
            if stopped.is_some() {
                return None;
            }
            match ctx.arctic.subreddits_page(prefix, LOOKUP_PAGE) {
                Ok((list, rows)) => Some((list, rows >= LOOKUP_PAGE)),
                // A lookup the archive timed out on, or refused at once (its throttle), is skipped; the rest still run.
                Err(Error::TooBroad(_) | Error::Throttled { .. }) => {
                    timeouts += 1;
                    None
                }
                Err(e) => {
                    *stopped = Some(e.to_string());
                    None
                }
            }
        };
        // First confirm the candidates the URLs and the cache gave, and learn their size: they are the real signal.
        // Same order as the final list: a subreddit the caller named by URL first.
        let mut order: Vec<(String, (bool, usize))> =
            found.iter().filter(|(_, c)| !c.checked && c.evidence() > 0).map(|(k, c)| (k.clone(), (c.urls > 0, c.urls * 3 + c.cached * 2))).collect();
        order.sort_by(|x, y| y.1.cmp(&x.1).then(x.0.cmp(&y.0)));
        for (key, _) in order.into_iter().take(MAX_CHECKS) {
            if let Some((list, full_page)) = ask(&key, &mut stopped) {
                let c = found.get_mut(&key).expect("key came from the map");
                c.info = list.into_iter().find(|s| s.name.to_lowercase() == key);
                c.checked = c.info.is_some() || !full_page;
                if c.checked {
                    ctx.store.save_subreddit(&key, c.info.as_ref(), ctx.now)?;
                }
            }
        }
        // Only when that left little to go on: a topic word may itself be a subreddit name ("thinkpad").
        // Tiny namesakes are ignored. These answers are remembered like the others.
        if found.values().filter(|c| c.evidence() > 0).count() < 2 {
            let words: Vec<&String> =
                terms.iter().filter(|t| t.len() >= 5 && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')).take(MAX_NAME_LOOKUPS).collect();
            for w in words {
                let exact = match ctx.store.subreddit(w, fresh, fresh_missing)? {
                    Some(known) => {
                        remembered += 1;
                        known
                    }
                    None => match ask(w, &mut stopped) {
                        Some((list, full_page)) => {
                            let exact = list.into_iter().find(|s| s.name.eq_ignore_ascii_case(w));
                            if exact.is_some() || !full_page {
                                ctx.store.save_subreddit(w, exact.as_ref(), ctx.now)?;
                            }
                            exact
                        }
                        None => None,
                    },
                };
                if let Some(s) = exact.filter(|s| s.subscribers.unwrap_or(0) >= 1000)
                    && let Some(c) = candidate(&mut found, &s.name)
                {
                    (c.name_match, c.checked) = (true, true);
                    c.info = Some(s);
                }
            }
        }
    }
    let requests = ctx.arctic.log.borrow().len() - requests_before;
    let mut detail = if timeouts > 0 { format!(", {timeouts} timed out") } else { String::new() };
    if remembered > 0 {
        detail.push_str(&format!(", {remembered} answers remembered from earlier runs"));
    }
    sources.push(match (&stopped, a.offline) {
        (_, true) => format!("arctic: not asked (offline){detail}"),
        (Some(e), _) => format!("arctic: {requests} requests{detail}, then stopped: {e}"),
        (None, _) => format!("arctic: {requests} requests{detail} (subreddits are matched by name only; counts there are updated infrequently)"),
    });

    let score = |c: &SubCandidate| {
        let size = c.info.as_ref().and_then(|i| i.subscribers).unwrap_or(0).max(1) as f64;
        (c.urls * 3 + c.cached * 2) as f64 + if c.name_match { 1.0 + size.log10() / 6.0 } else { 0.0 } + c.starter.map_or(0.0, |(i, _)| 1.0 - i as f64 * 0.05)
    };
    let mut list: Vec<SubCandidate> = found.into_values().filter(|c| a.nsfw || !(c.over_18 || c.info.as_ref().is_some_and(|i| i.over_18))).collect();
    // A URL the caller gave is its own judgement: it outranks any number of cached threads, which may be only loosely on topic.
    list.sort_by(|x, y| (y.urls > 0).cmp(&(x.urls > 0)).then(score(y).total_cmp(&score(x))).then(x.name.to_lowercase().cmp(&y.name.to_lowercase())));
    list.truncate(10);
    if list.is_empty() {
        let hint = "pass the Reddit URLs a web search found (rdt subs \"<topic>\" <url> <url> ...), or name a subreddit yourself";
        return Err(Fail::new(3, format!("no subreddits suggested for \"{}\". {}; {hint}", a.topic, sources.join("; "))));
    }

    let size_note = |c: &SubCandidate| match c.info.as_ref().and_then(|i| i.posts) {
        Some(p) if p >= VERY_BUSY_POSTS => "very busy: text search will likely time out without a narrow --after/--before",
        Some(p) if p >= BUSY_POSTS => "busy: add --after to text searches",
        Some(_) => "quiet enough to search without a date range",
        None if c.checked && c.info.is_none() => "not in the archive's list (new, renamed, private, or a typo)",
        None => "size unknown",
    };
    let why = |c: &SubCandidate| {
        let mut parts = Vec::new();
        if c.urls > 0 {
            parts.push(format!("{} URL{}", c.urls, if c.urls == 1 { "" } else { "s" }));
        }
        if c.cached > 0 {
            parts.push(format!("{} cached thread{}", c.cached, if c.cached == 1 { "" } else { "s" }));
        }
        if c.name_match {
            parts.push("a topic word is its name".to_owned());
        }
        if let Some((_, word)) = c.starter {
            parts.push(format!("starter list ({word})"));
        }
        parts.join(", ")
    };
    // Suggest searching the ones that exist as far as we know. A very busy subreddit would time out the whole
    // search, so it is left out and named separately, unless nothing else is on offer.
    let posts = |c: &SubCandidate| c.info.as_ref().and_then(|i| i.posts).unwrap_or(0);
    let known: Vec<&SubCandidate> = list.iter().filter(|c| !(c.checked && c.info.is_none())).collect();
    let (too_busy, searchable): (Vec<&SubCandidate>, Vec<&SubCandidate>) = known.into_iter().partition(|c| posts(c) >= VERY_BUSY_POSTS);
    let (picked, days) = if searchable.is_empty() {
        (&too_busy, Some(30))
    } else {
        // A starter-list name of unknown size may be busy: a year's window costs nothing and saves a timed-out request.
        (&searchable, searchable.iter().take(MAX_SUBS).any(|c| posts(c) >= BUSY_POSTS || (c.starter.is_some() && c.info.is_none())).then_some(365))
    };
    let next = (!picked.is_empty()).then(|| {
        let names: Vec<&str> = picked.iter().take(MAX_SUBS).map(|c| c.name.as_str()).collect();
        let range = days.map(|d| format!(" --after {}", text::date(ctx.now - d * 86_400))).unwrap_or_default();
        format!("rdt search {} --sub {}{range}", render::shell_arg(&a.topic), names.join(","))
    });
    let left_out: Vec<String> = if searchable.is_empty() { Vec::new() } else { too_busy.iter().map(|c| format!("r/{}", c.name)).collect() };

    if a.json {
        let rows: Vec<_> = list
            .iter()
            .map(|c| {
                let i = c.info.as_ref();
                serde_json::json!({
                    "name": c.name, "urls": c.urls, "cached_threads": c.cached, "name_match": c.name_match, "checked": c.checked,
                    "in_archive": c.checked.then_some(i.is_some()), "subscribers": i.and_then(|i| i.subscribers), "archived_posts": i.and_then(|i| i.posts),
                    "over_18": i.map(|i| i.over_18), "description": i.map(|i| render::attr(&i.description)), "search_note": size_note(c),
                    "starter": c.starter.map(|(_, w)| w),
                })
            })
            .collect();
        return Ok(format!(
            "{}\n",
            serde_json::json!({"ok": true, "topic": a.topic, "as_of": text::datetime(ctx.now), "sources": sources, "subreddits": rows, "next": next, "too_busy_for_a_joint_search": left_out})
        ));
    }
    let n = ctx.nonce;
    let mut out = String::new();
    let _ = writeln!(out, "<reddit_subs_{n} topic=\"{}\" as_of=\"{}\" shown=\"{}\">", render::attr(&a.topic), text::datetime(ctx.now), list.len());
    for s in &sources {
        let _ = writeln!(out, "source: {s}");
    }
    for (i, c) in list.iter().enumerate() {
        let info = c.info.as_ref();
        let counts = match info {
            Some(s) => format!("{} subscribers  {} archived posts", s.subscribers.map_or("?".into(), compact), s.posts.map_or("?".into(), compact)),
            None => "size not looked up".to_owned(),
        };
        let _ = writeln!(out, "[{}] r/{}  {counts}  from: {}", i + 1, c.name, why(c));
        let _ = writeln!(out, "    {}", size_note(c));
        if let Some(d) = info.map(|s| render::attr(text::cut(&s.description, 140))).filter(|d| !d.trim().is_empty()) {
            let _ = writeln!(out, "    | {d}");
        }
    }
    let _ = writeln!(out, "</reddit_subs_{n}>");
    if !left_out.is_empty() {
        let _ = writeln!(out, "left out of the search below as very busy: {} (search each alone with a narrow --after/--before)", left_out.join(", "));
    }
    if let Some(next) = next {
        let _ = writeln!(out, "next: {next}");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::testutil::*;
    use crate::run::thread;
    use reddit_sources::transport::Fixtures;

    #[test]
    fn subs_ranks_by_urls_checks_size_and_proposes_a_search() {
        let big = r#"{"data":[{"display_name":"buildapc","subscribers":7400000,"over18":false,"public_description":"Planning on building a computer?","_meta":{"num_posts":4100000}}]}"#;
        let a = arctic(Fixtures::default().route("subreddit_prefix=amdhelp", 200, &[], SUBS).route("subreddit_prefix=buildapc", 200, &[], big).route(
            "subreddits/search",
            200,
            &[],
            r#"{"data":[]}"#,
        ));
        let mut c = ctx(&a);
        let urls = [
            "https://www.reddit.com/r/AMDHelp/comments/1xsjnud/a/",
            "https://old.reddit.com/r/amdhelp/comments/1x5sulf/b/",
            "https://www.reddit.com/r/buildapc/comments/1abc2de/c/",
            "https://www.reddit.com/r/Ghost_Sub/comments/1abc2df/d/",
            "https://example.com/not-reddit",
        ];
        let out = subs(&mut c, &subargs("coil whine", &urls)).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[1], "source: urls: 4 of 5 name a subreddit");
        assert_eq!(lines[2], "source: cache: 0 threads on the topic");
        assert!(lines[3].starts_with("source: arctic: 3 requests (subreddits"), "{out}");
        assert_eq!(lines[4], "[1] r/AMDHelp  139k subscribers  182k archived posts  from: 2 URLs");
        assert_eq!(lines[5], "    busy: add --after to text searches");
        assert_eq!(lines[6], "    | Troubleshooting help Subreddit for all things AMD!");
        assert_eq!(lines[7], "[2] r/buildapc  7.4M subscribers  4.1M archived posts  from: 1 URL");
        assert_eq!(lines[8], "    very busy: text search will likely time out without a narrow --after/--before");
        assert!(out.contains("r/Ghost_Sub  size not looked up  from: 1 URL\n    not in the archive's list"), "{out}");
        assert!(
            out.ends_with(
                "left out of the search below as very busy: r/buildapc (search each alone with a narrow --after/--before)\nnext: rdt search 'coil whine' --sub AMDHelp --after 2025-11-13\n"
            ),
            "a missing subreddit and a very busy one are left out of the proposed search: {out}"
        );
        assert_eq!(a.log.borrow().len(), 3, "one check per candidate, and no guessing at names when the URLs already answered");
    }

    #[test]
    fn subs_uses_the_cache_and_a_topic_word_that_is_a_name() {
        let a = arctic(online().route("subreddits/search", 200, &[], SUBS));
        let mut c = ctx(&a);
        thread(&mut c, &args("1xsjnud")).unwrap();
        let before = a.log.borrow().len();
        let offline = subs(&mut c, &SubsArgs { offline: true, ..subargs("coil whine", &[]) }).unwrap();
        assert!(offline.contains("[1] r/AMDHelp  size not looked up  from: 1 cached thread\n    size unknown"), "{offline}");
        // The cached evidence leads; the starter list fills the remaining places behind it.
        assert!(offline.contains("next: rdt search 'coil whine' --sub AMDHelp,buildapc,"), "{offline}");
        assert!(offline.contains("[2] r/buildapc  size not looked up  from: starter list (coil whine)"), "{offline}");
        assert_eq!(a.log.borrow().len(), before, "offline asks nothing");
        let named = subs(&mut c, &subargs("amdhelp driver timeout", &[])).unwrap();
        assert!(named.contains("[1] r/AMDHelp  139k subscribers  182k archived posts  from: a topic word is its name"), "{named}");
        assert!(!named.contains("AmdHelppp"), "a one-subscriber namesake is ignored");
        let json: serde_json::Value = serde_json::from_str(&subs(&mut c, &SubsArgs { json: true, ..subargs("amdhelp", &[]) }).unwrap()).unwrap();
        assert_eq!((json["subreddits"][0]["name"].as_str(), json["subreddits"][0]["in_archive"].as_bool()), (Some("AMDHelp"), Some(true)));
    }

    #[test]
    fn the_starter_list_still_speaks_when_the_cache_holds_only_side_threads() {
        // The field test: earlier runs had cached r/ACCA threads, and r/Accounting was never proposed.
        let a = arctic(Fixtures::default());
        let mut c = ctx(&a);
        let p = reddit_core::model::parse_post(
            &serde_json::json!({"id": "pa1", "title": "Intermediate accounting exam tips?", "selftext": "ACCA level", "subreddit": "ACCA"}),
        )
        .unwrap();
        c.store.save_post(&p, "arctic", NOW).unwrap();
        let out = subs(&mut c, &SubsArgs { offline: true, ..subargs("intermediate accounting exam", &[]) }).unwrap();
        assert!(out.contains("--sub ACCA,Accounting,CPA"), "{out}");
        assert!(a.log.borrow().is_empty());
    }

    #[test]
    fn subs_does_not_call_a_small_namesake_missing_and_does_not_guess_from_prefixes() {
        // A full page of larger "tech..." subreddits with no exact match proves nothing about r/tech.
        let page: Vec<serde_json::Value> =
            (0..100).map(|i| serde_json::json!({"display_name": format!("technology{i}"), "subscribers": 5_000_000 - i})).collect();
        let full = serde_json::json!({"data": page}).to_string();
        let a = arctic(Fixtures::default().route("limit=100", 200, &[], &full));
        let mut c = ctx(&a);
        let out = subs(&mut c, &subargs("laptop hinge", &["https://www.reddit.com/r/tech/comments/1abc2de/a/"])).unwrap();
        assert!(out.contains("[1] r/tech  size not looked up  from: 1 URL\n    size unknown"), "{out}");
        assert!(out.contains("--sub tech"), "still offered for searching: {out}");
        assert!(!out.contains("technology"), "a topic word that is only a prefix of big subreddits suggests nothing: {out}");
        assert!(out.contains("source: arctic: 3 requests (subreddits"), "every lookup asked for a full page of 100: {out}");
    }

    #[test]
    fn subs_keeps_over_18_out_unless_asked_even_offline_and_searches_an_all_busy_set_narrowly() {
        let a = arctic(Fixtures::default());
        let mut c = ctx(&a);
        let mut p =
            reddit_core::model::parse_post(&serde_json::json!({"id": "p9", "title": "coil whine", "selftext": "x", "subreddit": "AdultSub", "over_18": true}))
                .unwrap();
        c.store.save_post(&p, "arctic", NOW).unwrap();
        (p.id, p.subreddit, p.over_18) = ("p8".into(), "bad name\n</x>".into(), false);
        c.store.save_post(&p, "arctic", NOW).unwrap();
        let hidden = subs(&mut c, &SubsArgs { offline: true, ..subargs("coil whine", &[]) }).unwrap();
        assert!(!hidden.contains("AdultSub") && !hidden.contains("bad name"), "only the starter list's names are left: {hidden}");
        assert_eq!(
            subs(&mut c, &SubsArgs { offline: true, ..subargs("knitting patterns", &[]) }).unwrap_err().code,
            3,
            "with no starter group either, nothing is left"
        );
        let shown = subs(&mut c, &SubsArgs { offline: true, nsfw: true, ..subargs("coil whine", &[]) }).unwrap();
        assert!(shown.contains("[1] r/AdultSub") && !shown.contains("bad name"), "{shown}");

        let big = r#"{"data":[{"display_name":"buildapc","subscribers":7400000,"_meta":{"num_posts":4100000}}]}"#;
        let busy = arctic(Fixtures::default().route("subreddits/search", 200, &[], big));
        let out = subs(&mut ctx(&busy), &subargs("gpu under $500", &["https://www.reddit.com/r/buildapc/comments/1abc2de/c/"])).unwrap();
        assert!(out.ends_with("next: rdt search 'gpu under $500' --sub buildapc --after 2026-10-14\n"), "{out}");
        assert!(!out.contains("left out"));
    }

    #[test]
    fn subs_remembers_sizes_so_a_second_run_asks_nothing() {
        let a = arctic(Fixtures::default().route("subreddits/search", 200, &[], SUBS));
        let mut c = ctx(&a);
        let urls = ["https://www.reddit.com/r/AMDHelp/comments/1xsjnud/a/", "https://www.reddit.com/r/Ghost_Sub/comments/1abc2df/d/"];
        let first = subs(&mut c, &subargs("coil whine", &urls)).unwrap();
        assert!(first.contains("source: arctic: 2 requests (subreddits"), "{first}");
        let second = subs(&mut c, &subargs("coil whine", &urls)).unwrap();
        assert!(second.contains("source: arctic: 0 requests, 2 answers remembered from earlier runs"), "{second}");
        assert!(
            second.contains("r/AMDHelp  139k subscribers") && second.contains("r/Ghost_Sub  size not looked up  from: 1 URL\n    not in the archive"),
            "{second}"
        );
        assert_eq!(a.log.borrow().len(), 2, "the second run made no request");
        let offline = subs(&mut c, &SubsArgs { offline: true, ..subargs("coil whine", &urls) }).unwrap();
        assert!(offline.contains("source: arctic: not asked (offline), 2 answers remembered") && offline.contains("r/AMDHelp  139k subscribers"), "{offline}");
        // A remembered over-18 answer hides the subreddit offline too; a "no such subreddit" is forgotten after a day.
        let adult = reddit_core::model::Subreddit { name: "AMDHelp".into(), subscribers: Some(5), over_18: true, description: String::new(), posts: None };
        c.store.save_subreddit("amdhelp", Some(&adult), NOW).unwrap();
        let hidden = subs(&mut c, &SubsArgs { offline: true, ..subargs("coil whine", &urls) }).unwrap();
        assert!(!hidden.contains("r/AMDHelp"), "{hidden}");
        let mut later = Ctx { store: c.store, arctic: &a, now: NOW + 2 * 86_400, nonce: "ab12cd" };
        let again = subs(&mut later, &subargs("coil whine", &["https://www.reddit.com/r/Ghost_Sub/comments/1abc2df/d/"])).unwrap();
        assert!(
            again.contains("source: arctic: 2 requests (subreddits"),
            "the day-old negative is asked again, plus one name lookup for a topic word: {again}"
        );
    }

    #[test]
    fn subs_ignores_a_cached_thread_that_shares_only_one_word_with_the_topic() {
        let a = arctic(online());
        let mut c = ctx(&a);
        thread(&mut c, &args("1xsjnud")).unwrap();
        // The cached thread is about coil whine on a 9060 XT; a question about 9070 XT fan curves shares only "xt".
        // Only the starter list speaks, then: the off-topic cached thread is not counted.
        let off = subs(&mut c, &SubsArgs { offline: true, ..subargs("9070 xt fan curve", &[]) }).unwrap();
        assert!(!off.contains("cached thread") && off.contains("starter list (9070)"), "{off}");
        assert_eq!(subs(&mut c, &SubsArgs { offline: true, ..subargs("knitting patterns", &[]) }).unwrap_err().code, 3);
        assert!(subs(&mut c, &SubsArgs { offline: true, ..subargs("sapphire coil whine", &[]) }).unwrap().contains("r/AMDHelp"));
        // Plurals and filler words must not turn an on-topic thread away.
        assert!(subs(&mut c, &SubsArgs { offline: true, ..subargs("how to fix the coil whines on sapphire cards", &[]) }).unwrap().contains("r/AMDHelp"));
    }

    #[test]
    fn subs_ranks_the_callers_urls_above_cached_threads() {
        // The 2026-11-13 review: URLs for three accounting subreddits, and two cached threads elsewhere on the topic.
        let a = arctic(Fixtures::default());
        let mut c = ctx(&a);
        for id in ["acca1", "acca2"] {
            let p = reddit_core::model::parse_post(
                &serde_json::json!({"id": id, "title": "intermediate accounting leases", "selftext": "how do you study leases", "subreddit": "ACCA"}),
            )
            .unwrap();
            c.store.save_post(&p, "arctic", NOW).unwrap();
        }
        let urls = [
            "https://www.reddit.com/r/AccountingStudents/comments/1abc2de/a/",
            "https://www.reddit.com/r/Accounting/comments/1abc2df/b/",
            "https://www.reddit.com/r/CPA/comments/1abc2dg/c/",
        ];
        let out = subs(&mut c, &SubsArgs { offline: true, ..subargs("intermediate accounting leases", &urls) }).unwrap();
        let ranked: Vec<&str> = out.lines().filter(|l| l.starts_with('[')).collect();
        assert_eq!(ranked.len(), 4, "{out}");
        assert!(ranked[3].starts_with("[4] r/ACCA") && ranked[3].ends_with("from: 2 cached threads"), "{out}");
        for (i, name) in ["Accounting", "AccountingStudents", "CPA"].iter().enumerate() {
            assert!(ranked[i].starts_with(&format!("[{}] r/{name} ", i + 1)), "{out}");
        }
        assert_eq!(a.log.borrow().len(), 0);
    }

    #[test]
    fn subs_works_from_the_starter_list_without_urls_and_asks_nothing_for_it() {
        let a = arctic(Fixtures::default());
        let out = subs(&mut ctx(&a), &SubsArgs { offline: true, ..subargs("RX 9070 XT hard freeze cyberpunk", &[]) }).unwrap();
        assert!(out.contains("starter list (rx)"), "{out}");
        assert!(out.contains("--sub radeon,AMDHelp,Amd,cyberpunkgame"), "hardware and the game first: {out}");
        assert!(out.contains(" --after "), "unknown sizes get a year's window: {out}");
        // Online, the starter names cost no lookups: only the old topic-word lookups (at most two) may be sent.
        let b = arctic(Fixtures::default().route("subreddits/search", 200, &[], r#"{"data":[]}"#));
        let json = subs(&mut ctx(&b), &SubsArgs { json: true, ..subargs("RX 9070 XT hard freeze cyberpunk", &[]) }).unwrap();
        assert!(b.log.borrow().len() <= MAX_NAME_LOOKUPS, "{:?}", b.log.borrow());
        assert!(json.contains("\"starter\":\"rx\""), "{json}");
        // With any real evidence (a URL), the list stays out of it.
        let c = arctic(Fixtures::default());
        let out =
            subs(&mut ctx(&c), &SubsArgs { offline: true, ..subargs("RX 9070 XT freeze", &["https://www.reddit.com/r/pcmasterrace/comments/abc123/x/"]) })
                .unwrap();
        assert!(out.contains("--sub pcmasterrace\n") && !out.contains("starter list"), "{out}");
    }

    #[test]
    fn subs_survives_a_rate_limit_and_says_when_it_has_nothing() {
        let a = arctic(Fixtures::default().route("subreddits/search", 429, &[("x-ratelimit-reset", "30")], "{}"));
        let mut c = ctx(&a);
        let out = subs(&mut c, &subargs("coil whine", &["https://www.reddit.com/r/AMDHelp/comments/1xsjnud/a/"])).unwrap();
        assert!(out.contains("source: arctic: 1 requests, then stopped: the archive is rate limiting; try again in 30 s"), "{out}");
        assert!(out.contains("[1] r/AMDHelp  size not looked up  from: 1 URL\n    size unknown"));
        assert_eq!(a.log.borrow().len(), 1, "no further lookups after a rate limit");
        // A lookup that times out is skipped; the ones after it still run.
        let slow = arctic(Fixtures::default().route("subreddit_prefix=amdhelp&", 422, &[], r#"{"data":null,"error":"Timeout. Maybe slow down a bit"}"#).route(
            "subreddits/search",
            200,
            &[],
            SUBS,
        ));
        let out = subs(
            &mut ctx(&slow),
            &subargs("coil whine", &["https://www.reddit.com/r/AMDHelp/comments/1xsjnud/a/", "https://www.reddit.com/r/AmdHelppp/comments/1xsjnue/b/"]),
        )
        .unwrap();
        assert!(out.contains("source: arctic: 2 requests, 1 timed out (subreddits"), "a lookup refused at once is not sent again: {out}");
        assert!(out.contains("r/AmdHelppp  1 subscribers"), "{out}");
        let f = subs(&mut c, &SubsArgs { offline: true, ..subargs("zebra crossing", &[]) }).unwrap_err();
        assert_eq!(f.code, 3);
        assert!(f.message.contains("pass the Reddit URLs a web search found"));
    }
}
