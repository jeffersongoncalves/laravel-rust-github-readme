//! Fetch a GitHub repository README and render it to HTML for Laravel for Rust: conditional
//! (ETag) requests, a check window and a negative cache, relative asset/link rewriting, and
//! HTML helpers (external links, lazy images, scrollable tables).
//!
//! The returned HTML is UNTRUSTED (third-party README). Sanitize it before display.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use laravel::config::{Config, Env};
use laravel::container::Registrar;
use laravel::foundation::ServiceProvider;
use laravel::http::client::PendingRequest;
use pulldown_cmark::{CowStr, Event, Options, Parser, Tag};
use regex::{Captures, Regex};
use serde_json::Value;

const ATTR_VALUE: &str = r#"(?:"([^"]*)"|'([^']*)'|([^\s"'>]+))"#;

/// Package config, read from `GITHUB_README_*` env vars.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubReadmeConfig {
    /// `GITHUB_TOKEN` or `GITHUB_README_TOKEN` (raises the 60/h anonymous limit).
    pub token: Option<String>,
    /// `GITHUB_README_USER_AGENT`, default `laravel-github-readme`.
    pub user_agent: String,
    /// Serve the cached HTML without asking GitHub for this long. `GITHUB_README_CHECK_INTERVAL`
    /// (minutes), default 10.
    pub check_interval: Duration,
    /// Remember a missing README for this long. `GITHUB_README_MISSING_TTL` (minutes), default 1440.
    pub missing_ttl: Duration,
    /// `GITHUB_README_API_URL`, default `https://api.github.com`.
    pub api_url: String,
}

impl Default for GitHubReadmeConfig {
    fn default() -> Self {
        Self {
            token: None,
            user_agent: "laravel-github-readme".into(),
            check_interval: Duration::from_secs(10 * 60),
            missing_ttl: Duration::from_secs(1440 * 60),
            api_url: "https://api.github.com".into(),
        }
    }
}

#[derive(Debug, Clone)]
struct Entry {
    html: Option<String>,
    etag: Option<String>,
    default_branch: Option<String>,
    checked: Instant,
}

/// README fetcher with a per-process cache keyed by repo + ref.
#[derive(Debug, Clone, Default)]
pub struct GitHubReadme {
    config: GitHubReadmeConfig,
    // ponytail: per-process memory cache, lost on restart; move to laravel cache if that matters.
    cache: Arc<Mutex<HashMap<(String, String), Entry>>>,
}

impl GitHubReadme {
    #[must_use]
    pub fn new(config: GitHubReadmeConfig) -> Self {
        Self {
            config,
            cache: Arc::default(),
        }
    }

    fn http(&self, accept: &str) -> PendingRequest {
        let request = PendingRequest::new()
            .base_url(self.config.api_url.trim_end_matches('/'))
            .header("User-Agent", &self.config.user_agent)
            .header("Accept", accept);
        match self.config.token.as_deref().filter(|t| !t.is_empty()) {
            Some(token) => request.token(token),
            None => request,
        }
    }

    fn entry(&self, key: &(String, String)) -> Option<Entry> {
        self.cache.lock().ok()?.get(key).cloned()
    }

