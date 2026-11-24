//! `rdt search` (and `rdt local`, which is a search that stays offline).

use super::{Ctx, Fail, KEEP_DAYS, MAX_SUBS, warn};
use reddit_core::model::{Post, State};
use reddit_core::rank::{self, Candidate};
use reddit_core::render::{self, SearchMeta};
use reddit_core::store::{Budget, SlowSearch};
use reddit_core::text;
use reddit_sources::arctic::{self, Arctic, Error, Query};
use reddit_sources::transport::{Clock, Transport};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

/// Said before a search sends anything, when the machine-wide budget cannot carry it at full pace.
pub fn budget_warning(b: &Budget, planned: usize, now_ms: u64) -> Option<String> {
    let secs = |at: u64| at.saturating_sub(now_ms).div_ceil(1000);
    if let Some(until) = b.blocked_until_ms {
        return Some(format!(
            "rate limited, retry in {} s: the archive limited an rdt run on this PC; nothing is sent until then (with --wait, up to 90 s is waited out)",
            secs(until)
        ));
    }
    if (b.left() as usize) < planned {
        let free = b.frees_at_ms.map(|t| format!("; the next slot frees in {} s", secs(t))).unwrap_or_default();
        return Some(format!(
            "budget low: {} of {} requests left this minute, shared by every rdt run on this PC; this search needs about {planned}, so it will pause for slots{free}",
            b.left(),
            b.cap
        ));
    }
    None
}

/// The coverage status of a subreddit whose search failed.
fn status_of(e: &Error) -> &'static str {
    match e {
        Error::TooBroad(_) => "timed_out",
        Error::RateLimited { .. } => "rate_limited",
        Error::Busy { .. } => "budget_used_up",
        _ => "failed",
    }
}

/// Errors after which nothing more is sent in this run: the archive or the shared budget said stop.
fn stops_run(e: &Error) -> bool {
    matches!(e, Error::RateLimited { .. } | Error::Busy { .. } | Error::Refused(_) | Error::Unavailable(_))
}

const DAY: i64 = 86_400;
/// How long a timed-out search is remembered: the archive's load changes over hours, not minutes.
const SLOW_MEMORY_SECS: i64 = 6 * 3600;
/// Posts asked for per request.
const PAGE: usize = 25;
/// No text slice is narrower than this, and a narrower window that timed out is not remembered. Narrower is not
/// cheaper for the archive: on r/pokemoncardcollectors (2026-11-24) a 14-day text search timed out on all 6 tries,
/// while 1- and 2-month windows answered 5 of 7 and 6 months timed out.
const MIN_SLICE_DAYS: i64 = 30;
/// Without `--after`, text slices reach back this far (the title search has no date limit).
const SLICE_SPAN_DAYS: i64 = 180;
/// How wide a search without a date window counts as when it times out: its first slice is then the last 180 days.
const UNBOUNDED_DAYS: i64 = 2 * SLICE_SPAN_DAYS;
/// Requests beyond its first that one timed-out subreddit may get, and that all of them together may get in a run.
/// Each one is also booked in the machine-wide ledger like any other request, and is sent only while the shared
/// budget has a slot to spare beyond what the run's remaining subreddits need.
pub const EXTRA_PER_SUB: usize = 4;
pub const EXTRA_PER_RUN: usize = 8;
/// Every request of a split waits this long after the archive last answered: it throttles heavy searches sent close
/// together (see `Arctic::cool_down`), and a throttled slice would be halved for nothing.
const COOL_DOWN_MS: u64 = 20_000;
/// No split request is sent once a run has been searching this long, so an agent's command timeout does not cut a
/// run off before it prints what it found.
const SPLIT_TIME_MS: u64 = 240_000;

/// The first request a subreddit gets, from what recent runs learned.
#[derive(Debug, PartialEq)]
pub enum Plan {
    /// Search the text as asked.
    Text,
    /// Do not send the whole-window text search: a window at least this wide timed out recently. Search the titles
    /// over the whole window and the text in slices this many days wide, newest first. With the reason.
    Split { width: i64, why: String },
}

/// The width of the first text slice after a window `failed` days wide timed out: a narrower width that answered
/// recently, else half, never under two weeks.
fn first_width(failed: i64, worked: Option<i64>) -> i64 {
    match worked {
        Some(k) if k.max(MIN_SLICE_DAYS) < failed => k.max(MIN_SLICE_DAYS),
        _ => (failed / 2).max(MIN_SLICE_DAYS),
    }
}

/// Picks the first request for a subreddit. `asked_days` is the requested window (`None`: no window).
pub fn plan_for(slow: Option<&SlowSearch>, asked_days: Option<i64>) -> Plan {
    let Some(s) = slow else { return Plan::Text };
    match (s.narrowest_failed_days, asked_days) {
        // Only searches without a window failed, or this window is narrower than anything that failed.
        (None, Some(_)) => return Plan::Text,
        (Some(failed), Some(asked)) if asked < failed => return Plan::Text,
        _ => {}
    }
    let failed = s.narrowest_failed_days.unwrap_or(UNBOUNDED_DAYS);
    let times = if s.timeouts == 1 { "once".to_owned() } else { format!("{} times", s.timeouts) };
    let down_to = match s.narrowest_failed_days {
        Some(f) => format!("down to a {f}-day window"),
        None => "without a date range".to_owned(),
    };
    let worked = match s.widest_worked_days {
        Some(k) if k < failed => format!("; a {k}-day window answered"),
        _ => String::new(),
    };
    Plan::Split { width: first_width(failed, s.widest_worked_days), why: format!("text search timed out {times} in the last 6 hours, {down_to}{worked}") }
}

/// One request of a split search, for the coverage.
struct Part {
    after: Option<String>,
    before: Option<String>,
    status: &'static str,
    posts: usize,
    page_full: bool,
    reached_back_to: Option<String>,
    error: Option<String>,
}

impl Part {
    fn new(after: Option<&str>, before: Option<&str>) -> Part {
        Part {
            after: after.map(str::to_owned),
            before: before.map(str::to_owned),
            status: "not_sent",
            posts: 0,
            page_full: false,
            reached_back_to: None,
            error: None,
        }
    }

    fn answered(&mut self, posts: &[Post]) {
        self.status = "answered";
        self.posts = posts.len();
        self.page_full = posts.len() >= PAGE;
        // A full page means older matches in this part were not seen: it reaches back only to its oldest post.
        self.reached_back_to = if self.page_full { posts.iter().map(|p| p.created).min().map(text::date) } else { self.after.clone() };
    }

    fn failed(&mut self, e: &Error) {
        self.status = status_of(e);
        self.error = Some(e.to_string());
    }

    fn json(&self) -> Value {
        json!({"after": self.after, "before": self.before, "status": self.status, "posts": self.posts, "page_full": self.page_full,
               "reached_back_to": self.reached_back_to, "error": self.error})
    }
}

/// What a split search found and covered in one subreddit.
struct Split {
    titles: Part,
    title_posts: Vec<Post>,
    slices: Vec<Part>,
    text_posts: Vec<Post>,
    /// Date ranges whose text was not searched, with why.
    not_searched: Vec<Value>,
    sent: usize,
    stop: Option<Error>,
    /// The newest text slice that answered, for the comment search.
    newest: Option<(Option<String>, Option<String>)>,
    /// How far back the text search reached without a gap.
    text_reached_back_to: Option<String>,
}

/// How a subreddit's split search may spend requests.
struct Allowance {
    /// Requests it may send in all.
    max: usize,
    /// The first one stands in for the whole-window search the plan skipped: it needs no spare slot and is sent
    /// whatever the time.
    first_is_base: bool,
    /// Requests the rest of the run still needs from the shared budget.
    reserved: usize,
    /// No split request is sent after this moment (the archive client's clock, ms).
    deadline_ms: u64,
}

/// Whether the shared budget has a slot for one more request beyond `reserved` right now. Without a ledger (tests,
/// or a cache that cannot be opened for writing) only the run's own caps apply.
fn has_spare<T: Transport, C: Clock>(arctic: &Arctic<T, C>, reserved: usize) -> bool {
    arctic.budget().is_none_or(|b| b.blocked_until_ms.is_none() && b.left() as usize > reserved)
}

