//! HTTP layer: one cookie-keeping client, login form post, page/binary fetch.

use anyhow::{bail, Context, Result};
use reqwest::blocking::{Client, Response};
use reqwest::cookie::Jar;
use reqwest::StatusCode;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;
use url::Url;

pub const DEFAULT_BASE: &str = "https://www.msweb.jp/msdroot/";
/// Result of a (possibly conditional) file request.
pub enum Fetch {
    NotModified,
    Done {
        bytes: Vec<u8>,
        etag: Option<String>,
        last_modified: Option<String>,
        /// File name the server suggests (Content-Disposition), if any.
        filename: Option<String>,
    },
}

/// `attachment; filename="x.pdf"` or RFC 5987 `filename*=UTF-8''x.pdf`.
fn disposition_name(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    if let Some(idx) = lower.find("filename*=") {
        let rest = &value[idx + "filename*=".len()..];
        let rest = rest.split(';').next().unwrap_or(rest).trim();
        let encoded = rest.splitn(2, "''").nth(1).unwrap_or(rest);
        let decoded = percent_encoding::percent_decode_str(encoded).decode_utf8_lossy().to_string();
        if !decoded.trim().is_empty() {
            return Some(decoded.trim().trim_matches('"').to_string());
        }
    }
    if let Some(idx) = lower.find("filename=") {
        let rest = &value[idx + "filename=".len()..];
        let rest = rest.split(';').next().unwrap_or(rest).trim();
        let unquoted = rest.trim_matches('"').trim_matches('\'');
        if !unquoted.trim().is_empty() {
            return Some(unquoted.trim().to_string());
        }
    }
    None
}

const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36";

#[derive(Clone)]
pub struct Session {
    client: Client,
    pub base: Url,
    pub user: String,
}

fn normalize_base(base: &str) -> Result<Url> {
    let trimmed = base.trim();
    let with_scheme = if trimmed.starts_with("http") { trimmed.to_string() } else { format!("https://{trimmed}") };
    let mut url = Url::parse(&with_scheme).with_context(|| format!("invalid base URL: {base}"))?;
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    Ok(url)
}

/// True when the failure is worth another attempt (dropped connection, timeout).
fn transient(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}").to_lowercase();
    text.contains("timed out")
        || text.contains("timeout")
        || text.contains("connection")
        || text.contains("dns")
        || text.contains("temporarily")
        || text.contains("reset")
        || text.contains("broken pipe")
}

