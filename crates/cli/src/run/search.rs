//! `rdt search` (and `rdt local`, which is a search that stays offline).

use super::{Ctx, Fail, KEEP_DAYS, MAX_SUBS, warn};
use reddit_core::model::{Post, State};
use reddit_core::rank::{self, Candidate};
use reddit_core::render::{self, SearchMeta};
use reddit_core::store::{Budget, Slice, SlowSearch};
use reddit_core::text;
use reddit_sources::arctic::{self, Error, Query, REQUEST_MS, SEARCH_COOL_MS};
use reddit_sources::transport::{Clock, Transport};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

/// Said before a search sends anything, when the machine-wide budget cannot carry it at full pace.
pub fn budget_warning(b: &Budget, planned: usize, now_ms: u64) -> Option<String> {
    let secs = |at: u64| at.saturating_sub(now_ms).div_ceil(1000);
    if let Some(until) = b.blocked_until_ms {
        return Some(format!(
            "rate limited, retry in {} s: the archive limited an rdt run on this PC; nothing is sent until then (a search waits for it within its --max-time; other commands with --wait, up to 90 s)",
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
        Error::Throttled { .. } => "throttled",
        Error::Held { .. } => "held",
        Error::RateLimited { .. } => "rate_limited",
        Error::Busy { .. } => "budget_used_up",
        _ => "failed",
    }
}

/// The archive's throttle, or the PC's shared pace held this search past its time: this subreddit stops, the run
/// goes on, and it may get a second turn.
fn is_hold(e: &Error) -> bool {
    matches!(e, Error::Throttled { .. } | Error::Held { .. })
}

/// The oldest real creation time among posts (a row without one reads as 0 and is ignored).
fn oldest_of(posts: &[Post]) -> Option<i64> {
    posts.iter().map(|p| p.created).filter(|&t| t > 0).min()
}

/// Errors after which nothing more is sent in this run: the archive or the shared budget said stop.
fn stops_run(e: &Error) -> bool {
    matches!(e, Error::RateLimited { .. } | Error::Busy { .. } | Error::Refused(_) | Error::Unavailable(_))
}

const DAY: i64 = 86_400;
/// How long a real timeout is remembered: the archive's load changes over hours, not minutes.
const SLOW_MEMORY_SECS: i64 = 6 * 3600;
/// How long a date range a search already answered is reused by a later run of the same search instead of asked again.
const SLICE_MEMORY_SECS: i64 = 6 * 3600;
/// Posts asked for per request.
const PAGE: usize = 25;
/// No slice is narrower than this. A real timeout (seconds spent by the archive) halves the slice down to here.
const MIN_SLICE_DAYS: i64 = 7;
/// Without `--after`, once the first request comes back with a full page, slices reach back this far.
const SLICE_SPAN_DAYS: i64 = 180;
/// How wide a search without a date window counts as when it times out.
const UNBOUNDED_DAYS: i64 = 2 * SLICE_SPAN_DAYS;
/// After a first request that came back full, the rest of the window is walked in about this many slices: results
/// from across the whole range, not a second page of the newest weeks.
const TARGET_SLICES: i64 = 8;
/// Requests one subreddit's text search may send in a run. A throttled request sent again after its hold counts once;
/// the machine-wide search lane paces those.
pub const MAX_REQUESTS_PER_SUB: usize = 12;
/// A second turn for a subreddit cut short is not started with less than this left of the search's time.
const SECOND_TURN_MS: u64 = 15_000;
/// How long a search may take in all unless `--max-time` says otherwise, in seconds. Shared fairly between the
/// subreddits still to search, so one slow subreddit cannot starve the rest.
pub const DEFAULT_MAX_TIME_S: u64 = 300;

/// The first request a subreddit gets, from what recent runs learned.
#[derive(Debug, PartialEq)]
pub enum Plan {
    /// Search the text over the whole window first.
    Text,
    /// Do not send the whole-window text search: a window at least this wide really timed out recently. Search the
    /// text in slices this many days wide, newest first. With the reason.
    Split { width: i64, why: String },
}

/// The width of the first text slice after a window `failed` days wide timed out: a narrower width that answered
/// recently, else half, never under a week.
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

/// One request (or one range reused from an earlier run) of a subreddit's text search, for the coverage.
struct Part {
    after: Option<String>,
    before: Option<String>,
    status: &'static str,
    posts: usize,
    page_full: bool,
    reached_back_to: Option<String>,
    error: Option<String>,
    reused: bool,
}

impl Part {
    fn new(after: Option<String>, before: Option<String>) -> Part {
        Part { after, before, status: "not_sent", posts: 0, page_full: false, reached_back_to: None, error: None, reused: false }
    }

    /// `rows` is how many rows the archive sent, read or not: fullness is judged on those.
    fn answered(&mut self, posts: &[Post], rows: usize) {
        self.status = "answered";
        self.posts = posts.len();
        self.page_full = rows >= PAGE;
        // A full page means older matches in this range were not seen: it reaches back only to its oldest post.
        self.reached_back_to = if self.page_full { oldest_of(posts).map(text::date) } else { shown_param(&self.after) };
    }

    fn failed(&mut self, e: &Error) {
        self.status = status_of(e);
        self.error = Some(e.to_string());
    }

    fn json(&self) -> Value {
        json!({"after": shown_param(&self.after), "before": shown_param(&self.before), "status": self.status, "posts": self.posts, "page_full": self.page_full,
               "reached_back_to": self.reached_back_to, "error": self.error, "reused": self.reused})
    }
}

/// What one subreddit's text search found and covered.
#[derive(Default)]
struct Walk {
    slices: Vec<Part>,
    posts: Vec<Post>,
    /// Date ranges whose text was not searched, with why.
    not_searched: Vec<Value>,
    /// Requests sent (ranges reused from the cache are not).
    sent: usize,
    reused: usize,
    stop: Option<Error>,
    /// The error that ended the walk, if one did (a throttle that did not lift, say).
    failure: Option<Error>,
    /// The newest range that answered, for the comment search.
    newest: Option<(Option<String>, Option<String>)>,
    /// How far back the text was searched without a gap from the window's end (0: all of it); a full page counts as
    /// searched, and its row says so.
    reached: Option<i64>,
    /// A range was left unsearched: nothing older counts towards `reached`.
    gapped: bool,
    /// The walk stopped because its share of the search's time ran out.
    out_of_time: bool,
    /// Posts reused from the cache rather than sent by the archive in this run.
    reused_ids: HashSet<String>,
    /// The newest range was reused from an earlier run that searched up to this moment; posts since then were not
    /// asked for.
    as_of: Option<i64>,
}

impl Walk {
    fn answered(&self) -> usize {
        self.slices.iter().filter(|p| p.status == "answered").count()
    }
}

/// Midnight UTC at or before `t`.
fn midnight(t: i64) -> i64 {
    text::epoch(&text::date(t)).unwrap_or(t - t.rem_euclid(DAY))
}

/// A date for a bound at midnight, else the exact second (the archive takes both).
fn bound(t: i64) -> String {
    if t.rem_euclid(DAY) == 0 { text::date(t) } else { t.to_string() }
}

/// A bound for the reader: a date at midnight, else a UTC date and time (to the minute).
fn shown(t: i64) -> String {
    if t.rem_euclid(DAY) == 0 { text::date(t) } else { text::datetime(t) }
}

/// A bound as sent to the archive, for the reader.
fn shown_param(p: &Option<String>) -> Option<String> {
    p.as_ref().map(|v| v.parse::<i64>().map_or_else(|_| v.clone(), shown))
}

/// A subreddit's text search over `[start, end)`, newest first. The first request covers `width` days (`None`: the
/// whole window); when it comes back with a full page the rest of the window is walked in about `TARGET_SLICES`
/// slices, so the results span the range. A range an earlier run answered within `SLICE_MEMORY_SECS` is reused, not
/// asked again. A slice the archive really timed out on (it spent seconds) is halved down to a week, then skipped;
/// a throttled one has already been sent again by the client after its hold, and if the archive still refuses, the
/// walk stops for this subreddit. It also stops at `deadline_ms`, at `MAX_REQUESTS_PER_SUB`, or on an error that
/// stops the run, and says which dates were not searched and why.
#[allow(clippy::too_many_arguments)]
fn walk<T: Transport, C: Clock>(
    ctx: &Ctx<T, C>,
    a: &SearchArgs,
    sub: &str,
    start: Option<i64>,
    end: i64,
    width: Option<i64>,
    deadline_ms: u64,
    remember: bool,
    max_requests: usize,
) -> Result<Walk, Fail> {
    let mut w = Walk::default();
    let cached = ctx.store.slices(sub, &a.query, ctx.now - SLICE_MEMORY_SECS)?;
    let mut floor = start;
    let mut width = width;
    let mut cur = end;
    // Widths that answered are worth remembering once this subreddit has really timed out (now or recently).
    let mut remember = remember;
    // Without --after, slices stop here (once a first page came back full, or when the plan starts with slices).
    let mut cut_at: Option<i64> = None;
    if floor.is_none() && width.is_some() {
        floor = Some(end - SLICE_SPAN_DAYS * DAY);
        cut_at = floor;
    }
    // Widths that really timed out at the current position; cleared when a slice answers.
    let mut failed_here: Vec<i64> = Vec::new();
    // The `before` a request at `cur` sends: none for the open end of a window with no --before.
    let before_of = |cur: i64| if cur == end && a.before.is_none() { None } else { Some(bound(cur)) };
    let gap = |from: Option<i64>, cur: i64, why: &str| json!({"after": from.map(shown), "before": shown_param(&before_of(cur)), "why": why});
    // Once a first request came back full, the rest of the window is split evenly.
    let spread = |cur: i64, floor: Option<i64>| floor.map(|f| (((cur - f) / DAY + TARGET_SLICES - 1) / TARGET_SLICES).max(MIN_SLICE_DAYS));
    loop {
        if cur <= 0 || floor.is_some_and(|f| cur <= f) {
            break;
        }
        // A range an earlier run of this search answered that covers `cur`, the one letting the walk go furthest back:
        // reused. Near the open end of the window it may stop a few hours short of now; it is then reused as of its time
        // (`as_of`). A full page covered only down to its oldest post.
        // Only the range that reached furthest forward was open-ended (searched up to "now" then); any other range
        // must cover `cur` itself, or the newest posts between its end and `cur` would be skipped unsaid.
        let newest_before = cached.iter().map(|s| s.before).max();
        let slack = |s: &Slice| if cur == end && a.before.is_none() && Some(s.before) == newest_before { SLICE_MEMORY_SECS } else { 0 };
        let mut best: Option<(i64, &Slice, Vec<Post>, bool)> = None;
        for s in cached.iter().filter(|s| s.after < cur && cur <= s.before + slack(s)) {
            let mut posts = Vec::new();
            for id in &s.ids {
                if let Some((p, ..)) = ctx.store.post(id)? {
                    posts.push(p);
                }
            }
            let oldest = oldest_of(&posts);
            if s.page_full && oldest.is_none_or(|o| o >= cur) {
                continue;
            }
            // A full page over the whole window: the walk goes on below its oldest post, as when it was first asked.
            let whole = w.slices.is_empty() && s.page_full && s.after <= floor.unwrap_or(0);
            let next = match oldest {
                Some(o) if whole => o,
                _ => s.after,
            };
            if best.as_ref().is_none_or(|(n, ..)| next < *n) {
                best = Some((next, s, posts, whole));
            }
        }
        if let Some((next, s, posts, whole)) = best {
            if cur > s.before {
                // The open end of the window, answered by an earlier run less than SLICE_MEMORY_SECS ago: reused as
                // of then, and said so, rather than asked again for the minutes since.
                w.as_of = Some(s.before);
            }
            let mut part = Part::new((s.after > 0).then(|| bound(s.after)), Some(bound(s.before)));
            part.answered(&posts, if s.page_full { PAGE } else { 0 });
            part.reused = true;
            w.newest.get_or_insert((part.after.clone(), part.before.clone()));
            w.slices.push(part);
            // Read from the cache: shown, never written back (a post blanked meanwhile must stay blank).
            w.reused_ids.extend(posts.iter().map(|p| p.id.clone()));
            w.posts.extend(posts);
            w.reused += 1;
            cur = next;
            if whole && floor.is_none() {
                let f = end - SLICE_SPAN_DAYS * DAY;
                floor = Some(f);
                cut_at = Some(f);
            }
            if width.is_none() {
                width = spread(cur, floor);
            }
            if !w.gapped {
                w.reached = Some(cur);
            }
            continue;
        }
        let why_not = if w.sent >= max_requests {
            Some(format!("the {MAX_REQUESTS_PER_SUB} requests one subreddit may send in a run were used; run the same search again to continue from here"))
        } else if ctx.arctic.now_ms().max(ctx.arctic.search_ready_at()).saturating_add(REQUEST_MS) > deadline_ms {
            w.out_of_time = true;
            Some("the search's time (--max-time, shared between its subreddits) ran out; run the same search again to continue from here".to_owned())
        } else {
            None
        };
        if let Some(why) = why_not {
            w.gapped = true;
            w.not_searched.push(gap(floor, cur, &why));
            break;
        }
        let after_t = match width {
            None => floor,
            Some(d) => Some(floor.map_or(midnight(cur - d * DAY), |f| midnight(cur - d * DAY).max(f))),
        };
        let span = after_t.map(|t| ((cur - t) / DAY).max(1));
        let (after_s, before_s) = (after_t.map(bound), before_of(cur));
        let mut part = Part::new(after_s.clone(), before_s.clone());
        let q = Query { subreddit: sub, text: &a.query, after: after_s.as_deref(), before: before_s.as_deref(), limit: PAGE };
        w.sent += 1;
        match ctx.arctic.search_posts_page(&q) {
            Ok((posts, rows)) => {
                part.answered(&posts, rows);
                let ids = posts.iter().map(|p| p.id.clone()).collect();
                // A range never reaches past now: a --before in the future does not cover time that has not happened yet.
                let range = Slice { after: after_t.unwrap_or(0), before: cur.min(ctx.now), page_full: part.page_full, ids };
                ctx.store.save_slice(sub, &a.query, &range, ctx.now)?;
                if let (true, Some(d)) = (remember, span) {
                    ctx.store.record_search_worked(sub, ctx.now, d)?;
                }
                failed_here.clear();
                w.newest.get_or_insert((after_s, before_s));
                let oldest = oldest_of(&posts);
                let full = part.page_full;
                w.slices.push(part);
                w.posts.extend(posts);
                if width.is_none() && full && oldest.is_some() {
                    // A full page over the whole window saw only its newest matches: the rest of the window is walked
                    // from below its oldest post, in slices, so the results span the range. (A full page in a slice
                    // is left at that: breadth over depth; its row says older matches were not all seen.)
                    cur = oldest.unwrap_or(0);
                    if floor.is_none() {
                        let f = end - SLICE_SPAN_DAYS * DAY;
                        floor = Some(f);
                        cut_at = Some(f);
                    }
                    width = spread(cur, floor);
                } else {
                    cur = after_t.unwrap_or(0);
                }
                if !w.gapped {
                    w.reached = Some(cur);
                }
            }
            Err(Error::TooBroad(msg)) => {
                // The archive spent seconds on it: a narrower range is cheaper. A range under a week is not
                // remembered; it says little about the widths later runs use.
                if span.is_none_or(|d| d >= MIN_SLICE_DAYS) {
                    ctx.store.record_search_timeout(sub, ctx.now, span)?;
                }
                remember = true;
                part.failed(&Error::TooBroad(msg));
                w.slices.push(part);
                let d = span.unwrap_or(UNBOUNDED_DAYS);
                failed_here.push(d);
                let next = (d / 2).max(MIN_SLICE_DAYS);
                if d <= MIN_SLICE_DAYS || failed_here.contains(&next) {
                    // Even the narrowest slice timed out here: skip it and carry on with the next one.
                    w.gapped = true;
                    w.not_searched.push(
                        json!({"after": shown_param(&after_s), "before": shown_param(&before_of(cur)), "why": format!("text search timed out on a {d}-day slice, the narrowest tried")}),
                    );
                    failed_here.clear();
                    cur = after_t.unwrap_or(0);
                } else {
                    width = Some(next);
                    if floor.is_none() {
                        // A search without a window that timed out: slices reach back the usual span.
                        let f = end - SLICE_SPAN_DAYS * DAY;
                        floor = Some(f);
                        cut_at = Some(f);
                    }
                }
            }
            Err(e) => {
                part.failed(&e);
                w.slices.push(part);
                w.gapped = true;
                w.not_searched.push(gap(floor, cur, &format!("stopped: {e}")));
                w.failure = Some(e.clone());
                if stops_run(&e) {
                    w.stop = Some(e);
                }
                break;
            }
        }
    }
    if let Some(f) = cut_at
        && cur <= f
    {
        w.not_searched.push(json!({"after": null, "before": shown(f),
            "why": format!("no --after was given: once the first page was full, text was searched back over the last {SLICE_SPAN_DAYS} days only")}));
    }
    Ok(w)
}

/// What one subreddit's walk found, for the reader: its `source:` line, its coverage row, its post ids (newest
/// first, each once) and whether one request covered the whole window as asked.
fn report(sub: &str, a: &SearchArgs, w: &Walk, why: Option<&str>, throttled: u32, requests: usize) -> (String, Value, Vec<String>, bool) {
    let mut ids: Vec<String> = Vec::new();
    for p in &w.posts {
        if !ids.contains(&p.id) {
            ids.push(p.id.clone());
        }
    }
    let answered = w.answered();
    let whole = answered == 1 && w.slices.len() == 1 && w.not_searched.is_empty() && !w.slices[0].page_full && w.slices[0].after == a.after;
    let status = match (answered, w.not_searched.is_empty()) {
        (0, _) => w.stop.as_ref().map_or_else(|| w.slices.last().map_or("failed", |p| p.status), status_of),
        (_, true) if w.slices.len() == 1 => "answered",
        (_, true) => "split",
        (_, false) => "partial",
    };
    let reached = w.reached.filter(|&t| t > 0).map(shown);
    let as_of = w.as_of.map(|t| format!(" (the newest range as searched by an earlier run at {})", text::datetime(t))).unwrap_or_default();
    let full_pages = w.slices.iter().filter(|p| p.page_full).count();
    let line = if whole || (status == "answered" && w.slices.len() == 1) {
        format!("arctic r/{sub}: {} posts (newest first; the archive has no relevance order){as_of}", ids.len())
    } else if answered == 0 {
        let e = w.slices.last().and_then(|p| p.error.clone()).unwrap_or_else(|| "not searched".to_owned());
        format!("arctic r/{sub}: {e}")
    } else {
        let gaps: Vec<String> = w
            .not_searched
            .iter()
            .map(|g| {
                format!("{} to {}: {}", g["after"].as_str().unwrap_or("the start"), g["before"].as_str().unwrap_or("now"), g["why"].as_str().unwrap_or(""))
            })
            .collect();
        let gaps = if gaps.is_empty() { String::new() } else { format!("; not searched {}", gaps.join("; ")) };
        let reused = if w.reused > 0 { format!(" ({} reused from an earlier run)", w.reused) } else { String::new() };
        let full = if full_pages > 0 { format!("; {full_pages} came back full, so older matches in those were not all seen") } else { String::new() };
        let lead = why.map(|y| format!("{y}; ")).unwrap_or_default();
        format!(
            "arctic r/{sub}: {lead}text in {answered} of {} date ranges{reused}{as_of}: {} posts{}{full}{gaps}",
            w.slices.len(),
            ids.len(),
            reached.as_deref().map(|d| format!(", back to {d}")).unwrap_or_default()
        )
    };
    let mut row = json!({
        "subreddit": sub, "status": status, "posts": ids.len(), "after": a.after, "before": a.before, "query": a.query,
        "requests": requests, "reused": w.reused, "throttled": throttled,
        "slices": w.slices.iter().map(Part::json).collect::<Vec<_>>(),
        "not_searched": w.not_searched, "reached_back_to": reached, "page_full": full_pages > 0,
        "as_of": w.as_of.map(text::datetime),
    });
    if let Some(y) = why {
        row["why"] = json!(y);
    }
    if let Some(e) = &w.stop {
        row["error"] = json!(e.to_string());
    } else if answered == 0
        && let Some(e) = w.slices.last().and_then(|p| p.error.clone())
    {
        row["error"] = json!(e);
    }
    (line, row, ids, whole)
}

/// A subreddit cut short by a throttle or by its share of the time, waiting for a second turn.
struct Again<'s> {
    sub: &'s str,
    row: usize,
    source: usize,
    list: usize,
    sent: usize,
    throttled: u32,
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
    /// Seconds the whole search may take (`--max-time`).
    pub max_time_s: u64,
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
    // A throttle that did not lift within the search's time: with nothing found, it is the answer (exit 5, with
    // the wait), not "nothing found".
    let mut held_back: Vec<(String, Error)> = Vec::new();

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
        // Timed-out searches are narrowed here, per subreddit, never also retried blindly by the client.
        ctx.arctic.take_timeout_retry();
        let run_end_ms = ctx.arctic.now_ms().saturating_add(a.max_time_s.saturating_mul(1000));
        let mut again: Vec<Again> = Vec::new();
        let end = before.unwrap_or(ctx.now);
        let asked_days = after.map(|s| ((end - s) / DAY).max(1));
        'subs: for (i, sub) in searchable.iter().enumerate() {
            // The time left is shared fairly between this subreddit and the ones after it.
            let left = run_end_ms.saturating_sub(ctx.arctic.now_ms());
            let deadline_ms = ctx.arctic.now_ms() + left / (searchable.len() - i) as u64;
            ctx.arctic.set_deadline(Some(deadline_ms));
            let q = Query { subreddit: sub, text: &a.query, after: a.after.as_deref(), before: a.before.as_deref(), limit: PAGE };
            // What recent runs learned decides the first request: a window that really timed out is not asked again.
            let slow = ctx.store.slow_search(sub, ctx.now - SLOW_MEMORY_SECS)?;
            let plan = plan_for(slow.as_ref(), asked_days);
            let (width, why) = match plan {
                Plan::Text => (None, None),
                Plan::Split { width, why } => (Some(width), Some(why)),
            };
            let throttles_before = ctx.arctic.throttles.get();
            // With --comments the walk leaves room for the comment search (a text search too: cool-down, then request).
            let walk_deadline = if a.comments { deadline_ms.saturating_sub(SEARCH_COOL_MS + REQUEST_MS) } else { deadline_ms };
            let w = walk(ctx, a, sub, after, end, width, walk_deadline, slow.is_some(), MAX_REQUESTS_PER_SUB)?;
            let throttled = ctx.arctic.throttles.get() - throttles_before;
            let (line, row, ids, whole) = report(sub, a, &w, why.as_deref(), throttled, w.sent);
            sources.push(line);
            lists.push((format!("arctic:{sub}"), ids));
            // Cut short by a throttle or by its share of the time: it gets another turn with the time left at the end.
            if w.stop.is_none() && (w.out_of_time || w.failure.as_ref().is_some_and(is_hold)) {
                again.push(Again { sub, row: coverage.len(), source: sources.len() - 1, list: lists.len() - 1, sent: w.sent, throttled });
            }
            coverage.push(row);
            if let Some(e) = w.failure.as_ref().filter(|e| is_hold(e)) {
                held_back.push((sub.to_string(), e.clone()));
            }
            for p in w.posts {
                if !w.reused_ids.contains(&p.id) {
                    ctx.store.save_post(&p, arctic::NAME, ctx.now)?;
                }
                found.entry(p.id.clone()).or_insert(Candidate { post: p, comments: Vec::new(), cached_comments: false });
            }
            if let Some(e) = w.stop {
                for rest in searchable.iter().skip(i + 1) {
                    coverage.push(json!({"subreddit": rest, "status": "not_reached"}));
                }
                stopped = Some(e.into());
                break 'subs;
            }
            // A comment search over the whole window would cost like the post search did: it uses the window as
            // asked only when one request covered it, else the newest range that answered, or is not sent.
            let comment_window = if whole { Some((a.after.clone(), a.before.clone())) } else { w.newest };
            if a.comments {
                let Some((c_after, c_before)) = comment_window else {
                    sources.push(format!("arctic r/{sub} comments: not searched: no text range answered"));
                    if let Some(row) = coverage.last_mut() {
                        row["comments"] = json!("not_sent");
                    }
                    continue;
                };
                let cq = Query { after: c_after.as_deref(), before: c_before.as_deref(), ..q.clone() };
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
                        if stops_run(&e) {
                            for rest in searchable.iter().skip(i + 1) {
                                coverage.push(json!({"subreddit": rest, "status": "not_reached"}));
                            }
                            stopped = Some(e.into());
                            break 'subs;
                        }
                    }
                }
            }
        }
        // Second turns, with the time the others left: each walk reuses what its first turn answered and goes on.
        if stopped.is_none() {
            let n = again.len();
            for (k, g) in again.into_iter().enumerate() {
                let now = ctx.arctic.now_ms();
                if now.max(ctx.arctic.search_ready_at()).saturating_add(SECOND_TURN_MS) > run_end_ms || g.sent >= MAX_REQUESTS_PER_SUB {
                    continue;
                }
                let deadline_ms = now + run_end_ms.saturating_sub(now) / (n - k) as u64;
                ctx.arctic.set_deadline(Some(deadline_ms));
                let slow = ctx.store.slow_search(g.sub, ctx.now - SLOW_MEMORY_SECS)?;
                let (width, why) = match plan_for(slow.as_ref(), asked_days) {
                    Plan::Text => (None, None),
                    Plan::Split { width, why } => (Some(width), Some(why)),
                };
                let throttles_before = ctx.arctic.throttles.get();
                let w = walk(ctx, a, g.sub, after, end, width, deadline_ms, slow.is_some(), MAX_REQUESTS_PER_SUB - g.sent)?;
                let throttled = g.throttled + (ctx.arctic.throttles.get() - throttles_before);
                let (line, mut row, ids, _) = report(g.sub, a, &w, why.as_deref(), throttled, g.sent + w.sent);
                if let Some(c) = coverage[g.row].get("comments") {
                    row["comments"] = c.clone();
                }
                row["turns"] = json!(2);
                coverage[g.row] = row;
                sources[g.source] = line;
                lists[g.list].1 = ids;
                // Only this subreddit's own hold is replaced by what its second turn found.
                held_back.retain(|(s, _)| s != g.sub);
                if let Some(e) = w.failure.as_ref().filter(|e| is_hold(e)) {
                    held_back.push((g.sub.to_string(), e.clone()));
                }
                for p in w.posts {
                    if w.reused_ids.contains(&p.id) {
                        found.entry(p.id.clone()).or_insert(Candidate { post: p, comments: Vec::new(), cached_comments: false });
                        continue;
                    }
                    ctx.store.save_post(&p, arctic::NAME, ctx.now)?;
                    found.entry(p.id.clone()).or_insert(Candidate { post: p, comments: Vec::new(), cached_comments: false });
                }
                if let Some(e) = w.stop {
                    stopped = Some(e.into());
                    break;
                }
            }
        }
        ctx.arctic.set_deadline(None);
        for rest in &over {
            coverage.push(json!({"subreddit": rest, "status": "skipped", "error": format!("only {MAX_SUBS} subreddits are searched per run")}));
        }
    }
    let by = |status: &str| -> Vec<Value> { coverage.iter().filter(|r| r["status"] == status).map(|r| r["subreddit"].clone()).collect() };
    let mut coverage_block = json!({
        "offline": a.offline,
        "asked": subs,
        // The whole window was searched: in one request, or in date ranges (status "split").
        "answered": coverage.iter().filter(|r| ["answered", "split"].iter().any(|s| r["status"] == *s)).map(|r| r["subreddit"].clone()).collect::<Vec<_>>(),
        "split": by("split"),
        // Some date ranges answered and some were not searched: each row's `not_searched` says which and why.
        "partial": by("partial"),
        // The archive refused the text search at once each time it was sent, within the search's time.
        "throttled": by("throttled"),
        // Not sent: the PC's shared pace for text searches (a throttle's hold, other rdt runs) ran past the time.
        "held": by("held"),
        // Answered, but the newest range was reused from an earlier run of the same search (row: `as_of`).
        "as_of_earlier_run": coverage.iter().filter(|r| r["as_of"].is_string()).map(|r| r["subreddit"].clone()).collect::<Vec<_>>(),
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
        let mut fail = match (stopped, held_back.pop().map(|(_, e)| e)) {
            (Some(f), _) => f,
            (None, Some(e)) => e.into(),
            (None, None) => Fail::new(3, format!("nothing found for \"{}\". {}", a.query, sources.join("; "))),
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
    use reddit_sources::arctic::{Arctic, SEARCH_COOL_MS, THROTTLE_HOLDS_S, THROTTLE_TRIES};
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
        assert!(matches!(plan_for(Some(&slow(3, Some(14), None)), Some(60)), Plan::Split { width: 7, .. }), "never narrower than a week, never a scan");
        assert!(
            matches!(plan_for(Some(&slow(3, Some(40), Some(60))), Some(90)), Plan::Split { width: 20, .. }),
            "an answer wider than a later failure is not trusted"
        );
        assert!(
            matches!(plan_for(Some(&slow(1, Some(90), Some(3))), Some(120)), Plan::Split { width: 7, .. }),
            "a tiny window that answered still gives week-wide slices"
        );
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

    fn two_years() -> String {
        text::date(NOW - 730 * DAY)
    }

    #[test]
    fn a_fast_timeout_is_the_archive_throttling_and_the_same_request_is_sent_again() {
        let a = arctic(Fixtures::default().route("posts/search", 422, &[], TIMEOUT).took(600).then("posts/search", 200, &[], POSTS_SEARCH));
        let mut c = ctx(&a);
        let json = search(&mut c, &SearchArgs { json: true, after: Some(two_years()), ..sargs("coil whine", &["CreateMod"]) }).unwrap();
        let calls = calls(&a);
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[0], calls[1], "sent again unchanged, not narrowed");
        assert_eq!(a.now_ms(), THROTTLE_HOLDS_S[0] * 1000, "after the throttle's hold");
        let row = coverage(&json)["subreddits"][0].clone();
        assert_eq!((row["status"].as_str(), row["throttled"].as_u64(), row["posts"].as_u64()), (Some("answered"), Some(1), Some(3)));
        assert_eq!(c.store.slow_search("CreateMod", 0).unwrap(), None, "a throttle says nothing about the window: not remembered");
    }

    #[test]
    fn a_throttle_that_does_not_lift_is_reported_with_its_wait_within_the_time() {
        let a = arctic(Fixtures::default().route("posts/search", 422, &[], TIMEOUT).took(500));
        let mut c = ctx(&a);
        let f = search(&mut c, &SearchArgs { json: true, after: Some(two_years()), ..sargs("coil whine", &["a", "b"]) }).unwrap_err();
        let calls = calls(&a);
        let for_a: Vec<&String> = calls.iter().filter(|u| u.contains("subreddit=a&")).collect();
        assert_eq!(for_a.len(), THROTTLE_TRIES as usize, "{calls:?}");
        assert!(for_a.iter().all(|u| *u == for_a[0]), "the same request each time: {for_a:?}");
        assert!(calls.len() <= 2 * THROTTLE_TRIES as usize);
        // The holds grow and every send waits out the one before it.
        let holds: Vec<u64> = a.clock().sleeps.borrow().iter().copied().filter(|&ms| ms > 2000).collect();
        assert!(holds.windows(2).all(|w| w[0] <= w[1] + 2000), "{holds:?}");
        assert!(a.now_ms() <= DEFAULT_MAX_TIME_S * 1000, "within the search's time: {}", a.now_ms());
        assert_eq!(f.code, 5, "{}", f.message);
        assert!(f.retry_after_s.is_some() && f.message.contains("throttling"), "{}", f.message);
        let cov = f.coverage.unwrap();
        assert_eq!(cov["throttled"], json!(["a", "b"]));
        assert!(cov["subreddits"][0]["not_searched"][0]["why"].as_str().unwrap().starts_with("stopped: the archive is throttling"));
        assert_eq!(c.store.slow_search("a", 0).unwrap(), None);
    }

    #[test]
    fn a_subreddit_cut_short_by_a_throttle_gets_a_second_turn_with_the_time_left() {
        let mut f = Fixtures::default();
        for _ in 0..THROTTLE_TRIES {
            f = f.then("subreddit=a&", 422, &[], TIMEOUT).took(500);
        }
        let a = arctic(f.then("subreddit=a&", 200, &[], POSTS_SEARCH).route("posts/search", 200, &[], POSTS_SEARCH));
        let json = search(&mut ctx(&a), &SearchArgs { json: true, after: Some(two_years()), ..sargs("coil whine", &["a", "b"]) }).unwrap();
        let calls = calls(&a);
        assert_eq!(calls.iter().filter(|u| u.contains("subreddit=a&")).count(), THROTTLE_TRIES as usize + 1, "{calls:?}");
        assert!(calls.last().unwrap().contains("subreddit=a&"), "a's second turn came after b: {calls:?}");
        let cov = coverage(&json);
        assert_eq!(cov["answered"], json!(["a", "b"]));
        let row = &cov["subreddits"][0];
        assert_eq!((row["turns"].as_u64(), row["throttled"].as_u64(), row["requests"].as_u64()), (Some(2), Some(THROTTLE_TRIES as u64), Some(2)));
        assert!(a.now_ms() <= DEFAULT_MAX_TIME_S * 1000);
    }

    #[test]
    fn a_slow_timeout_halves_the_window_and_is_remembered() {
        let d60 = text::date(NOW - 60 * DAY);
        let a = arctic(
            Fixtures::default()
                .route("before=", 200, &[], POSTS_SEARCH)
                .route(&format!("after={d60}"), 200, &[], POSTS_SEARCH)
                .route("posts/search", 422, &[], TIMEOUT)
                .took(6000),
        );
        let mut c = ctx(&a);
        let d120 = text::date(NOW - 120 * DAY);
        let json = search(&mut c, &SearchArgs { json: true, after: Some(d120.clone()), ..sargs("coil whine", &["CreateMod"]) }).unwrap();
        let calls = calls(&a);
        assert_eq!(calls.len(), 3, "the window, then two 60-day slices: {calls:?}");
        assert!(calls[1].contains(&format!("after={d60}")) && !calls[1].contains("before="), "{}", calls[1]);
        assert!(calls[2].contains(&format!("after={d120}&before={d60}")), "{}", calls[2]);
        let row = coverage(&json)["subreddits"][0].clone();
        assert_eq!((row["status"].as_str(), row["reached_back_to"].as_str()), (Some("split"), Some(d120.as_str())));
        assert_eq!(
            c.store.slow_search("CreateMod", 0).unwrap(),
            Some(SlowSearch { timeouts: 1, narrowest_failed_days: Some(120), widest_worked_days: Some(60) })
        );
        // The next run starts from the width that answered, without the whole-window search.
        let json = search(&mut c, &SearchArgs { json: true, after: Some(d120), ..sargs("binder rings", &["CreateMod"]) }).unwrap();
        let next = &calls_after(&a, 3)[0];
        assert!(next.contains(&format!("after={d60}")), "{next}");
        assert!(coverage(&json)["subreddits"][0]["why"].as_str().unwrap().contains("a 60-day window answered"));
    }

    fn calls_after(a: &Arctic<Fixtures, FakeClock>, n: usize) -> Vec<String> {
        calls(a)[n..].to_vec()
    }

    #[test]
    fn a_week_that_still_times_out_is_skipped_and_the_walk_goes_on() {
        let d7 = text::date(NOW - 7 * DAY);
        let a = arctic(Fixtures::default().route(&format!("before={d7}"), 200, &[], POSTS_SEARCH).route("posts/search", 422, &[], TIMEOUT).took(6000));
        let mut c = ctx(&a);
        let json = search(&mut c, &SearchArgs { json: true, after: Some(text::date(NOW - 14 * DAY)), ..sargs("coil whine", &["sub"]) }).unwrap();
        let row = coverage(&json)["subreddits"][0].clone();
        assert_eq!(row["status"], "partial");
        let gap = &row["not_searched"][0];
        assert_eq!((gap["after"].as_str(), gap["before"].as_str()), (Some(d7.as_str()), None));
        assert!(gap["why"].as_str().unwrap().contains("7-day slice"), "{gap}");
        assert_eq!(row["reached_back_to"], Value::Null, "the newest week was not searched, so nothing is covered without a gap");
        assert_eq!(calls(&a).len(), 3, "14 days, 7 days, then the older week");
    }

    #[test]
    fn a_full_first_page_walks_the_rest_of_the_window_in_slices() {
        let page = full_page();
        let a = arctic(Fixtures::default().route("before=", 200, &[], POSTS_SEARCH).route("posts/search", 200, &[], &page));
        let after = two_years();
        let json = search(&mut ctx(&a), &SearchArgs { json: true, after: Some(after.clone()), ..sargs("coil whine", &["CreateMod"]) }).unwrap();
        let n = calls(&a).len();
        assert!((TARGET_SLICES as usize..=TARGET_SLICES as usize + 2).contains(&n), "the window and about {TARGET_SLICES} slices: {n}");
        let row = coverage(&json)["subreddits"][0].clone();
        assert_eq!(row["status"], "split");
        assert_eq!(row["reached_back_to"], after.as_str(), "the whole window was searched");
        assert_eq!(row["not_searched"], json!([]));
        let slices = row["slices"].as_array().unwrap();
        assert_eq!((slices[0]["page_full"].as_bool(), slices[0]["reached_back_to"].as_str()), (Some(true), Some(text::date(NOW - 3 * DAY - 24 * 60).as_str())));
        assert_eq!(slices[1]["before"], text::datetime(NOW - 3 * DAY - 24 * 60), "the walk goes on from below the first page's oldest post");
        for pair in slices[1..].windows(2) {
            assert_eq!(pair[0]["after"], pair[1]["before"], "adjacent, no gap and no overlap");
        }
        assert_eq!(slices.last().unwrap()["after"], after.as_str());
        let posts = row["posts"].as_u64().unwrap();
        assert_eq!(posts, 28, "25 from the first page and the fixture's 3 (the same 3 in every slice)");
    }

    #[test]
    fn the_same_search_run_again_continues_where_it_stopped() {
        let page = full_page();
        let a = arctic(Fixtures::default().route("before=", 200, &[], POSTS_SEARCH).route("posts/search", 200, &[], &page));
        let mut c = ctx(&a);
        // Requests go at 0, 20 and 40 s (the lane's cool-down); the next could not start before 60 s.
        let args = SearchArgs { json: true, after: Some(two_years()), max_time_s: 50, ..sargs("coil whine", &["CreateMod"]) };
        let json = search(&mut c, &args).unwrap();
        let first = calls(&a);
        assert_eq!(first.len(), 3, "{first:?}");
        let row = coverage(&json)["subreddits"][0].clone();
        assert_eq!(row["status"], "partial");
        let gap = &row["not_searched"][0];
        assert!(gap["why"].as_str().unwrap().contains("run the same search again"), "{gap}");
        assert_eq!(gap["after"], two_years().as_str());
        assert_eq!(gap["before"], row["reached_back_to"], "not searched from exactly where the search stopped");
        // Ten minutes later: the earlier run's ranges are reused (the newest as of its time), the rest is asked.
        c.now = NOW + 600;
        let json = search(&mut c, &SearchArgs { max_time_s: 300, ..args }).unwrap();
        let again = calls_after(&a, first.len());
        assert!(again.iter().all(|u| !first.contains(u)), "nothing asked twice: {again:?}");
        let row = coverage(&json)["subreddits"][0].clone();
        assert_eq!((row["status"].as_str(), row["reused"].as_u64()), (Some("split"), Some(3)), "{row}");
        assert_eq!(row["reached_back_to"], two_years().as_str());
        assert_eq!(row["as_of"], text::datetime(NOW).as_str());
        assert!(row["posts"].as_u64().unwrap() >= 25, "the first run's newest page is part of the answer: {row}");
        // Reused posts are read from the cache, not written back: their fetch time is still the first run's.
        assert_eq!(c.store.post("full00").unwrap().unwrap().2, NOW);
    }

    #[test]
    fn comments_still_get_their_search_when_busy_subreddits_use_up_the_time() {
        let page = full_page();
        let a = arctic(
            Fixtures::default()
                .route("comments/search", 200, &[], COMMENTS_SEARCH)
                .route("posts/ids", 200, &[], POSTS_IDS)
                .route("before=", 200, &[], &page)
                .route("posts/search", 200, &[], &page),
        );
        let json =
            search(&mut ctx(&a), &SearchArgs { comments: true, json: true, after: Some(two_years()), ..sargs("coil whine", &["a", "b", "c", "d", "e"]) })
                .unwrap();
        let cov = coverage(&json);
        let rows = cov["subreddits"].as_array().unwrap();
        assert!(rows.iter().all(|r| r["comments"]["status"] == "answered"), "{:?}", rows.iter().map(|r| r["comments"].clone()).collect::<Vec<_>>());
        assert!(a.now_ms() <= DEFAULT_MAX_TIME_S * 1000);
    }

    #[test]
    fn a_range_asked_with_a_future_before_covers_only_up_to_now() {
        let a = arctic(Fixtures::default().route("posts/search", 200, &[], POSTS_SEARCH));
        let mut c = ctx(&a);
        search(&mut c, &SearchArgs { json: true, after: Some(two_years()), before: Some(text::date(NOW + 30 * DAY)), ..sargs("coil whine", &["sub"]) })
            .unwrap();
        c.now = NOW + 5 * 3600;
        let json = search(&mut c, &SearchArgs { json: true, after: Some(two_years()), ..sargs("coil whine", &["sub"]) }).unwrap();
        let row = coverage(&json)["subreddits"][0].clone();
        assert_eq!(row["as_of"], text::datetime(NOW).as_str(), "the 5 hours since are said to be from the earlier run: {row}");
    }

    #[test]
    fn with_wait_a_throttled_search_still_keeps_its_time() {
        let a = arctic(Fixtures::default().route("posts/search", 422, &[], TIMEOUT).took(500));
        a.set_max_wait(90);
        let f = search(&mut ctx(&a), &SearchArgs { json: true, max_time_s: 60, after: Some(two_years()), ..sargs("coil whine", &["a", "b", "c", "d", "e"]) })
            .unwrap_err();
        assert!(a.now_ms() <= 60_000, "--wait does not stretch --max-time: {} ms", a.now_ms());
        assert_eq!(f.code, 5);
        let a = arctic(Fixtures::default().route("posts/search", 422, &[], TIMEOUT).took(500));
        search(&mut ctx(&a), &SearchArgs { json: true, after: Some(two_years()), ..sargs("coil whine", &["a", "b", "c", "d", "e"]) }).unwrap_err();
        assert!(a.now_ms() <= DEFAULT_MAX_TIME_S * 1000, "{} ms", a.now_ms());
    }

    #[test]
    fn another_runs_long_hold_on_the_lane_ends_one_subreddit_not_the_run() {
        let dir = std::env::temp_dir().join(format!("rdt-run-test-{}-{}", std::process::id(), line!()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("c.sqlite");
        let clock = FakeClock::default();
        clock.advance(NOW as u64 * 1000);
        let start = clock.now_ms();
        // Another run was throttled four times in a row: text searches are held for 90 s.
        Store::open(&path).unwrap().search_done(0, start + 90_000).unwrap();
        let a = Arctic::new(Fixtures::default().route("posts/search", 200, &[], POSTS_SEARCH), clock).with_ledger(Box::new(Store::open(&path).unwrap()));
        let mut c = Ctx { store: Store::open(&path).unwrap(), arctic: &a, now: NOW, nonce: "ab12cd" };
        let json = search(&mut c, &SearchArgs { json: true, ..sargs("coil whine", &["a", "b", "c", "d", "e"]) }).unwrap();
        let cov = coverage(&json);
        assert_eq!(cov["budget_used_up"], json!([]), "a lane hold is not a used-up budget");
        assert_eq!(cov["not_reached"], json!([]), "and it does not stop the run");
        assert_eq!(cov["answered"].as_array().unwrap().len(), 5, "the held ones got their second turn: {cov}");
        assert!(a.now_ms() >= start + 90_000, "nothing was sent before the hold ended");
        drop(c);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_second_rate_limit_in_a_search_stops_the_run() {
        let page = full_page();
        let mut f = Fixtures::default();
        for _ in 0..6 {
            f = f.then("before=", 429, &[("x-ratelimit-reset", "3")], "{}").then("before=", 200, &[], POSTS_SEARCH);
        }
        let a = arctic(f.route("posts/search", 200, &[], &page));
        let json = search(&mut ctx(&a), &SearchArgs { json: true, after: Some(two_years()), ..sargs("coil whine", &["a"]) }).unwrap();
        let limited = a.log.borrow().iter().filter(|(_, st)| *st == 429).count();
        assert_eq!(limited, 2, "one rate limit waited out per run; the second stops it");
        assert_eq!(coverage(&json)["subreddits"][0]["status"], "partial");
    }

    #[test]
    fn a_full_page_with_an_unreadable_row_is_still_full() {
        let mut v: Value = serde_json::from_str(&full_page()).unwrap();
        v["data"][5].as_object_mut().unwrap().remove("id");
        v["data"][0].as_object_mut().unwrap().remove("created_utc");
        let a = arctic(Fixtures::default().route("before=", 200, &[], POSTS_SEARCH).route("posts/search", 200, &[], &v.to_string()));
        let json = search(&mut ctx(&a), &SearchArgs { json: true, after: Some(two_years()), ..sargs("coil whine", &["CreateMod"]) }).unwrap();
        let row = coverage(&json)["subreddits"][0].clone();
        assert_eq!(row["slices"][0]["page_full"], true, "25 rows came back: full, though one could not be read");
        assert!(calls(&a).len() > 1, "so the rest of the window was searched, not claimed");
        assert_eq!(row["slices"][1]["before"], text::datetime(NOW - 3 * DAY - 24 * 60), "a row without a time is not the oldest");
    }

    #[test]
    fn a_subreddit_still_throttled_after_its_second_turn_is_why_nothing_was_found() {
        let mut f = Fixtures::default();
        for _ in 0..THROTTLE_TRIES {
            f = f.then("subreddit=b&", 422, &[], TIMEOUT).took(500);
        }
        let f = f.then("subreddit=b&", 200, &[], r#"{"data":[]}"#).route("subreddit=a&", 422, &[], TIMEOUT).took(500);
        let a = arctic(f);
        let fail =
            search(&mut ctx(&a), &SearchArgs { json: true, max_time_s: 900, after: Some(two_years()), ..sargs("zebra crossing", &["a", "b"]) }).unwrap_err();
        let cov = fail.coverage.clone().unwrap();
        assert_eq!((cov["throttled"].clone(), cov["answered"].clone()), (json!(["a"]), json!(["b"])), "{cov}");
        assert_eq!(fail.code, 5, "a is why nothing was found, though b answered later: {}", fail.message);
    }

    #[test]
    fn a_rate_limit_mid_walk_is_waited_out_once_then_stops_the_run_and_keeps_what_was_found() {
        let page = full_page();
        let a = arctic(Fixtures::default().route("before=", 429, &[("x-ratelimit-reset", "3")], "{}").route("posts/search", 200, &[], &page));
        let json = search(&mut ctx(&a), &SearchArgs { json: true, after: Some(two_years()), ..sargs("coil whine", &["a", "b"]) }).unwrap();
        assert_eq!(calls(&a).iter().filter(|u| u.contains("before=")).count(), 2, "the 3 s limit waited out once, then not again");
        let cov = coverage(&json);
        assert_eq!((cov["partial"].clone(), cov["not_reached"].clone()), (json!(["a"]), json!(["b"])));
        assert!(cov["subreddits"][0]["not_searched"][0]["why"].as_str().unwrap().starts_with("stopped: the archive is rate limiting"));
        assert_eq!(cov["subreddits"][0]["posts"], 25);
    }

    #[test]
    fn comments_are_searched_over_the_newest_range_that_answered() {
        let d60 = text::date(NOW - 60 * DAY);
        let a = arctic(
            Fixtures::default()
                .route("comments/search", 200, &[], COMMENTS_SEARCH)
                .route("posts/ids", 200, &[], POSTS_IDS)
                .route("before=", 200, &[], POSTS_SEARCH)
                .route(&format!("after={d60}"), 200, &[], POSTS_SEARCH)
                .route("posts/search", 422, &[], TIMEOUT)
                .took(6000),
        );
        let json =
            search(&mut ctx(&a), &SearchArgs { comments: true, json: true, after: Some(text::date(NOW - 120 * DAY)), ..sargs("coil whine", &["AMDHelp"]) })
                .unwrap();
        let comment_call = calls(&a).into_iter().find(|u| u.contains("comments/search")).unwrap();
        assert!(comment_call.contains(&format!("after={d60}")) && !comment_call.contains("before="), "{comment_call}");
        assert_eq!(coverage(&json)["subreddits"][0]["comments"]["status"], "answered");
    }

    #[test]
    fn heavy_searches_keep_the_cool_down_between_them_and_cheap_lookups_do_not() {
        let a = arctic(Fixtures::default().route("comments/search", 200, &[], COMMENTS_SEARCH).route("posts/ids", 200, &[], POSTS_IDS).route(
            "posts/search",
            200,
            &[],
            POSTS_SEARCH,
        ));
        search(&mut ctx(&a), &SearchArgs { comments: true, json: true, ..sargs("coil whine", &["a", "b"]) }).unwrap();
        let calls = calls(&a);
        assert_eq!(calls.iter().filter(|u| u.contains("/search?")).count(), 4, "{calls:?}");
        // Three cool-downs between four searches; cheap lookups add only their 2 s gap.
        assert!((3 * SEARCH_COOL_MS..=3 * SEARCH_COOL_MS + 2 * 2000).contains(&a.now_ms()), "{}", a.now_ms());
    }

    #[test]
    fn a_window_older_than_the_slice_memory_is_asked_again() {
        let a = arctic(Fixtures::default().route("posts/search", 200, &[], POSTS_SEARCH));
        let mut c = ctx(&a);
        let args = SearchArgs { json: true, after: Some(two_years()), ..sargs("coil whine", &["sub"]) };
        search(&mut c, &args).unwrap();
        let json = search(&mut c, &args).unwrap();
        assert_eq!(calls(&a).len(), 1, "the answered window is reused within 6 hours");
        assert_eq!(coverage(&json)["subreddits"][0]["reused"], 1);
        // An hour later the open end reused from the first run is not a gap: it is reported with its time.
        c.now = NOW + 3600;
        let json = search(&mut c, &args).unwrap();
        let row = coverage(&json)["subreddits"][0].clone();
        assert_eq!(calls(&a).len(), 1);
        assert_eq!((row["status"].as_str(), row["as_of"].as_str()), (Some("answered"), Some(text::datetime(NOW).as_str())));
        assert_eq!((row["not_searched"].clone(), row["reached_back_to"].as_str()), (json!([]), Some(two_years().as_str())));
        c.now = NOW + SLICE_MEMORY_SECS + 60;
        search(&mut c, &args).unwrap();
        assert_eq!(calls(&a).len(), 2, "and asked again after that");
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
        // (Another query: the same one would reuse the window the first search answered and ask nothing.)
        search(&mut c, &SearchArgs { after: Some(text::date(NOW - 20 * DAY)), ..sargs("coil whine card", &["AMDHelp"]) }).unwrap();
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
        // Within the search's time the 12 s are waited out once; a second limit stops the run.
        assert_eq!(a.log.borrow().len(), 2, "sent again once after the wait, and the second subreddit not tried");
        assert!(calls(&a).iter().all(|u| u.contains("subreddit=a&")));
        assert_eq!(a.clock().sleeps.borrow().iter().max(), Some(&13_000));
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
        // Another run's 429 is seen here: a search with less time than the wait sends nothing and says why.
        let blocked_until = a.now_ms() + 40_000;
        Store::open(&path).unwrap().block_until(blocked_until).unwrap();
        let mut c = c;
        let f = search(&mut c, &SearchArgs { json: true, max_time_s: 30, ..sargs("coil whine", &["a"]) }).unwrap_err();
        assert_eq!((f.code, a.log.borrow().len()), (5, 1), "only sources' one request was sent");
        assert!(f.coverage.unwrap()["budget_note"].as_str().unwrap().starts_with("rate limited, retry in 40 s"));
        // With the usual time the limit is waited out and the search then goes, after it and not before.
        let out = search(&mut c, &SearchArgs { json: true, ..sargs("coil whine", &["a"]) }).unwrap();
        assert_eq!(a.log.borrow().len(), 2);
        assert!(a.now_ms() >= blocked_until);
        assert!(coverage(&out)["budget_note"].as_str().unwrap_or("").starts_with("rate limited, retry in 3"), "{}", coverage(&out));
        drop(c);
        std::fs::remove_dir_all(&dir).ok();
    }
}
