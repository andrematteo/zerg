//! `zerg` — a distributed HTTP load tester.
//!
//! The library drives concurrent request *swarms* against a target and reports
//! latency and error statistics. It runs standalone on a single machine or
//! distributed across a fleet of workers.
//!
//! # Single-machine use
//!
//! Build a swarm with [`swarm`] and run it with [`Swarm::zerg`]:
//!
//! ```no_run
//! use std::time::Duration;
//!
//! let result = zerg::swarm("https://example.com")
//!     .concurrency(200)
//!     .threads(4)
//!     .duration(Duration::from_secs(30))
//!     .zerg()?;
//!
//! println!("{result}");
//! # Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
//! ```
//!
//! Customize the request and the success criterion with
//! [`SwarmBuilder::request`] and [`SwarmBuilder::expecting`]; build bodies with
//! [`empty`], [`full`], or the [`json!`] macro.
//!
//! # Distributed use
//!
//! A [`hatchery`] coordinates a fleet of [`drone`] workers, splitting the load
//! by each drone's probed [`capacity`]; an [`overlord`] renders live telemetry.
//! Drones stream [`progress`] during a run, the REST wire types live in
//! [`protocol`], and results are consolidated and rendered by [`table`].
//! Per-endpoint replay of captured traffic is handled by [`har`] and [`runner`].

use std::{
    convert::Infallible,
    error::Error,
    iter,
    net::ToSocketAddrs,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use bytes::Bytes;
use futures::{stream::FuturesUnordered, StreamExt};
use http_body_util::{combinators::BoxBody, BodyExt, Empty, Full};
use hyper::{body::Incoming, Method, Request, Response, Uri};
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::TokioExecutor,
};

pub use result::BenchmarkResult;
pub use uri::UriExt;

pub mod capacity;
pub mod drone;
pub mod har;
pub mod hatchery;
pub mod overlord;
pub mod progress;
pub mod protocol;
mod result;
pub mod runner;
pub mod table;
mod uri;

/// Unified request body type. In hyper 1.x a body is no longer a single
/// concrete `hyper::Body`, so `Empty`/`Full` are boxed into one type, letting
/// the same `MakeRequest` signature serve empty (GET) and byte (POST/PUT) bodies.
pub type Body = BoxBody<Bytes, Infallible>;

/// An empty request body.
pub fn empty() -> Body {
    Empty::<Bytes>::new().boxed()
}

/// A request body built from bytes (e.g. a serialized JSON payload).
pub fn full(data: impl Into<Bytes>) -> Body {
    Full::new(data.into()).boxed()
}