    fn store(&self, key: (String, String), entry: Entry) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(key, entry);
        }
    }

    /// README HTML for a GitHub URL (any `github.com/owner/repo...` link), or `None` when the
    /// URL isn't a repo, the README is missing, or GitHub fails with nothing cached.
    pub async fn fetch_html(&self, github_url: &str, r#ref: Option<&str>) -> Option<String> {
        let repo = repo_from_url(github_url)?;
        let key = (repo.clone(), r#ref.unwrap_or("default").to_owned());
        let cached = self.entry(&key);

        if let Some(entry) = &cached {
            let age = entry.checked.elapsed();
            match &entry.html {
                Some(html) if age < self.config.check_interval => return Some(html.clone()),
                None if age < self.config.missing_ttl => return None,
                _ => {}
            }
        }
        self.refresh(&repo, r#ref, key, cached).await
    }

    /// Ask GitHub now, ignoring the check window.
    pub async fn revalidate(&self, repo: &str, r#ref: Option<&str>) -> Option<String> {
        let key = (repo.to_owned(), r#ref.unwrap_or("default").to_owned());
        let cached = self.entry(&key);
        self.refresh(repo, r#ref, key, cached).await
    }

    async fn refresh(
        &self,
        repo: &str,
        r#ref: Option<&str>,
        key: (String, String),
        cached: Option<Entry>,
    ) -> Option<String> {
        let stale = cached.as_ref().and_then(|e| e.html.clone());
        let mut request = self.http("application/vnd.github.raw");
        // Only send If-None-Match with HTML in hand, or a 304 would leave nothing to serve.
        if let Some(etag) = cached
            .as_ref()
            .and_then(|e| e.etag.as_deref())
            .filter(|_| stale.is_some())
        {
            request = request.header("If-None-Match", etag);
        }
        let mut request = request.get(format!("/repos/{repo}/readme"));
        if let Some(r) = r#ref {
            request = request.query([("ref", r)]);
        }
        let response = request.send().await.ok();
        let status = response.as_ref().map_or(0, |r| r.status().as_u16());
        let now = Instant::now();

        match (status, stale) {
            (304, Some(html)) => {
                self.store(
                    key,
                    Entry {
                        checked: now,
                        ..cached.unwrap_or_else(|| empty(now))
                    },
                );
                Some(html)
            }
            (200, _) => {
                let response = response?;
                let etag = response.header("etag").map(str::to_owned);
                let markdown = response.text().into_owned();
                let branch = match r#ref {
                    Some(r) => Some(r.to_owned()),
                    None => match cached.as_ref().and_then(|e| e.default_branch.clone()) {
                        Some(branch) => Some(branch),
                        None => self.default_branch(repo).await,
                    },
                };
                let branch_ref = branch.as_deref();
                let markdown = rewrite_relative_assets(&markdown, repo, branch_ref);
                let html = rewrite_relative_links(&render_markdown(&markdown), repo, branch_ref);
                self.store(
                    key,
                    Entry {
                        html: Some(html.clone()),
                        etag,
                        default_branch: branch,
                        checked: now,
                    },
                );
                Some(html)
            }
            (404, _) => {
                self.store(key, empty(now));
                None
            }
            // Network/API error: serve the stale HTML if any.
            (_, Some(html)) => {
                self.store(
                    key,
                    Entry {
                        checked: now,
                        ..cached.unwrap_or_else(|| empty(now))
                    },
                );
                Some(html)
            }
            _ => None,
        }
    }

    async fn default_branch(&self, repo: &str) -> Option<String> {
        let response = self
            .http("application/vnd.github+json")
            .get(format!("/repos/{repo}"))
            .send()
            .await
            .ok()
            .filter(|r| !r.failed())?;
        let body: Value = response.json().ok()?;
        body["default_branch"].as_str().map(str::to_owned)
    }
}

fn empty(now: Instant) -> Entry {
    Entry {
        html: None,
        etag: None,
        default_branch: None,
        checked: now,
    }
}

/// `owner/repo` from any github.com URL.
#[must_use]
pub fn repo_from_url(url: &str) -> Option<String> {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)github\.com/([^/]+/[^/?#]+)").expect("valid pattern"));
    RE.captures(url)
        .map(|m| m[1].trim_end_matches('/').to_owned())
}

/// Strip leading `./`, `../` and `/` so the path joins the repo-root base URL.
fn strip_relative_prefix(path: &str) -> &str {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:\.{1,2}(?:/|$)|/)+").expect("valid pattern"));
    RE.find(path).map_or(path, |m| &path[m.end()..])
}

fn attr(caps: &Captures<'_>, first: usize) -> String {
    (first..first + 3)
        .filter_map(|i| caps.get(i))
        .map(|m| m.as_str())
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Point relative image sources (markdown and `<img>`) at raw.githubusercontent.com.
#[must_use]
pub fn rewrite_relative_assets(markdown: &str, repo: &str, r#ref: Option<&str>) -> String {
    static MD_IMAGE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(!\[[^\]]*\]\()([^)]+)(\))").expect("valid pattern"));
    static IMG: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(r"(?i)<img\b([^>]*?)\ssrc={ATTR_VALUE}")).expect("valid pattern")
    });
    static ABSOLUTE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^(https?://|//|data:)").expect("valid pattern"));
    static RAW: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)[?&]raw=true\b").expect("valid pattern"));

    let base = format!(
        "https://raw.githubusercontent.com/{repo}/{}/",
        r#ref.unwrap_or("HEAD")
    );
    let rewrite = |src: &str| -> String {
        let src = src.trim();
        if ABSOLUTE.is_match(src) {
            return src.to_owned();
        }
        let clean = RAW.replace_all(src, "");
        format!("{base}{}", strip_relative_prefix(&clean))
    };

    let markdown = MD_IMAGE.replace_all(markdown, |m: &Captures<'_>| {
        format!("{}{}{}", &m[1], rewrite(&m[2]), &m[3])
    });
    IMG.replace_all(&markdown, |m: &Captures<'_>| {
        let src = attr(m, 2);
        let url = rewrite(&src);
        if src.is_empty() || url == src {
            m[0].to_owned()
        } else {
            format!("<img{} src=\"{}\"", &m[1], url.replace('"', "&quot;"))
        }
    })
    .into_owned()
}