const PAGE_FOUND: &str = "a page of posts was already found in newer slices";

/// The search for a subreddit whose whole-window text search timed out (or is known to): the titles over the whole
/// window in one request, then the text in date slices, newest first, `width` days wide. A slice that times out is
/// halved down to two weeks; the next slice reaches back from where the last one answered. It stops when the window
/// is covered, a page's worth of posts is in, the allowance or the run's time for splitting is spent or the shared
/// budget has no slot to spare, and says which dates were not searched and why.
fn split_search<T: Transport, C: Clock>(
    ctx: &Ctx<T, C>,
    a: &SearchArgs,
    sub: &str,
    start: Option<i64>,
    end: i64,
    width: i64,
    allow: Allowance,
) -> Result<Split, Fail> {
    let mut s = Split {
        titles: Part::new(a.after.as_deref(), a.before.as_deref()),
        title_posts: Vec::new(),
        slices: Vec::new(),
        text_posts: Vec::new(),
        not_searched: Vec::new(),
        sent: 0,
        stop: None,
        newest: None,
        text_reached_back_to: None,
    };
    // Why the next request may not be sent, if so. When it may, the cool-down has been waited out, and the shared
    // budget is read after that wait, since other runs may have used slots meanwhile.
    let refused = |s: &Split| -> Option<&'static str> {
        let base = allow.first_is_base && s.sent == 0;
        if s.sent >= allow.max {
            return Some("the extra requests a run allows for timed-out subreddits were used");
        }
        if !base && ctx.arctic.now_ms() >= allow.deadline_ms {
            return Some("the time a run allows for split searches was used");
        }
        ctx.arctic.cool_down(COOL_DOWN_MS);
        if !base && !has_spare(ctx.arctic, allow.reserved) {
            return Some("the shared request budget had no slot to spare");
        }
        None
    };

    // Titles over the whole window: on busy subreddits the archive answers this where the text search times out.
    if let Some(why) = refused(&s) {
        s.titles.error = Some(why.to_owned());
    } else {
        let q = Query { subreddit: sub, text: &a.query, after: a.after.as_deref(), before: a.before.as_deref(), limit: PAGE };
        s.sent += 1;
        match ctx.arctic.search_titles_once(&q) {
            Ok(posts) => {
                s.titles.answered(&posts);
                s.title_posts = posts;
            }
            Err(e) => {
                s.titles.failed(&e);
                if stops_run(&e) {
                    s.not_searched.push(json!({"after": a.after, "before": a.before, "why": format!("stopped: {e}")}));
                    s.stop = Some(e);
                    return Ok(s);
                }
            }
        }
    }

    // The text, in slices.
    let floor = start.unwrap_or(end - SLICE_SPAN_DAYS * DAY);
    let mut width = width;
    let mut cur = end;
    // When the newest answered slice was a full page, the posts older than its oldest one were not seen.
    let mut unseen_from: Option<i64> = None;
    // A range whose text was not searched: from the asked start (none without --after) to `cur`.
    let gap = |cur: i64, unseen_from: Option<i64>, why: &str| {
        let before = match unseen_from {
            // The oldest post's day was only partly seen: it is counted as not searched.
            Some(t) => Some(text::date(t + DAY)),
            None if cur == end => a.before.clone(),
            None => Some(text::date(cur)),
        };
        json!({"after": a.after, "before": before, "why": why})
    };
    if start.is_some_and(|s| width >= (end - s) / DAY) {
        s.not_searched.push(json!({"after": a.after, "before": a.before, "why": "the text search of this window timed out, and it is too short to split"}));
    } else {
        // Widths that timed out at the current position; cleared when a slice answers.
        let mut failed_here: Vec<i64> = Vec::new();
        // The whole days a slice of `w` days from `cur` spans, after the window's start and midnight are applied.
        let span_of = |cur: i64, w: i64| {
            let from_at = text::epoch(&text::date((cur - w * DAY).max(floor))).unwrap_or(floor);
            ((cur - from_at) / DAY).max(1)
        };
        loop {
            if cur <= floor {
                break;
            }
            let why = if s.text_posts.len() >= PAGE { Some(PAGE_FOUND) } else { refused(&s) };
            if let Some(why) = why {
                s.not_searched.push(gap(cur, unseen_from.filter(|_| why == PAGE_FOUND), why));
                break;
            }
            let from = text::date((cur - width * DAY).max(floor));
            // Slices meet at midnight, so the next one starts exactly where this one ended.
            let from_at = text::epoch(&from).unwrap_or(floor);
            // Whole days this slice spans; the newest one's part of today is not counted.
            let span = ((cur - from_at) / DAY).max(1);
            let before = if cur == end { a.before.clone() } else { Some(text::date(cur)) };
            let mut part = Part::new(Some(&from), before.as_deref());
            let q = Query { subreddit: sub, text: &a.query, after: Some(&from), before: before.as_deref(), limit: PAGE };
            s.sent += 1;
            match ctx.arctic.search_posts_once(&q) {
                Ok(posts) => {
                    part.answered(&posts);
                    ctx.store.record_search_worked(sub, ctx.now, span)?;
                    failed_here.clear();
                    unseen_from = if part.page_full { posts.iter().map(|p| p.created).min() } else { None };
                    s.text_reached_back_to = part.reached_back_to.clone();
                    s.newest.get_or_insert((part.after.clone(), part.before.clone()));
                    s.text_posts.extend(posts);
                    s.slices.push(part);
                    cur = from_at;
                }
                Err(Error::TooBroad(msg)) => {
                    // A tail cut short by the window's start says nothing about the widths later runs use.
                    if span >= MIN_SLICE_DAYS {
                        ctx.store.record_search_timeout(sub, ctx.now, Some(span))?;
                    }
                    part.failed(&Error::TooBroad(msg));
                    s.slices.push(part);
                    failed_here.push(span);
                    // Next: half of what was actually asked, else once a wider slice (narrower is not always cheaper for
                    // the archive). Never a slice already refused here, so no request is sent twice unchanged.
                    let next = [(span / 2).max(MIN_SLICE_DAYS), 2 * MIN_SLICE_DAYS].into_iter().find(|w| !failed_here.contains(&span_of(cur, *w)));
                    match next {
                        Some(w) => width = w,
                        None => {
                            let tried: Vec<String> = failed_here.iter().map(|d| format!("{d}-day")).collect();
                            s.not_searched.push(gap(cur, None, &format!("text search timed out on {} slices here", tried.join(" and "))));
                            break;
                        }
                    }
                }
                Err(e) => {
                    part.failed(&e);
                    s.slices.push(part);
                    s.not_searched.push(gap(cur, None, &format!("stopped: {e}")));
                    if stops_run(&e) {
                        s.stop = Some(e);
                    }
                    break;
                }
            }
        }
        if cur <= floor {
            if let Some(t) = unseen_from {
                // The oldest slice came back full: its posts older than the oldest one shown were not seen.
                s.not_searched.push(gap(cur, Some(t), "the oldest slice returned a full page; its older posts were not seen"));
            } else if start.is_none() {
                s.not_searched.push(json!({"after": null, "before": text::date(floor),
                    "why": format!("no --after was given: text was searched over the last {SLICE_SPAN_DAYS} days only (titles over all dates)")}));
            }
        }
    }
    Ok(s)
}

pub struct SearchArgs {
    pub query: String,
    pub subs: Vec<String>,
    pub after: Option<String>,
    pub before: Option<String>,
    pub limit: usize,
    pub comments: bool,
    pub pace: String,
    pub offline: bool,
    pub nsfw: bool,
    pub explain: bool,
    pub json: bool,
}

