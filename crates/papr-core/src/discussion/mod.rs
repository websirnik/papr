//! Discussion threads, read natively in the reader's comments sheet.
//!
//! Each site is an *adapter*: a module that recognises the site's discussion
//! URLs and reads a whole thread into the common [`Thread`] shape, its
//! comment HTML already through the shared allowlist sanitizer
//! ([`crate::sanitize`]). Hacker News ([`hn`]) is the first. Lobsters,
//! Lemmy, Discourse and WordPress/Blogger comment feeds plug in the same way:
//!
//! 1. add a [`Site`] variant (and its name in [`Site::as_str`] / [`Site::parse`]);
//! 2. write a module with `thread_id(comments_url) -> Option<String>` and
//!    `fetch(client, id) -> AppResult<Thread>`;
//! 3. route both in [`ThreadRef::from_comments_url`] and [`ThreadRef::fetch`].
//!
//! Nothing above the adapter knows which site a thread came from, beyond its
//! name for "View on …".
//!
//! Storage, under the fork's schema rules (additive, `fork_` prefixed, no
//! `user_version` bump, so upstream still opens the database):
//! - `fork_discussion_cache`: each thread as last fetched, as JSON, so
//!   reopening one is instant and works offline. Fresh for [`FRESH_SECS`];
//!   kept [`KEEP_CACHE_SECS`] for offline reading.
//! - `fork_discussion_seen`: the comment ids already shown per thread, for
//!   marking what is new since the last visit.

pub mod hn;

use crate::error::{AppError, AppResult};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// How long a fetched thread is shown without asking the site again.
pub const FRESH_SECS: i64 = 10 * 60;
/// Cached threads not fetched for this long are dropped.
const KEEP_CACHE_SECS: i64 = 14 * 86_400;
/// Seen-comment records for threads not opened for this long are dropped.
/// Hacker News threads stop taking comments after two weeks.
const KEEP_SEEN_SECS: i64 = 90 * 86_400;

/// A site with a discussion adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Site {
    Hn,
}

impl Site {
    pub fn as_str(self) -> &'static str {
        match self {
            Site::Hn => "hn",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "hn" => Some(Site::Hn),
            _ => None,
        }
    }
}

/// Which thread: the site and the thread's id there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadRef {
    pub site: Site,
    pub id: String,
}

impl ThreadRef {
    /// The thread an article's comments URL points at, when a site adapter
    /// can read it natively.
    pub fn from_comments_url(url: &str) -> Option<Self> {
        hn::thread_id(url).map(|id| Self { site: Site::Hn, id })
    }

    /// A thread named by the frontend.
    pub fn new(site: &str, id: &str) -> AppResult<Self> {
        let site =
            Site::parse(site).ok_or_else(|| AppError::other(format!("unknown site {site}")))?;
        let id = id.trim();
        let valid = match site {
            Site::Hn => !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()),
        };
        if !valid {
            return Err(AppError::other(format!("invalid thread id {id}")));
        }
        Ok(Self {
            site,
            id: id.to_string(),
        })
    }

    /// Read the whole thread from its site.
    pub async fn fetch(&self, client: &reqwest::Client) -> AppResult<Thread> {
        match self.site {
            Site::Hn => hn::fetch(client, &self.id).await,
        }
    }
}

/// A discussion thread as the comments sheet shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Thread {
    pub site: Site,
    pub id: String,
    /// The thread's page on its site ("View on HN").
    pub url: String,
    pub title: Option<String>,
    /// Who submitted the story; their comments get an OP badge.
    pub author: Option<String>,
    pub points: Option<i64>,
    /// The site's own comment count, which can include comments this thread
    /// leaves out (deleted or dead ones with no replies).
    pub comment_count: usize,
    /// The story's own text, sanitized: Ask HN, Show HN and other text posts.
    pub text_html: Option<String>,
    /// The article the story links to, if it links elsewhere.
    pub story_url: Option<String>,
    /// Unix seconds.
    pub created_at: Option<i64>,
    /// Top-level comments in the site's ranking, replies nested.
    pub comments: Vec<Comment>,
}