/// Point relative `<a href>` URLs at github.com blob URLs.
#[must_use]
pub fn rewrite_relative_links(html: &str, repo: &str, r#ref: Option<&str>) -> String {
    static A: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(r"(?i)<a([^>]*?)\shref={ATTR_VALUE}([^>]*)>")).expect("valid pattern")
    });
    static SKIP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(https?:|//|mailto:|tel:|javascript:|data:|#)").expect("valid pattern")
    });
    let base = format!(
        "https://github.com/{repo}/blob/{}/",
        r#ref.unwrap_or("HEAD")
    );
    A.replace_all(html, |m: &Captures<'_>| {
        let href = attr(m, 2);
        if href.is_empty() || SKIP.is_match(&href) {
            return m[0].to_owned();
        }
        let url = format!("{base}{}", strip_relative_prefix(&href)).replace('"', "&quot;");
        format!("<a{} href=\"{url}\"{}>", &m[1], &m[5])
    })
    .into_owned()
}

/// GitHub-flavoured markdown → HTML. Raw HTML is dropped and unsafe link schemes are blanked.
#[must_use]
pub fn render_markdown(markdown: &str) -> String {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;
    let safe = |url: CowStr<'static>| -> CowStr<'static> {
        let lower = url.trim().to_ascii_lowercase();
        if ["javascript:", "vbscript:", "file:", "data:"]
            .iter()
            .any(|scheme| lower.starts_with(scheme))
        {
            CowStr::Borrowed("")
        } else {
            url
        }
    };
    let events = Parser::new_ext(markdown, options).filter_map(|event| match event {
        Event::Html(_) | Event::InlineHtml(_) => None,
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) => Some(Event::Start(Tag::Link {
            link_type,
            dest_url: safe(dest_url.into_static()),
            title,
            id,
        })),
        other => Some(other),
    });
    let mut html = String::new();
    pulldown_cmark::html::push_html(&mut html, events);
    html
}

