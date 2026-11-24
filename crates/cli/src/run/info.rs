//! `rdt cite`, `rdt verify-quote`, `rdt sources` and `rdt doctor`.

use super::{Ctx, Fail, bare};
use reddit_core::render;
use reddit_core::store::Store;
use reddit_core::text;
use reddit_sources::transport::{Clock, Transport};
use std::fmt::Write;
use std::path::Path;

pub fn cite<T: Transport, C: Clock>(ctx: &Ctx<T, C>, ids: &[String]) -> Result<String, Fail> {
    if ids.is_empty() {
        return Err(Fail::new(2, "give one or more ids such as t3_abc123 or t1_def456"));
    }
    let mut out = String::new();
    let mut hits = 0;
    for raw in ids {
        let lower = raw.trim().to_lowercase();
        let comment = if lower.starts_with("t3_") { None } else { ctx.store.comment(bare(&lower, "t1_"))? };
        let post_id = comment.as_ref().map_or_else(|| bare(&lower, "t3_").to_owned(), |c| c.post_id.clone());
        let Some((p, ..)) = ctx.store.post(&post_id)? else {
            let _ = writeln!(out, "[{raw}] not in the cache");
            continue;
        };
        hits += 1;
        let who = |a: &Option<String>| a.as_deref().map_or("[unknown]".to_owned(), |a| format!("u/{}", render::attr(a)));
        let (subreddit, title) = (render::attr(&p.subreddit), render::attr(&p.title));
        match comment {
            Some(c) => {
                let _ = writeln!(
                    out,
                    "[t1_{}] {}, comment in r/{} on \"{}\", {}. https://www.reddit.com{}{}/",
                    c.id,
                    who(&c.author),
                    subreddit,
                    title,
                    text::date(c.created),
                    p.permalink,
                    c.id
                );
            }
            None => {
                let _ = writeln!(
                    out,
                    "[t3_{}] {}, \"{}\", r/{}, {}. https://www.reddit.com{}",
                    p.id,
                    who(&p.author),
                    title,
                    subreddit,
                    text::date(p.created),
                    p.permalink
                );
            }
        }
    }
    if hits == 0 { Err(Fail::new(3, out.trim_end().to_owned())) } else { Ok(out) }
}

pub fn verify_quote<T: Transport, C: Clock>(ctx: &Ctx<T, C>, id: &str, quote: &str) -> Result<String, Fail> {
    let lower = id.trim().to_lowercase();
    let body = if lower.starts_with("t3_") {
        ctx.store.post(bare(&lower, "t3_"))?.map(|(p, ..)| format!("{}\n{}", p.title, p.selftext))
    } else {
        match ctx.store.comment(bare(&lower, "t1_"))? {
            Some(c) => Some(c.body),
            None => ctx.store.post(&lower)?.map(|(p, ..)| format!("{}\n{}", p.title, p.selftext)),
        }
    };
    let body = body.ok_or_else(|| Fail::new(3, format!("{id} is not in the cache")))?;
    if render::quote_matches(&body, quote) {
        return Ok(format!("verified: the quote appears in {id}\n"));
    }
    let mut message = format!("not verified: the quote does not appear word for word in {id}");
    if let Some(span) = close_match(&body, quote) {
        let _ = write!(message, "\nclose match (differs in case or punctuation): \"{span}\"");
    }
    Err(Fail::new(3, message))
}

