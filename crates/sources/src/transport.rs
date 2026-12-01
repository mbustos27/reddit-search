//! HTTP behind a trait, with a real HTTPS client and a replaying one for tests. Also the clock, so pacing is testable.

use std::cell::{Cell, RefCell};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
    /// How long the server took to answer, in milliseconds. A throttled search is refused in under a second, while a
    /// search the archive really ran takes seconds, so this tells the two apart.
    pub elapsed_ms: u64,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

pub trait Transport {
    /// `Err` means no HTTP response at all (DNS, TLS, timeout). Any status code is an `Ok`.
    fn get(&self, url: &str) -> Result<Response, String>;
}

pub trait Clock {
    fn now_ms(&self) -> u64;
    fn sleep_ms(&self, ms: u64);
}

/// Wall-clock milliseconds since the Unix epoch, so that separate processes can compare times in the shared ledger.
#[derive(Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
    }
    fn sleep_ms(&self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

/// HTTPS through Windows' own TLS (SChannel) and the Windows certificate store. One identity, stated plainly; it is
/// never varied to get past a refusal. Redirects are not followed, so a request can only ever reach the host it names.
pub struct Https {
    agent: ureq::Agent,
}

pub const USER_AGENT: &str = concat!("rdt/", env!("CARGO_PKG_VERSION"), " (personal research tool)");
const MAX_BODY: u64 = 64 * 1024 * 1024;

impl Default for Https {
    fn default() -> Self {
        let agent = ureq::Agent::config_builder()
            .user_agent(USER_AGENT)
            .timeout_global(Some(Duration::from_secs(45)))
            .http_status_as_error(false)
            .max_redirects(0)
            .https_only(true)
            .tls_config(ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls).root_certs(ureq::tls::RootCerts::PlatformVerifier).build())
            .build()
            .into();
        Https { agent }
    }
}

impl Transport for Https {
    fn get(&self, url: &str) -> Result<Response, String> {
        let started = std::time::Instant::now();
        let result = self.fetch(url).map(|mut r| {
            r.elapsed_ms = started.elapsed().as_millis() as u64;
            r
        });
        if std::env::var_os("RDT_TRACE").is_some() {
            eprintln!("{}", trace_line(url, &result, started.elapsed().as_millis()));
        }
        result
    }
}

impl Https {
    fn fetch(&self, url: &str) -> Result<Response, String> {
        let mut resp = self.agent.get(url).call().map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let headers = resp.headers().iter().map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned())).collect();
        let body = resp.body_mut().with_config().limit(MAX_BODY).read_to_string().map_err(|e| e.to_string())?;
        Ok(Response { status, headers, body, elapsed_ms: 0 })
    }
}

/// With `RDT_TRACE` set, one stderr line per request: what was asked, how long the archive took, its status, its
/// rate-limit headers and the start of any error body. For measuring where a slow search spends its time.
fn trace_line(url: &str, result: &Result<Response, String>, ms: u128) -> String {
    let path = url.split_once("/api/").map_or(url, |(_, p)| p);
    match result {
        Err(e) => format!("rdt-trace: {path} -> no response after {ms} ms: {e}"),
        Ok(r) => {
            let limits: Vec<String> = r
                .headers
                .iter()
                .filter(|(k, _)| k.to_ascii_lowercase().starts_with("x-ratelimit") || k.eq_ignore_ascii_case("retry-after"))
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            let body = if r.status == 200 && !r.body.contains("\"error\"") {
                String::new()
            } else {
                format!(" body: {}", r.body.chars().take(160).collect::<String>())
            };
            format!("rdt-trace: {path} -> {} in {ms} ms, {} bytes [{}]{body}", r.status, r.body.len(), limits.join(" "))
        }
    }
}

/// Replays canned responses: the first route whose text appears in the URL answers. Records every URL asked for.
#[derive(Default)]
pub struct Fixtures {
    routes: Vec<(String, Response)>,
    pub calls: RefCell<Vec<String>>,
    used: RefCell<Vec<usize>>,
}

impl Fixtures {
    pub fn route(mut self, url_contains: &str, status: u16, headers: &[(&str, &str)], body: &str) -> Self {
        let headers = headers.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        self.routes.push((url_contains.to_owned(), Response { status, headers, body: body.to_owned(), elapsed_ms: 0 }));
        self
    }

    /// The last route added answers after this long (as reported in `Response::elapsed_ms`; no real time passes).
    pub fn took(mut self, ms: u64) -> Self {
        if let Some((_, r)) = self.routes.last_mut() {
            r.elapsed_ms = ms;
        }
        self
    }

    /// Answers in turn: the first matching route not yet used, else the last matching one. For a request that fails
    /// and then answers when it is sent again.
    pub fn then(self, url_contains: &str, status: u16, headers: &[(&str, &str)], body: &str) -> Self {
        self.route(url_contains, status, headers, body)
    }
}

impl Transport for Fixtures {
    fn get(&self, url: &str) -> Result<Response, String> {
        self.calls.borrow_mut().push(url.to_owned());
        // A route answers once while a later route for the same text is waiting; the last one keeps answering.
        let mut used = self.used.borrow_mut();
        let matching: Vec<usize> = (0..self.routes.len()).filter(|&i| url.contains(self.routes[i].0.as_str())).collect();
        let pick = matching.iter().copied().find(|&i| {
            let later = matching.iter().any(|&j| j > i && self.routes[j].0 == self.routes[i].0);
            !(later && used.contains(&i))
        });
        let i = pick.ok_or_else(|| format!("no fixture for {url}"))?;
        used.push(i);
        Ok(self.routes[i].1.clone())
    }
}

/// A clock that only moves when told to sleep, and remembers each sleep.
#[derive(Default)]
pub struct FakeClock {
    now: Cell<u64>,
    pub sleeps: RefCell<Vec<u64>>,
}

impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        self.now.get()
    }
    fn sleep_ms(&self, ms: u64) {
        self.sleeps.borrow_mut().push(ms);
        self.now.set(self.now.get() + ms);
    }
}

impl FakeClock {
    pub fn advance(&self, ms: u64) {
        self.now.set(self.now.get() + ms);
    }
}