pub fn search<T: Transport, C: Clock>(ctx: &mut Ctx<T, C>, a: &SearchArgs) -> Result<String, Fail> {
    let terms = text::terms(&a.query);
    if terms.is_empty() {
        return Err(Fail::new(2, "the query has no searchable words"));
    }
    let half_life = match a.pace.as_str() {
        "fast" => Some(180.0),
        "normal" => Some(730.0),
        "timeless" => None,
        other => return Err(Fail::new(2, format!("--pace must be fast, normal or timeless, not {other}"))),
    };
    let range = |name: &str, v: &Option<String>| match v.as_deref().map(text::epoch) {
        Some(None) => Err(Fail::new(2, format!("--{name} must be a date like 2026-01-31"))),
        Some(Some(t)) => Ok(Some(t)),
        None => Ok(None),
    };
    let (after, before) = (range("after", &a.after)?, range("before", &a.before)?);
    let subs: Vec<&str> = a.subs.iter().map(|s| s.trim().trim_start_matches("r/")).filter(|s| !s.is_empty()).collect();
    // A result the archive did not match on the text itself (a cache match) must contain at least half the query's
    // key words: one shared common word is not a match.
    let key = rank::key_terms(&terms);
    let floor = rank::needed_for_search(&key);
    if !a.offline {
        ctx.store.purge_before(ctx.now - KEEP_DAYS * 86_400)?;
    }

    let mut sources = Vec::new();
    let mut lists: Vec<(String, Vec<String>)> = Vec::new();
    let mut found: HashMap<String, Candidate> = HashMap::new();
    let mut stopped: Option<Fail> = None;
    let mut coverage: Vec<Value> = Vec::new();
    let mut budget_note: Option<String> = None;

    if a.offline {
        sources.push("arctic: not asked (offline)".to_owned());
    } else if subs.is_empty() {
        sources.push("arctic: not asked. The archive searches text only inside a subreddit: pass --sub name[,name], or find thread URLs with a web search and use rdt thread".to_owned());
    } else {
        // The archive answers a subreddit it does not hold with an empty list, which reads like "nothing found".
        // When an earlier lookup (rdt subs) said within the last day that there is no such subreddit, say so and send
        // nothing; such a name does not take one of the searched places.
        let mut searchable: Vec<&str> = Vec::new();
        for sub in &subs {
            if let Some(None) = ctx.store.subreddit(sub, ctx.now - KEEP_DAYS * DAY, ctx.now - DAY)? {
                sources.push(format!("arctic r/{sub}: not searched: the archive's list of subreddits has no such name (checked within the last day)"));
                coverage.push(json!({"subreddit": sub, "status": "not_in_archive"}));
            } else {
                searchable.push(sub);
            }
        }
        if searchable.len() > MAX_SUBS {
            sources.push(format!("arctic: only the first {MAX_SUBS} subreddits were searched"));
        }
        let over: Vec<&str> = searchable.split_off(searchable.len().min(MAX_SUBS));
        // Say before anything is sent whether the machine-wide budget can carry this search.
        let per_sub = if a.comments { 2 } else { 1 };
        let planned = searchable.len() * per_sub;
        if let Some(b) = ctx.arctic.budget() {
            budget_note = budget_warning(&b, planned, ctx.arctic.now_ms());
            if let Some(n) = &budget_note {
                warn(n);
            }
        }
        // Timed-out searches are split here, per subreddit, never also retried blindly by the client.
        ctx.arctic.take_timeout_retry();
        let mut extra_left = EXTRA_PER_RUN;
        // Once a split search got no answer at all, the archive is struggling: later timeouts are reported, not split.
        let mut splitting = true;
        // After a timeout or a split, every later search in the run waits out the cool-down too: a request sent close
        // behind heavy ones gets a throttled "timeout" that would be remembered as the window's fault.
        let mut cooling = false;
        let deadline_ms = ctx.arctic.now_ms() + SPLIT_TIME_MS;
        let end = before.unwrap_or(ctx.now);
        let asked_days = after.map(|s| ((end - s) / DAY).max(1));
        'subs: for (i, sub) in searchable.iter().enumerate() {
            let q = Query { subreddit: sub, text: &a.query, after: a.after.as_deref(), before: a.before.as_deref(), limit: PAGE };
            // Requests the subreddits after this one need, and this one's comment search.
            let reserved = (searchable.len() - i - 1) * per_sub + usize::from(a.comments);
            // What recent runs learned decides the first request: a window that already timed out is not asked again.
            let slow = ctx.store.slow_search(sub, ctx.now - SLOW_MEMORY_SECS)?;
            let plan = plan_for(slow.as_ref(), asked_days);
            if cooling && plan == Plan::Text {
                ctx.arctic.cool_down(COOL_DOWN_MS);
            }
            // A timeout this close behind another answer may be the archive's throttle, not the window: not remembered.
            let close_behind = ctx.arctic.ms_since_answer().is_some_and(|ms| ms < COOL_DOWN_MS);
            let split = match plan {
                Plan::Split { width, why } => {
                    let max = if splitting { 1 + EXTRA_PER_SUB.min(extra_left) } else { 1 };
                    let allow = Allowance { max, first_is_base: true, reserved, deadline_ms };
                    Some((split_search(ctx, a, sub, after, end, width, allow)?, why, 1))
                }
                Plan::Text => match ctx.arctic.search_posts(&q) {
                    Ok(posts) => {
                        // A window that answered on a subreddit known to time out is worth remembering.
                        if let (Some(_), Some(days)) = (&slow, asked_days) {
                            ctx.store.record_search_worked(sub, ctx.now, days)?;
                        }
                        let full = posts.len() >= q.limit;
                        let oldest = posts.iter().map(|p| p.created).min();
                        sources.push(format!("arctic r/{sub}: {} posts (newest first; the archive has no relevance order)", posts.len()));
                        lists.push((format!("arctic:{sub}"), posts.iter().map(|p| p.id.clone()).collect()));
                        coverage.push(json!({
                            "subreddit": sub, "status": "answered", "posts": posts.len(), "after": q.after, "before": q.before, "query": q.text,
                            // A full page means older matches exist that were not seen: coverage reaches back only this far.
                            "reached_back_to": if full { oldest.map(text::date) } else { q.after.map(str::to_owned) },
                            "page_full": full,
                        }));
                        for p in posts {
                            ctx.store.save_post(&p, arctic::NAME, ctx.now)?;
                            found.entry(p.id.clone()).or_insert(Candidate { post: p, comments: Vec::new(), cached_comments: false });
                        }
                        None
                    }
                    Err(Error::TooBroad(msg)) => {
                        // Not remembered either: a window under 30 days, which says little about the widths later runs use.
                        if !close_behind && asked_days.is_none_or(|d| d >= MIN_SLICE_DAYS) {
                            ctx.store.record_search_timeout(sub, ctx.now, asked_days)?;
                        }
                        cooling = true;
                        let failed = asked_days.unwrap_or(UNBOUNDED_DAYS);
                        let width = first_width(failed, slow.as_ref().and_then(|s| s.widest_worked_days));
                        let allowed = if splitting { EXTRA_PER_SUB.min(extra_left) } else { 0 };
                        if allowed == 0 {
                            let e = Error::TooBroad(msg);
                            sources.push(format!("arctic r/{sub}: {e}"));
                            let why = if splitting {
                                "the extra requests a run allows for timed-out subreddits were used"
                            } else {
                                "an earlier split search in this run got no answer"
                            };
                            coverage.push(json!({"subreddit": sub, "status": "timed_out", "error": e.to_string(), "not_split": why}));
                            continue;
                        }
                        let allow = Allowance { max: allowed, first_is_base: false, reserved, deadline_ms };
                        let why = match asked_days {
                            Some(d) => format!("text search of the whole {d}-day window timed out"),
                            None => "text search without a date range timed out".to_owned(),
                        };
                        Some((split_search(ctx, a, sub, after, end, width, allow)?, why, 0))
                    }
                    Err(e) => {
                        sources.push(format!("arctic r/{sub}: {e}"));
                        coverage.push(json!({"subreddit": sub, "status": status_of(&e), "error": e.to_string()}));
                        if stops_run(&e) {
                            for rest in searchable.iter().skip(i + 1) {
                                coverage.push(json!({"subreddit": rest, "status": "not_reached"}));
                            }
                            stopped = Some(e.into());
                            break 'subs;
                        }
                        continue;
                    }
                },
            };
            // The window the comment search covers: as asked, or the newest text slice that answered.
            let mut comment_window = Some((a.after.clone(), a.before.clone()));
            if let Some((s, why, base)) = split {
                extra_left = extra_left.saturating_sub(s.sent.saturating_sub(base));
                cooling = true;
                let answered = s.titles.status == "answered" || s.slices.iter().any(|p| p.status == "answered");
                // Only a split that asked and got nothing says the archive is struggling; one the budget held back does not.
                if !answered && s.sent > base {
                    splitting = false;
                }
                let mut ids: Vec<String> = Vec::new();
                for p in s.title_posts.iter().chain(&s.text_posts) {
                    if !ids.contains(&p.id) {
                        ids.push(p.id.clone());
                    }
                }
                let answered_slices = s.slices.iter().filter(|p| p.status == "answered").count();
                let titles = match s.titles.status {
                    "answered" => format!("titles only, whole window: {} posts", s.titles.posts),
                    "not_sent" => format!("titles not searched ({})", s.titles.error.as_deref().unwrap_or("")),
                    st => format!("titles: {st}"),
                };
                let text_part = if s.slices.is_empty() {
                    "text not searched".to_owned()
                } else {
                    format!(
                        "text in {answered_slices} of {} date slices: {} posts{}",
                        s.slices.len(),
                        s.text_posts.len(),
                        s.text_reached_back_to.as_deref().map(|d| format!(", back to {d}")).unwrap_or_default()
                    )
                };
                let gaps: Vec<String> = s
                    .not_searched
                    .iter()
                    .map(|g| {
                        format!(
                            "{} to {}: {}",
                            g["after"].as_str().unwrap_or("the start"),
                            g["before"].as_str().unwrap_or("now"),
                            g["why"].as_str().unwrap_or("")
                        )
                    })
                    .collect();
                let gaps = if gaps.is_empty() { String::new() } else { format!("; text not searched {}", gaps.join("; ")) };
                sources.push(format!("arctic r/{sub}: {why}; split: {titles}; {text_part}{gaps}"));
                // One list per subreddit, titles first: a post both searches found is not counted twice in the fusion.
                lists.push((format!("arctic:{sub}"), ids.clone()));
                let text_answered = s.slices.iter().any(|p| p.status == "answered");
                let status = match (text_answered, answered) {
                    (true, _) => "split",
                    // Only the titles answered: the text of this subreddit was not searched at all.
                    (false, true) => "titles_only",
                    (false, false) => s.stop.as_ref().map_or("timed_out", status_of),
                };
                coverage.push(json!({
                    "subreddit": sub, "status": status, "posts": ids.len(), "after": a.after, "before": a.before, "query": a.query, "why": why,
                    "requests": s.sent + 1 - base, "titles": s.titles.json(), "slices": s.slices.iter().map(Part::json).collect::<Vec<_>>(),
                    "not_searched": s.not_searched, "reached_back_to": s.text_reached_back_to,
                }));
                for p in s.title_posts.into_iter().chain(s.text_posts) {
                    ctx.store.save_post(&p, arctic::NAME, ctx.now)?;
                    found.entry(p.id.clone()).or_insert(Candidate { post: p, comments: Vec::new(), cached_comments: false });
                }
                if let Some(e) = s.stop {
                    for rest in searchable.iter().skip(i + 1) {
                        coverage.push(json!({"subreddit": rest, "status": "not_reached"}));
                    }
                    stopped = Some(e.into());
                    break 'subs;
                }
                // A comment search over the whole window would time out like the post search: it uses the newest
                // slice that answered, or is not sent.
                comment_window = s.newest;
            }
            if a.comments {
                let Some((c_after, c_before)) = comment_window else {
                    sources.push(format!("arctic r/{sub} comments: not searched: no text slice answered"));
                    if let Some(row) = coverage.last_mut() {
                        row["comments"] = json!("not_sent");
                    }
                    continue;
                };
                let cq = Query { after: c_after.as_deref(), before: c_before.as_deref(), ..q.clone() };
                if cooling {
                    ctx.arctic.cool_down(COOL_DOWN_MS);
                }
                match ctx.arctic.search_comments(&cq) {
                    Ok(comments) => {
                        sources.push(format!("arctic r/{sub} comments: {} matches", comments.len()));
                        let mut order = Vec::new();
                        for c in &comments {
                            if !order.contains(&c.post_id) {
                                order.push(c.post_id.clone());
                            }
                        }
                        let missing: Vec<String> = order.iter().filter(|id| !found.contains_key(*id)).cloned().collect();
                        if !missing.is_empty() {
                            for p in ctx.arctic.posts_by_ids(&missing).unwrap_or_default() {
                                ctx.store.save_post(&p, arctic::NAME, ctx.now)?;
                                found.insert(p.id.clone(), Candidate { post: p, comments: Vec::new(), cached_comments: false });
                            }
                        }
                        for c in comments.into_iter().filter(|c| c.state == State::Live) {
                            if let Some(cand) = found.get_mut(&c.post_id) {
                                cand.comments.push((c.id, c.body));
                            }
                        }
                        lists.push((format!("arctic-comments:{sub}"), order));
                        if let Some(row) = coverage.last_mut() {
                            row["comments"] = json!({"status": "answered", "after": c_after, "before": c_before});
                        }
                    }
                    Err(e) => {
                        sources.push(format!("arctic r/{sub} comments: {e}"));
                        if let Some(row) = coverage.last_mut() {
                            row["comments"] = json!(status_of(&e));
                        }
                    }
                }
            }
        }
        for rest in &over {
            coverage.push(json!({"subreddit": rest, "status": "skipped", "error": format!("only {MAX_SUBS} subreddits are searched per run")}));
        }
    }
    let by = |status: &str| -> Vec<Value> { coverage.iter().filter(|r| r["status"] == status).map(|r| r["subreddit"].clone()).collect() };
    let mut coverage_block = json!({
        "offline": a.offline,
        "asked": subs,
        "answered": coverage.iter().filter(|r| ["answered", "split"].iter().any(|s| r["status"] == *s)).map(|r| r["subreddit"].clone()).collect::<Vec<_>>(),
        // The whole-window text search timed out: titles over the whole window, text in date slices (see each row).
        "split": by("split"),
        // Only a title search answered; the text was not searched. Not counted as answered.
        "titles_only": by("titles_only"),
        "not_in_archive": by("not_in_archive"),
        "timed_out": by("timed_out"),
        "rate_limited": by("rate_limited"),
        "budget_used_up": by("budget_used_up"),
        "failed": by("failed"),
        "not_reached": by("not_reached"),
        "skipped": by("skipped"),
        "comments_searched": a.comments && !a.offline,
        "requested": {"after": a.after, "before": a.before},
        "subreddits": coverage,
        "budget_note": budget_note,
    });

    let from_archive: HashSet<String> = found.keys().cloned().collect();
    let matches = ctx.store.matches(&terms, 50)?;
    let mut cache_order = Vec::new();
    for m in matches {
        if !cache_order.contains(&m.post_id) {
            cache_order.push(m.post_id.clone());
        }
        if !found.contains_key(&m.post_id) {
            let Some((post, ..)) = ctx.store.post(&m.post_id)? else { continue };
            found.insert(m.post_id.clone(), Candidate { post, comments: Vec::new(), cached_comments: false });
        }
        if let (Some(cid), Some(cand)) = (m.comment_id, found.get_mut(&m.post_id))
            && !cand.comments.iter().any(|(id, _)| *id == cid)
        {
            cand.comments.push((cid, m.text));
        }
    }
    // The cache matches any one of the query's words; a thread it alone found must contain most of them.
    let mut left_out = 0;
    cache_order.retain(|id| {
        if from_archive.contains(id) {
            return true;
        }
        let Some(c) = found.get(id) else { return false };
        let mut body = format!("{}\n{}", c.post.title, c.post.selftext);
        for (_, t) in &c.comments {
            body.push('\n');
            body.push_str(t);
        }
        let keep = rank::covered(&body, &key).len() >= floor;
        if !keep {
            found.remove(id);
            left_out += 1;
        }
        keep
    });
    let note = if left_out > 0 { format!(" ({left_out} more left out: they contain fewer than half the query's words)") } else { String::new() };
    sources.push(format!("cache: {} threads matched{note}", cache_order.len()));
    coverage_block["cache_left_out"] = serde_json::json!(left_out);
    lists.push(("cache".to_owned(), cache_order));

    let mut candidates: Vec<Candidate> = found.into_values().collect();
    candidates.retain(|c| (a.nsfw || !c.post.over_18) && after.is_none_or(|t| c.post.created >= t) && before.is_none_or(|t| c.post.created < t));
    for c in &mut candidates {
        c.cached_comments = ctx.store.post(&c.post.id)?.is_some_and(|p| p.3.is_some());
    }
    let total = candidates.len();
    let mut ranked = rank::rank(candidates, &lists, &terms, ctx.now, half_life);
    let folded = ranked.len();
    ranked.truncate(a.limit.max(1));

    if ranked.is_empty() {
        let mut fail = match stopped {
            Some(f) => f,
            None => Fail::new(3, format!("nothing found for \"{}\". {}", a.query, sources.join("; "))),
        };
        fail.coverage = Some(coverage_block);
        return Err(fail);
    }
    let _ = total;
    let meta = SearchMeta { query: &a.query, now: ctx.now, nonce: ctx.nonce, sources, candidates: folded, explain: a.explain, coverage: Some(coverage_block) };
    Ok(if a.json { format!("{}\n", render::search_json(&ranked, &meta)) } else { render::search_text(&ranked, &meta) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::testutil::*;
    use crate::run::{sources, thread};
    use reddit_core::store::Store;
    use reddit_sources::arctic::{Arctic, PACING};
    use reddit_sources::transport::{FakeClock, Fixtures};

    fn coverage(json: &str) -> Value {
        serde_json::from_str::<Value>(json).unwrap()["coverage"].clone()
    }

    fn calls(a: &Arctic<Fixtures, FakeClock>) -> Vec<String> {
        a.transport().calls.borrow().clone()
    }

    #[test]
    fn the_plan_follows_what_recent_runs_learned() {
        let slow = |timeouts, narrowest, widest| SlowSearch { timeouts, narrowest_failed_days: narrowest, widest_worked_days: widest };
        assert_eq!(plan_for(None, None), Plan::Text);
        assert!(matches!(plan_for(Some(&slow(1, None, None)), None), Plan::Split { width: 180, .. }), "no window failed: the last 180 days first");
        assert_eq!(plan_for(Some(&slow(1, None, None)), Some(400)), Plan::Text, "only unbounded searches failed");
        assert_eq!(plan_for(Some(&slow(2, Some(30), None)), Some(14)), Plan::Text, "narrower than anything that failed");
        assert!(
            matches!(plan_for(Some(&slow(2, Some(90), None)), Some(90)), Plan::Split { width: 45, why } if why.contains("2 times") && why.contains("90-day")),
            "half of what failed"
        );
        assert!(matches!(plan_for(Some(&slow(1, Some(90), None)), None), Plan::Split { width: 45, .. }), "no window is wider than any");
        // A width that answered recently is where the next run starts, instead of giving up on the text.
        assert!(matches!(plan_for(Some(&slow(3, Some(100), Some(40))), Some(180)), Plan::Split { width: 40, why } if why.contains("a 40-day window answered")));
        assert!(matches!(plan_for(Some(&slow(3, Some(14), None)), Some(60)), Plan::Split { width: 30, .. }), "never narrower than 30 days, never a scan");
        assert!(
            matches!(plan_for(Some(&slow(3, Some(40), Some(60))), Some(90)), Plan::Split { width: 30, .. }),
            "an answer wider than a later failure is not trusted"
        );
        assert!(
            matches!(plan_for(Some(&slow(1, Some(90), Some(3))), Some(120)), Plan::Split { width: 30, .. }),
            "a tiny window that answered still gives 30-day slices"
        );
    }

    #[test]
    fn a_timed_out_search_is_split_into_titles_and_date_slices() {
        // The text search without a date range times out; titles and dated slices answer.
        let a = arctic(Fixtures::default().route("title=", 200, &[], POSTS_SEARCH).route("after=", 200, &[], POSTS_SEARCH).route(
            "posts/search",
            422,
            &[],
            TIMEOUT,
        ));
        let mut c = ctx(&a);
        let json = search(&mut c, &SearchArgs { json: true, ..sargs("coil whine", &["AMDHelp"]) }).unwrap();
        let calls = calls(&a);
        assert_eq!(calls.len(), 3, "the search, the titles, one 180-day slice: {calls:?}");
        assert!(calls[1].contains("title=coil%20whine") && !calls[1].contains("after="), "titles over the whole range: {}", calls[1]);
        let since = text::date(NOW - 180 * DAY);
        assert!(calls[2].contains(&format!("query=coil%20whine&after={since}")), "{}", calls[2]);
        assert!(a.log.borrow().iter().all(|(_, s)| [200, 422].contains(s)));
        let cov = coverage(&json);
        assert_eq!((cov["answered"].clone(), cov["split"].clone()), (json!(["AMDHelp"]), json!(["AMDHelp"])));
        let row = &cov["subreddits"][0];
        assert_eq!((row["status"].as_str(), row["requests"].as_u64(), row["posts"].as_u64()), (Some("split"), Some(3), Some(3)));
        assert_eq!(row["titles"]["status"], "answered");
        assert_eq!(row["slices"][0]["after"], since.as_str());
        assert!(row["not_searched"][0]["why"].as_str().unwrap().contains("last 180 days only"), "{row}");
        let src = serde_json::from_str::<Value>(&json).unwrap()["sources"][0].as_str().unwrap().to_owned();
        assert!(src.contains("titles only, whole window: 3 posts") && src.contains("text in 1 of 1 date slices"), "{src}");
        // Each request of the split waits out the cool-down after the archive's last answer.
        assert_eq!(c.arctic.now_ms(), 2 * COOL_DOWN_MS);
        assert_eq!(c.store.slow_search("AMDHelp", 0).unwrap(), Some(SlowSearch { timeouts: 1, narrowest_failed_days: None, widest_worked_days: Some(180) }));
    }

    /// A 120-day search whose 60-day slice times out: the slice is halved, then the next older slice follows.
    fn halving() -> Arctic<Fixtures, FakeClock> {
        let d30 = text::date(NOW - 30 * DAY);
        arctic(Fixtures::default().route(&format!("after={d30}"), 200, &[], POSTS_SEARCH).route("before=", 200, &[], POSTS_SEARCH).route(
            "posts/search",
            422,
            &[],
            TIMEOUT,
        ))
    }

    #[test]
    fn a_slice_that_times_out_is_halved_and_the_rest_is_reported() {
        let a = halving();
        let mut c = ctx(&a);
        let after = text::date(NOW - 120 * DAY);
        let json = search(&mut c, &SearchArgs { json: true, after: Some(after.clone()), ..sargs("binder rings", &["pokemoncardcollectors"]) }).unwrap();
        let calls = calls(&a);
        assert_eq!(calls.len(), 1 + EXTRA_PER_SUB, "the search and the extra requests one subreddit may get: {calls:?}");
        let (d30, d60) = (text::date(NOW - 30 * DAY), text::date(NOW - 60 * DAY));
        assert!(calls[2].contains(&format!("after={d60}")) && !calls[2].contains("before="), "60 days first: {}", calls[2]);
        assert!(calls[3].contains(&format!("after={d30}")) && !calls[3].contains("before="), "then 30: {}", calls[3]);
        assert!(calls[4].contains(&format!("after={d60}&before={d30}")), "then the next older 30 days: {}", calls[4]);
        let row = coverage(&json)["subreddits"][0].clone();
        assert_eq!(row["titles"]["status"], "timed_out");
        let st: Vec<&str> = row["slices"].as_array().unwrap().iter().map(|p| p["status"].as_str().unwrap()).collect();
        assert_eq!(st, ["timed_out", "answered", "answered"]);
        assert_eq!(row["reached_back_to"], d60.as_str(), "text covered without a gap back to here");
        let gap = &row["not_searched"][0];
        assert_eq!((gap["after"].as_str(), gap["before"].as_str()), (Some(after.as_str()), Some(d60.as_str())));
        assert!(gap["why"].as_str().unwrap().contains("extra requests"), "{gap}");
        // Remembered: the two text searches that failed (not the titles) and the widest slice that answered.
        assert_eq!(
            c.store.slow_search("pokemoncardcollectors", 0).unwrap(),
            Some(SlowSearch { timeouts: 2, narrowest_failed_days: Some(60), widest_worked_days: Some(30) })
        );
    }

    #[test]
    fn the_next_run_starts_from_the_width_that_answered() {
        let a = halving();
        let mut c = ctx(&a);
        let args = SearchArgs { json: true, after: Some(text::date(NOW - 120 * DAY)), ..sargs("binder rings", &["pokemoncardcollectors"]) };
        search(&mut c, &args).unwrap();
        let first = a.log.borrow().len();
        let json = search(&mut c, &args).unwrap();
        let calls = calls(&a);
        assert!(calls[first].contains("title="), "no whole-window text search this time: {}", calls[first]);
        assert!(calls[first + 1].contains(&format!("after={}", text::date(NOW - 30 * DAY))), "30-day slices straight away: {}", calls[first + 1]);
        let row = coverage(&json)["subreddits"][0].clone();
        assert!(row["why"].as_str().unwrap().contains("a 30-day window answered"), "{row}");
        assert_eq!(row["requests"].as_u64(), Some(calls.len() as u64 - first as u64));
        assert!(calls.len() - first <= 1 + EXTRA_PER_SUB);
    }

    #[test]
    fn a_run_never_spends_more_than_its_extra_requests() {
        // Titles answer everywhere, so every timed-out subreddit would keep splitting if nothing stopped it.
        let a = arctic(Fixtures::default().route("title=", 200, &[], POSTS_SEARCH).route("posts/search", 422, &[], TIMEOUT));
        let json = search(&mut ctx(&a), &SearchArgs { json: true, ..sargs("coil whine", &["a", "b", "c", "d", "e"]) }).unwrap();
        assert_eq!(a.log.borrow().len(), 5 + EXTRA_PER_RUN);
        let cov = coverage(&json);
        assert_eq!(cov["titles_only"], json!(["a", "b"]), "only the titles answered");
        assert_eq!(cov["answered"], json!([]), "titles alone do not count as an answered subreddit");
        assert_eq!(cov["timed_out"], json!(["c", "d", "e"]));
        assert!(cov["subreddits"][2]["not_split"].as_str().unwrap().contains("extra requests"));
        for sub in ["a", "b", "c"] {
            let n = calls(&a).iter().filter(|u| u.contains(&format!("subreddit={sub}&"))).count();
            assert!(n <= 1 + EXTRA_PER_SUB, "r/{sub}: {n}");
        }
    }

    #[test]
    fn when_a_split_gets_no_answer_at_all_later_timeouts_are_only_reported() {
        let a = arctic(Fixtures::default().route("posts/search", 422, &[], TIMEOUT));
        let f = search(&mut ctx(&a), &SearchArgs { json: true, ..sargs("coil whine", &["a", "b", "c"]) }).unwrap_err();
        assert_eq!(a.log.borrow().len(), 1 + EXTRA_PER_SUB + 2, "a and its split, then one each for b and c");
        let cov = f.coverage.unwrap();
        assert_eq!(cov["timed_out"], json!(["a", "b", "c"]));
        assert!(cov["subreddits"][1]["not_split"].as_str().unwrap().contains("got no answer"));
        assert_eq!(f.code, 3);
    }

    #[test]
    fn splitting_uses_only_spare_slots_of_the_shared_budget() {
        let dir = std::env::temp_dir().join(format!("rdt-run-test-{}-{}", std::process::id(), line!()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("c.sqlite");
        let clock = FakeClock::default();
        clock.advance(NOW as u64 * 1000);
        let start = clock.now_ms();
        // Another rdt run on this PC booked 7 of the minute's 10 requests just now.
        let other = Store::open(&path).unwrap();
        for _ in 0..7 {
            other.book_request(start, "arctic", "posts/search", PACING, 60_000).unwrap();
        }
        let a = Arctic::new(Fixtures::default().route("posts/search", 422, &[], TIMEOUT), clock).with_ledger(Box::new(Store::open(&path).unwrap()));
        let mut c = Ctx { store: Store::open(&path).unwrap(), arctic: &a, now: NOW, nonce: "ab12cd" };
        let f = search(&mut c, &SearchArgs { json: true, ..sargs("coil whine", &["a", "b"]) }).unwrap_err();
        let calls = calls(&a);
        // a: the search, then titles (a slot to spare beyond b's one); a slice would leave b none. b: its search.
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(calls[2].contains("subreddit=b&"), "b was not starved: {calls:?}");
        let used = c.store.budget(a.now_ms(), PACING).unwrap().used;
        assert!(used <= PACING.cap, "never more than the shared cap in a minute: {used}");
        let cov = f.coverage.unwrap();
        let gap = &cov["subreddits"][0]["not_searched"][0];
        assert!(gap["why"].as_str().unwrap().contains("no slot to spare"), "{gap}");
        drop(c);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_search_known_to_time_out_skips_the_whole_window_and_its_comments() {
        let a = arctic(Fixtures::default().route("posts/search", 422, &[], TIMEOUT));
        let mut c = ctx(&a);
        c.store.record_search_timeout("AMDHelp", NOW - 60, None).unwrap();
        let f = search(&mut c, &SearchArgs { comments: true, json: true, ..sargs("coil whine", &["AMDHelp"]) }).unwrap_err();
        let calls = calls(&a);
        assert!(calls[0].contains("title="), "the first request is the titles: {}", calls[0]);
        assert_eq!(calls.len(), 1 + EXTRA_PER_SUB, "titles, then slices of 180, 90, 45 and 22 days");
        assert!(calls.iter().all(|u| !u.contains("comments/search")), "no slice answered: no comment search");
        let cov = f.coverage.unwrap();
        assert_eq!(cov["timed_out"], json!(["AMDHelp"]));
        assert_eq!(cov["subreddits"][0]["comments"], "not_sent");
    }

    #[test]
    fn comments_are_searched_over_the_newest_slice_that_answered() {
        let a = arctic(
            Fixtures::default()
                .route("comments/search", 200, &[], COMMENTS_SEARCH)
                .route("posts/ids", 200, &[], POSTS_IDS)
                .route("title=", 200, &[], POSTS_SEARCH)
                .route("after=", 200, &[], POSTS_SEARCH)
                .route("posts/search", 422, &[], TIMEOUT),
        );
        let json = search(&mut ctx(&a), &SearchArgs { comments: true, json: true, ..sargs("coil whine", &["AMDHelp"]) }).unwrap();
        let comment_call = calls(&a).into_iter().find(|u| u.contains("comments/search")).unwrap();
        assert!(comment_call.contains(&format!("after={}", text::date(NOW - 180 * DAY))), "{comment_call}");
        assert_eq!(coverage(&json)["subreddits"][0]["comments"]["status"], "answered");
    }

    #[test]
    fn after_a_split_every_later_search_waits_out_the_cool_down() {
        let a = arctic(
            Fixtures::default()
                .route("comments/search", 200, &[], COMMENTS_SEARCH)
                .route("posts/ids", 200, &[], POSTS_IDS)
                .route("title=", 200, &[], POSTS_SEARCH)
                .route("after=", 200, &[], POSTS_SEARCH)
                .route("posts/search", 422, &[], TIMEOUT),
        );
        search(&mut ctx(&a), &SearchArgs { comments: true, json: true, ..sargs("coil whine", &["a", "b"]) }).unwrap();
        // a: search, titles, slice, comments; b: search, titles, slice, comments.
        let calls = calls(&a);
        assert_eq!(calls.iter().filter(|u| u.contains("comments/search")).count(), 2, "{calls:?}");
        let sleeps = a.clock().sleeps.borrow().clone();
        assert_eq!(sleeps.len(), calls.len() - 1, "every request after the first timeout waited: {sleeps:?}");
        // Searches wait out the cool-down; a cheap lookup by id keeps the normal pace.
        for (url, ms) in calls.iter().skip(1).zip(&sleeps) {
            let wanted = if url.contains("/search?") { COOL_DOWN_MS } else { 2000 };
            assert_eq!(*ms, wanted, "{url}: {sleeps:?}");
        }
    }

    #[test]
    fn a_slice_cut_short_by_the_window_start_is_not_sent_twice() {
        // A 60-day width answered recently, 70 failed; the asked 70 days leave a 10-day tail that times out.
        let d60 = text::date(NOW - 60 * DAY);
        let a = arctic(Fixtures::default().route("title=", 200, &[], POSTS_SEARCH).route(&format!("after={d60}"), 200, &[], POSTS_SEARCH).route(
            "posts/search",
            422,
            &[],
            TIMEOUT,
        ));
        let mut c = ctx(&a);
        c.store.record_search_timeout("sub", NOW - 60, Some(70)).unwrap();
        c.store.record_search_worked("sub", NOW - 60, 60).unwrap();
        let json = search(&mut c, &SearchArgs { json: true, after: Some(text::date(NOW - 70 * DAY)), ..sargs("coil whine", &["sub"]) }).unwrap();
        let calls = calls(&a);
        assert_eq!(calls.len(), 3, "titles, the 60 days, the 10-day tail once: {calls:?}");
        let row = coverage(&json)["subreddits"][0].clone();
        assert!(row["not_searched"][0]["why"].as_str().unwrap().contains("10-day slice"), "{row}");
        assert_eq!(row["not_searched"][0]["before"], d60.as_str());
        assert_eq!(c.store.slow_search("sub", 0).unwrap().unwrap().narrowest_failed_days, Some(70), "a tail under 30 days is not remembered");
    }

    #[test]
    fn after_a_split_got_nothing_a_remembered_split_sends_only_its_titles() {
        let a = arctic(Fixtures::default().route("posts/search", 422, &[], TIMEOUT));
        let mut c = ctx(&a);
        c.store.record_search_timeout("b", NOW - 60, None).unwrap();
        let f = search(&mut c, &SearchArgs { json: true, ..sargs("coil whine", &["a", "b"]) }).unwrap_err();
        assert_eq!(a.log.borrow().len(), 1 + EXTRA_PER_SUB + 1, "a and its split, then b's titles only");
        let row = f.coverage.unwrap()["subreddits"][1].clone();
        let gap = &row["not_searched"][0];
        assert_eq!(gap["after"], Value::Null, "no --after: nothing before the 180 days is claimed as searched");
        assert!(gap["why"].as_str().unwrap().contains("extra requests"), "{gap}");
    }

    /// A page of 25 posts, newest 3 days back, one minute apart.
    fn full_page() -> String {
        let v: Value = serde_json::from_str(POSTS_SEARCH).unwrap();
        let one = v["data"][0].clone();
        let rows: Vec<Value> = (0..25)
            .map(|i| {
                let mut p = one.clone();
                p["id"] = json!(format!("full{i:02}"));
                p["created_utc"] = json!(NOW - 3 * DAY - i * 60);
                p
            })
            .collect();
        json!({ "data": rows }).to_string()
    }

    #[test]
    fn a_full_page_in_the_oldest_slice_is_not_claimed_as_covered() {
        let page = full_page();
        let a = arctic(Fixtures::default().route("title=", 200, &[], POSTS_SEARCH).route("after=", 200, &[], &page).route("posts/search", 422, &[], TIMEOUT));
        let json = search(&mut ctx(&a), &SearchArgs { json: true, ..sargs("coil whine", &["sub"]) }).unwrap();
        let row = coverage(&json)["subreddits"][0].clone();
        assert_eq!(row["status"], "split");
        let oldest = text::date(NOW - 3 * DAY - 24 * 60);
        assert_eq!(row["reached_back_to"], oldest.as_str());
        let gaps = row["not_searched"].as_array().unwrap();
        assert_eq!(gaps.len(), 1, "no claim that the 180 days were searched: {gaps:?}");
        assert_eq!(gaps[0]["after"], Value::Null);
        assert_eq!(gaps[0]["before"], text::date(NOW - 3 * DAY - 24 * 60 + DAY).as_str(), "the oldest post's day counts as not searched");
    }

    #[test]
    fn a_timeout_close_behind_another_answer_is_not_remembered() {
        // b's search goes 2 s after a's answer: its timeout may be the archive's throttle, not the window.
        let a = arctic(Fixtures::default().route("subreddit=a&", 200, &[], POSTS_SEARCH).route("posts/search", 422, &[], TIMEOUT));
        let mut c = ctx(&a);
        search(&mut c, &SearchArgs { after: Some(text::date(NOW - 90 * DAY)), ..sargs("coil whine", &["a", "b"]) }).unwrap();
        // Only the slices that timed out after their cool-down are remembered (45, 30, then once wider: 60), not b's
        // first search.
        let calls = calls(&a);
        assert!(calls[5].contains(&format!("after={}", text::date(NOW - 60 * DAY))), "a wider slice after 30 days failed: {calls:?}");
        assert_eq!(c.store.slow_search("b", 0).unwrap().unwrap().timeouts, 3, "{calls:?}");
        // Alone, the same timeout is remembered.
        let a = arctic(Fixtures::default().route("posts/search", 422, &[], TIMEOUT));
        let mut c = ctx(&a);
        search(&mut c, &SearchArgs { after: Some(text::date(NOW - 90 * DAY)), ..sargs("coil whine", &["b"]) }).unwrap_err();
        assert_eq!(c.store.slow_search("b", 0).unwrap().unwrap().timeouts, 4, "the 90-day search and its three slices");
    }

    #[test]
    fn a_short_window_that_times_out_searches_titles_only() {
        let a = arctic(Fixtures::default().route("title=", 200, &[], POSTS_SEARCH).route("posts/search", 422, &[], TIMEOUT));
        let mut c = ctx(&a);
        let json = search(&mut c, &SearchArgs { json: true, after: Some(text::date(NOW - 10 * DAY)), ..sargs("coil whine", &["AMDHelp"]) }).unwrap();
        assert_eq!(a.log.borrow().len(), 2, "the search and the titles; the window is too short to split");
        let row = coverage(&json)["subreddits"][0].clone();
        assert_eq!(row["status"], "titles_only");
        assert!(row["not_searched"][0]["why"].as_str().unwrap().contains("too short to split"));
        assert_eq!(c.store.slow_search("AMDHelp", 0).unwrap(), None, "a 10-day timeout says little about wider windows: not remembered");
    }

    #[test]
    fn a_rate_limit_while_splitting_stops_the_run_and_keeps_what_was_found() {
        let a = arctic(Fixtures::default().route("title=", 429, &[("x-ratelimit-reset", "3")], "{}").route("posts/search", 422, &[], TIMEOUT));
        let f = search(&mut ctx(&a), &SearchArgs { json: true, ..sargs("coil whine", &["a", "b"]) }).unwrap_err();
        assert_eq!(*a.log.borrow(), [("posts/search".to_owned(), 422), ("posts/search".to_owned(), 429)], "sent once: not waited out and tried again");
        let cov = f.coverage.unwrap();
        assert_eq!((cov["rate_limited"].clone(), cov["not_reached"].clone()), (json!(["a"]), json!(["b"])));
        assert_eq!(f.code, 5);
        // A rate limit after a slice answered keeps that slice's posts.
        let a = arctic(
            Fixtures::default()
                .route("title=", 200, &[], POSTS_SEARCH)
                .route(&format!("after={}", text::date(NOW - 180 * DAY)), 429, &[("x-ratelimit-reset", "3")], "{}")
                .route("posts/search", 422, &[], TIMEOUT),
        );
        let json = search(&mut ctx(&a), &SearchArgs { json: true, ..sargs("coil whine", &["a", "b"]) }).unwrap();
        let cov = coverage(&json);
        assert_eq!((cov["titles_only"].clone(), cov["not_reached"].clone()), (json!(["a"]), json!(["b"])));
        assert!(cov["subreddits"][0]["not_searched"][0]["why"].as_str().unwrap().starts_with("stopped: the archive is rate limiting"));
    }

    #[test]
    fn archive_matches_are_kept_whatever_the_floor_says() {
        // The archive matched these on the text; the floor applies only to what the cache found.
        let a = arctic(Fixtures::default().route("posts/search", 200, &[], POSTS_SEARCH));
        let json = search(&mut ctx(&a), &SearchArgs { json: true, ..sargs("replay leases deferred taxes", &["AMDHelp"]) }).unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["results"].as_array().unwrap().len(), 3, "{json}");
    }

    #[test]
    fn a_window_that_answers_on_a_slow_subreddit_is_remembered() {
        let a = arctic(Fixtures::default().route("posts/search", 200, &[], POSTS_SEARCH));
        let mut c = ctx(&a);
        search(&mut c, &SearchArgs { after: Some(text::date(NOW - 20 * DAY)), ..sargs("coil whine", &["AMDHelp"]) }).unwrap();
        assert_eq!(c.store.slow_search("AMDHelp", 0).unwrap(), None, "nothing is written for a subreddit that never timed out");
        c.store.record_search_timeout("AMDHelp", NOW - 60, Some(90)).unwrap();
        search(&mut c, &SearchArgs { after: Some(text::date(NOW - 20 * DAY)), ..sargs("coil whine", &["AMDHelp"]) }).unwrap();
        assert_eq!(c.store.slow_search("AMDHelp", 0).unwrap().unwrap().widest_worked_days, Some(20));
    }

    #[test]
    fn a_missing_subreddit_does_not_take_a_searched_place() {
        let a = arctic(Fixtures::default().route("posts/search", 200, &[], POSTS_SEARCH));
        let mut c = ctx(&a);
        c.store.save_subreddit("gone", None, NOW - 60).unwrap();
        let json = search(&mut c, &SearchArgs { json: true, ..sargs("coil whine", &["gone", "a", "b", "c", "d", "e"]) }).unwrap();
        assert_eq!(a.log.borrow().len(), 5);
        let cov = coverage(&json);
        assert_eq!(cov["skipped"], json!([]));
        assert_eq!(cov["not_in_archive"], json!(["gone"]));
    }

    #[test]
    fn a_subreddit_known_to_be_missing_is_not_searched() {
        let a = arctic(Fixtures::default().route("posts/search", 200, &[], POSTS_SEARCH));
        let mut c = ctx(&a);
        c.store.save_subreddit("accountingstudents", None, NOW - 3600).unwrap();
        let json = search(&mut c, &SearchArgs { json: true, ..sargs("coil whine", &["AccountingStudents", "AMDHelp"]) }).unwrap();
        assert_eq!(coverage(&json)["not_in_archive"], json!(["AccountingStudents"]));
        assert_eq!(a.log.borrow().len(), 1, "only AMDHelp was asked");
        // A "no such subreddit" older than a day is not trusted: the name is searched again.
        c.now = NOW + 2 * 86_400;
        search(&mut c, &sargs("coil whine", &["AccountingStudents"])).unwrap();
        assert_eq!(a.log.borrow().len(), 2);
    }

    #[test]
    fn a_cached_thread_sharing_one_word_with_the_query_is_left_out() {
        let a = arctic(online());
        let mut c = ctx(&a);
        thread(&mut c, &args("1xsjnud")).unwrap();
        let f = search(&mut c, &SearchArgs { offline: true, ..sargs("whine leases deferred taxes", &[]) }).unwrap_err();
        assert_eq!(f.code, 3);
        assert!(f.message.contains("1 more left out"), "{}", f.message);
        assert!(search(&mut c, &SearchArgs { offline: true, ..sargs("sapphire coil whine taxes", &[]) }).is_ok(), "three of four words is enough");
    }

    #[test]
    fn search_merges_archive_and_cache_and_ranks() {
        let a = arctic(online().route("posts/search", 200, &[], POSTS_SEARCH).route("comments/search", 200, &[], COMMENTS_SEARCH));
        let mut c = ctx(&a);
        thread(&mut c, &args("1xsjnud")).unwrap();
        let out = search(&mut c, &SearchArgs { comments: true, explain: true, ..sargs("\"coil whine\" 9060xt", &["r/AMDHelp"]) }).unwrap();
        assert!(out.contains("source: arctic r/AMDHelp: 3 posts"), "{out}");
        assert!(out.contains("source: arctic r/AMDHelp comments: 3 matches"));
        assert!(out.contains("[1] t3_1xsjnud  r/AMDHelp  2026-11-10"), "the thread naming the card ranks first: {out}");
        assert!(out.contains("via: arctic:AMDHelp#1, arctic-comments:AMDHelp#1, cache#1"));
        assert!(out.contains("  cached\n"));
        assert!(out.contains("explain: score"));
        assert!(out.contains("next: rdt thread t3_1xsjnud"));
        let json = search(&mut c, &SearchArgs { json: true, ..sargs("coil whine", &["AMDHelp"]) }).unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["results"][0]["id"], "t3_1xsjnud");
    }

    #[test]
    fn search_without_a_subreddit_uses_the_cache_and_says_why() {
        let a = arctic(online());
        let mut c = ctx(&a);
        thread(&mut c, &args("1xsjnud")).unwrap();
        let calls = a.log.borrow().len();
        let out = search(&mut c, &sargs("coil whine", &[])).unwrap();
        assert!(out.contains("source: arctic: not asked. The archive searches text only inside a subreddit"));
        assert!(out.contains("t3_1xsjnud"));
        assert_eq!(a.log.borrow().len(), calls, "no request was made");
        let none = search(&mut c, &sargs("zebra crossing", &[])).unwrap_err();
        assert_eq!(none.code, 3);
        assert_eq!(search(&mut c, &SearchArgs { after: Some("last week".into()), ..sargs("x1", &[]) }).unwrap_err().code, 2);
        assert_eq!(
            search(&mut c, &SearchArgs { after: Some("2027-01-01".into()), ..sargs("coil whine", &[]) }).unwrap_err().code,
            3,
            "date filters apply to cache hits too"
        );
    }

    #[test]
    fn search_reports_a_rate_limit_with_its_wait() {
        let a = arctic(Fixtures::default().route("posts/search", 429, &[("x-ratelimit-reset", "12")], "{}"));
        let f = search(&mut ctx(&a), &sargs("coil whine", &["a", "b"])).unwrap_err();
        assert_eq!((f.code, f.retry_after_s), (5, Some(12)));
        assert_eq!(a.log.borrow().len(), 1, "the second subreddit is not tried after a rate limit");
        let f = search(&mut ctx(&a), &SearchArgs { json: true, ..sargs("coil whine", &["a", "b"]) }).unwrap_err();
        let cov = f.coverage.expect("a stopped search still says what it covered");
        assert_eq!((cov["rate_limited"].clone(), cov["not_reached"].clone()), (json!(["a"]), json!(["b"])));
    }

    #[test]
    fn the_budget_warning_comes_before_anything_is_sent() {
        let b = |used, blocked, frees| Budget { used, cap: 10, window_ms: 60_000, blocked_until_ms: blocked, frees_at_ms: frees };
        assert_eq!(budget_warning(&b(2, None, None), 5, 0), None);
        let low = budget_warning(&b(8, None, None), 5, 0).unwrap();
        assert!(low.starts_with("budget low: 2 of 10 requests left this minute"), "{low}");
        let full = budget_warning(&b(10, None, Some(30_500)), 1, 0).unwrap();
        assert!(full.ends_with("the next slot frees in 31 s"), "{full}");
        assert!(budget_warning(&b(0, Some(74_000), None), 1, 0).unwrap().starts_with("rate limited, retry in 74 s"));
    }

    #[test]
    fn sources_shows_the_shared_budget_and_search_reports_it() {
        let dir = std::env::temp_dir().join(format!("rdt-run-test-{}-{}", std::process::id(), line!()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("c.sqlite");
        let clock = FakeClock::default();
        clock.advance(NOW as u64 * 1000);
        let a = Arctic::new(Fixtures::default().route("posts/search", 200, &[], POSTS_SEARCH), clock).with_ledger(Box::new(Store::open(&path).unwrap()));
        let c = Ctx { store: Store::open(&path).unwrap(), arctic: &a, now: NOW, nonce: "ab12cd" };
        let out = sources(&c).unwrap();
        assert!(out.contains("budget   9 of 10 requests left this minute, shared by every rdt run on this PC"), "{out}");
        // Another run's 429 is seen here: the search sends nothing and says why.
        Store::open(&path).unwrap().block_until(a.now_ms() + 40_000).unwrap();
        let mut c = c;
        let f = search(&mut c, &SearchArgs { json: true, ..sargs("coil whine", &["a"]) }).unwrap_err();
        assert_eq!((f.code, a.log.borrow().len()), (5, 1), "only sources' one request was sent");
        assert!(f.coverage.unwrap()["budget_note"].as_str().unwrap().starts_with("rate limited, retry in 40 s"));
        drop(c);
        std::fs::remove_dir_all(&dir).ok();
    }
}
