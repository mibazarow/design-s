//! The network tools' transport (R5, R7).
//!
//! `webfetch` is one GET without JavaScript. Redirects are not followed: a redirect is reported
//! with its target, and the caller fetches that URL through the same checks, so a hop cannot walk
//! the request into a private address. A private or loopback host is refused unless the caller
//! explicitly allows it (tests do; the shipped host does not).
//!
//! The page is data. The host wraps the text with an "untrusted" marker before the model sees it,
//! because instructions found in a page are never the user's instructions (R7).

use std::io::Read;
use std::net::{IpAddr, ToSocketAddrs};
use std::time::Duration;

/// The most a fetch returns; a larger body is cut and marked truncated.
pub const MAX_FETCH_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchOptions {
    /// Allow loopback and private addresses. Off in the product, on in tests.
    pub allow_private: bool,
    pub max_bytes: usize,
    pub timeout: Duration,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self { allow_private: false, max_bytes: MAX_FETCH_BYTES, timeout: Duration::from_secs(20) }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub url: String,
    pub status: u16,
    pub content_type: String,
    pub text: String,
    pub bytes: usize,
    pub truncated: bool,
    /// Set on a 3xx: the page the caller may fetch next, if it is same-origin.
    pub redirect: Option<String>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum NetError {
    #[error("the URL must start with http:// or https://")]
    BadScheme,
    #[error("the URL has no host")]
    NoHost,
    #[error("private and loopback addresses are not fetched")]
    PrivateHost,
    #[error("the request failed: {0}")]
    Transport(String),
    #[error("the page is {0}, not text; download it as an asset instead")]
    NotText(String),
    #[error("the file is larger than the {0} byte limit")]
    TooLarge(usize),
}

/// Checks an outbound URL before a tool uses it: http(s) only, and a public host unless the
/// caller explicitly allows loopback (tests do; the product does not).
pub fn ensure_public_url(url: &str, allow_private: bool) -> Result<(), NetError> {
    let target = Target::parse(url)?;
    if !allow_private {
        target.ensure_public()?;
    }
    Ok(())
}

/// Fetches `url` and returns its text. HTML is reduced to readable text.
pub fn fetch(url: &str, options: &FetchOptions) -> Result<Page, NetError> {
    let target = Target::parse(url)?;
    if !options.allow_private {
        target.ensure_public()?;
    }
    let config = ureq::Agent::config_builder().http_status_as_error(false).max_redirects(0).timeout_global(Some(options.timeout)).build();
    let agent = ureq::Agent::new_with_config(config);
    let response = agent
        .get(url)
        .header("Accept", "text/html,application/xhtml+xml,application/json;q=0.9,text/plain;q=0.8,*/*;q=0.1")
        .call()
        .map_err(|e| NetError::Transport(e.to_string()))?;
    let status = response.status().as_u16();
    let content_type = response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let location = response.headers().get("location").and_then(|v| v.to_str().ok()).map(str::to_string);
    if (300..400).contains(&status) {
        // Reported, not followed: the caller fetches the target through the same host checks.
        return Ok(Page { url: url.to_string(), status, content_type, text: String::new(), bytes: 0, truncated: false, redirect: location });
    }
    let mut body = Vec::new();
    let mut reader = response.into_body().into_reader().take((options.max_bytes + 1) as u64);
    reader.read_to_end(&mut body).map_err(|e| NetError::Transport(e.to_string()))?;
    let truncated = body.len() > options.max_bytes;
    body.truncate(options.max_bytes);
    let bytes = body.len();
    let text = if is_text(&content_type) {
        let raw = String::from_utf8_lossy(&body);
        if content_type.contains("html") || raw.trim_start().starts_with('<') { html_to_text(&raw) } else { raw.to_string() }
    } else {
        return Err(NetError::NotText(if content_type.is_empty() { "binary".to_string() } else { content_type }));
    };
    Ok(Page { url: url.to_string(), status, content_type, text, bytes, truncated, redirect: None })
}

/// A fetched binary (an image for `asset_download`). Redirects are reported, not followed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Download {
    pub url: String,
    pub status: u16,
    pub content_type: String,
    pub bytes: Vec<u8>,
    pub redirect: Option<String>,
}

