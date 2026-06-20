//! Minimal HAR (HTTP Archive) loader for replaying captured requests as load.
//!
//! Only the fields actually used (`log.entries[].request`) are modeled. Each
//! entry becomes a [`RequestTemplate`] whose target URI is rebuilt onto a base
//! URL: the captured host/port is dropped and only the path+query is reused,
//! since the swarm resolves a single address for the whole run.

use std::error::Error;
use std::path::Path;

use serde::Deserialize;

use crate::{
    empty, full,
    http::{Body, Method, Request, Uri},
};

#[derive(Deserialize)]
struct Har {
    log: HarLog,
}

#[derive(Deserialize)]
struct HarLog {
    entries: Vec<HarEntry>,
}

#[derive(Deserialize)]
struct HarEntry {
    request: HarRequest,
}

#[derive(Deserialize)]
struct HarRequest {
    method: String,
    url: String,
    #[serde(default)]
    headers: Vec<HarHeader>,
    #[serde(rename = "postData", default)]
    post_data: Option<HarPostData>,
}

#[derive(Deserialize)]
struct HarHeader {
    name: String,
    value: String,
}

#[derive(Deserialize, Default)]
struct HarPostData {
    #[serde(default)]
    text: String,
}

/// A captured request, ready to be rebuilt into a `Request<Body>` on demand.
pub struct RequestTemplate {
    method: Method,
    uri: Uri,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RequestTemplate {
    /// Sets (or replaces) a header, e.g. to inject a fresh `Authorization`
    /// token over whatever the capture contained.
    pub fn set_header(&mut self, name: &str, value: &str) {
        let lower = name.to_ascii_lowercase();
        self.headers
            .retain(|(n, _)| n.to_ascii_lowercase() != lower);
        self.headers.push((name.to_string(), value.to_string()));
    }

    /// Grouping/reporting identity, `"METHOD /path"`. The query string is
    /// omitted so variants of the same endpoint group together.
    pub fn label(&self) -> String {
        format!("{} {}", self.method, self.uri.path())
    }

    /// Builds a fresh `Request<Body>`; cheap enough to call per iteration.
    pub fn build(&self) -> Request<Body> {
        let mut builder = Request::builder()
            .method(self.method.clone())
            .uri(self.uri.clone());

        for (name, value) in &self.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }

        let body = if self.body.is_empty() {
            empty()
        } else {
            full(self.body.clone())
        };

        builder
            .body(body)
            .expect("HAR entry produced an invalid request")
    }
}

/// Headers that must not be replayed verbatim. Three reasons: they are managed
/// by the HTTP stack, they are HTTP/2 pseudo-headers (the `:`-prefixed ones)
/// that would make a request invalid, or they carry stale credentials. A
/// captured `cookie`/`authorization` would conflict with the token injected at
/// runtime (a frequent cause of 401s), so the runtime `set_header` is the only
/// source of auth.
fn is_forbidden_header(name: &str) -> bool {
    if name.starts_with(':') {
        return true;
    }
    matches!(
        name.to_ascii_lowercase().as_str(),
        "host"
            | "content-length"
            | "connection"
            | "transfer-encoding"
            | "keep-alive"
            | "proxy-connection"
            | "upgrade"
            | "cookie"
            | "authorization"
    )
}

/// Rebuilds a captured URL onto `base`: keeps the base scheme+authority (the
/// target) and reuses only the path+query from the capture.
fn retarget(captured_url: &str, base: &Uri) -> Result<Uri, Box<dyn Error + Send + Sync>> {
    let captured: Uri = captured_url.parse()?;

    let mut parts = base.clone().into_parts();
    parts.path_and_query = captured
        .into_parts()
        .path_and_query
        .or_else(|| Some("/".parse().expect("'/' is a valid path")));

    Ok(Uri::from_parts(parts)?)
}

/// Loads a HAR file from disk, retargeting each entry onto `base`.
pub fn load_har(
    path: impl AsRef<Path>,
    base: &Uri,
) -> Result<Vec<RequestTemplate>, Box<dyn Error + Send + Sync>> {
    load_har_from_str(&std::fs::read_to_string(path)?, base)
}