/// The passage of `body` that equals `quote` once case is ignored and punctuation counts as a space, made safe to
/// print on one line. Only offered when the printed text itself passes `quote_matches`, so quoting it verifies.
fn close_match(body: &str, quote: &str) -> Option<String> {
    // The same normalisation as `quote_matches`, so the span is cut from the text that check reads.
    let flat = text::collapse_ws(&text::strip_invisible(body).0.replace("\n| ", "\n").replace(" | ", " "));
    // Each folded character with the byte range of the character it came from.
    let fold = |s: &str| {
        let mut out: Vec<(char, usize, usize)> = Vec::new();
        for (i, c) in s.char_indices() {
            if c.is_alphanumeric() {
                out.extend(c.to_lowercase().map(|l| (l, i, i + c.len_utf8())));
            } else if out.last().is_some_and(|l| l.0 != ' ') {
                out.push((' ', i, i + c.len_utf8()));
            }
        }
        while out.last().is_some_and(|l| l.0 == ' ') {
            out.pop();
        }
        out
    };
    let (hay, needle) = (fold(&flat), fold(quote));
    let needle: Vec<char> = needle.iter().map(|n| n.0).collect();
    if needle.is_empty() || needle.len() > hay.len() {
        return None;
    }
    // Whole words only: a match that starts or ends inside a word is not the passage the quote meant.
    let start = (0..=hay.len() - needle.len()).find(|&i| {
        (i == 0 || hay[i - 1].0 == ' ')
            && hay.get(i + needle.len()).is_none_or(|n| n.0 == ' ')
            && hay[i..i + needle.len()].iter().zip(&needle).all(|(h, n)| h.0 == *n)
    })?;
    let span = &flat[hay[start].1..hay[start + needle.len() - 1].2];
    // Matching folded text means the span is about as long as the quote; anything far longer is not a close match.
    if span.chars().count() > quote.chars().count() + 20 {
        return None;
    }
    let shown = render::attr(span);
    render::quote_matches(body, &shown).then_some(shown)
}

pub fn sources<T: Transport, C: Clock>(ctx: &Ctx<T, C>) -> Result<String, Fail> {
    let mut out = String::from("reddit   not used: Reddit has closed its API to new apps; this tool never contacts Reddit\n");
    match ctx.arctic.newest() {
        Ok(Some(t)) => {
            let lag = (ctx.now - t).max(0);
            let verdict = if lag < 3600 {
                "current"
            } else if lag < 86_400 * 3 {
                "lagging"
            } else {
                "STALE: treat 'no recent results' with suspicion"
            };
            let _ = writeln!(
                out,
                "arctic   reachable; newest post {} ({} behind): {verdict}",
                text::datetime(t),
                if lag < 120 { format!("{lag} s") } else { format!("{} min", lag / 60) }
            );
        }
        Ok(None) => out.push_str("arctic   reachable but returned no posts\n"),
        Err(e) => {
            let _ = writeln!(out, "arctic   {e}");
        }
    }
    let s = ctx.store.stats()?;
    let _ = writeln!(
        out,
        "cache    {} threads with comments, {} comments; {} archive requests in the last hour",
        s.threads_with_comments,
        s.comments,
        ctx.store.requests_since(ctx.now - 3600)?
    );
    if let Some(b) = ctx.arctic.budget() {
        let now_ms = ctx.arctic.now_ms();
        let secs = |at: u64| at.saturating_sub(now_ms).div_ceil(1000);
        let _ = write!(out, "budget   {} of {} requests left this minute, shared by every rdt run on this PC", b.left(), b.cap);
        if let Some(until) = b.blocked_until_ms {
            let _ = write!(out, "; rate limited, retry in {} s", secs(until));
        } else if let Some(t) = b.frees_at_ms {
            let _ = write!(out, "; the next slot frees in {} s", secs(t));
        }
        out.push('\n');
    }
    Ok(out)
}