pub fn download(url: &str, options: &FetchOptions, max_bytes: usize) -> Result<Download, NetError> {
    let target = Target::parse(url)?;
    if !options.allow_private {
        target.ensure_public()?;
    }
    let config = ureq::Agent::config_builder().http_status_as_error(false).max_redirects(0).timeout_global(Some(options.timeout)).build();
    let agent = ureq::Agent::new_with_config(config);
    let response = agent.get(url).header("Accept", "image/*,*/*;q=0.5").call().map_err(|e| NetError::Transport(e.to_string()))?;
    let status = response.status().as_u16();
    let content_type = response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let location = response.headers().get("location").and_then(|v| v.to_str().ok()).map(str::to_string);
    if (300..400).contains(&status) {
        return Ok(Download { url: url.to_string(), status, content_type, bytes: Vec::new(), redirect: location });
    }
    if !(200..300).contains(&status) {
        return Err(NetError::Transport(format!("the server answered HTTP {status}")));
    }
    let mut bytes = Vec::new();
    response.into_body().into_reader().take((max_bytes + 1) as u64).read_to_end(&mut bytes).map_err(|e| NetError::Transport(e.to_string()))?;
    if bytes.len() > max_bytes {
        return Err(NetError::TooLarge(max_bytes));
    }
    Ok(Download { url: url.to_string(), status, content_type, bytes, redirect: None })
}

/// Whether the bytes start like a raster image, whatever the server labelled them.
pub fn looks_like_image(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(&[0xff, 0xd8, 0xff])
        || bytes.starts_with(b"GIF87a")
        || bytes.starts_with(b"GIF89a")
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
}

fn is_text(content_type: &str) -> bool {
    content_type.is_empty()
        || content_type.starts_with("text/")
        || content_type.contains("json")
        || content_type.contains("xml")
        || content_type.contains("javascript")
        || content_type.contains("x-www-form-urlencoded")
}

struct Target {
    host: String,
}

impl Target {
    fn parse(url: &str) -> Result<Self, NetError> {
        let (scheme, rest) = url.split_once("://").ok_or(NetError::BadScheme)?;
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return Err(NetError::BadScheme);
        }
        let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        let authority = authority.rsplit('@').next().unwrap_or(authority);
        let host = if let Some(stripped) = authority.strip_prefix('[') {
            stripped.split(']').next().unwrap_or(stripped).to_string()
        } else {
            authority.split(':').next().unwrap_or(authority).to_string()
        };
        if host.is_empty() {
            return Err(NetError::NoHost);
        }
        Ok(Self { host: host.to_ascii_lowercase() })
    }

    fn ensure_public(&self) -> Result<(), NetError> {
        if is_private_name(&self.host) {
            return Err(NetError::PrivateHost);
        }
        // A name can resolve to a private address; resolve and check the addresses too.
        let Ok(addresses) = (self.host.as_str(), 0u16).to_socket_addrs() else {
            // A name that does not resolve now is not necessarily private; the request reports it.
            return Ok(());
        };
        for address in addresses {
            if is_private_ip(address.ip()) {
                return Err(NetError::PrivateHost);
            }
        }
        Ok(())
    }
}

fn is_private_name(host: &str) -> bool {
    host == "localhost"
        || host.ends_with(".localhost")
        || host == "0.0.0.0"
        || host == "::1"
        || host.starts_with("127.")
        || host.starts_with("10.")
        || host.starts_with("192.168.")
        || host.starts_with("169.254.")
        || host.starts_with("172.16.")
        || (16..=31).any(|n| host.starts_with(&format!("172.{n}.")))
        || host.ends_with(".local")
        || host.ends_with(".internal")
}

fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unspecified(),
    }
}

