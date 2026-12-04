//! GitHub release feeds (`github.com/{owner}/{repo}/releases.atom`), shown the
//! way github.com/{owner}/{repo}/releases shows them: published releases,
//! prereleases included, drafts never.
//!
//! The atom document lists every *tag*, and nothing in it tells a tag without
//! a release from a release named after its tag. So the releases come from the
//! REST API (`GET /repos/{owner}/{repo}/releases`, HTML bodies), and each one
//! becomes an article with exactly the guid its atom entry has
//! (`tag:github.com,2008:Repository/{repo id}/{tag}`). Nothing an earlier atom
//! fetch stored is duplicated.
//!
//! Rate limits. Without a token GitHub allows 60 API requests an hour per IP
//! address, and a 304 answer to a conditional request still counts against
//! that (it is only free with a token). The atom document, which github.com
//! serves with a stable ETag and no such limit, is therefore fetched first and
//! used to detect changes. The API is asked only in three cases: the entries
//! changed since its last answer, the one-time cleanup below is pending, or
//! a couple of days have passed (a safety net, offset per feed so the feeds
//! don't all come due together). Requests are conditional (ETag), at most two
//! are in flight, and every answer's `X-RateLimit-Remaining`/`-Reset` is
//! recorded in `settings`, shared by the app and the CLI. Below a small
//! reserve, or after a 403/429 rate-limit answer, nothing is sent until the
//! window resets. Meanwhile the atom entries are still ingested, but only those
//! whose tag the API already confirmed as a release
//! (`fork_github_release_tags`). Every other entry waits for the next API
//! answer, so a bare tag never shows up.
//!
//! An optional token ([`TOKEN_SETTING`], Settings → Network, empty by default)
//! raises the limit to 5,000 an hour. It is sent only to [`API_BASE`].
//!
//! One-time cleanup. The first time the API answers for a feed, stored entries
//! whose tag is not a release are deleted, unless the user starred them, saved
//! them for later, highlighted or tagged them. "Not a release" has to be told
//! apart from "an older release", so the listing is paged (100 per page) until
//! every stored tag has turned up or the list ends. The deletions are not
//! tombstoned: if such a tag gets a release later, it shows up.

use crate::db::{self, NewArticle};
use crate::error::AppResult;
use crate::ingestion::{fetch, parse};
use crate::models::{Rule, SourceType};
use crate::sanitize;
use chrono::{DateTime, NaiveDateTime, Utc};
use reqwest::header::{HeaderMap, ACCEPT, ETAG, IF_NONE_MATCH, LINK, RETRY_AFTER};
use reqwest::StatusCode;
use rusqlite::{params, Connection};
use serde::Deserialize;
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{Mutex, Semaphore};

/// Where release lists come from; the token is only ever sent here.
pub const API_BASE: &str = "https://api.github.com";
/// Setting holding the optional GitHub token (missing or empty: none).
pub const TOKEN_SETTING: &str = "fork_github_token";
const RATE_REMAINING: &str = "fork_github_rate_remaining";
const RATE_RESET: &str = "fork_github_rate_reset";
const RATE_AUTHED: &str = "fork_github_rate_authed";

/// Release notes rendered as HTML (`body_html`), for the articles.
const ACCEPT_HTML: &str = "application/vnd.github.html+json";
/// Plain answers (notes as markdown, not rendered), for paging through tags.
const ACCEPT_JSON: &str = "application/vnd.github+json";
const API_VERSION: &str = "2022-11-28";
/// Releases a listing turns into articles (the API's newest first).
const LIST_PER_PAGE: usize = 30;
/// GitHub renders the notes of a whole page within about ten seconds or
/// answers 502. Repositories with very long notes (stablyai/orca: 1.3 MB of
/// markdown for 30 releases) only fit this many; such a feed keeps using it.
const SMALL_PAGE: usize = 10;
/// Page size while the cleanup looks for every stored tag (plain answers).
const SCAN_PER_PAGE: usize = 100;
/// Most cleanup pages fetched for one feed in one refresh (10,000 releases).
const MAX_SCAN_PAGES: u32 = 100;
/// Requests left unused in each rate-limit window, so other GitHub clients on
/// the same address (or the next manual refresh) are not starved.
const RESERVE_ANONYMOUS: i64 = 5;
const RESERVE_TOKEN: i64 = 100;
/// API requests in flight at once; GitHub's secondary limits punish bursts.
const API_CONCURRENCY: usize = 2;
/// Ask the API again this long after its last answer even if the atom entries
/// look unchanged (a release added to an old tag that the atom document's ten
/// newest tags don't include), plus up to a day's offset per feed.
const RESYNC_AFTER_SECS: i64 = 2 * 86_400;

fn unix_now() -> i64 {
    Utc::now().timestamp()
}

// ─────────────────────────── feeds and tags ───────────────────────────

/// The repository a releases feed belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repo {
    pub owner: String,
    pub name: String,
}