/// One comment and its replies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Comment {
    pub id: String,
    /// `None` for a placeholder.
    pub author: Option<String>,
    /// Unix seconds.
    pub created_at: Option<i64>,
    /// Sanitized HTML; empty for a placeholder.
    pub html: String,
    /// Set for a deleted or dead comment, kept only as a placeholder because
    /// it has replies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gone: Option<Gone>,
    pub children: Vec<Comment>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Gone {
    Deleted,
    Dead,
}

/// Every comment in `comments`, replies included.
pub fn count(comments: &[Comment]) -> usize {
    comments.iter().map(|c| 1 + count(&c.children)).sum()
}

/// A thread from the cache and when it was fetched (unix seconds).
#[derive(Debug, Clone, PartialEq)]
pub struct Cached {
    pub thread: Thread,
    pub fetched_at: i64,
}

impl Cached {
    pub fn is_fresh(&self, now: i64) -> bool {
        now - self.fetched_at < FRESH_SECS
    }
}

/// The cached copy of a thread, if any. A row this build cannot read (an
/// older shape) counts as none.
pub fn cached(conn: &Connection, thread: &ThreadRef) -> AppResult<Option<Cached>> {
    let row: Option<(i64, String)> = conn
        .query_row(
            "SELECT fetched_at, data FROM fork_discussion_cache WHERE site = ?1 AND thread_id = ?2",
            params![thread.site.as_str(), thread.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(row.and_then(|(fetched_at, data)| {
        serde_json::from_str(&data)
            .ok()
            .map(|thread| Cached { thread, fetched_at })
    }))
}

/// Cache a freshly fetched thread, and drop threads nobody fetched lately.
pub fn store(conn: &Connection, thread: &Thread, now: i64) -> AppResult<()> {
    let data = serde_json::to_string(thread).map_err(|e| AppError::other(e.to_string()))?;
    conn.execute(
        "INSERT INTO fork_discussion_cache (site, thread_id, fetched_at, data)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(site, thread_id) DO UPDATE SET fetched_at = ?3, data = ?4",
        params![thread.site.as_str(), thread.id, now, data],
    )?;
    conn.execute(
        "DELETE FROM fork_discussion_cache WHERE fetched_at < ?1",
        params![now - KEEP_CACHE_SECS],
    )?;
    Ok(())
}

/// The comment ids shown on earlier visits, or `None` if the thread was
/// never opened.
pub fn seen(conn: &Connection, thread: &ThreadRef) -> AppResult<Option<Vec<String>>> {
    let data: Option<String> = conn
        .query_row(
            "SELECT seen_ids FROM fork_discussion_seen WHERE site = ?1 AND thread_id = ?2",
            params![thread.site.as_str(), thread.id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(data.map(|d| serde_json::from_str(&d).unwrap_or_default()))
}

/// Record a visit: `ids` join the thread's seen comments.
pub fn mark_seen(conn: &Connection, thread: &ThreadRef, ids: &[String], now: i64) -> AppResult<()> {
    let tx = conn.unchecked_transaction()?;
    let mut all: BTreeSet<String> = seen(&tx, thread)?.unwrap_or_default().into_iter().collect();
    all.extend(ids.iter().cloned());
    let data = serde_json::to_string(&all).map_err(|e| AppError::other(e.to_string()))?;
    tx.execute(
        "INSERT INTO fork_discussion_seen (site, thread_id, seen_ids, visited_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(site, thread_id) DO UPDATE SET seen_ids = ?3, visited_at = ?4",
        params![thread.site.as_str(), thread.id, data, now],
    )?;
    tx.execute(
        "DELETE FROM fork_discussion_seen WHERE visited_at < ?1",
        params![now - KEEP_SEEN_SECS],
    )?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use std::path::Path;

    fn thread(id: &str, comments: Vec<Comment>) -> Thread {
        Thread {
            site: Site::Hn,
            id: id.into(),
            url: format!("https://news.ycombinator.com/item?id={id}"),
            title: Some("A story".into()),
            author: Some("op".into()),
            points: Some(120),
            comment_count: count(&comments),
            text_html: None,
            story_url: Some("https://example.com/story".into()),
            created_at: Some(1_700_000_000),
            comments,
        }
    }

    fn comment(id: &str, children: Vec<Comment>) -> Comment {
        Comment {
            id: id.into(),
            author: Some(format!("user{id}")),
            created_at: Some(1_700_000_100),
            html: format!("<p>comment {id}</p>"),
            gone: None,
            children,
        }
    }

    #[test]
    fn comments_urls_name_their_thread() {
        assert_eq!(
            ThreadRef::from_comments_url("https://news.ycombinator.com/item?id=50761388"),
            Some(ThreadRef {
                site: Site::Hn,
                id: "50761388".into()
            })
        );
        assert_eq!(
            ThreadRef::from_comments_url("https://lobste.rs/s/abc"),
            None
        );
        assert_eq!(
            ThreadRef::from_comments_url("https://example.com/post#comments"),
            None
        );
        assert!(ThreadRef::new("hn", "123").is_ok());
        assert!(ThreadRef::new("hn", "12a").is_err());
        assert!(ThreadRef::new("hn", "").is_err());
        assert!(ThreadRef::new("reddit", "1").is_err());
        let json = serde_json::to_string(&ThreadRef::new("hn", "7").unwrap()).unwrap();
        assert_eq!(json, r#"{"site":"hn","id":"7"}"#);
    }

    #[test]
    fn a_thread_reads_back_from_the_cache_until_it_goes_stale() {
        let conn = db::open(Path::new(":memory:")).unwrap();
        let r = ThreadRef::new("hn", "1").unwrap();
        assert_eq!(cached(&conn, &r).unwrap(), None);
        let t = thread("1", vec![comment("2", vec![comment("3", vec![])])]);
        store(&conn, &t, 1_000_000).unwrap();
        let c = cached(&conn, &r).unwrap().unwrap();
        assert_eq!(c.thread, t);
        assert!(c.is_fresh(1_000_000 + FRESH_SECS - 1));
        assert!(!c.is_fresh(1_000_000 + FRESH_SECS));
        // A later fetch replaces it; a thread nobody fetched for weeks goes.
        store(&conn, &thread("9", vec![]), 1_000_000 + KEEP_CACHE_SECS + 1).unwrap();
        assert_eq!(cached(&conn, &r).unwrap(), None);
        // A row in a shape this build can't read is no cache at all.
        conn.execute(
            "UPDATE fork_discussion_cache SET data = '{\"old\":1}' WHERE thread_id = '9'",
            [],
        )
        .unwrap();
        assert_eq!(
            cached(&conn, &ThreadRef::new("hn", "9").unwrap()).unwrap(),
            None
        );
    }

    #[test]
    fn seen_comments_accumulate_per_thread() {
        let conn = db::open(Path::new(":memory:")).unwrap();
        let r = ThreadRef::new("hn", "1").unwrap();
        let other = ThreadRef::new("hn", "2").unwrap();
        assert_eq!(seen(&conn, &r).unwrap(), None, "never opened");
        mark_seen(&conn, &r, &["a".into(), "b".into()], 100).unwrap();
        mark_seen(&conn, &r, &["b".into(), "c".into()], 200).unwrap();
        assert_eq!(
            seen(&conn, &r).unwrap(),
            Some(vec!["a".into(), "b".into(), "c".into()])
        );
        assert_eq!(seen(&conn, &other).unwrap(), None);
        // Opened with nothing in it yet: a visit all the same.
        mark_seen(&conn, &other, &[], 300).unwrap();
        assert_eq!(seen(&conn, &other).unwrap(), Some(vec![]));
        // Threads not opened for months are forgotten.
        mark_seen(&conn, &other, &[], 300 + KEEP_SEEN_SECS).unwrap();
        assert_eq!(seen(&conn, &r).unwrap(), None);
    }
}
