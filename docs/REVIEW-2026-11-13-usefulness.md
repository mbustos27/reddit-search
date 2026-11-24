# Usefulness review: rdt 0.3.0 on a non-hardware topic (2026-11-13)

**Setup:** two `reddit-scout` runs in parallel on one topic outside hardware and games (how students study for intermediate financial accounting, and which outside resources they use), with the subreddits split between them as the new prompt asks: A got r/Accounting and r/AccountingStudents, B got r/CPA, r/college and one of its choice. Each was told to keep to about ten requests. Afterwards the request log, the cache and two archive probes were checked, and the features the field test left untested were tried by hand.

## Verdict

**The mechanics now hold; the usefulness on this kind of topic is poor, and the limit is the archive's search, not the pacing.** The two runs read **one thread between them**. Everything the 0.3.0 work set out to fix behaved as designed, and it is the honest reporting (coverage, verbatim stderr) that makes the poor result visible rather than hidden.

| | Rating | Evidence |
|---|---|---|
| Shared pacing | Good | 38 requests in 40 minutes from two parallel runs: never closer than 2.0 s, never more than 10 in a minute, **no rate limit at all** (the 2026-11-12 field test hit one) |
| Wasted requests | Poor | 21 of 38 were archive timeouts (422) and 2 were 502s: 61% of the budget bought nothing |
| Coverage reporting | Good | Both runs cited the coverage block, including every narrowed window, instead of reconstructing it |
| Finding threads | Poor | r/Accounting never answered, even with a three-week window; r/CPA and r/college mostly timed out; r/AccountingStudents answered with 0 posts |
| Result relevance | Weak | When the archive gave nothing, the ranked list was filled with unrelated cached threads (GPU, ACCA) |
| Agent discipline | Good, two slips | Notes written first, stderr quoted verbatim, snippet-only threads kept apart; but A ran two commands at once, and B put one unverified quote in its report (it said so) |

## Problems found, most important first

### 1. Busy subreddits cannot be searched, and every new search pays to learn that again
r/Accounting (about 1.1 M subscribers, 493 k archived posts) timed out on every query, down to a window of a few weeks. Each `rdt search` is a new process, so the narrower retry (one per run) is spent again on every call: the scouts made 9 to 11 searches each and kept paying a timeout plus a retry for the same subreddit.
- **Tool:** remember timeouts per subreddit in the cache, as sizes already are (for example "timed out 3 times in the last hour at windows down to 21 days"). A later search then starts from a window known to work, or skips the subreddit and says so in the coverage, at no cost.
- **Tool, to probe first:** the archive also accepts `title=` (title only) besides `query=` (title and body). A title-only search may be cheap enough to answer on big subreddits. One or two probe requests would tell.
- **Agent:** after two timeouts on one subreddit, stop searching it in that run and report it.

### 2. Unrelated cached threads are presented as results
`rdt local "intermediate accounting youtube leases deferred taxes"` matched 23 cached threads; several share one common word with the query. `search` and `local` rank them without a floor, so a scout sees "11 results" where none are on the topic. `subs` already requires two thirds of the topic's words before a cached thread counts; search has no such rule.
- **Tool:** mark or drop cache matches that hit fewer than half of the query's key words, and say how many were dropped.

### 3. `rdt subs` lets off-topic cached threads outrank the URLs given to it
Given URLs for r/AccountingStudents, r/Accounting and r/CPA, `subs` ranked r/ACCA first on the strength of two cached threads (cached threads count 2 each, a URL 3). Minor, but it is the wrong way round when the URLs came from the agent's own judgement.

### 4. The starter list knows only tech and games
By design so far. For this topic it proposed nothing and `subs` fell back to the cache. Adding groups outside tech (study, careers, finance, cooking, …) needs each name checked; fewer correct names beat many guesses.

### 5. `verify-quote` gives no hint when a quote is close
"kernel power 41" fails against "Kernel-Power 41". Failing is right for a quotation, but showing the closest passage would let an agent fix the quote instead of dropping it.

### 6. The archive itself was unsteady
Two 502s during the runs and two more in the probes afterwards (`rdt search ... --sub AccountingStudents` and a `subs` size check). `rdt sources` reported the archive current minutes earlier. Nothing in the tool can fix this; the exit lines described it correctly.

## Checked and fine
- `rdt ui`: page loads, lists the 24 cached threads, refuses API calls from another Host header (403).
- `verify-quote`, `cite`, `local --json` (now with an `offline: true` coverage block).
- The live cache upgraded itself to schema 3 on first use and kept its threads and request history.
- `--comments` and `cache check` were not exercised (the archive was returning 502s; not worth the requests today).

## Round 2: what was changed (rdt 0.4.0, same day)

- **Found during the fixes:** r/AccountingStudents is **not in the archive** at all (a `subs` lookup said so). Scout A's "0 posts, answered" there was the archive's empty answer for an unknown name, not an empty subreddit.
- `run.rs` (1700 lines) split into `run/{mod,thread,search,subs,cache,info}.rs`, a pure move checked line by line by the reviewer.
- **Timeouts remembered per subreddit** for 6 hours. A later search skips a window that already failed: straight to 180 days when only unbounded searches failed, or a **scan** (the newest 100 posts, kept only if they contain most of the query's words) when even a narrow window failed. Same one request either way.
- **Known-missing subreddits** (a "no" from `subs` within a day) are skipped with coverage status `not_in_archive` and do not take one of the five places.
- **Relevance floor:** cache matches need half the query's key words (punctuation ignored); the rest are counted as left out. Archive text matches are kept as the archive matched them.
- **subs:** URL-named subreddits rank first; the starter list is offered whenever no URL was given, ranked below cached evidence (cached threads from earlier runs had pushed r/Accounting out); the list gained non-tech groups (accounting, personal finance, cooking, cars, home repair, fitness, legal, careers, college, programming), with ambiguous triggers ("job", "debt", "budget", "engine", "code"…) kept out.
- **verify-quote** offers the exact passage when a quote differs only in case or punctuation.
- **Scout prompt:** stop a subreddit after two timeouts; check unsure names with `subs`; one command at a time, stated plainly.
- Reviewed twice (7 findings, all fixed, each guard proven by a mutation test); requests never above 0.3.0. 132 tests.

**Re-test** (one scout, same question, rdt 0.4.0 before the last `subs` change): 3 threads read with about 9 requests (before: 1 thread for 38 requests across two scouts), every quote verified, r/AccountingStudents reported `not_in_archive` at no cost, one CPA timeout reported and not retried. Findings were concrete: several users independently named the same YouTube lecture series, plus a practice method, with one dissent noted. Part of the gain is the archive's lighter load at that moment (r/Accounting answered this time), so the comparison is indicative, not controlled.

## Suggested next steps (from round 1)
1. Remember per-subreddit timeouts (problem 1). Biggest gain: it turns most of the wasted requests into free answers.
2. A relevance floor for cache matches in `search` and `local` (problem 2).
3. Probe `title=` search on one busy subreddit (problem 1, two requests).
4. Agent: stop a subreddit after two timeouts; one command at a time is already in the prompt but was broken once.
5. The smaller ones (3, 4, 5) when convenient.
