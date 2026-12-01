//! What each command does. Generic over the transport so every flow is tested against recorded responses.

use reddit_core::store::Store;
use reddit_sources::arctic::{self, Arctic, Error};
use reddit_sources::transport::{Clock, Transport};

mod cache;
mod info;
mod search;
mod subs;
#[cfg(test)]
pub(crate) mod testutil;
mod thread;

pub use cache::{cache_check, cache_forget, cache_purge, cache_stats};
pub use info::{cite, doctor, sources, verify_quote};
pub use search::{DEFAULT_MAX_TIME_S, SearchArgs, search};
pub use subs::{SubsArgs, subs};
pub use thread::{ThreadArgs, resolve, thread};

/// A cached thread is reused without asking the archive again for this long.
const FRESH_SECS: i64 = 6 * 3600;
/// Threads not fetched or re-checked for this long are deleted when the tool next runs.
pub const KEEP_DAYS: i64 = 30;
const MAX_SUBS: usize = 5;

#[derive(Debug, PartialEq)]
pub struct Fail {
    pub code: i32,
    pub message: String,
    pub retry_after_s: Option<u64>,
    /// What a search covered before it stopped, for `--json`.
    pub coverage: Option<serde_json::Value>,
}

impl Fail {
    pub fn new(code: i32, message: impl Into<String>) -> Fail {
        Fail { code, message: message.into(), retry_after_s: None, coverage: None }
    }
}

/// A line for stderr, shown as it happens. Tests stay quiet.
fn warn(line: &str) {
    if !cfg!(test) {
        eprintln!("rdt: {line}");
    }
}

impl From<reddit_core::store::Error> for Fail {
    fn from(e: reddit_core::store::Error) -> Fail {
        Fail::new(6, format!("cache error: {e}"))
    }
}

impl From<Error> for Fail {
    fn from(e: Error) -> Fail {
        let (code, retry) = match &e {
            Error::NotFound(_) => (3, None),
            Error::RateLimited { retry_after_s } | Error::Busy { retry_after_s } | Error::Throttled { retry_after_s } | Error::Held { retry_after_s } => {
                (5, Some(*retry_after_s))
            }
            Error::Unsupported(_) => (2, None),
            Error::Refused(_) | Error::TooBroad(_) | Error::Unavailable(_) => (6, None),
        };
        Fail { code, message: e.to_string(), retry_after_s: retry, coverage: None }
    }
}

pub struct Ctx<'a, T: Transport, C: Clock> {
    pub store: Store,
    pub arctic: &'a Arctic<T, C>,
    pub now: i64,
    pub nonce: &'a str,
}

impl<T: Transport, C: Clock> Ctx<'_, T, C> {
    /// Writes the requests made so far to the cache's request log (endpoint and status only).
    /// With a ledger the requests are already booked there, so this only clears the run's own list.
    pub fn flush_log(&self) {
        let made: Vec<(String, u16)> = self.arctic.log.borrow_mut().drain(..).collect();
        if self.arctic.has_ledger() {
            return;
        }
        for (endpoint, status) in made {
            let _ = self.store.log_request(self.now, arctic::NAME, &endpoint, status);
        }
    }
}

fn bare<'a>(id: &'a str, prefix: &str) -> &'a str {
    let id = id.trim();
    id.strip_prefix(prefix).unwrap_or(id)
}

fn compact(n: i64) -> String {
    match n {
        1_000_000.. => format!("{:.1}M", n as f64 / 1e6),
        1_000.. => format!("{}k", n / 1000),
        _ => n.to_string(),
    }
}