/// Reduces a client error to a short, low-cardinality label for the error
/// breakdown. hyper-util messages look like "client error (Connect)"; the
/// category inside the parentheses is extracted ("connect"), falling back to
/// the first segment so unexpected shapes still produce something short.
fn classify_error(e: &(dyn Error + 'static)) -> String {
    let msg = e.to_string();
    if let (Some(open), Some(close)) = (msg.find('('), msg.rfind(')')) {
        if open < close {
            return msg[open + 1..close].to_lowercase();
        }
    }
    msg.split(':').next().unwrap_or(&msg).trim().to_lowercase()
}

pub mod http {
    pub use super::{empty, full, Body};
    pub use hyper::{body::Incoming, header, Method, Request, Response, StatusCode, Uri};
}

type MakeRequest = Arc<dyn Fn(&Uri) -> Request<Body> + Send + Sync + 'static>;
type Expectation = Arc<dyn Fn(Response<Incoming>) -> bool + Send + Sync + 'static>;

pub fn swarm<T>(uri: T) -> SwarmBuilder
where
    Uri: TryFrom<T>,
    <Uri as TryFrom<T>>::Error: Into<Box<dyn Error + Send + Sync>>,
{
    Swarm::builder().uri(uri)
}

pub struct Swarm {
    uri: Uri,
    duration: Duration,
    timeout: Duration,
    threads: usize,
    concurrency: usize,
    make_request: MakeRequest,
    expectation_matcher: Expectation,
}

impl Swarm {
    pub fn builder() -> SwarmBuilder {
        SwarmBuilder::default()
    }

    /// Runs the load test with a throwaway progress handle (no live telemetry).
    pub fn zerg(self) -> Result<BenchmarkResult, Box<dyn Error + Send + Sync>> {
        self.zerg_with_progress(crate::progress::Progress::new())
    }

    /// Like [`zerg`], but increments `progress` live during the run so an
    /// observer (e.g. a Drone's telemetry thread) can sample totals, errors and
    /// latency at ~1 Hz. The hot loop only does relaxed atomic adds.
    pub fn zerg_with_progress(
        self,
        progress: crate::progress::Progress,
    ) -> Result<BenchmarkResult, Box<dyn Error + Send + Sync>> {
        if self.concurrency == 0 {
            return Err("concurrency must be greater than 0".into());
        }
        if self.duration.is_zero() {
            return Err("duration must be greater than 0".into());
        }

        // rustls 0.23 needs a process-wide crypto provider installed before any
        // TLS connection is built. install_default errors if already set, which
        // we ignore — it only needs to succeed once per process.
        let _ = rustls::crypto::ring::default_provider().install_default();

        // Resolve DNS once, up front, so failures surface here instead of
        // panicking later. Only the first address is used (no round-robin):
        // this tool targets a single endpoint.
        let authority = self
            .uri
            .authority()
            .ok_or("uri has no authority (expected host[:port])")?;
        let host = authority.host().to_string();
        // `to_socket_addrs` won't infer the port, so derive it from the scheme.
        let port = authority
            .port_u16()
            .unwrap_or_else(|| match self.uri.scheme_str() {
                Some("https") => 443,
                _ => 80,
            });
        let addr = (host.as_str(), port)
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| format!("could not resolve any socket address for '{host}:{port}'"))?;

        // Start `true` so a worker can't observe `false` before the run begins
        // and exit immediately (startup race).
        let running = Arc::new(AtomicBool::new(true));

        let dns = tower::service_fn(move |_| async move { Ok::<_, Infallible>(iter::once(addr)) });

        let uri = Arc::new(self.uri);

        let concurrency = self.concurrency;
        // At least one thread, never more threads than tasks.
        let threads = self.threads.max(1).min(concurrency);
        let timeout = self.timeout;

        let handles = (0..threads)
            .map(|thread_index| {
                let running = running.clone();
                let uri = uri.clone();
                let make_request = self.make_request.clone();
                let expectation_matcher = self.expectation_matcher.clone();
                let progress = progress.clone();

                // Spread the remainder so task counts sum to exactly `concurrency`.
                let task_count = concurrency / threads
                    + if thread_index < concurrency % threads {
                        1
                    } else {
                        0
                    };

                std::thread::spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("failed to build tokio runtime");

                    let tasks = (0..task_count).map(|_| {
                        let uri = uri.clone();
                        let running = running.clone();
                        let make_request = make_request.clone();
                        let expectation_matcher = expectation_matcher.clone();
                        let progress = progress.clone();

                        async move {
                            let mut http_connector = HttpConnector::new_with_resolver(dns);
                            http_connector.set_nodelay(true);
                            // The HTTPS connector requires the inner connector
                            // to not enforce a scheme.
                            http_connector.enforce_http(false);

                            // One connector for both schemes: TLS when the URL
                            // is https, plaintext otherwise.
                            let https = HttpsConnectorBuilder::new()
                                .with_native_roots()
                                .expect("no native root certificates found")
                                .https_or_http()
                                // .enable_http1()
                                .enable_http2()
                                .wrap_connector(http_connector);

                            let http: Client<_, Body> =
                                Client::builder(TokioExecutor::new()).build(https);

                            let mut result = BenchmarkResult::default();

                            while running.load(Ordering::Acquire) {
                                let req = (make_request)(&uri);
                                let start = Instant::now();

                                match tokio::time::timeout(timeout, http.request(req)).await {
                                    Ok(Ok(res)) => {
                                        let elapsed = start.elapsed();
                                        // Read status before the matcher consumes the response.
                                        let status = res.status().as_u16();
                                        if (expectation_matcher)(res) {
                                            result.success += 1;
                                            progress.record_success(elapsed);
                                        } else {
                                            *result.http_errors.entry(status).or_insert(0) += 1;
                                            progress.record_http_error(elapsed);
                                        }
                                        result.timings.push(elapsed);
                                        result.min_time = result.min_time.min(elapsed);
                                        result.max_time = result.max_time.max(elapsed);
                                    }
                                    Ok(Err(e)) => {
                                        *result
                                            .tcp_errors
                                            .entry(classify_error(&e))
                                            .or_insert(0) += 1;
                                        progress.record_tcp_error();
                                    }
                                    Err(_) => {
                                        *result
                                            .tcp_errors
                                            .entry(result::TIMEOUT_KEY.to_string())
                                            .or_insert(0) += 1;
                                        progress.record_tcp_error();
                                    }
                                }
                            }

                            result
                        }
                    });

                    let tasks = FuturesUnordered::from_iter(tasks).collect::<Vec<_>>();
                    let results = runtime.block_on(tasks);
                    results.into_iter().sum::<BenchmarkResult>()
                })
            })
            .collect::<Vec<thread::JoinHandle<_>>>();

        let start = Instant::now();
        thread::sleep(self.duration);
        running.store(false, Ordering::Release);
        let elapsed = start.elapsed();

        // Surface worker panics instead of discarding them — a swallowed panic
        // is what makes a broken run look like an all-zeros result.
        let mut results = BenchmarkResult::default();
        let mut panics = 0usize;
        for handle in handles {
            match handle.join() {
                Ok(partial) => results += partial,
                Err(payload) => {
                    panics += 1;
                    let msg = payload
                        .downcast_ref::<&str>()
                        .map(|s| s.to_string())
                        .or_else(|| payload.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "<non-string panic payload>".to_string());
                    eprintln!("zerg: worker thread panicked: {msg}");
                }
            }
        }

        if panics > 0 && results.total_request_count() == 0 && results.tcp_error_count() == 0 {
            return Err(format!(
                "all {panics} worker thread(s) panicked; no requests were made (see stderr above)"
            )
            .into());
        }

        // Wall-clock run duration; authoritative for throughput.
        results.elapsed = elapsed;
        Ok(results)
    }
}