/// Removes scripts, styles and tags and collapses whitespace. Not a full HTML parser: enough to
/// read a page, and it never executes or keeps markup the model would have to parse.
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let lower = html.to_ascii_lowercase();
    let mut i = 0usize;
    while i < html.len() {
        // Skip raw-text elements whole.
        let rest = &lower[i..];
        if rest.starts_with("<script") || rest.starts_with("<style") || rest.starts_with("<noscript") {
            let end_tag = rest.split_once("<script").map(|_| "script").or_else(|| rest.split_once("<style").map(|_| "style")).unwrap_or("noscript");
            let close = format!("</{end_tag}");
            if let Some(end) = rest.find(&close) {
                i += end + close.len();
                if let Some(gt) = html[i..].find('>') {
                    i += gt + 1;
                }
                continue;
            }
        }
        if html.as_bytes().get(i) == Some(&b'<') {
            let Some(gt) = html[i..].find('>') else {
                break;
            };
            // A block tag separates words; an inline one does not glue them either.
            out.push(' ');
            i += gt + 1;
            continue;
        }
        let ch = html[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    let decoded = decode_entities(&out);
    collapse(&decoded)
}

fn decode_entities(text: &str) -> String {
    text.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
}

fn collapse(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            space = true;
            continue;
        }
        if space && !out.is_empty() {
            out.push(' ');
        }
        space = false;
        out.push(ch);
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::net::TcpListener;

    /// Serves one response on a loopback port.
    fn serve_response(response: String) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 4096];
                let _ = stream.read(&mut buffer);
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        port
    }

    /// Serves a body with the right Content-Length.
    fn serve(content_type: &str, body: &str) -> u16 {
        serve_response(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ))
    }

    fn options() -> FetchOptions {
        FetchOptions { allow_private: true, ..FetchOptions::default() }
    }

    #[test]
    fn html_becomes_readable_text() {
        let html =
            "<html><head><style>p{color:red}</style><script>alert('x')</script></head><body><h1>Title</h1><p>Hello &amp; welcome</p></body></html>";
        let text = html_to_text(html);
        assert!(text.contains("Title"));
        assert!(text.contains("Hello & welcome"));
        assert!(!text.contains("alert"));
        assert!(!text.contains("color:red"));
        assert!(!text.contains('<'));
    }

    #[test]
    fn a_private_host_is_refused_unless_allowed() {
        let url = "http://127.0.0.1:1/";
        assert_eq!(fetch(url, &FetchOptions::default()), Err(NetError::PrivateHost));
        // Allowed, the request proceeds and fails on the connection, not on the policy.
        assert!(matches!(fetch(url, &options()), Err(NetError::Transport(_))));
    }

    #[test]
    fn a_non_http_scheme_is_refused() {
        assert_eq!(fetch("ftp://example.com/", &options()), Err(NetError::BadScheme));
        assert_eq!(fetch("file:///etc/passwd", &options()), Err(NetError::BadScheme));
    }

    #[test]
    fn a_page_is_fetched_and_reduced() {
        let port = serve("text/html; charset=utf-8", "<html><body><p>Hello page</p></body></html>");
        let page = fetch(&format!("http://127.0.0.1:{port}/"), &options()).expect("fetch");
        assert_eq!(page.status, 200);
        assert!(page.text.contains("Hello page"), "{}", page.text);
        assert!(!page.truncated);
    }

    #[test]
    fn a_large_page_is_cut_and_marked() {
        let body = format!("<html><body>{}</body></html>", "x".repeat(10_000));
        let port = serve("text/html", &body);
        let page = fetch(&format!("http://127.0.0.1:{port}/"), &FetchOptions { allow_private: true, max_bytes: 1_000, ..FetchOptions::default() })
            .expect("fetch");
        assert!(page.truncated);
        assert_eq!(page.bytes, 1_000);
    }

    #[test]
    fn a_binary_page_is_not_text() {
        let port = serve("image/png", "PNG");
        assert!(matches!(fetch(&format!("http://127.0.0.1:{port}/"), &options()), Err(NetError::NotText(_))));
    }

    #[test]
    fn a_redirect_is_reported_not_followed() {
        let port =
            serve_response("HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string());
        let page = fetch(&format!("http://127.0.0.1:{port}/"), &options()).expect("fetch");
        assert_eq!(page.status, 302);
        assert_eq!(page.redirect.as_deref(), Some("http://127.0.0.1:1/secret"));
        assert!(page.text.is_empty());
    }

    #[test]
    fn a_json_page_is_kept_verbatim() {
        let port = serve("application/json", "{\"ok\":true}");
        let page = fetch(&format!("http://127.0.0.1:{port}/"), &options()).expect("fetch");
        assert_eq!(page.text, "{\"ok\":true}");
    }
}