fn retrying<T>(mut call: impl FnMut() -> Result<T>, attempts: usize) -> Result<T> {
    let mut last: Option<anyhow::Error> = None;
    for attempt in 0..attempts {
        match call() {
            Ok(v) => return Ok(v),
            Err(e) => {
                let again = transient(&e) && attempt + 1 < attempts;
                last = Some(e);
                if !again {
                    break;
                }
                std::thread::sleep(Duration::from_millis(500 * (1 << attempt)));
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("request failed")))
}

/// Resolve the host once, with retries and IPv4 first. The system resolver on
/// this class of machine stalls for seconds at a time; pinning the address means
/// the rest of the session never waits on DNS again.
fn resolve_host(host: &str, port: u16) -> Option<SocketAddr> {
    for attempt in 0..10 {
        if let Ok(addrs) = (host, port).to_socket_addrs() {
            let all: Vec<SocketAddr> = addrs.collect();
            if let Some(v4) = all.iter().find(|a| a.is_ipv4()) {
                return Some(*v4);
            }
            if let Some(any) = all.first() {
                return Some(*any);
            }
        }
        if attempt < 9 {
            std::thread::sleep(Duration::from_millis(400));
        }
    }
    None
}

impl Session {
    /// Anonymous client (still keeps cookies, so login can reuse it).
    pub fn anon(base: &str) -> Result<Self> {
        let jar = Arc::new(Jar::default());
        let mut builder = Client::builder()
            .cookie_provider(jar)
            .user_agent(UA)
            .connect_timeout(Duration::from_secs(25))
            .timeout(Duration::from_secs(600))
            .redirect(reqwest::redirect::Policy::limited(10));

        let base = normalize_base(base)?;
        if let Some(host) = base.host_str() {
            let port = base.port_or_known_default().unwrap_or(443);
            if let Some(addr) = resolve_host(host, port) {
                builder = builder.resolve(host, addr);
            }
        }
        let client = builder.build().context("building HTTP client")?;
        Ok(Self { client, base, user: String::new() })
    }

    pub fn resolve(&self, rel: &str) -> Result<Url> {
        self.base.join(rel).with_context(|| format!("bad link: {rel}"))
    }

    /// POST the login form and confirm we landed inside the app.
    pub fn login(base: &str, user: &str, pass: &str, lang: &str) -> Result<Self> {
        let mut sess = Self::anon(base)?;
        let url = sess.resolve("login.php")?;
        let resp = retrying(
            || {
                sess.client
                    .post(url.clone())
                    .header("Referer", url.as_str())
                    .form(&[("userid", user), ("password", pass), ("lang", lang), ("act", "login")])
                    .send()
                    .with_context(|| format!("could not reach the login page ({url})"))
            },
            5,
        )
        .map_err(|e| anyhow::anyhow!("{e:#}\n\nThe site did not answer 5 times in a row. Check the connection and press Sign in again."))?;

        let status = resp.status();
        let body = resp.text().unwrap_or_default();
        if !status.is_success() {
            bail!("login request failed with HTTP {status}");
        }
        // The site re-serves the login form (HTTP 200) when the credentials are wrong.
        if body.to_lowercase().contains("login page") || body.contains("name=\"act\" value=\"login\"") {
            bail!("login rejected: wrong username or password");
        }

        let index_url = sess.resolve("index.php")?;
        let probe = retrying(|| sess.client.get(index_url.clone()).send().context("could not open the main page"), 5)?;
        let landed = probe.url().clone();
        let code = probe.status();
        if code == StatusCode::UNAUTHORIZED {
            bail!("login rejected: wrong username or password");
        }
        if landed.path().contains("login.php") {
            bail!("login rejected: wrong username or password");
        }
        if !code.is_success() {
            bail!("main page returned HTTP {code}");
        }

        sess.user = user.to_string();
        Ok(sess)
    }

    fn get(&self, url: &Url) -> Result<Response> {
        let resp = self.client.get(url.clone()).header("Referer", self.base.as_str()).send()?;
        let landed_login = resp.url().path().contains("login.php");
        let asked_login = url.path().contains("login.php");
        if landed_login && !asked_login {
            bail!("session expired (redirected to login)");
        }
        if !resp.status().is_success() {
            bail!("HTTP {} for {url}", resp.status());
        }
        Ok(resp)
    }

    pub fn text(&self, rel: &str) -> Result<String> {
        let url = self.resolve(rel)?;
        Ok(self.get(&url)?.text().context("decoding page")?)
    }

    pub fn text_at(&self, url: &Url) -> Result<String> {
        Ok(self.get(url)?.text().context("decoding page")?)
    }

    /// Conditional download. A matching ETag / Last-Modified short-circuits to
    /// `NotModified` with no body, so unchanged documents cost one small request.
    pub fn download(&self, url: &Url, etag: Option<&str>, modified: Option<&str>) -> Result<Fetch> {
        let mut req = self.client.get(url.clone()).header("Referer", self.base.as_str());
        if let Some(tag) = etag {
            if !tag.is_empty() {
                req = req.header(reqwest::header::IF_NONE_MATCH, tag);
            }
        }
        if let Some(ts) = modified {
            if !ts.is_empty() {
                req = req.header(reqwest::header::IF_MODIFIED_SINCE, ts);
            }
        }
        let resp = req.send().with_context(|| format!("requesting {url}"))?;

        if resp.status() == StatusCode::NOT_MODIFIED {
            return Ok(Fetch::NotModified);
        }
        let landed_login = resp.url().path().contains("login.php");
        if landed_login && !url.path().contains("login.php") {
            bail!("session expired (redirected to login)");
        }
        if !resp.status().is_success() {
            bail!("HTTP {} for {url}", resp.status());
        }

        let header = |name: reqwest::header::HeaderName| {
            resp.headers().get(name).and_then(|v| v.to_str().ok()).map(|v| v.to_string())
        };
        let etag = header(reqwest::header::ETAG);
        let last_modified = header(reqwest::header::LAST_MODIFIED);
        let filename = header(reqwest::header::CONTENT_DISPOSITION).and_then(|v| disposition_name(&v));
        let bytes = resp.bytes().context("reading file body")?.to_vec();
        Ok(Fetch::Done { bytes, etag, last_modified, filename })
    }
}