/// Parses in-memory HAR content (e.g. shipped over the wire to a Drone),
/// retargeting each entry onto `base` and dropping forbidden headers.
pub fn load_har_from_str(
    raw: &str,
    base: &Uri,
) -> Result<Vec<RequestTemplate>, Box<dyn Error + Send + Sync>> {
    let har: Har = serde_json::from_str(raw)?;

    let mut templates = Vec::with_capacity(har.log.entries.len());
    for entry in har.log.entries {
        let req = entry.request;
        let headers = req
            .headers
            .into_iter()
            .filter(|h| !is_forbidden_header(&h.name))
            .map(|h| (h.name, h.value))
            .collect();

        templates.push(RequestTemplate {
            method: Method::from_bytes(req.method.as_bytes())?,
            uri: retarget(&req.url, base)?,
            headers,
            body: req
                .post_data
                .map(|p| p.text.into_bytes())
                .unwrap_or_default(),
        });
    }

    Ok(templates)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::Uri;

    const SAMPLE: &str = r#"{
        "log": { "entries": [
            { "request": {
                "method": "GET",
                "url": "https://capture.example.com/api/users?page=2",
                "headers": [
                    { "name": "Accept", "value": "application/json" },
                    { "name": "Cookie", "value": "sid=secret" },
                    { "name": "Authorization", "value": "Bearer stale" },
                    { "name": "Host", "value": "capture.example.com" }
                ]
            }},
            { "request": {
                "method": "POST",
                "url": "https://capture.example.com/api/orders",
                "headers": [],
                "postData": { "text": "{\"item\":1}" }
            }}
        ]}
    }"#;

    fn base() -> Uri {
        "https://target.example.com".parse().unwrap()
    }

    #[test]
    fn forbidden_headers() {
        for h in [
            "host",
            "Content-Length",
            "connection",
            "cookie",
            "Authorization",
            ":method",
            ":authority",
        ] {
            assert!(is_forbidden_header(h), "{h} should be forbidden");
        }
        for h in ["accept", "X-Custom", "user-agent"] {
            assert!(!is_forbidden_header(h), "{h} should be allowed");
        }
    }

    #[test]
    fn parses_all_entries() {
        let templates = load_har_from_str(SAMPLE, &base()).unwrap();
        assert_eq!(templates.len(), 2);
    }

    #[test]
    fn label_is_method_and_path_without_query() {
        let templates = load_har_from_str(SAMPLE, &base()).unwrap();
        assert_eq!(templates[0].label(), "GET /api/users");
        assert_eq!(templates[1].label(), "POST /api/orders");
    }

    #[test]
    fn retargets_onto_base_keeping_path_and_query() {
        let templates = load_har_from_str(SAMPLE, &base()).unwrap();
        let req = templates[0].build();
        assert_eq!(req.uri().authority().unwrap().host(), "target.example.com");
        assert_eq!(req.uri().path(), "/api/users");
        assert_eq!(req.uri().query(), Some("page=2"));
    }

    #[test]
    fn drops_forbidden_but_keeps_safe_headers() {
        let templates = load_har_from_str(SAMPLE, &base()).unwrap();
        let req = templates[0].build();
        assert!(req.headers().get("accept").is_some());
        assert!(req.headers().get("cookie").is_none());
        assert!(req.headers().get("authorization").is_none());
        assert!(req.headers().get("host").is_none());
    }

    #[test]
    fn injected_token_overrides_captured_auth() {
        let mut templates = load_har_from_str(SAMPLE, &base()).unwrap();
        for t in &mut templates {
            t.set_header("authorization", "Bearer fresh");
        }
        let req = templates[0].build();
        assert_eq!(req.headers().get("authorization").unwrap(), "Bearer fresh");
    }

    #[test]
    fn empty_har_parses_to_no_templates() {
        let empty = r#"{ "log": { "entries": [] } }"#;
        assert!(load_har_from_str(empty, &base()).unwrap().is_empty());
    }
}