/// One search result.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub snippet: String,
}

impl SearchHit {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({"title": self.title, "url": self.url, "snippet": self.snippet})
    }
}

/// Searches a SearXNG-compatible endpoint (`GET {base}/search?q=…&format=json`). No provider ships
/// with the app; the user configures a base URL, so search never sends queries to a company we
/// chose for them (R13, R12).
pub fn search(base: &str, query: &str, limit: usize, options: &FetchOptions) -> Result<Vec<SearchHit>, NetError> {
    if query.trim().is_empty() {
        return Ok(Vec::new());
    }
    let target = Target::parse(base)?;
    if !options.allow_private {
        target.ensure_public()?;
    }
    let url = format!("{}/search?q={}&format=json", base.trim_end_matches('/'), encode_component(query));
    let config = ureq::Agent::config_builder().http_status_as_error(false).max_redirects(0).timeout_global(Some(options.timeout)).build();
    let agent = ureq::Agent::new_with_config(config);
    let response = agent.get(&url).header("Accept", "application/json").call().map_err(|e| NetError::Transport(e.to_string()))?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(NetError::Transport(format!("search endpoint answered HTTP {status}")));
    }
    let mut body = Vec::new();
    response
        .into_body()
        .into_reader()
        .take((options.max_bytes.min(4 * 1024 * 1024) + 1) as u64)
        .read_to_end(&mut body)
        .map_err(|e| NetError::Transport(e.to_string()))?;
    let value: serde_json::Value =
        serde_json::from_slice(&body).map_err(|e| NetError::Transport(format!("search endpoint sent invalid JSON: {e}")))?;
    let hits = value
        .get("results")
        .and_then(serde_json::Value::as_array)
        .map(|results| {
            results
                .iter()
                .filter_map(|r| {
                    let title = r.get("title").and_then(serde_json::Value::as_str)?.to_string();
                    let url = r.get("url").and_then(serde_json::Value::as_str)?.to_string();
                    let snippet = r.get("content").and_then(serde_json::Value::as_str).unwrap_or("").to_string();
                    Some(SearchHit { title, url, snippet })
                })
                .take(limit.clamp(1, 20))
                .collect()
        })
        .unwrap_or_default();
    Ok(hits)
}

/// Percent-encodes a query component (`application/x-www-form-urlencoded`, spaces as `+`).
fn encode_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod search_tests {
    use super::*;
    use std::io::Write as _;
    use std::net::TcpListener;

    fn serve_json(body: String) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 4096];
                let _ = stream.read(&mut buffer);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        port
    }

    fn options() -> FetchOptions {
        FetchOptions { allow_private: true, ..FetchOptions::default() }
    }

    #[test]
    fn search_parses_results_and_limits_them() {
        let body = r#"{"results":[{"title":"One","url":"https://a/","content":"first"},{"title":"Two","url":"https://b/","content":"second"},{"title":"Three","url":"https://c/"}]}"#.to_string();
        let port = serve_json(body);
        let hits = search(&format!("http://127.0.0.1:{port}"), "design tips", 2, &options()).expect("search");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].title, "One");
        assert_eq!(hits[0].url, "https://a/");
        assert_eq!(hits[1].snippet, "second");
    }

    #[test]
    fn an_empty_query_searches_nothing() {
        assert!(search("http://127.0.0.1:1", "   ", 5, &options()).expect("search").is_empty());
    }

    #[test]
    fn the_query_is_percent_encoded() {
        assert_eq!(encode_component("a b&c/д"), "a+b%26c%2F%D0%B4");
    }

    #[test]
    fn a_bad_endpoint_is_an_error() {
        assert!(matches!(search("http://127.0.0.1:1", "x", 3, &options()), Err(NetError::Transport(_))));
    }
}