pub struct SwarmBuilder {
    uri: Result<Uri, Box<dyn Error + Send + Sync>>,
    duration: Duration,
    timeout: Duration,
    threads: usize,
    concurrency: usize,
    make_request: MakeRequest,
    expectation_matcher: Expectation,
}

impl Default for SwarmBuilder {
    fn default() -> Self {
        Self {
            uri: Err("missing uri".into()),
            duration: Duration::from_secs(1),
            timeout: Duration::from_secs(30),
            threads: 1,
            concurrency: 100,
            make_request: Arc::new(|uri| {
                Request::builder()
                    .uri(uri)
                    .method(Method::GET)
                    .body(empty())
                    .unwrap()
            }),
            expectation_matcher: Arc::new(|res| res.status().is_success()),
        }
    }
}

impl SwarmBuilder {
    pub fn uri<T>(self, uri: T) -> Self
    where
        Uri: TryFrom<T>,
        <Uri as TryFrom<T>>::Error: Into<Box<dyn Error + Send + Sync>>,
    {
        Self {
            uri: TryFrom::try_from(uri).map_err(Into::into),
            ..self
        }
    }

    pub fn duration(self, duration: Duration) -> Self {
        Self { duration, ..self }
    }

    /// Maximum time to wait for a single request before counting it as an error.
    pub fn timeout(self, timeout: Duration) -> Self {
        Self { timeout, ..self }
    }

    pub fn threads(self, threads: usize) -> Self {
        Self { threads, ..self }
    }

    pub fn concurrency(self, concurrency: usize) -> Self {
        Self {
            concurrency,
            ..self
        }
    }

    pub fn request(self, f: impl Fn(&Uri) -> Request<Body> + Send + Sync + 'static) -> Self {
        Self {
            make_request: Arc::new(f),
            ..self
        }
    }

    pub fn expecting(self, f: impl Fn(Response<Incoming>) -> bool + Send + Sync + 'static) -> Self {
        Self {
            expectation_matcher: Arc::new(f),
            ..self
        }
    }

    pub fn build(self) -> Result<Swarm, Box<dyn Error + Send + Sync>> {
        Ok(Swarm {
            uri: self.uri?,
            duration: self.duration,
            timeout: self.timeout,
            threads: self.threads,
            concurrency: self.concurrency,
            make_request: self.make_request,
            expectation_matcher: self.expectation_matcher,
        })
    }

    /// Builds and runs with a throwaway progress handle.
    pub fn zerg(self) -> Result<BenchmarkResult, Box<dyn Error + Send + Sync>> {
        self.build()?.zerg()
    }

    /// Builds and runs, forwarding `progress` for live telemetry.
    pub fn zerg_with_progress(
        self,
        progress: crate::progress::Progress,
    ) -> Result<BenchmarkResult, Box<dyn Error + Send + Sync>> {
        self.build()?.zerg_with_progress(progress)
    }
}

pub use serde_json;

/// Builds a request body from a JSON literal, ready for `Request::builder().body(..)`.
#[macro_export]
macro_rules! json {
    ($($json:tt)+) => {
        $crate::full($crate::serde_json::to_vec(&$crate::serde_json::json!($($json)+)).unwrap())
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt;

    #[derive(Debug)]
    struct TestError(&'static str);
    impl fmt::Display for TestError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}", self.0)
        }
    }
    impl Error for TestError {}

    #[test]
    fn classify_error_extracts_parenthetical_category() {
        let e = TestError("client error (Connect)");
        assert_eq!(classify_error(&e), "connect");
        let e = TestError("client error (SendRequest)");
        assert_eq!(classify_error(&e), "sendrequest");
    }

    #[test]
    fn classify_error_falls_back_to_first_segment() {
        let e = TestError("dns failure: host not found");
        assert_eq!(classify_error(&e), "dns failure");
    }

    // These hit the early validation guards, which return before any DNS
    // resolution or TLS setup — so they make no network calls.
    #[test]
    fn zerg_rejects_zero_concurrency() {
        let err = swarm("http://localhost")
            .concurrency(0)
            .duration(Duration::from_secs(1))
            .zerg()
            .unwrap_err();
        assert!(err.to_string().contains("concurrency"));
    }

    #[test]
    fn zerg_rejects_zero_duration() {
        let err = swarm("http://localhost")
            .concurrency(1)
            .duration(Duration::from_secs(0))
            .zerg()
            .unwrap_err();
        assert!(err.to_string().contains("duration"));
    }

    #[test]
    fn builder_propagates_invalid_uri() {
        // An empty URI is invalid and should surface on build/run.
        assert!(swarm("").duration(Duration::from_secs(1)).zerg().is_err());
    }
}