/// Add `target="_blank" rel="nofollow noopener"` to off-site absolute links (existing ones kept).
#[must_use]
pub fn mark_external_links(html: &str, self_host: &str) -> String {
    static A: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)<a([^>]*?)\shref="(https?://[^"]+)"([^>]*)>"#).expect("valid pattern")
    });
    static HOST: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^https?://([^/:?#]+)").expect("valid pattern"));
    static TARGET: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\btarget\s*=").expect("valid pattern"));
    static REL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\brel\s*=").expect("valid pattern"));
    let self_host = self_host.trim().to_lowercase();
    A.replace_all(html, |m: &Captures<'_>| {
        let host = HOST
            .captures(&m[2])
            .map(|h| h[1].to_lowercase())
            .unwrap_or_default();
        if host.is_empty() || host == self_host {
            return m[0].to_owned();
        }
        let attrs = format!("{}{}", &m[1], &m[3]);
        let mut extras = String::new();
        if !TARGET.is_match(&attrs) {
            extras.push_str(r#" target="_blank""#);
        }
        if !REL.is_match(&attrs) {
            extras.push_str(r#" rel="nofollow noopener""#);
        }
        if extras.is_empty() {
            m[0].to_owned()
        } else {
            format!("<a{} href=\"{}\"{}{extras}>", &m[1], &m[2], &m[3])
        }
    })
    .into_owned()
}

/// `decoding="async"` on every image, `loading="lazy"` on all but the first (the LCP banner).
#[must_use]
pub fn lazyload_images(html: &str) -> String {
    static IMG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<img\b([^>]*?)>").expect("valid pattern"));
    static DECODING: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\bdecoding\s*=").expect("valid pattern"));
    static LOADING: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\bloading\s*=").expect("valid pattern"));
    let mut index = 0;
    IMG.replace_all(html, |m: &Captures<'_>| {
        let attrs = drop_self_closing(&m[1]);
        let first = index == 0;
        index += 1;
        let mut extras = String::new();
        if !DECODING.is_match(attrs) {
            extras.push_str(r#" decoding="async""#);
        }
        if !first && !LOADING.is_match(attrs) {
            extras.push_str(r#" loading="lazy""#);
        }
        if extras.is_empty() {
            m[0].to_owned()
        } else {
            format!("<img{attrs}{extras}>")
        }
    })
    .into_owned()
}

/// Drop a self-closing slash after whitespace/quote; an unquoted `src=x/` keeps its own.
fn drop_self_closing(attrs: &str) -> &str {
    let trimmed = attrs.trim_end();
    match trimmed.strip_suffix('/') {
        Some(rest) if rest.is_empty() || rest.ends_with(char::is_whitespace) => rest.trim_end(),
        Some(rest) if rest.ends_with(['"', '\'']) => rest,
        _ => trimmed,
    }
}

/// Wrap each `<table>` in `<div class="md-table-scroll">`.
#[must_use]
pub fn wrap_tables(html: &str) -> String {
    static TABLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<table\b[^>]*>.*?</table>").expect("valid pattern"));
    TABLE
        .replace_all(html, r#"<div class="md-table-scroll">$0</div>"#)
        .into_owned()
}

/// Reads `GITHUB_README_*` env vars and registers a shared [`GitHubReadme`].
pub struct GitHubReadmeServiceProvider;

impl ServiceProvider for GitHubReadmeServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        let defaults = GitHubReadmeConfig::default();
        let minutes = |key: &str, default: Duration| {
            env.get::<u64>(key)
                .map_or(default, |m| Duration::from_secs(m * 60))
        };
        config.set(GitHubReadmeConfig {
            token: env
                .get::<String>("GITHUB_TOKEN")
                .or_else(|| env.get("GITHUB_README_TOKEN"))
                .filter(|t| !t.is_empty()),
            user_agent: env
                .get("GITHUB_README_USER_AGENT")
                .unwrap_or(defaults.user_agent),
            check_interval: minutes("GITHUB_README_CHECK_INTERVAL", defaults.check_interval),
            missing_ttl: minutes("GITHUB_README_MISSING_TTL", defaults.missing_ttl),
            api_url: env.get("GITHUB_README_API_URL").unwrap_or(defaults.api_url),
        });
    }

    fn register(&self, app: &mut Registrar) {
        let config = app.config().section::<GitHubReadmeConfig>().clone();
        app.instance(GitHubReadme::new(config));
    }
}