pub fn doctor<T: Transport, C: Clock>(ctx: &Ctx<T, C>, path: &Path) -> Result<String, Fail> {
    let probe = Store::memory()?;
    probe.save_post(
        &reddit_core::model::parse_post(&serde_json::json!({"id": "probe", "title": "coil whine fix", "selftext": "undervolting stopped the whine"}))
            .ok_or_else(|| Fail::new(6, "parser self-check failed"))?,
        "probe",
        0,
    )?;
    let fts = probe.matches(&["whining".to_owned()], 5)?.len() == 1;
    let s = ctx.store.stats()?;
    Ok(format!(
        "storage   SQLite full-text search {}\ncache     {} ({} posts)\nhttps     client built (Windows TLS); identifies as \"{}\"\nnetwork   no requests sent\n",
        if fts { "ok (stemmed match found)" } else { "FAILED" },
        path.display(),
        s.posts,
        reddit_sources::transport::USER_AGENT
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::testutil::*;
    use crate::run::thread;
    use reddit_sources::transport::Fixtures;

    #[test]
    fn cite_and_verify_quote_work_from_the_cache() {
        let a = arctic(online());
        let mut c = ctx(&a);
        thread(&mut c, &args("1xsjnud")).unwrap();
        let out = cite(&c, &["t3_1xsjnud".into(), "t1_19sfqopne46x0".into(), "t1_nope".into()]).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert!(
            lines[0].starts_with("[t3_1xsjnud] u/user_")
                && lines[0].ends_with("https://www.reddit.com/r/AMDHelp/comments/1xsjnud/about_sapphire_pulse_9060xt_16g_coil_whine/")
        );
        assert!(lines[1].ends_with("/about_sapphire_pulse_9060xt_16g_coil_whine/19sfqopne46x0/"));
        assert_eq!(lines[2], "[t1_nope] not in the cache");
        assert_eq!(cite(&c, &["t1_nope".into()]).unwrap_err().code, 3);
        assert!(verify_quote(&c, "t3_1xsjnud", "-120 mV and -10% power draw").is_ok());
        assert_eq!(verify_quote(&c, "t3_1xsjnud", "words nobody wrote").unwrap_err().code, 3);
        assert_eq!(verify_quote(&c, "t1_nope", "x").unwrap_err().code, 3);
    }

    #[test]
    fn verify_quote_offers_the_exact_passage_when_only_case_or_punctuation_differ() {
        let a = arctic(Fixtures::default());
        let c = ctx(&a);
        let body = "Event log shows Kernel-Power 41 every time.\nThen \"it\" <b>rebooted</b>, sadly.";
        let p = reddit_core::model::parse_post(&serde_json::json!({"id": "kp41", "title": "Hard freeze", "selftext": body})).unwrap();
        c.store.save_post(&p, "arctic", NOW).unwrap();
        let f = verify_quote(&c, "t3_kp41", "kernel power 41").unwrap_err();
        assert_eq!(f.code, 3);
        assert!(f.message.starts_with("not verified: the quote does not appear word for word in t3_kp41\n"), "{}", f.message);
        assert!(f.message.ends_with("close match (differs in case or punctuation): \"Kernel-Power 41\""), "{}", f.message);
        assert!(verify_quote(&c, "t3_kp41", "Kernel-Power 41").is_ok(), "the offered passage verifies");
        // No close passage, or only part of a word: no hint.
        for q in ["kernel power 42", "ernel power 41", "words nobody wrote"] {
            let f = verify_quote(&c, "t3_kp41", q).unwrap_err();
            assert!(f.code == 3 && !f.message.contains("close match"), "{q}: {}", f.message);
        }
        // A passage with quote marks or angle brackets cannot be printed exactly, so it is not offered.
        assert!(!verify_quote(&c, "t3_kp41", "then it b rebooted b").unwrap_err().message.contains("close match"));
    }

    #[test]
    fn sources_reports_freshness() {
        let a = arctic(Fixtures::default().route("posts/search", 200, &[], POSTS_SEARCH));
        let out = sources(&ctx(&a)).unwrap();
        assert!(out.contains("arctic   reachable; newest post 2026-11-10T10:37Z"), "{out}");
        assert!(out.contains("lagging"));
        let down = arctic(Fixtures::default());
        assert!(sources(&ctx(&down)).unwrap().contains("arctic   the archive is unavailable"));
    }
}