impl Repo {
    fn path(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

fn is_name(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The repository whose releases `feed_url` lists, when it is a github.com
/// `/{owner}/{repo}/releases.atom` feed.
pub fn releases_repo(feed_url: &str) -> Option<Repo> {
    let url = url::Url::parse(feed_url.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if host != "github.com" && host != "www.github.com" {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        [owner, name, file]
            if file.eq_ignore_ascii_case("releases.atom") && is_name(owner) && is_name(name) =>
        {
            Some(Repo {
                owner: (*owner).to_string(),
                name: (*name).to_string(),
            })
        }
        _ => None,
    }
}

const GUID_PREFIX: &str = "tag:github.com,2008:Repository/";

/// `(repository id, tag)` from a GitHub atom entry id.
fn split_guid(guid: &str) -> Option<(i64, &str)> {
    let (id, tag) = guid.strip_prefix(GUID_PREFIX)?.split_once('/')?;
    let id = id.parse().ok()?;
    (!tag.is_empty()).then_some((id, tag))
}

/// The guid GitHub's atom document gives the entry for `tag`.
fn release_guid(repo_id: i64, tag: &str) -> String {
    format!("{GUID_PREFIX}{repo_id}/{tag}")
}

fn percent_decode(s: &str) -> String {
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The tag a stored or fetched entry stands for: from its GitHub atom id, or
/// else from a `…/releases/tag/{tag}` link.
pub fn article_tag(guid: &str, url: Option<&str>) -> Option<String> {
    if let Some((_, tag)) = split_guid(guid) {
        return Some(tag.to_string());
    }
    let (_, rest) = url?.split_once("/releases/tag/")?;
    let tag = percent_decode(rest.split(['?', '#']).next().unwrap_or(""));
    (!tag.is_empty()).then_some(tag)
}

/// `owner/name` as GitHub names the repository now, from a release page
/// address (the API follows renames, and its links use the current name).
fn repo_path_of(html_url: &str) -> Option<String> {
    let url = url::Url::parse(html_url).ok()?;
    if url.host_str() != Some("github.com") {
        return None;
    }
    let mut segments = url.path_segments()?;
    let (owner, name) = (segments.next()?, segments.next()?);
    (segments.next() == Some("releases") && is_name(owner) && is_name(name))
        .then(|| format!("{owner}/{name}"))
}

// ─────────────────────────── releases ───────────────────────────

/// One entry of `GET /repos/{owner}/{repo}/releases`.
#[derive(Clone, Debug, Deserialize)]
pub struct Release {
    pub tag_name: String,
    #[serde(default)]
    pub name: Option<String>,
    pub html_url: String,
    #[serde(default)]
    pub body_html: Option<String>,
    #[serde(default)]
    pub author: Option<Author>,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Author {
    pub login: String,
}

/// The article for a release, or `None` for a draft (never shown). A
/// prerelease is a release like any other. Title: the release name, or its tag
/// when unnamed; link: the release page; body: GitHub's rendered notes.
pub fn release_article(release: &Release, repo_id: i64) -> Option<NewArticle> {
    if release.draft || release.tag_name.is_empty() {
        return None;
    }
    let title = release
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or(&release.tag_name)
        .to_string();
    let raw = release.body_html.as_deref().unwrap_or("");
    let content_html =
        (!raw.trim().is_empty()).then(|| sanitize::sanitize(raw, Some(&release.html_url)));
    let image_url = content_html.as_deref().and_then(sanitize::first_image);
    let published_at = release
        .published_at
        .as_deref()
        .or(release.created_at.as_deref())
        .and_then(|d| DateTime::parse_from_rfc3339(d).ok())
        .map(|d| parse::clamp_publish_date(d.with_timezone(&Utc)).to_rfc3339());
    Some(NewArticle {
        guid: release_guid(repo_id, &release.tag_name),
        url: Some(release.html_url.clone()),
        title,
        author: release.author.as_ref().map(|a| a.login.clone()),
        summary: None,
        content_html,
        body_text: sanitize::html_to_text(raw),
        image_url,
        published_at,
        enclosures: Vec::new(),
        comments_url: None,
    })
}

fn published(article: &NewArticle) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(article.published_at.as_deref()?)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

// ─────────────────────────── rate limit ───────────────────────────

/// What is left of the current rate-limit window, as GitHub last reported it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RateBudget {
    authed: bool,
    /// Requests left in the window (`None`: unknown, e.g. a new window).
    remaining: Option<i64>,
    /// When the window resets (unix seconds).
    reset: i64,
    changed: bool,
}

impl RateBudget {
    pub fn new(authed: bool) -> Self {
        Self {
            authed,
            remaining: None,
            reset: 0,
            changed: false,
        }
    }

    /// The state an earlier refresh left. Ignored when it was recorded under
    /// the other kind of limit (a token was added or removed since).
    pub fn load(conn: &Connection, authed: bool) -> Self {
        let mut budget = Self::new(authed);
        if db::setting_flag(conn, RATE_AUTHED, false) == authed {
            budget.remaining = db::get_setting(conn, RATE_REMAINING)
                .ok()
                .flatten()
                .and_then(|v| v.parse().ok());
            budget.reset = db::setting_parsed(conn, RATE_RESET, 0);
        }
        budget
    }

    fn store(&mut self, conn: &Connection) -> AppResult<()> {
        if !self.changed {
            return Ok(());
        }
        db::set_setting(conn, RATE_AUTHED, if self.authed { "1" } else { "0" })?;
        let remaining = self.remaining.map(|r| r.to_string()).unwrap_or_default();
        db::set_setting(conn, RATE_REMAINING, &remaining)?;
        db::set_setting(conn, RATE_RESET, &self.reset.to_string())?;
        self.changed = false;
        Ok(())
    }

    fn reserve(&self) -> i64 {
        if self.authed {
            RESERVE_TOKEN
        } else {
            RESERVE_ANONYMOUS
        }
    }

    /// Requests that may still be made (`None`: unknown, so allowed).
    fn available(&mut self, now: i64) -> Option<i64> {
        if now >= self.reset {
            // A new window: unknown until the next answer reports it.
            self.remaining = None;
        }
        self.remaining.map(|r| r - self.reserve())
    }

    /// Claim one request; `false` while this window's allowance is spent.
    pub fn try_take(&mut self, now: i64) -> bool {
        match self.available(now) {
            Some(left) if left <= 0 => false,
            _ => {
                if let Some(r) = self.remaining.as_mut() {
                    *r -= 1;
                }
                true
            }
        }
    }

    /// Whether `n` more requests fit in this window.
    pub fn can_afford(&mut self, n: i64, now: i64) -> bool {
        self.available(now).is_none_or(|left| left >= n)
    }

    /// When requests may resume, while none may be made.
    pub fn blocked_until(&mut self, now: i64) -> Option<i64> {
        matches!(self.available(now), Some(left) if left <= 0).then_some(self.reset)
    }

    fn observe(&mut self, remaining: Option<i64>, reset: Option<i64>) {
        if remaining.is_some() || reset.is_some() {
            self.changed = true;
        }
        if let Some(r) = remaining {
            self.remaining = Some(r);
        }
        if let Some(t) = reset {
            self.reset = t;
        }
    }

    fn exhaust(&mut self, until: i64) {
        self.remaining = Some(0);
        self.reset = until;
        self.changed = true;
    }
}

// ─────────────────────────── API client ───────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
enum ApiError {
    /// This window's budget is spent; not even asked.
    Budget,
    /// GitHub answered with a rate-limit error; nothing until `until`.
    RateLimited {
        until: i64,
    },
    Status(u16),
    Network(String),
}

impl ApiError {
    /// A limit, not a fault: the feed waits for a later refresh.
    fn waits(&self) -> bool {
        matches!(self, Self::Budget | Self::RateLimited { .. })
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Budget => write!(f, "request budget for this hour is used up"),
            Self::RateLimited { until } => write!(f, "rate-limited until {until} (unix time)"),
            Self::Status(401) => write!(f, "401 Unauthorized (check the GitHub token in Settings)"),
            Self::Status(404) => write!(f, "404 Not Found (repository missing or private)"),
            Self::Status(code) => write!(f, "HTTP {code}"),
            Self::Network(e) => write!(f, "{e}"),
        }
    }
}

enum Answer {
    NotModified,
    Body {
        bytes: Vec<u8>,
        etag: Option<String>,
        link: Option<String>,
    },
}

struct Page {
    releases: Vec<Release>,
    etag: Option<String>,
    next: Option<String>,
    last: Option<u32>,
}

fn header_text(headers: &HeaderMap, name: impl reqwest::header::AsHeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

fn header_num(headers: &HeaderMap, name: &str) -> Option<i64> {
    header_text(headers, name)?.trim().parse().ok()
}

/// The target of the `rel` link in a `Link` header.
fn link_target(link: &str, rel: &str) -> Option<String> {
    link.split(',').find_map(|part| {
        let mut pieces = part.split(';');
        let url = pieces.next()?.trim().strip_prefix('<')?.strip_suffix('>')?;
        let is_rel = pieces.any(|p| {
            p.trim()
                .strip_prefix("rel=")
                .is_some_and(|v| v.trim_matches('"').split_whitespace().any(|r| r == rel))
        });
        is_rel.then(|| url.to_string())
    })
}

/// `s` as one URL path segment: everything but unreserved characters
/// percent-encoded, so a tag like `release-publish/abc` or `@scope/pkg@1.0`
/// stays one segment.
fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn page_number(url: &str) -> Option<u32> {
    url::Url::parse(url)
        .ok()?
        .query_pairs()
        .find(|(k, _)| k == "page")
        .and_then(|(_, v)| v.parse().ok())
}

/// The GitHub REST API as one refresh uses it: the optional token, the shared
/// rate-limit budget and the cap on requests in flight.
pub struct Api {
    client: reqwest::Client,
    base: String,
    token: Option<String>,
    budget: std::sync::Mutex<RateBudget>,
    gate: Semaphore,
    calls: AtomicUsize,
}

impl Api {
    pub fn new(
        client: reqwest::Client,
        base: &str,
        token: Option<String>,
        budget: RateBudget,
    ) -> Self {
        Self {
            client,
            base: base.trim_end_matches('/').to_string(),
            token,
            budget: std::sync::Mutex::new(budget),
            gate: Semaphore::new(API_CONCURRENCY),
            calls: AtomicUsize::new(0),
        }
    }

    /// The API as configured: the user's token, if any, and the budget the
    /// last refresh recorded.
    pub fn from_settings(conn: &Connection, client: reqwest::Client) -> Self {
        let token = db::get_setting(conn, TOKEN_SETTING)
            .ok()
            .flatten()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        let budget = RateBudget::load(conn, token.is_some());
        Self::new(client, API_BASE, token, budget)
    }

    /// Record the rate-limit state for the next refresh (and the CLI).
    pub fn save(&self, conn: &Connection) -> AppResult<()> {
        self.budget().store(conn)
    }

    /// API requests sent so far.
    pub fn requests(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }

    /// When requests may resume, while the budget is spent.
    pub fn blocked_until(&self) -> Option<i64> {
        self.budget().blocked_until(unix_now())
    }

    fn budget(&self) -> std::sync::MutexGuard<'_, RateBudget> {
        self.budget.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn can_afford(&self, n: i64) -> bool {
        self.budget().can_afford(n, unix_now())
    }

    /// Whether `url` is on the API host, the only place the token may go.
    fn owns(&self, url: &str) -> bool {
        url.strip_prefix(self.base.as_str())
            .is_some_and(|rest| rest.starts_with('/'))
    }

    async fn get(&self, url: &str, accept: &str, etag: Option<&str>) -> Result<Answer, ApiError> {
        if !self.budget().try_take(unix_now()) {
            return Err(ApiError::Budget);
        }
        let _permit = self
            .gate
            .acquire()
            .await
            .map_err(|e| ApiError::Network(e.to_string()))?;
        self.calls.fetch_add(1, Ordering::Relaxed);
        let mut req = self
            .client
            .get(url)
            .header(ACCEPT, accept)
            .header("X-GitHub-Api-Version", API_VERSION);
        if let Some(token) = self.token.as_deref().filter(|_| self.owns(url)) {
            req = req.bearer_auth(token);
        }
        if let Some(tag) = etag {
            req = req.header(IF_NONE_MATCH, tag);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| ApiError::Network(e.to_string()))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let remaining = header_num(&headers, "x-ratelimit-remaining");
        let reset = header_num(&headers, "x-ratelimit-reset");
        self.budget().observe(remaining, reset);
        match status {
            StatusCode::NOT_MODIFIED => return Ok(Answer::NotModified),
            StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS => {
                let now = unix_now();
                let retry_after = header_num(&headers, RETRY_AFTER.as_str());
                let message = resp.text().await.unwrap_or_default().to_ascii_lowercase();
                let limited = status == StatusCode::TOO_MANY_REQUESTS
                    || remaining == Some(0)
                    || retry_after.is_some()
                    || message.contains("rate limit");
                if limited {
                    let until = retry_after
                        .map(|secs| now + secs)
                        .or(reset.filter(|r| *r > now))
                        .unwrap_or(now + 60);
                    self.budget().exhaust(until);
                    return Err(ApiError::RateLimited { until });
                }
                return Err(ApiError::Status(status.as_u16()));
            }
            s if !s.is_success() => return Err(ApiError::Status(s.as_u16())),
            _ => {}
        }
        let etag = header_text(&headers, ETAG);
        let link = header_text(&headers, LINK);
        let bytes = fetch::read_capped(resp)
            .await
            .map_err(|e| ApiError::Network(e.to_string()))?;
        Ok(Answer::Body { bytes, etag, link })
    }

    /// One page of a release listing; `None` when unchanged (304).
    async fn list(
        &self,
        url: &str,
        accept: &str,
        etag: Option<&str>,
    ) -> Result<Option<Page>, ApiError> {
        match self.get(url, accept, etag).await? {
            Answer::NotModified => Ok(None),
            Answer::Body { bytes, etag, link } => {
                let releases: Vec<Release> = serde_json::from_slice(&bytes)
                    .map_err(|e| ApiError::Network(format!("unexpected answer: {e}")))?;
                let next = link.as_deref().and_then(|l| link_target(l, "next"));
                let last = link
                    .as_deref()
                    .and_then(|l| link_target(l, "last"))
                    .and_then(|u| page_number(&u));
                Ok(Some(Page {
                    releases,
                    etag,
                    next,
                    last,
                }))
            }
        }
    }

    /// Whether `tag` has a published release. GitHub answers 404 for a tag
    /// with no release (and for a draft the caller may not see); a draft it
    /// does show is not a release either.
    async fn has_release(&self, path: &str, tag: &str) -> Result<bool, ApiError> {
        let url = format!(
            "{}/repos/{path}/releases/tags/{}",
            self.base,
            encode_segment(tag)
        );
        match self.get(&url, ACCEPT_JSON, None).await {
            Ok(Answer::Body { bytes, .. }) => serde_json::from_slice::<Release>(&bytes)
                .map(|r| !r.draft)
                .map_err(|e| ApiError::Network(format!("unexpected answer: {e}"))),
            Ok(Answer::NotModified) => Err(ApiError::Status(304)),
            Err(ApiError::Status(404)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The repository's numeric id (part of every entry's guid). Only needed
    /// when the atom document had no entry to read it from.
    async fn repo_id(&self, path: &str) -> Result<i64, ApiError> {
        #[derive(Deserialize)]
        struct Info {
            id: i64,
        }
        let url = format!("{}/repos/{path}", self.base);
        match self.get(&url, ACCEPT_JSON, None).await? {
            Answer::Body { bytes, .. } => serde_json::from_slice::<Info>(&bytes)
                .map(|i| i.id)
                .map_err(|e| ApiError::Network(format!("unexpected answer: {e}"))),
            Answer::NotModified => Err(ApiError::Status(304)),
        }
    }
}

// ─────────────────────────── per-feed state ───────────────────────────

/// What the database knows about one release feed before a sync.
#[derive(Clone, Debug, Default)]
pub struct FeedState {
    repo_path: Option<String>,
    repo_id: Option<i64>,
    api_etag: Option<String>,
    atom_sig: Option<String>,
    synced_at: Option<i64>,
    cleaned: bool,
    /// Listing page size, when this feed needs a smaller one.
    page_size: Option<usize>,
    /// Tags the API has confirmed as releases.
    known: HashSet<String>,
    /// While the cleanup is pending: tags of stored entries it would remove
    /// if they turn out not to be releases.
    unconfirmed: HashSet<String>,
    /// Before the API's first answer for a feed that was already being read:
    /// the date of its oldest stored entry. Releases older than that were
    /// never news in this feed, so they go in already read.
    history_before: Option<DateTime<Utc>>,
}

fn sqlite_time(s: &str) -> Option<DateTime<Utc>> {
    NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
        .map(|t| t.and_utc())
        .ok()
        .or_else(|| {
            DateTime::parse_from_rfc3339(s)
                .ok()
                .map(|t| t.with_timezone(&Utc))
        })
}

pub fn load_state(conn: &Connection, feed_id: i64) -> AppResult<FeedState> {
    let mut state = conn.query_row(
        "SELECT fork_gh_repo, fork_gh_repo_id, fork_gh_etag, fork_gh_atom_sig,
                fork_gh_synced_at, fork_gh_cleaned_at, last_fetched_at, fork_gh_page_size
         FROM feeds WHERE id = ?1",
        params![feed_id],
        |r| {
            Ok(FeedState {
                repo_path: r.get(0)?,
                repo_id: r.get(1)?,
                api_etag: r.get(2)?,
                atom_sig: r.get(3)?,
                synced_at: r.get(4)?,
                cleaned: r.get::<_, Option<i64>>(5)?.is_some(),
                history_before: r
                    .get::<_, Option<String>>(6)?
                    .as_deref()
                    .and_then(sqlite_time),
                page_size: r
                    .get::<_, Option<i64>>(7)?
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| (1..=LIST_PER_PAGE).contains(n)),
                ..FeedState::default()
            })
        },
    )?;
    // `history_before` holds the last fetch so far; it only matters until the
    // API first answers, and then it is the oldest stored entry, if any.
    if state.synced_at.is_some() {
        state.history_before = None;
    } else if state.history_before.is_some() {
        let oldest: Option<String> = conn.query_row(
            "SELECT MIN(datetime(COALESCE(published_at, fetched_at))) FROM articles WHERE feed_id = ?1",
            params![feed_id],
            |r| r.get(0),
        )?;
        if let Some(oldest) = oldest.as_deref().and_then(sqlite_time) {
            state.history_before = Some(oldest);
        }
    }
    state.known = known_tags(conn, feed_id)?;
    if !state.cleaned {
        state.unconfirmed = cleanup_candidates(conn, feed_id)?
            .into_iter()
            .map(|(_, tag)| tag)
            .filter(|tag| !state.known.contains(tag))
            .collect();
    }
    Ok(state)
}

/// The tags the API has confirmed as releases for a feed.
pub fn known_tags(conn: &Connection, feed_id: i64) -> AppResult<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT tag FROM fork_github_release_tags WHERE feed_id = ?1")?;
    let tags = stmt
        .query_map(params![feed_id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(tags)
}

fn remember_tags(conn: &Connection, feed_id: i64, tags: &[String]) -> AppResult<()> {
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare(
            "INSERT OR IGNORE INTO fork_github_release_tags(feed_id, tag) VALUES (?1, ?2)",
        )?;
        for tag in tags {
            stmt.execute(params![feed_id, tag])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// `(article id, tag)` for each stored entry the cleanup may remove: every
/// one the user has not kept (starred, saved for later, highlighted, tagged).
fn cleanup_candidates(conn: &Connection, feed_id: i64) -> AppResult<Vec<(i64, String)>> {
    let mut stmt = conn.prepare(
        "SELECT id, guid, url FROM articles a
         WHERE feed_id = ?1 AND is_starred = 0 AND read_later = 0
           AND NOT EXISTS (SELECT 1 FROM highlights h WHERE h.article_id = a.id)
           AND NOT EXISTS (SELECT 1 FROM article_tags t WHERE t.article_id = a.id)",
    )?;
    let rows = stmt
        .query_map(params![feed_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, guid, url)| article_tag(&guid, url.as_deref()).map(|tag| (id, tag)))
        .collect())
}

/// Delete a feed's entries for the `bare` tags (tags without a release),
/// except those the user kept. Returns how many were deleted.
pub fn remove_tag_entries(
    conn: &Connection,
    feed_id: i64,
    bare: &HashSet<String>,
) -> AppResult<usize> {
    let doomed: Vec<i64> = cleanup_candidates(conn, feed_id)?
        .into_iter()
        .filter(|(_, tag)| bare.contains(tag))
        .map(|(id, _)| id)
        .collect();
    let tx = conn.unchecked_transaction()?;
    for id in &doomed {
        tx.execute("DELETE FROM articles WHERE id = ?1", params![id])?;
    }
    tx.commit()?;
    Ok(doomed.len())
}

fn mark_read(conn: &Connection, feed_id: i64, guid: &str) -> AppResult<()> {
    conn.execute(
        "UPDATE articles SET is_read = 1 WHERE feed_id = ?1 AND guid = ?2",
        params![feed_id, guid],
    )?;
    Ok(())
}

/// A fingerprint of the atom entries (id, title, date). It changes when a tag
/// is added or removed or a release is published or edited, but not with
/// per-request details in the bodies, such as signed image addresses.
fn atom_signature(entries: &[NewArticle]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for entry in entries {
        let date = entry.published_at.as_deref().unwrap_or("");
        for part in [entry.guid.as_str(), entry.title.as_str(), date] {
            for byte in part.bytes().chain([0x1f]) {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0100_0000_01b3);
            }
        }
    }
    format!("{hash:016x}")
}

fn resync_after(feed_id: i64) -> i64 {
    RESYNC_AFTER_SECS + feed_id.rem_euclid(24) * 3600
}

// ─────────────────────────── sync ───────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
enum ApiStatus {
    /// The atom entries had not changed, so the API was not asked.
    NotNeeded,
    /// The API answered (a listing, or a 304 for an unchanged one).
    Answered,
    /// Rate-limited or out of budget: asked again on a later refresh.
    Waiting,
    Failed(String),
}

enum AtomFetch {
    NotModified,
    Fetched {
        parsed: parse::ParsedFeed,
        etag: Option<String>,
        last_modified: Option<String>,
    },
    Failed(String),
}

/// What one sync of a release feed fetched, for [`apply`] to store.
pub struct Synced {
    atom: AtomFetch,
    api: ApiStatus,
    /// Articles to store, each with whether it goes in already read.
    articles: Vec<(NewArticle, bool)>,
    /// Tags the API confirmed as releases.
    learned: Vec<String>,
    /// Stored tags confirmed not to be releases: set once the cleanup has
    /// seen enough of the listing to be sure.
    bare: Option<HashSet<String>>,
    repo_id: Option<i64>,
    repo_path: Option<String>,
    api_etag: Option<String>,
    atom_sig: Option<String>,
    page_size: Option<usize>,
}

#[derive(Default)]
struct Listing {
    /// Non-draft releases, newest first, at most one listing page.
    releases: Vec<Release>,
    learned: Vec<String>,
    bare: Option<HashSet<String>>,
    etag: Option<String>,
    repo_id: Option<i64>,
    repo_path: Option<String>,
    /// The listing page size this feed needs, when not the default.
    page_size: Option<usize>,
}

/// The newest releases with their notes as HTML; `None` when unchanged (304).
/// When GitHub runs out of time rendering a page (5xx), asks once more for
/// `SMALL_PAGE` releases and reports the size that worked.
async fn latest(
    api: &Api,
    path: &str,
    per_page: usize,
    etag: Option<&str>,
) -> Result<(Option<Page>, usize), ApiError> {
    let url = |n: usize| format!("{}/repos/{path}/releases?per_page={n}", api.base);
    match api.list(&url(per_page), ACCEPT_HTML, etag).await {
        Err(ApiError::Status(code)) if code >= 500 && per_page > SMALL_PAGE => {
            log::info!(
                "github: {path}: HTTP {code} for {per_page} releases, asking for {SMALL_PAGE}"
            );
            let page = api.list(&url(SMALL_PAGE), ACCEPT_HTML, None).await?;
            Ok((page, SMALL_PAGE))
        }
        answer => answer.map(|page| (page, per_page)),
    }
}

/// Where the listing page left off, for the cleanup's check.
struct ListingEnd {
    /// Whether the listing has more pages.
    more: bool,
    /// Its last page number, from the `Link` header.
    last: Option<u32>,
    per_page: usize,
}

/// The cleanup's check: which `unconfirmed` tags are not releases. `found`
/// holds the release tags seen so far (the listing). Tags still missing are
/// settled the cheaper way: one request each (`/releases/tags/{tag}`, 404
/// for a bare tag) when there are no more of them than pages left to read,
/// otherwise by paging through the plain release list (100 per page, notes
/// not rendered) until all have turned up or the list ends. GitHub serves
/// only the first 1000 releases of a list (422 after that); paging that hits
/// that cap checks the rest one by one. Returns the tags with no release,
/// or `None` when it had to stop early (budget, a failed request) and
/// nothing may be removed yet.
async fn scan(
    api: &Api,
    path: &str,
    unconfirmed: &HashSet<String>,
    found: &mut HashSet<String>,
    end: ListingEnd,
) -> Option<HashSet<String>> {
    let missing = |found: &HashSet<String>| -> HashSet<String> {
        unconfirmed
            .iter()
            .filter(|tag| !found.contains(*tag))
            .cloned()
            .collect()
    };
    if !end.more {
        return Some(missing(found));
    }
    // Pages of 100 still to read: the listing's last page holds at most
    // `last * per_page` releases. Unknown without a `Link` header.
    let mut left = end
        .last
        .map(|last| (last as usize * end.per_page).div_ceil(SCAN_PER_PAGE));
    let mut url = format!(
        "{}/repos/{path}/releases?per_page={SCAN_PER_PAGE}",
        api.base
    );
    let mut pages = 0u32;
    loop {
        let still = missing(found);
        if still.is_empty() {
            return Some(still);
        }
        if left.is_none_or(|left| still.len() <= left) {
            return check_each(api, path, still, found).await;
        }
        if pages >= MAX_SCAN_PAGES || !api.can_afford(left.unwrap_or(1) as i64) {
            return None;
        }
        let page = match api.list(&url, ACCEPT_JSON, None).await {
            Ok(Some(page)) => page,
            // Nothing was offered to revalidate, so a 304 is meaningless.
            Ok(None) => return None,
            Err(ApiError::Status(422)) => {
                log::info!("github: {path}: the release list stops at 1000, checking tags");
                return check_each(api, path, still, found).await;
            }
            Err(e) => {
                log::info!("github: {path}: stopped paging through releases ({e})");
                return None;
            }
        };
        pages += 1;
        found.extend(
            page.releases
                .iter()
                .filter(|r| !r.draft)
                .map(|r| r.tag_name.clone()),
        );
        let Some(next) = page.next else {
            return Some(missing(found));
        };
        left = page
            .last
            .map(|last| last.saturating_sub(pages).max(1) as usize);
        url = next;
    }
}

/// Asks about each tag in `tags`: releases join `found`; the rest are
/// returned. `None` when the budget cannot cover them all or a request
/// fails (what it confirmed stays in `found`).
async fn check_each(
    api: &Api,
    path: &str,
    tags: HashSet<String>,
    found: &mut HashSet<String>,
) -> Option<HashSet<String>> {
    if !api.can_afford(tags.len() as i64) {
        return None;
    }
    let mut bare = HashSet::new();
    for tag in tags {
        match api.has_release(path, &tag).await {
            Ok(true) => {
                found.insert(tag);
            }
            Ok(false) => {
                bare.insert(tag);
            }
            Err(e) => {
                log::info!("github: {path}: stopped checking tags ({e})");
                return None;
            }
        }
    }
    Some(bare)
}

async fn list_releases(
    api: &Api,
    repo: &Repo,
    state: &FeedState,
    repo_id: Option<i64>,
) -> Result<Listing, ApiError> {
    let path = state.repo_path.clone().unwrap_or_else(|| repo.path());
    let per_page = state.page_size.unwrap_or(LIST_PER_PAGE);
    // Revalidate only a listing whose releases are all stored: before the
    // cleanup, the full answer is needed for its tags.
    let etag = state.api_etag.as_deref().filter(|_| state.cleaned);
    let (page, used) = latest(api, &path, per_page, etag).await?;
    let mut listing = Listing {
        page_size: (used != per_page).then_some(used),
        ..Listing::default()
    };
    // `None`: unchanged since the last listing, which is all stored already.
    if let Some(page) = page {
        listing.releases = page.releases.into_iter().filter(|r| !r.draft).collect();
        listing.etag = page.etag;
        let mut found: HashSet<String> = listing
            .releases
            .iter()
            .map(|r| r.tag_name.clone())
            .collect();
        if !state.cleaned {
            let end = ListingEnd {
                more: page.next.is_some(),
                last: page.last,
                per_page: used,
            };
            listing.bare = scan(api, &path, &state.unconfirmed, &mut found, end).await;
        }
        listing.learned = found.into_iter().collect();
    }
    listing.repo_path = listing
        .releases
        .first()
        .and_then(|r| repo_path_of(&r.html_url));
    if repo_id.is_none() && !listing.releases.is_empty() {
        listing.repo_id = Some(api.repo_id(&path).await?);
    }
    Ok(listing)
}

/// Fetch one release feed: the atom document, then, when needed and allowed,
/// the API's release listing. Network only; [`apply`] stores the result.
///
/// `prefetched` is the atom document when the caller already has it (the
/// subscribe flow); otherwise it is fetched from `atom_url`, conditionally
/// with `etag`/`last_modified` once the feed has been synced.
#[allow(clippy::too_many_arguments)]
pub async fn fetch(
    api: &Api,
    feed_id: i64,
    atom_url: &str,
    repo: &Repo,
    state: &FeedState,
    etag: Option<String>,
    last_modified: Option<String>,
    prefetched: Option<parse::ParsedFeed>,
) -> Synced {
    let now = unix_now();
    let first = state.synced_at.is_none() || !state.cleaned;
    let atom = match prefetched {
        Some(parsed) => AtomFetch::Fetched {
            parsed,
            etag: None,
            last_modified: None,
        },
        None => {
            // Until the API has answered and the cleanup is done, fetch the
            // whole document: its entries give the repository id and the
            // fingerprint the next refresh compares against.
            let (etag, last_modified) = if first {
                (None, None)
            } else {
                (etag, last_modified)
            };
            match fetch::conditional_get(
                &api.client,
                atom_url,
                etag.as_deref(),
                last_modified.as_deref(),
            )
            .await
            {
                Ok(fetch::Fetched::NotModified) => AtomFetch::NotModified,
                Ok(fetch::Fetched::Body {
                    bytes,
                    etag,
                    last_modified,
                }) => match parse::parse_feed(&bytes, atom_url) {
                    Ok(parsed) => AtomFetch::Fetched {
                        parsed,
                        etag,
                        last_modified,
                    },
                    Err(e) => AtomFetch::Failed(e.to_string()),
                },
                Err(e) => AtomFetch::Failed(e.to_string()),
            }
        }
    };
    let mut synced = Synced {
        atom,
        api: ApiStatus::NotNeeded,
        articles: Vec::new(),
        learned: Vec::new(),
        bare: None,
        repo_id: state.repo_id,
        repo_path: None,
        api_etag: None,
        atom_sig: None,
        page_size: None,
    };
    if matches!(synced.atom, AtomFetch::Failed(_)) {
        return synced;
    }
    let entries: &[NewArticle] = match &synced.atom {
        AtomFetch::Fetched { parsed, .. } => &parsed.articles,
        _ => &[],
    };
    if matches!(synced.atom, AtomFetch::Fetched { .. }) {
        synced.atom_sig = Some(atom_signature(entries));
        if synced.repo_id.is_none() {
            synced.repo_id = entries
                .iter()
                .find_map(|e| split_guid(&e.guid))
                .map(|(id, _)| id);
        }
    }
    let changed = synced.atom_sig.is_some() && synced.atom_sig != state.atom_sig;
    let stale = state
        .synced_at
        .is_some_and(|at| now - at >= resync_after(feed_id));

    let mut releases = Vec::new();
    if first || changed || stale {
        match list_releases(api, repo, state, synced.repo_id).await {
            Ok(listing) => {
                synced.api = ApiStatus::Answered;
                releases = listing.releases;
                synced.learned = listing.learned;
                synced.bare = listing.bare;
                synced.api_etag = listing.etag;
                synced.repo_path = listing.repo_path;
                synced.page_size = listing.page_size;
                if listing.repo_id.is_some() {
                    synced.repo_id = listing.repo_id;
                }
            }
            Err(e) if e.waits() => {
                log::info!("github: {} waits for the API: {e}", repo.path());
                synced.api = ApiStatus::Waiting;
            }
            Err(e) => {
                log::warn!("github: {}: {e}", repo.path());
                synced.api = ApiStatus::Failed(e.to_string());
            }
        }
    }

    let mut known = state.known.clone();
    known.extend(synced.learned.iter().cloned());
    let mut listed = HashSet::new();
    if let Some(repo_id) = synced.repo_id {
        // The first answer for a feed that was already being read: releases
        // older than anything it had stored were never news here, so they go
        // in read instead of flooding the unread count. Newer ones are what
        // the bare tags crowded out, and arrive unread.
        let history_before = state.history_before;
        for release in &releases {
            let Some(article) = release_article(release, repo_id) else {
                continue;
            };
            let history = history_before
                .is_some_and(|before| published(&article).is_some_and(|at| at < before));
            listed.insert(article.guid.clone());
            synced.articles.push((article, history));
        }
    }
    // Atom entries for tags the API already confirmed: how a new release
    // still arrives while the API is out of reach. Anything else waits.
    for entry in entries {
        if listed.contains(&entry.guid) {
            continue;
        }
        let confirmed =
            article_tag(&entry.guid, entry.url.as_deref()).is_some_and(|tag| known.contains(&tag));
        if confirmed {
            synced.articles.push((entry.clone(), false));
        }
    }
    synced
}

fn record_fetch(conn: &Connection, feed_id: i64, error: Option<&str>) {
    let _ = match error {
        Some(e) => db::set_feed_error(conn, feed_id, e),
        None => db::touch_feed(conn, feed_id),
    };
}

/// Store what [`fetch`] found: confirmed tags, new articles, the one-time
/// cleanup, and the feed's sync state. Returns the number of new unread
/// articles and the error to show on the feed, if any.
pub async fn apply(
    db: &Mutex<Connection>,
    feed_id: i64,
    feed_url: &str,
    synced: Synced,
    dedup: bool,
    rules: &[Rule],
) -> (usize, Option<String>) {
    let Synced {
        atom,
        api,
        articles,
        learned,
        bare,
        repo_id,
        repo_path,
        api_etag,
        atom_sig,
        page_size,
    } = synced;
    if let AtomFetch::Failed(e) = atom {
        let conn = db.lock().await;
        let _ = db::set_feed_error(&conn, feed_id, &e);
        return (0, Some(e));
    }
    if !learned.is_empty() {
        let conn = db.lock().await;
        if let Err(e) = remember_tags(&conn, feed_id, &learned) {
            log::warn!("github: recording release tags of feed {feed_id} failed: {e}");
        }
    }
    let mut new_count = 0usize;
    for chunk in articles.chunks(64) {
        let conn = db.lock().await;
        for (article, history) in chunk {
            match db::upsert_article(&conn, feed_id, article, dedup, rules) {
                Ok(true) if *history => {
                    if let Err(e) = mark_read(&conn, feed_id, &article.guid) {
                        log::warn!("github: marking an older release read failed: {e}");
                    }
                }
                Ok(true) => new_count += 1,
                Ok(false) => {}
                Err(e) => log::warn!("github upsert failed (feed {feed_id}): {e}"),
            }
        }
    }

    let conn = db.lock().await;
    let now = unix_now();
    let mut cleaned = false;
    if let Some(bare) = &bare {
        match remove_tag_entries(&conn, feed_id, bare) {
            Ok(removed) => {
                cleaned = true;
                if removed > 0 {
                    log::info!("github: removed {removed} tag-only entries from feed {feed_id}");
                }
            }
            Err(e) => log::warn!("github: cleanup of feed {feed_id} failed: {e}"),
        }
    }
    let stored = if api == ApiStatus::Answered {
        conn.execute(
            "UPDATE feeds SET
                fork_gh_synced_at  = ?2,
                fork_gh_atom_sig   = COALESCE(?3, fork_gh_atom_sig),
                fork_gh_etag       = COALESCE(?4, fork_gh_etag),
                fork_gh_repo_id    = COALESCE(?5, fork_gh_repo_id),
                fork_gh_repo       = COALESCE(?6, fork_gh_repo),
                fork_gh_cleaned_at = CASE WHEN ?7 THEN ?2 ELSE fork_gh_cleaned_at END,
                fork_gh_page_size  = COALESCE(?8, fork_gh_page_size)
             WHERE id = ?1",
            params![
                feed_id,
                now,
                atom_sig,
                api_etag,
                repo_id,
                repo_path,
                cleaned,
                page_size.map(|n| n as i64)
            ],
        )
    } else {
        // Not asked, or still waiting: the fingerprint stays at what the API
        // last confirmed, so a change is still noticed after a wait.
        conn.execute(
            "UPDATE feeds SET fork_gh_repo_id = COALESCE(fork_gh_repo_id, ?2) WHERE id = ?1",
            params![feed_id, repo_id],
        )
    };
    if let Err(e) = stored {
        log::warn!("github: saving the sync state of feed {feed_id} failed: {e}");
    }

    let error = match &api {
        ApiStatus::Failed(e) => Some(format!("GitHub API: {e}")),
        _ => None,
    };
    // Keep the atom document's validators only once its entries are
    // accounted for. While the API still has to look at them, the next
    // refresh fetches the whole document again instead of a 304 that would
    // hide the change.
    let settled = matches!(api, ApiStatus::NotNeeded | ApiStatus::Answered);
    match atom {
        AtomFetch::Fetched {
            parsed,
            etag,
            last_modified,
        } => {
            let _ = db::update_feed_meta(
                &conn,
                feed_id,
                parsed.title.as_deref(),
                parsed.site_url.as_deref(),
                parsed.description.as_deref(),
                None,
            );
            if settled {
                let _ = db::set_feed_fetch_state(
                    &conn,
                    feed_id,
                    etag.as_deref(),
                    last_modified.as_deref(),
                    None,
                );
            } else {
                record_fetch(&conn, feed_id, error.as_deref());
            }
            let refined = parse::refine_source_type(SourceType::Rss, &parsed, feed_url);
            let _ = db::refine_feed_source_type(&conn, feed_id, refined);
        }
        _ => record_fetch(&conn, feed_id, error.as_deref()),
    }
    (new_count, error)
}

/// Fill a just-subscribed release feed from the API, using the atom document
/// the subscribe flow already fetched (`parsed`). When the API is out of
/// reach, nothing is stored yet; the next refresh catches up. Returns the
/// number of new unread articles.
pub async fn ingest_new_feed(
    db: &Mutex<Connection>,
    client: &reqwest::Client,
    feed_id: i64,
    feed_url: &str,
    repo: &Repo,
    parsed: parse::ParsedFeed,
) -> AppResult<usize> {
    let (api, state, dedup, rules) = {
        let conn = db.lock().await;
        (
            Api::from_settings(&conn, client.clone()),
            load_state(&conn, feed_id)?,
            db::setting_flag(&conn, "dedup_enabled", false),
            db::active_rules(&conn).unwrap_or_default(),
        )
    };
    let synced = fetch(
        &api,
        feed_id,
        feed_url,
        repo,
        &state,
        None,
        None,
        Some(parsed),
    )
    .await;
    let (new_count, _) = apply(db, feed_id, feed_url, synced, dedup, &rules).await;
    let conn = db.lock().await;
    api.save(&conn)?;
    Ok(new_count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;
    use std::sync::atomic::AtomicU32;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Clone, Debug)]
    struct Request {
        path: String,
        headers: Vec<(String, String)>,
    }

    impl Request {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    struct Reply {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Reply {
        fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: body.into(),
            }
        }
        fn json(value: serde_json::Value) -> Self {
            Self::new(200, value.to_string()).with("Content-Type", "application/json")
        }
        fn atom(body: String, etag: &str) -> Self {
            Self::new(200, body)
                .with("Content-Type", "application/atom+xml")
                .with("ETag", etag)
        }
        fn with(mut self, name: &str, value: &str) -> Self {
            self.headers.push((name.to_string(), value.to_string()));
            self
        }
    }

    struct Server {
        base: String,
        seen: Arc<std::sync::Mutex<Vec<Request>>>,
    }

    impl Server {
        fn requests(&self, prefix: &str) -> Vec<Request> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.path.starts_with(prefix))
                .cloned()
                .collect()
        }
        fn atom_url(&self) -> String {
            format!("{}/acme/rocket/releases.atom", self.base)
        }
        fn api(&self, token: Option<&str>) -> Api {
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            Api::new(
                client,
                &format!("{}/api", self.base),
                token.map(str::to_owned),
                RateBudget::new(token.is_some()),
            )
        }
    }

    /// A tiny HTTP server: `handler(base address, request)` gives each reply.
    async fn serve(handler: impl Fn(&str, &Request) -> Reply + Send + Sync + 'static) -> Server {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let handler = Arc::new(handler);
        let (server_base, server_seen) = (base.clone(), seen.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let (handler, base, seen) =
                    (handler.clone(), server_base.clone(), server_seen.clone());
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 4096];
                    while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&buf[..n]);
                    }
                    let text = String::from_utf8_lossy(&raw).into_owned();
                    let mut lines = text.lines();
                    let path = lines
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    let headers = lines
                        .take_while(|l| !l.is_empty())
                        .filter_map(|l| l.split_once(':'))
                        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                        .collect();
                    let request = Request { path, headers };
                    seen.lock().unwrap().push(request.clone());
                    let reply = handler(&base, &request);
                    let mut head = format!(
                        "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                        reply.status,
                        reply.body.len()
                    );
                    for (k, v) in &reply.headers {
                        head.push_str(&format!("{k}: {v}\r\n"));
                    }
                    head.push_str("\r\n");
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&reply.body).await;
                });
            }
        });
        Server { base, seen }
    }

    const REPO_ID: i64 = 4242;

    /// A releases.atom document like GitHub's, one entry per `(tag, title, updated)`.
    fn atom(entries: &[(&str, &str, &str)]) -> String {
        let entries: String = entries
            .iter()
            .map(|(tag, title, updated)| {
                format!(
                    r#"<entry>
    <id>tag:github.com,2008:Repository/{REPO_ID}/{tag}</id>
    <updated>{updated}</updated>
    <link rel="alternate" type="text/html" href="https://github.com/acme/rocket/releases/tag/{href}"/>
    <title>{title}</title>
    <content type="html">&lt;p&gt;Notes for {tag}&lt;/p&gt;</content>
    <author><name>octo</name></author>
  </entry>"#,
                    href = tag.replace('/', "%2F"),
                )
            })
            .collect();
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <id>tag:github.com,2008:https://github.com/acme/rocket/releases</id>
  <link type="text/html" rel="alternate" href="https://github.com/acme/rocket/releases"/>
  <title>Release notes from rocket</title>
  <updated>2026-12-02T00:00:00Z</updated>
  {entries}
</feed>"#
        )
    }

    fn release(tag: &str, name: &str, published: &str) -> serde_json::Value {
        json!({
            "tag_name": tag,
            "name": name,
            "html_url": format!("https://github.com/acme/rocket/releases/tag/{tag}"),
            "body_html": format!("<p>Release {tag}</p>"),
            "author": {"login": "octo"},
            "draft": false,
            "prerelease": false,
            "published_at": published,
            "created_at": published,
        })
    }

    fn repo() -> Repo {
        Repo {
            owner: "acme".into(),
            name: "rocket".into(),
        }
    }

    fn db_with_feed() -> (Mutex<Connection>, i64) {
        let conn = db::open(Path::new(":memory:")).unwrap();
        let id = db::insert_feed(
            &conn,
            "https://github.com/acme/rocket/releases.atom",
            Some("https://github.com/acme/rocket/releases"),
            "rocket",
            None,
            SourceType::Rss,
            None,
        )
        .unwrap();
        (Mutex::new(conn), id)
    }

    /// Store entries the way the plain atom refresh used to (every tag).
    async fn store_atom_entries(db: &Mutex<Connection>, feed_id: i64, doc: &str) {
        let parsed = parse::parse_feed(
            doc.as_bytes(),
            "https://github.com/acme/rocket/releases.atom",
        )
        .unwrap();
        let conn = db.lock().await;
        for article in &parsed.articles {
            db::upsert_article(&conn, feed_id, article, false, &[]).unwrap();
        }
    }

    async fn sync(
        db: &Mutex<Connection>,
        feed_id: i64,
        api: &Api,
        atom_url: &str,
    ) -> (usize, Option<String>) {
        let (state, etag, last_modified) = {
            let conn = db.lock().await;
            let state = load_state(&conn, feed_id).unwrap();
            let (etag, lm): (Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT etag, last_modified FROM feeds WHERE id = ?1",
                    params![feed_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            (state, etag, lm)
        };
        let synced = fetch(
            api,
            feed_id,
            atom_url,
            &repo(),
            &state,
            etag,
            last_modified,
            None,
        )
        .await;
        apply(db, feed_id, atom_url, synced, false, &[]).await
    }

    /// `(title, is_read)` of the feed's articles, by title.
    async fn titles(db: &Mutex<Connection>, feed_id: i64) -> Vec<(String, bool)> {
        let conn = db.lock().await;
        let mut stmt = conn
            .prepare("SELECT title, is_read FROM articles WHERE feed_id = ?1 ORDER BY title")
            .unwrap();
        let rows = stmt
            .query_map(params![feed_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        rows
    }

    async fn feed_column<T: rusqlite::types::FromSql>(
        db: &Mutex<Connection>,
        feed_id: i64,
        column: &str,
    ) -> T {
        let conn = db.lock().await;
        conn.query_row(
            &format!("SELECT {column} FROM feeds WHERE id = ?1"),
            params![feed_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn owned(rows: &[(&str, bool)]) -> Vec<(String, bool)> {
        rows.iter().map(|(t, r)| (t.to_string(), *r)).collect()
    }

    #[test]
    fn only_github_release_feeds_are_recognised() {
        assert_eq!(
            releases_repo("https://github.com/openclaw/openclaw/releases.atom"),
            Some(Repo {
                owner: "openclaw".into(),
                name: "openclaw".into()
            })
        );
        assert_eq!(
            releases_repo("https://www.github.com/nolimits4web/Swiper/releases.atom")
                .map(|r| r.path()),
            Some("nolimits4web/Swiper".into())
        );
        assert_eq!(
            releases_repo("http://GitHub.com/a/b.js/Releases.atom?x=1").map(|r| r.path()),
            Some("a/b.js".into())
        );
        for other in [
            "https://github.com/openclaw/openclaw/tags.atom",
            "https://github.com/openclaw/openclaw/commits/main.atom",
            "https://github.com/openclaw/releases.atom",
            "https://gitlab.com/a/b/releases.atom",
            "https://github.blog/changelog/feed/",
            "https://github.com/a/b/releases.atom/extra",
        ] {
            assert_eq!(releases_repo(other), None, "{other}");
        }
    }

    #[test]
    fn a_release_becomes_the_article_its_atom_entry_would_be() {
        let doc = atom(&[
            ("release-publish/abc1", "x", "2026-12-01T00:00:00Z"),
            ("v1.0", "x", "2026-11-01T00:00:00Z"),
        ]);
        let parsed = parse::parse_feed(
            doc.as_bytes(),
            "https://github.com/acme/rocket/releases.atom",
        )
        .unwrap();
        let mut r: Release =
            serde_json::from_value(release("v1.0", "Rocket 1.0", "2026-11-01T10:00:00Z")).unwrap();
        r.body_html = Some(r#"<p>Fixed <b>things</b></p><script>alert(1)</script><img src="https://user-images.githubusercontent.com/1/shot.png">"#.into());
        let a = release_article(&r, REPO_ID).unwrap();
        // Same identity as the atom entry, so nothing an atom fetch stored is duplicated.
        assert_eq!(a.guid, parsed.articles[1].guid);
        assert_eq!(a.title, "Rocket 1.0");
        assert_eq!(
            a.url.as_deref(),
            Some("https://github.com/acme/rocket/releases/tag/v1.0")
        );
        assert_eq!(a.author.as_deref(), Some("octo"));
        assert_eq!(a.published_at.as_deref(), Some("2026-11-01T10:00:00+00:00"));
        let html = a.content_html.unwrap();
        assert!(
            html.contains("<b>things</b>") && !html.contains("script"),
            "{html}"
        );
        assert_eq!(
            a.image_url.as_deref(),
            Some("https://user-images.githubusercontent.com/1/shot.png")
        );
        assert!(a.body_text.contains("Fixed things"));

        // Unnamed: the tag is the title. A tag with a slash keeps the guid
        // GitHub gives it, and the tag reads back from the encoded link too.
        let mut unnamed: Release =
            serde_json::from_value(release("release-publish/abc1", "", "2026-12-01T00:00:00Z"))
                .unwrap();
        unnamed.name = None;
        let b = release_article(&unnamed, REPO_ID).unwrap();
        assert_eq!(b.title, "release-publish/abc1");
        assert_eq!(b.guid, parsed.articles[0].guid);
        assert_eq!(
            article_tag("x", parsed.articles[0].url.as_deref()).as_deref(),
            Some("release-publish/abc1")
        );
        assert_eq!(
            article_tag(&parsed.articles[0].guid, None).as_deref(),
            Some("release-publish/abc1")
        );

        // Drafts never show; prereleases do.
        let mut draft = r.clone();
        draft.draft = true;
        assert!(release_article(&draft, REPO_ID).is_none());
        let mut pre = r.clone();
        pre.prerelease = true;
        assert!(release_article(&pre, REPO_ID).is_some());
    }

    #[test]
    fn the_budget_keeps_a_reserve_and_resets_with_the_window() {
        let now = 1_000_000;
        let mut b = RateBudget::new(false);
        assert!(b.try_take(now), "unknown remaining: allowed");
        b.observe(Some(7), Some(now + 600));
        assert!(b.can_afford(2, now) && !b.can_afford(3, now));
        assert!(b.try_take(now) && b.try_take(now));
        assert!(!b.try_take(now), "the last 5 stay unused");
        assert_eq!(b.blocked_until(now), Some(now + 600));
        assert!(b.try_take(now + 600), "a new window");
        assert_eq!(b.blocked_until(now + 600), None);
        let mut authed = RateBudget::new(true);
        authed.observe(Some(150), Some(now + 600));
        assert!(authed.can_afford(50, now) && !authed.can_afford(51, now));
    }

    #[tokio::test]
    async fn the_first_answer_keeps_releases_and_removes_tag_only_entries() {
        let (db, feed) = db_with_feed();
        // What the plain atom refresh stored: two releases, one release only
        // on the API's second page, a bare tag, and a bare tag the user starred.
        store_atom_entries(
            &db,
            feed,
            &atom(&[
                ("keep-me", "keep-me: wip", "2026-11-26T00:00:00Z"),
                ("nightly", "nightly: bump deps", "2026-11-25T00:00:00Z"),
                ("v2.0", "Rocket 2.0", "2026-11-20T00:00:00Z"),
                ("v1.0", "Rocket 1.0", "2026-01-10T00:00:00Z"),
            ]),
        )
        .await;
        {
            let conn = db.lock().await;
            conn.execute(
                "UPDATE articles SET is_starred = 1 WHERE guid LIKE '%/keep-me'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE feeds SET last_fetched_at = '2026-11-28 00:00:00' WHERE id = ?1",
                params![feed],
            )
            .unwrap();
        }
        fn newest() -> serde_json::Value {
            let mut draft = release("v3.0", "Rocket 3.0", "2026-12-03T00:00:00Z");
            draft["draft"] = json!(true);
            let mut beta = release("v2.1-beta", "Rocket 2.1 beta", "2026-12-02T00:00:00Z");
            beta["prerelease"] = json!(true);
            json!([
                draft,
                beta,
                release("v2.0", "Rocket 2.0", "2026-11-20T00:00:00Z"),
                release("v1.9", "Rocket 1.9", "2026-03-01T00:00:00Z"),
                release("v1.5", "Rocket 1.5", "2025-12-01T00:00:00Z"),
            ])
        }
        let server = serve(|base, req| match req.path.as_str() {
            "/acme/rocket/releases.atom" => Reply::atom(
                atom(&[
                    ("v2.1-beta", "Rocket 2.1 beta", "2026-12-02T00:00:00Z"),
                    ("nightly-2", "nightly-2: more deps", "2026-12-01T00:00:00Z"),
                    ("keep-me", "keep-me: wip", "2026-11-26T00:00:00Z"),
                    ("nightly", "nightly: bump deps", "2026-11-25T00:00:00Z"),
                    ("v2.0", "Rocket 2.0", "2026-11-20T00:00:00Z"),
                ]),
                "W/\"atom-1\"",
            ),
            // The newest releases, notes rendered; more exist (up to three
            // pages of 30: about one plain page, cheaper than asking about
            // the two missing tags one by one).
            "/api/repos/acme/rocket/releases?per_page=30" => {
                let page =
                    |n| format!("{base}/api/repositories/{REPO_ID}/releases?per_page=30&page={n}");
                Reply::json(newest())
                    .with(
                        "Link",
                        &format!("<{}>; rel=\"next\", <{}>; rel=\"last\"", page(2), page(3)),
                    )
                    .with("ETag", "W/\"list\"")
            }
            // The cleanup's plain pages.
            "/api/repos/acme/rocket/releases?per_page=100" => {
                let next =
                    format!("{base}/api/repositories/{REPO_ID}/releases?per_page=100&page=2");
                Reply::json(newest()).with(
                    "Link",
                    &format!("<{next}>; rel=\"next\", <{next}>; rel=\"last\""),
                )
            }
            "/api/repositories/4242/releases?per_page=100&page=2" => Reply::json(json!([release(
                "v1.0",
                "Rocket 1.0",
                "2026-01-10T00:00:00Z"
            )])),
            _ => Reply::new(404, "{}"),
        })
        .await;
        let api = server.api(None);
        let (new, error) = sync(&db, feed, &api, &server.atom_url()).await;
        assert_eq!(error, None);
        assert_eq!(
            titles(&db, feed).await,
            owned(&[
                ("Rocket 1.0", false),
                ("Rocket 1.5", true), // older than anything stored: history, not news
                ("Rocket 1.9", false), // crowded out by the bare tags: news
                ("Rocket 2.0", false),
                ("Rocket 2.1 beta", false), // a prerelease is a release
                ("keep-me: wip", false),    // tag only, but starred
            ])
        );
        assert_eq!(new, 2);
        // The listing, then plain pages until v1.0 turned up and the list ended.
        let calls = server.requests("/api");
        let accepts: Vec<_> = calls
            .iter()
            .map(|r| (r.path.as_str(), r.header("Accept").unwrap_or("")))
            .collect();
        assert_eq!(
            accepts,
            [
                ("/api/repos/acme/rocket/releases?per_page=30", ACCEPT_HTML),
                ("/api/repos/acme/rocket/releases?per_page=100", ACCEPT_JSON),
                (
                    "/api/repositories/4242/releases?per_page=100&page=2",
                    ACCEPT_JSON
                ),
            ]
        );
        assert_eq!(
            feed_column::<Option<String>>(&db, feed, "fork_gh_etag")
                .await
                .as_deref(),
            Some("W/\"list\"")
        );
        let known = known_tags(&*db.lock().await, feed).unwrap();
        assert_eq!(
            known,
            HashSet::from(["v2.1-beta", "v2.0", "v1.9", "v1.5", "v1.0"].map(String::from))
        );
        assert!(feed_column::<Option<i64>>(&db, feed, "fork_gh_cleaned_at")
            .await
            .is_some());
        assert!(feed_column::<Option<i64>>(&db, feed, "fork_gh_synced_at")
            .await
            .is_some());
        assert_eq!(
            feed_column::<Option<i64>>(&db, feed, "fork_gh_repo_id").await,
            Some(REPO_ID)
        );
        assert_eq!(
            feed_column::<Option<String>>(&db, feed, "fork_gh_repo")
                .await
                .as_deref(),
            Some("acme/rocket")
        );
    }

    #[tokio::test]
    async fn the_cleanup_keeps_what_the_user_kept() {
        let (db, feed) = db_with_feed();
        store_atom_entries(
            &db,
            feed,
            &atom(&[
                ("plain", "plain", "2026-11-01T00:00:00Z"),
                ("starred", "starred", "2026-11-02T00:00:00Z"),
                ("later", "later", "2026-11-03T00:00:00Z"),
                ("highlighted", "highlighted", "2026-11-04T00:00:00Z"),
                ("tagged", "tagged", "2026-11-05T00:00:00Z"),
                ("v1.0", "Rocket 1.0", "2026-11-06T00:00:00Z"),
            ]),
        )
        .await;
        let conn = db.lock().await;
        let id = |tag: &str| -> i64 {
            conn.query_row(
                "SELECT id FROM articles WHERE guid = ?1",
                params![release_guid(REPO_ID, tag)],
                |r| r.get(0),
            )
            .unwrap()
        };
        db::set_starred(&conn, id("starred"), true).unwrap();
        db::set_read_later(&conn, id("later"), true).unwrap();
        conn.execute(
            "INSERT INTO highlights(article_id, quote) VALUES (?1, 'Notes')",
            params![id("highlighted")],
        )
        .unwrap();
        let tag = db::create_tag(&conn, "keep").unwrap();
        db::set_article_tag(&conn, id("tagged"), tag, true).unwrap();
        let bare =
            HashSet::from(["plain", "starred", "later", "highlighted", "tagged"].map(String::from));
        assert_eq!(remove_tag_entries(&conn, feed, &bare).unwrap(), 1);
        drop(conn);
        let left: Vec<String> = titles(&db, feed)
            .await
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        assert_eq!(
            left,
            ["Rocket 1.0", "highlighted", "later", "starred", "tagged"]
        );
        // Gone from search too.
        let conn = db.lock().await;
        let hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM articles_fts WHERE articles_fts MATCH 'plain'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hits, 0);
    }

    #[tokio::test]
    async fn unchanged_entries_cost_no_request_and_a_304_changes_nothing() {
        let (db, feed) = db_with_feed();
        let phase = Arc::new(AtomicU32::new(1));
        let p = phase.clone();
        let server = serve(move |_, req| {
            let phase = p.load(Ordering::SeqCst);
            match req.path.as_str() {
                "/acme/rocket/releases.atom" => {
                    let etag = format!("W/\"atom-{phase}\"");
                    if req.header("If-None-Match") == Some(etag.as_str()) {
                        return Reply::new(304, "");
                    }
                    let mut entries = vec![("v1.0", "Rocket 1.0", "2026-11-01T00:00:00Z")];
                    if phase >= 2 {
                        entries.insert(0, ("v1.1", "Rocket 1.1", "2026-12-01T00:00:00Z"));
                    }
                    if phase >= 3 {
                        entries.insert(0, ("nightly-3", "nightly-3: ci", "2026-12-02T00:00:00Z"));
                    }
                    Reply::atom(atom(&entries), &etag)
                }
                "/api/repos/acme/rocket/releases?per_page=30" => {
                    // A bare tag (phase 3) leaves the release list as it was.
                    let etag = if phase == 1 {
                        "W/\"list-1\""
                    } else {
                        "W/\"list-2\""
                    };
                    if req.header("If-None-Match") == Some(etag) {
                        return Reply::new(304, "");
                    }
                    let mut list = vec![release("v1.0", "Rocket 1.0", "2026-11-01T00:00:00Z")];
                    if phase >= 2 {
                        list.insert(0, release("v1.1", "Rocket 1.1", "2026-12-01T00:00:00Z"));
                    }
                    Reply::json(json!(list)).with("ETag", etag)
                }
                _ => Reply::new(404, "{}"),
            }
        })
        .await;
        let api = server.api(None);
        sync(&db, feed, &api, &server.atom_url()).await;
        assert_eq!(server.requests("/api").len(), 1);

        // Same atom document (304): the API is not asked at all.
        sync(&db, feed, &api, &server.atom_url()).await;
        assert_eq!(server.requests("/api").len(), 1);

        // A new entry: one conditional listing, the new release lands.
        phase.store(2, Ordering::SeqCst);
        let (new, _) = sync(&db, feed, &api, &server.atom_url()).await;
        assert_eq!(new, 1);
        assert_eq!(server.requests("/api").len(), 2);
        assert_eq!(
            feed_column::<Option<String>>(&db, feed, "fork_gh_etag")
                .await
                .as_deref(),
            Some("W/\"list-2\"")
        );

        // A bare tag appears: the listing answers 304, nothing is added.
        phase.store(3, Ordering::SeqCst);
        let before: i64 = feed_column(&db, feed, "fork_gh_synced_at").await;
        let (new, error) = sync(&db, feed, &api, &server.atom_url()).await;
        assert_eq!((new, error), (0, None));
        let calls = server.requests("/api");
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[2].path, "/api/repos/acme/rocket/releases?per_page=30");
        assert_eq!(calls[2].header("If-None-Match"), Some("W/\"list-2\""));
        assert_eq!(
            titles(&db, feed).await,
            owned(&[("Rocket 1.0", false), ("Rocket 1.1", false)])
        );
        assert!(feed_column::<i64>(&db, feed, "fork_gh_synced_at").await >= before);
        assert_eq!(
            feed_column::<Option<String>>(&db, feed, "etag")
                .await
                .as_deref(),
            Some("W/\"atom-3\"")
        );
    }

    #[tokio::test]
    async fn while_rate_limited_only_known_release_tags_come_in() {
        let (db, feed) = db_with_feed();
        {
            let conn = db.lock().await;
            conn.execute(
                "UPDATE feeds SET fork_gh_synced_at = ?2, fork_gh_cleaned_at = ?2, fork_gh_atom_sig = 'old',
                        fork_gh_repo_id = ?3, etag = 'W/\"atom-old\"' WHERE id = ?1",
                params![feed, unix_now() - 3600, REPO_ID],
            )
            .unwrap();
            remember_tags(&conn, feed, &["v2.0".to_string()]).unwrap();
        }
        let limited = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let l = limited.clone();
        let reset = unix_now() + 1800;
        let server = serve(move |_, req| match req.path.as_str() {
            "/acme/rocket/releases.atom" => Reply::atom(
                atom(&[
                    ("v2.1", "Rocket 2.1", "2026-12-02T00:00:00Z"),
                    ("nightly", "nightly: deps", "2026-12-01T00:00:00Z"),
                    ("v2.0", "Rocket 2.0", "2026-11-20T00:00:00Z"),
                ]),
                "W/\"atom-new\"",
            ),
            "/api/repos/acme/rocket/releases?per_page=30" if l.load(Ordering::SeqCst) => {
                Reply::new(
                    403,
                    r#"{"message":"API rate limit exceeded for 127.0.0.1."}"#,
                )
                .with("X-RateLimit-Remaining", "0")
                .with("X-RateLimit-Reset", &reset.to_string())
            }
            "/api/repos/acme/rocket/releases?per_page=30" => Reply::json(json!([
                release("v2.1", "Rocket 2.1", "2026-12-02T00:00:00Z"),
                release("v2.0", "Rocket 2.0", "2026-11-20T00:00:00Z"),
            ])),
            _ => Reply::new(404, "{}"),
        })
        .await;
        let api = server.api(None);
        let (new, error) = sync(&db, feed, &api, &server.atom_url()).await;
        // Rate-limited is a wait, not a feed error; only the confirmed tag lands.
        assert_eq!((new, error), (1, None));
        assert_eq!(titles(&db, feed).await, owned(&[("Rocket 2.0", false)]));
        // The atom validators and fingerprint stay put, so the change is seen again.
        assert_eq!(
            feed_column::<Option<String>>(&db, feed, "etag")
                .await
                .as_deref(),
            Some("W/\"atom-old\"")
        );
        assert_eq!(
            feed_column::<Option<String>>(&db, feed, "fork_gh_atom_sig")
                .await
                .as_deref(),
            Some("old")
        );
        assert_eq!(api.blocked_until(), Some(reset));

        // Still limited: no further request goes out, still nothing unconfirmed.
        sync(&db, feed, &api, &server.atom_url()).await;
        assert_eq!(server.requests("/api").len(), 1);
        assert_eq!(titles(&db, feed).await.len(), 1);

        // The state survives to the next refresh (and the CLI) …
        {
            let conn = db.lock().await;
            api.save(&conn).unwrap();
            let mut stored = RateBudget::load(&conn, false);
            assert_eq!(stored.blocked_until(unix_now()), Some(reset));
            // … unless a token was added since: a different limit applies.
            assert_eq!(
                RateBudget::load(&conn, true).blocked_until(unix_now()),
                None
            );
            // Once the window resets, the API is asked again.
            db::set_setting(&conn, RATE_RESET, &(unix_now() - 1).to_string()).unwrap();
        }
        limited.store(false, Ordering::SeqCst);
        let budget = RateBudget::load(&*db.lock().await, false);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let api = Api::new(client, &format!("{}/api", server.base), None, budget);
        let (new, _) = sync(&db, feed, &api, &server.atom_url()).await;
        assert_eq!(new, 1);
        assert_eq!(
            titles(&db, feed).await,
            owned(&[("Rocket 2.0", false), ("Rocket 2.1", false)])
        );
        assert_eq!(
            feed_column::<Option<String>>(&db, feed, "etag")
                .await
                .as_deref(),
            Some("W/\"atom-new\"")
        );
    }

    #[tokio::test]
    async fn the_token_goes_to_the_api_only() {
        let (db, feed) = db_with_feed();
        let server = serve(|_, req| match req.path.as_str() {
            "/acme/rocket/releases.atom" => Reply::atom(
                atom(&[("v1.0", "Rocket 1.0", "2026-11-01T00:00:00Z")]),
                "W/\"a\"",
            ),
            "/api/repos/acme/rocket/releases?per_page=30" => Reply::json(json!([release(
                "v1.0",
                "Rocket 1.0",
                "2026-11-01T00:00:00Z"
            )])),
            _ => Reply::new(404, "{}"),
        })
        .await;
        let api = server.api(Some("ghp_test"));
        sync(&db, feed, &api, &server.atom_url()).await;
        let atom_req = &server.requests("/acme")[0];
        assert_eq!(atom_req.header("Authorization"), None);
        let api_req = &server.requests("/api")[0];
        assert_eq!(api_req.header("Authorization"), Some("Bearer ghp_test"));
        assert_eq!(api_req.header("Accept"), Some(ACCEPT_HTML));
        assert_eq!(api_req.header("X-GitHub-Api-Version"), Some(API_VERSION));
    }

    #[tokio::test]
    async fn a_new_subscription_shows_releases_only() {
        let (db, feed) = db_with_feed();
        let server = serve(|_, req| match req.path.as_str() {
            "/api/repos/acme/rocket/releases?per_page=30" => Reply::json(json!([release(
                "v1.0",
                "Rocket 1.0",
                "2026-11-01T00:00:00Z"
            )])),
            _ => Reply::new(404, "{}"),
        })
        .await;
        let doc = atom(&[
            ("latest-oss", "latest-oss: ci", "2026-12-01T00:00:00Z"),
            ("v1.0", "Rocket 1.0", "2026-11-01T00:00:00Z"),
        ]);
        let parsed = parse::parse_feed(doc.as_bytes(), &server.atom_url()).unwrap();
        let state = load_state(&*db.lock().await, feed).unwrap();
        let api = server.api(None);
        let synced = fetch(
            &api,
            feed,
            &server.atom_url(),
            &repo(),
            &state,
            None,
            None,
            Some(parsed),
        )
        .await;
        let (new, _) = apply(&db, feed, &server.atom_url(), synced, false, &[]).await;
        assert_eq!(new, 1);
        assert_eq!(titles(&db, feed).await, owned(&[("Rocket 1.0", false)]));
        assert!(
            server.requests("/acme").is_empty(),
            "the subscribe flow's document is reused"
        );
    }

    #[tokio::test]
    async fn notes_too_long_to_render_are_read_ten_at_a_time() {
        let (db, feed) = db_with_feed();
        let server = serve(|_, req| match req.path.as_str() {
            "/acme/rocket/releases.atom" => Reply::atom(
                atom(&[("v1.0", "Rocket 1.0", "2026-11-01T00:00:00Z")]),
                "W/\"a\"",
            ),
            // GitHub gives up rendering 30 releases' notes.
            "/api/repos/acme/rocket/releases?per_page=30" => Reply::new(502, "{}"),
            "/api/repos/acme/rocket/releases?per_page=10" => Reply::json(json!([release(
                "v1.0",
                "Rocket 1.0",
                "2026-11-01T00:00:00Z"
            )]))
            .with("ETag", "W/\"ten\""),
            _ => Reply::new(404, "{}"),
        })
        .await;
        let api = server.api(None);
        let (new, error) = sync(&db, feed, &api, &server.atom_url()).await;
        assert_eq!((new, error), (1, None));
        assert_eq!(
            feed_column::<Option<i64>>(&db, feed, "fork_gh_page_size").await,
            Some(10)
        );
        // From then on the feed asks for ten right away.
        {
            let conn = db.lock().await;
            conn.execute(
                "UPDATE feeds SET fork_gh_atom_sig = 'changed' WHERE id = ?1",
                params![feed],
            )
            .unwrap();
        }
        sync(&db, feed, &api, &server.atom_url()).await;
        let paths: Vec<String> = server
            .requests("/api")
            .into_iter()
            .map(|r| r.path)
            .collect();
        assert_eq!(
            paths,
            [
                "/api/repos/acme/rocket/releases?per_page=30",
                "/api/repos/acme/rocket/releases?per_page=10",
                "/api/repos/acme/rocket/releases?per_page=10",
            ]
        );
        assert_eq!(
            server.requests("/api")[2].header("If-None-Match"),
            Some("W/\"ten\"")
        );
    }

    /// The `/api` paths a server saw, sorted (per-tag checks go in any order).
    fn sorted_api_paths(server: &Server) -> Vec<String> {
        let mut paths: Vec<String> = server
            .requests("/api")
            .into_iter()
            .map(|r| r.path)
            .collect();
        paths.sort();
        paths
    }

    #[tokio::test]
    async fn a_few_tags_beyond_the_listing_are_checked_one_by_one() {
        let (db, feed) = db_with_feed();
        let stored = atom(&[
            (
                "release-publish/abc1",
                "release-publish/abc1: ship",
                "2026-11-25T00:00:00Z",
            ),
            ("v2.0", "Rocket 2.0", "2026-11-20T00:00:00Z"),
            ("@rocket/cli@0.1", "@rocket/cli@0.1", "2025-09-01T00:00:00Z"),
            ("v0.9", "Rocket 0.9", "2025-06-01T00:00:00Z"),
        ]);
        store_atom_entries(&db, feed, &stored).await;
        let server = serve(move |base, req| match req.path.as_str() {
            "/acme/rocket/releases.atom" => Reply::atom(stored.clone(), "W/\"a\""),
            // About 1200 releases: paging to the old ones would take 12
            // plain pages, three tags take three requests.
            "/api/repos/acme/rocket/releases?per_page=30" => {
                let page =
                    |n| format!("{base}/api/repositories/{REPO_ID}/releases?per_page=30&page={n}");
                Reply::json(json!([release(
                    "v2.0",
                    "Rocket 2.0",
                    "2026-11-20T00:00:00Z"
                )]))
                .with(
                    "Link",
                    &format!("<{}>; rel=\"next\", <{}>; rel=\"last\"", page(2), page(40)),
                )
            }
            "/api/repos/acme/rocket/releases/tags/release-publish%2Fabc1" => {
                Reply::new(404, r#"{"message":"Not Found"}"#)
            }
            "/api/repos/acme/rocket/releases/tags/%40rocket%2Fcli%400.1" => Reply::json(release(
                "@rocket/cli@0.1",
                "@rocket/cli@0.1",
                "2025-09-01T00:00:00Z",
            )),
            "/api/repos/acme/rocket/releases/tags/v0.9" => {
                Reply::json(release("v0.9", "Rocket 0.9", "2025-06-01T00:00:00Z"))
            }
            // Anything else is a mistake, not a bare tag.
            _ => Reply::new(500, "{}"),
        })
        .await;
        let api = server.api(None);
        let (_, error) = sync(&db, feed, &api, &server.atom_url()).await;
        assert_eq!(error, None);
        assert_eq!(
            titles(&db, feed).await,
            owned(&[
                ("@rocket/cli@0.1", false),
                ("Rocket 0.9", false),
                ("Rocket 2.0", false),
            ])
        );
        assert_eq!(
            sorted_api_paths(&server),
            [
                "/api/repos/acme/rocket/releases/tags/%40rocket%2Fcli%400.1",
                "/api/repos/acme/rocket/releases/tags/release-publish%2Fabc1",
                "/api/repos/acme/rocket/releases/tags/v0.9",
                "/api/repos/acme/rocket/releases?per_page=30",
            ]
        );
        assert!(feed_column::<Option<i64>>(&db, feed, "fork_gh_cleaned_at")
            .await
            .is_some());
        let known = known_tags(&*db.lock().await, feed).unwrap();
        assert_eq!(
            known,
            HashSet::from(["v2.0", "@rocket/cli@0.1", "v0.9"].map(String::from))
        );
    }

    #[tokio::test]
    async fn paging_that_reaches_the_1000_cap_checks_the_rest_one_by_one() {
        let (db, feed) = db_with_feed();
        let stored = atom(&[
            ("nightly-3", "nightly-3", "2026-11-28T00:00:00Z"),
            ("nightly-2", "nightly-2", "2026-11-27T00:00:00Z"),
            ("nightly-1", "nightly-1", "2026-11-26T00:00:00Z"),
            ("v2.0", "Rocket 2.0", "2026-11-20T00:00:00Z"),
            ("v0.5", "Rocket 0.5", "2024-01-01T00:00:00Z"),
        ]);
        store_atom_entries(&db, feed, &stored).await;
        let server = serve(move |base, req| {
            let page = |per: u32, n: u32| {
                format!("{base}/api/repositories/{REPO_ID}/releases?per_page={per}&page={n}")
            };
            let links = |per: u32, next: u32, last: u32| {
                format!(
                    "<{}>; rel=\"next\", <{}>; rel=\"last\"",
                    page(per, next),
                    page(per, last)
                )
            };
            let v2 = || json!([release("v2.0", "Rocket 2.0", "2026-11-20T00:00:00Z")]);
            match req.path.as_str() {
                "/acme/rocket/releases.atom" => Reply::atom(stored.clone(), "W/\"a\""),
                // One plain page by the listing's count: four missing tags
                // are dearer than that, so it pages.
                "/api/repos/acme/rocket/releases?per_page=30" => {
                    Reply::json(v2()).with("Link", &links(30, 2, 2))
                }
                "/api/repos/acme/rocket/releases?per_page=100" => {
                    Reply::json(v2()).with("Link", &links(100, 2, 2))
                }
                // GitHub stops listing at 1000 releases.
                "/api/repositories/4242/releases?per_page=100&page=2" => Reply::new(
                    422,
                    r#"{"message":"Only the first 1000 results are available."}"#,
                ),
                "/api/repos/acme/rocket/releases/tags/nightly-1"
                | "/api/repos/acme/rocket/releases/tags/nightly-2"
                | "/api/repos/acme/rocket/releases/tags/nightly-3" => {
                    Reply::new(404, r#"{"message":"Not Found"}"#)
                }
                "/api/repos/acme/rocket/releases/tags/v0.5" => {
                    Reply::json(release("v0.5", "Rocket 0.5", "2024-01-01T00:00:00Z"))
                }
                _ => Reply::new(500, "{}"),
            }
        })
        .await;
        let api = server.api(None);
        let (_, error) = sync(&db, feed, &api, &server.atom_url()).await;
        assert_eq!(error, None);
        assert_eq!(
            titles(&db, feed).await,
            owned(&[("Rocket 0.5", false), ("Rocket 2.0", false)])
        );
        assert_eq!(
            sorted_api_paths(&server),
            [
                "/api/repos/acme/rocket/releases/tags/nightly-1",
                "/api/repos/acme/rocket/releases/tags/nightly-2",
                "/api/repos/acme/rocket/releases/tags/nightly-3",
                "/api/repos/acme/rocket/releases/tags/v0.5",
                "/api/repos/acme/rocket/releases?per_page=100",
                "/api/repos/acme/rocket/releases?per_page=30",
                "/api/repositories/4242/releases?per_page=100&page=2",
            ]
        );
        assert!(feed_column::<Option<i64>>(&db, feed, "fork_gh_cleaned_at")
            .await
            .is_some());
    }

    #[test]
    fn link_headers_and_page_numbers_parse() {
        assert_eq!(
            encode_segment("@changesets/cli@2.27.1"),
            "%40changesets%2Fcli%402.27.1"
        );
        assert_eq!(encode_segment("v1.0-rc.1_x~"), "v1.0-rc.1_x~");
        assert_eq!(encode_segment("é #?"), "%C3%A9%20%23%3F");
        let link = r#"<https://api.github.com/repositories/1/releases?per_page=100&page=2>; rel="next", <https://api.github.com/repositories/1/releases?per_page=100&page=9>; rel="last""#;
        let next = link_target(link, "next").unwrap();
        assert!(next.ends_with("page=2"));
        assert_eq!(page_number(&link_target(link, "last").unwrap()), Some(9));
        assert_eq!(link_target(link, "prev"), None);
        assert_eq!(
            repo_path_of("https://github.com/chartjs/Chart.js/releases/tag/v4.0.0").as_deref(),
            Some("chartjs/Chart.js")
        );
        assert_eq!(
            repo_path_of("https://example.com/chartjs/Chart.js/releases/tag/v4.0.0"),
            None
        );
        assert_eq!(
            percent_decode("release-publish%2Fabc%zz%"),
            "release-publish/abc%zz%"
        );
    }
}
