//! Feed parsing (RSS / Atom / JSON Feed via `feed-rs`), feed auto-discovery,
//! and source-type detection for the multi-source aggregation feature.

use crate::comments::{self, ItemComments};
use crate::db::NewArticle;
use crate::error::AppResult;
use crate::models::{Enclosure, SourceType};
use crate::sanitize;
use feed_rs::model::{Entry, Feed as RawFeed};
use scraper::{Html, Selector};
use std::sync::LazyLock;
use url::Url;

/// Metadata + articles extracted from a single feed document.
pub struct ParsedFeed {
    pub title: Option<String>,
    pub site_url: Option<String>,
    pub description: Option<String>,
    pub icon: Option<String>,
    pub articles: Vec<NewArticle>,
}

/// Marker `feed-rs` hands back for any entry that carried no real `<guid>` /
/// `<id>`. `feed-rs`'s default generator synthesises an id by hashing the
/// entry's link + title, which quietly defeats dedup for feeds whose links
/// carry a per-request token (e.g. CNKI, issue #99): the hash — and thus the
/// stored guid — changes on every fetch, so each refresh re-ingests the whole
/// issue as new. We override the generator to emit this sentinel instead, so
/// `map_entry` can recognise "no stable id" and key off title + publish date.
/// The control chars can't appear in a real feed id, so there's no collision
/// with a legitimate guid.
const NO_STABLE_ID: &str = "\u{1}papr:no-stable-id\u{1}";

/// Parse raw feed bytes. `base_url` is the feed URL, used to resolve relatives.
pub fn parse_feed(bytes: &[u8], base_url: &str) -> AppResult<ParsedFeed> {
    let raw: RawFeed = feed_rs::parser::Builder::new()
        .id_generator(|_links, _title, _uri| NO_STABLE_ID.to_string())
        .build()
        .parse(bytes)?;

    let site_url = pick_site_url(&raw.links).or_else(|| Some(base_url.to_string()));
    // `feed-rs` drops RSS `<comments>`, so read it from the raw document. Each
    // RSS `<item>` becomes exactly one entry, in order, so equal counts pair
    // them by position; otherwise fall back to matching on the item link.
    let item_comments = comments::rss_item_comments(bytes);
    let aligned = item_comments.len() == raw.entries.len();
    let articles = raw
        .entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| {
            let explicit = if aligned {
                item_comments[i].comments.clone()
            } else {
                comments_by_link(&item_comments, e)
            };
            map_entry(e, site_url.as_deref().unwrap_or(base_url), explicit)
        })
        .collect();

    Ok(ParsedFeed {
        title: raw.title.map(|t| t.content),
        site_url,
        description: raw.description.map(|t| t.content),
        icon: raw.icon.or(raw.logo).map(|i| i.uri),
        articles,
    })
}

/// The `<comments>` of the RSS item whose `<link>` matches entry `e`'s.
fn comments_by_link(items: &[ItemComments], e: &Entry) -> Option<String> {
    let link = e.links.first()?.href.trim();
    items
        .iter()
        .find(|it| it.link.as_deref().map(str::trim) == Some(link))
        .and_then(|it| it.comments.clone())
}

fn pick_site_url(links: &[feed_rs::model::Link]) -> Option<String> {
    links
        .iter()
        .find(|l| l.rel.as_deref() == Some("alternate"))
        .or_else(|| links.iter().find(|l| l.rel.is_none()))
        .map(|l| l.href.clone())
}

/// Resolve a possibly-relative link href against the feed's base URL.
///
/// `feed_rs::parser::parse` does not carry a base URI, so an Atom feed that
/// uses relative entry links (`<link href="/posts/123">`) yields relative
/// hrefs. Stored unresolved, such a URL breaks "open in browser", full-text
/// extraction and sync URL-matching downstream. Joining against `base` turns
/// it into the absolute URL the rest of the app expects; an already-absolute
/// href is returned unchanged, and an unparseable pair falls back to the raw
/// value rather than dropping the link.
fn resolve_url(href: &str, base: &str) -> String {
    match Url::parse(href) {
        Ok(_) => href.to_string(),
        Err(_) => Url::parse(base)
            .ok()
            .and_then(|b| b.join(href).ok())
            .map(|u| u.to_string())
            .unwrap_or_else(|| href.to_string()),
    }
}

/// Infer an audio/video MIME type from a media URL's file extension, for
/// enclosures whose feed omitted the `type` attribute. Returns `None` for
/// unknown or non-media extensions.
fn mime_from_url(url: &str) -> Option<&'static str> {
    // Strip any query string / fragment before reading the extension.
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let ext = path.rsplit('.').next()?.to_ascii_lowercase();
    match ext.as_str() {
        "mp3" => Some("audio/mpeg"),
        "m4a" | "aac" => Some("audio/aac"),
        "ogg" | "oga" | "opus" => Some("audio/ogg"),
        "wav" => Some("audio/wav"),
        "flac" => Some("audio/flac"),
        "mp4" | "m4v" => Some("video/mp4"),
        "webm" => Some("video/webm"),
        "mov" => Some("video/quicktime"),
        _ => None,
    }
}

/// Clamp a feed-supplied publication date so it never lands in the future.
///
/// Misconfigured or spammy feeds routinely ship entries dated weeks, months,
/// or years ahead. Because the article list sorts on
/// `COALESCE(published_at, fetched_at) DESC`, a single such entry pins itself
/// to the top of the newest-first list permanently, burying genuinely recent
/// articles. A 24-hour grace window absorbs harmless publisher/client clock
/// skew; anything beyond it is clamped down to "now".
pub fn clamp_publish_date(
    date: chrono::DateTime<chrono::Utc>,
) -> chrono::DateTime<chrono::Utc> {
    let now = chrono::Utc::now();
    let cutoff = now + chrono::Duration::hours(24);
    if date > cutoff {
        now
    } else {
        date
    }
}

/// The entry's discussion page: an explicit RSS `<comments>` (resolved
/// against the feed's base, http(s) only), then an Atom
/// `<link rel="replies" type="text/html">`, then the Hacker News fallbacks
/// (see `comments.rs`). A candidate that is only an anchor on the article
/// page (Blogger's `post.html#comment-form`) is skipped, so the next source
/// gets its turn. One equal to the article URL (an Ask HN thread) is kept.
fn pick_comments_url(
    e: &Entry,
    explicit: Option<&str>,
    base: &str,
    url: Option<&str>,
    guid: &str,
    raw_html: &str,
) -> Option<String> {
    let elsewhere = |c: &String| !comments::is_article_anchor(c, url);
    explicit
        .and_then(|c| comments::web_url(&resolve_url(c.trim(), base)))
        .filter(elsewhere)
        .or_else(|| {
            e.links
                .iter()
                .find(|l| {
                    l.rel.as_deref() == Some("replies")
                        && l.media_type.as_deref().is_none_or(|t| t.contains("html"))
                })
                .and_then(|l| comments::web_url(&resolve_url(&l.href, base)))
                .filter(elsewhere)
        })
        .or_else(|| comments::hn_fallback(url, Some(guid), Some(raw_html)))
}

fn map_entry(e: &Entry, base: &str, explicit_comments: Option<String>) -> Option<NewArticle> {
    // Resolve a relative entry link against the feed's base URL — see
    // `resolve_url`. Done before `guid` falls back to the URL so the dedup
    // key is the absolute form too.
    let url = pick_site_url(&e.links).map(|u| resolve_url(&u, base));

    // Title / publish date are needed early so a feed without a stable id can
    // fall back to them for the dedup key (see `guid` below).
    let title = e
        .title
        .as_ref()
        .map(|t| t.content.trim().to_string())
        .filter(|t| !t.is_empty());
    let published_at = e
        .published
        .or(e.updated)
        .map(clamp_publish_date)
        .map(|d| d.to_rfc3339());

    // A real, feed-provided id is the ideal dedup key. `NO_STABLE_ID` means the
    // feed shipped no `<guid>`/`<id>` (see the const), so fall back to a key that
    // stays constant across fetches: title + publish date. Both are stable for a
    // given item, and the date disambiguates distinct items that share a title.
    // `\u{1f}` (unit separator) can't occur in either field, so it's a safe
    // delimiter. If there's not even a title to key on, the URL is all that's
    // left — volatile-token feeds will still duplicate, but that's unavoidable.
    let guid = if !e.id.trim().is_empty() && e.id != NO_STABLE_ID {
        e.id.clone()
    } else if let Some(title) = title.as_deref() {
        format!("{title}\u{1f}{}", published_at.as_deref().unwrap_or(""))
    } else {
        url.clone()?
    };

    let raw_html = e
        .content
        .as_ref()
        .and_then(|c| c.body.clone())
        .or_else(|| e.summary.as_ref().map(|s| s.content.clone()))
        .unwrap_or_default();
    let content_html = if raw_html.is_empty() {
        None
    } else {
        Some(sanitize::sanitize(&raw_html, Some(base)))
    };
    let body_text = sanitize::html_to_text(&raw_html);
    let comments_url = pick_comments_url(
        e,
        explicit_comments.as_deref(),
        base,
        url.as_deref(),
        &guid,
        &raw_html,
    );

    let summary = e
        .summary
        .as_ref()
        .map(|s| sanitize::html_to_text(&s.content))
        .filter(|s| !s.is_empty());

    // Image: prefer a media thumbnail, then any image-typed media content,
    // and finally — for the many feeds that ship no media metadata at all —
    // the first image embedded in the entry body, so card view still has a
    // thumbnail to show.
    let image_url = e
        .media
        .iter()
        .find_map(|m| {
            m.thumbnails
                .first()
                .map(|t| t.image.uri.clone())
                .or_else(|| {
                    m.content.iter().find_map(|c| {
                        let is_img = c
                            .content_type
                            .as_ref()
                            .map(|t| t.ty().as_str() == "image")
                            .unwrap_or(false);
                        if is_img {
                            c.url.as_ref().map(|u| u.to_string())
                        } else {
                            None
                        }
                    })
                })
        })
        .or_else(|| content_html.as_deref().and_then(sanitize::first_image));

    // Enclosures: audio/video media content (podcasts, video). Many real-world
    // podcast feeds ship an `<enclosure>` without a `type` attribute, leaving
    // `content_type` empty — in that case fall back to inferring the kind from
    // the URL's file extension so the episode stays playable.
    let enclosures: Vec<Enclosure> = e
        .media
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|c| {
            let url = c.url.as_ref()?.to_string();
            // `MediaTypeBuf`'s `Display` emits the type/subtype verbatim — it
            // does not canonicalise case. A feed declaring `type="AUDIO/MPEG"`
            // would then fail the `starts_with("audio")` test below and have
            // its episode silently dropped (and the frontend's own
            // case-sensitive `audio`/`video` filter would miss it too).
            // Lowercase the declared type so the kind check is case-insensitive.
            let declared = c
                .content_type
                .as_ref()
                .map(|t| t.to_string().to_ascii_lowercase());
            let mime_type = declared.or_else(|| mime_from_url(&url).map(String::from));
            let is_av = mime_type
                .as_deref()
                .map(|m| m.starts_with("audio") || m.starts_with("video"))
                .unwrap_or(false);
            if is_av {
                Some(Enclosure {
                    url,
                    mime_type,
                    length: c.size.map(|s| s as i64),
                })
            } else {
                None
            }
        })
        .collect();

    Some(NewArticle {
        guid,
        url,
        title: title.unwrap_or_else(|| "(untitled)".into()),
        author: e.authors.first().map(|p| p.name.clone()),
        summary,
        content_html,
        body_text,
        image_url,
        published_at,
        enclosures,
        comments_url,
    })
}

/// Detect the source type from a feed/site URL — drives differentiated UI.
pub fn detect_source_type(url: &str) -> SourceType {
    let parsed = Url::parse(url).ok();
    let host = parsed
        .as_ref()
        .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
        .unwrap_or_default();
    if host.contains("youtube.com") || host.contains("youtu.be") {
        SourceType::Youtube
    } else if host.contains("bsky.app") || host.contains("bsky.social") {
        SourceType::Bluesky
    } else if is_reddit_feed(&host, parsed.as_ref().map(|u| u.path()).unwrap_or("")) {
        // A Reddit subreddit `.rss` feed is fully recognisable from the URL —
        // host plus an `/r/<sub>` path. Classifying it here means an
        // OPML-imported subreddit feed gets its Reddit badge from the start
        // (`import_opml` only ever sees the URL); `normalize_source` already
        // tags the interactive `add_feed` path.
        SourceType::Reddit
    } else {
        // Mastodon and podcast detection happen after parsing (see refine_source_type).
        SourceType::Rss
    }
}

/// True when `host` + `path` look like a Reddit subreddit RSS feed
/// (`reddit.com` or a subdomain such as `www.`/`old.`, with an `/r/<sub>`
/// path). The Reddit front page feed (`/.rss`, no `/r/`) is intentionally
/// excluded — it is a generic aggregate, not a subreddit source.
fn is_reddit_feed(host: &str, path: &str) -> bool {
    let is_reddit_host = host == "reddit.com" || host.ends_with(".reddit.com");
    is_reddit_host && path.split('/').find(|s| !s.is_empty()) == Some("r")
}

/// Refine the source type once a feed has been parsed (e.g. audio enclosures
/// → podcast). `host` is the feed host for Mastodon's `/@user.rss` pattern.
pub fn refine_source_type(initial: SourceType, parsed: &ParsedFeed, feed_url: &str) -> SourceType {
    if initial != SourceType::Rss {
        return initial;
    }
    let has_audio = parsed.articles.iter().any(|a| {
        a.enclosures
            .iter()
            .any(|e| e.mime_type.as_deref().map(|m| m.starts_with("audio")).unwrap_or(false))
    });
    if has_audio {
        return SourceType::Podcast;
    }
    if feed_url.contains("/@") && feed_url.ends_with(".rss") {
        return SourceType::Mastodon;
    }
    // Reddit subreddit feeds are URL-recognisable; re-checking here lets a feed
    // imported before Reddit detection existed self-heal on its next refresh.
    if detect_source_type(feed_url) == SourceType::Reddit {
        return SourceType::Reddit;
    }
    SourceType::Rss
}

/// Given the HTML of a web page, find `<link rel="alternate">` feed URLs.
/// Runs synchronously (uses `scraper`); never hold the result across `.await`.
pub fn discover_feeds(html: &str, page_url: &str) -> Vec<String> {
    static ALTERNATE: LazyLock<Selector> =
        LazyLock::new(|| Selector::parse("link[rel~=alternate]").unwrap());
    let doc = Html::parse_document(html);
    let base = Url::parse(page_url).ok();
    let mut found = Vec::new();
    for el in doc.select(&ALTERNATE) {
        let ty = el.value().attr("type").unwrap_or("").to_lowercase();
        let is_feed = ty.contains("rss") || ty.contains("atom") || ty.contains("json");
        if !is_feed {
            continue;
        }
        if let Some(href) = el.value().attr("href") {
            let resolved = base
                .as_ref()
                .and_then(|b| b.join(href).ok())
                .map(|u| u.to_string())
                .unwrap_or_else(|| href.to_string());
            if !found.contains(&resolved) {
                found.push(resolved);
            }
        }
    }
    found
}

/// Decide whether bytes look like a feed (vs an HTML page) by attempting a parse.
pub fn looks_like_feed(bytes: &[u8]) -> bool {
    feed_rs::parser::parse(bytes).is_ok()
}

#[cfg(test)]
mod tests {
    use super::{clamp_publish_date, detect_source_type, mime_from_url, resolve_url};
    use crate::models::SourceType;
    use chrono::{Duration, Utc};

    #[test]
    fn detects_reddit_subreddit_feed_from_url() {
        // A subreddit `.rss` feed, on any reddit host, is classified as
        // Reddit purely from its URL — so an OPML-imported subreddit feed
        // gets its badge from the first poll, not stuck as plain `rss`.
        for url in [
            "https://www.reddit.com/r/rust/.rss",
            "https://reddit.com/r/rust/.rss",
            "https://old.reddit.com/r/rust/top/.rss",
            "https://www.reddit.com/r/rust/",
        ] {
            assert_eq!(
                detect_source_type(url),
                SourceType::Reddit,
                "expected Reddit for {url}"
            );
        }
    }

    #[test]
    fn reddit_front_page_feed_is_not_classified_as_a_subreddit() {
        // The site-wide aggregate feed (no `/r/<sub>`) is a generic feed.
        assert_eq!(
            detect_source_type("https://www.reddit.com/.rss"),
            SourceType::Rss
        );
    }

    #[test]
    fn non_reddit_url_is_not_classified_as_reddit() {
        // A lookalike host must not be mistaken for Reddit.
        assert_eq!(
            detect_source_type("https://notreddit.com/r/rust/.rss"),
            SourceType::Rss
        );
        assert_eq!(
            detect_source_type("https://example.com/feed.xml"),
            SourceType::Rss
        );
    }

    #[test]
    fn resolve_url_keeps_absolute_links_unchanged() {
        assert_eq!(
            resolve_url("https://other.example.com/post/1", "https://feed.example.com/rss"),
            "https://other.example.com/post/1"
        );
    }

    #[test]
    fn resolve_url_joins_relative_links_against_base() {
        // Root-relative and document-relative hrefs both resolve to absolutes.
        assert_eq!(
            resolve_url("/posts/123", "https://blog.example.com/feed.atom"),
            "https://blog.example.com/posts/123"
        );
        assert_eq!(
            resolve_url("123", "https://blog.example.com/posts/"),
            "https://blog.example.com/posts/123"
        );
    }

    #[test]
    fn resolve_url_falls_back_to_raw_when_base_is_unparseable() {
        assert_eq!(resolve_url("/posts/1", "not a url"), "/posts/1");
    }

    #[test]
    fn clamp_leaves_past_dates_untouched() {
        let past = Utc::now() - Duration::days(30);
        assert_eq!(clamp_publish_date(past), past);
    }

    #[test]
    fn clamp_allows_small_clock_skew() {
        // A few hours ahead — harmless publisher/client clock skew — is kept.
        let slightly_ahead = Utc::now() + Duration::hours(6);
        assert_eq!(clamp_publish_date(slightly_ahead), slightly_ahead);
    }

    #[test]
    fn clamp_pulls_far_future_dates_back_to_now() {
        let far_future = Utc::now() + Duration::days(365);
        let clamped = clamp_publish_date(far_future);
        assert!(clamped < far_future);
        // Clamped to roughly "now" — within a generous tolerance of the call.
        assert!((Utc::now() - clamped).num_seconds().abs() < 5);
    }

    #[test]
    fn infers_audio_and_video_from_extension() {
        assert_eq!(mime_from_url("https://cdn.example.com/ep1.mp3"), Some("audio/mpeg"));
        assert_eq!(mime_from_url("http://x/y/show.m4a"), Some("audio/aac"));
        assert_eq!(mime_from_url("https://x/clip.MP4"), Some("video/mp4"));
        assert_eq!(mime_from_url("https://x/clip.webm"), Some("video/webm"));
    }

    #[test]
    fn ignores_query_and_fragment_when_reading_extension() {
        assert_eq!(
            mime_from_url("https://traffic.example.com/ep.mp3?token=abc&t=1"),
            Some("audio/mpeg")
        );
        assert_eq!(mime_from_url("https://x/ep.m4a#chapter2"), Some("audio/aac"));
    }

    #[test]
    fn returns_none_for_non_media_or_extensionless_urls() {
        assert_eq!(mime_from_url("https://example.com/article.html"), None);
        assert_eq!(mime_from_url("https://example.com/feed"), None);
        assert_eq!(mime_from_url("https://example.com/image.jpg"), None);
    }

    #[test]
    fn enclosure_with_uppercase_mime_is_kept_and_normalised() {
        // A podcast feed whose `<enclosure>` declares an upper/mixed-case
        // `type`. Without case-folding, the audio/video filter would drop the
        // episode entirely, leaving it unplayable and the feed misclassified.
        let rss = br#"<?xml version="1.0"?>
            <rss version="2.0"><channel><title>Pod</title>
              <item>
                <title>Ep 1</title>
                <enclosure url="https://cdn.example.com/ep1.bin"
                           type="AUDIO/MPEG" length="123" />
              </item>
            </channel></rss>"#;
        let parsed = super::parse_feed(rss, "https://example.com/feed").unwrap();
        let enc = &parsed.articles[0].enclosures;
        assert_eq!(enc.len(), 1, "uppercase-typed audio enclosure must survive");
        assert_eq!(enc[0].mime_type.as_deref(), Some("audio/mpeg"));
    }

    // A CNKI-style feed: no `<guid>`, and every `<link>` carries a per-request
    // token that changes between fetches. Two fetches of the *same* item must
    // yield the *same* guid so `(feed_id, guid)` dedup collapses them — otherwise
    // every refresh re-ingests the whole issue as new articles (issue #99).
    fn cnki_like(token: &str) -> Vec<u8> {
        format!(
            r#"<?xml version="1.0"?>
            <rss version="2.0"><channel><title>CNKI</title>
              <item>
                <title>某某研究进展</title>
                <link>https://kns.cnki.net/kcms2/article/abstract?v={token}</link>
                <pubDate>Tue, 01 Jan 2026 00:00:00 GMT</pubDate>
              </item>
            </channel></rss>"#
        )
        .into_bytes()
    }

    #[test]
    fn guidless_feed_with_volatile_url_dedups_by_title_and_date() {
        let a = super::parse_feed(&cnki_like("TOKEN_A"), "https://rss.cnki.net/x").unwrap();
        let b = super::parse_feed(&cnki_like("TOKEN_B"), "https://rss.cnki.net/x").unwrap();
        assert_eq!(
            a.articles[0].guid, b.articles[0].guid,
            "same item across fetches must share a guid despite the changing URL"
        );
        // The URL itself is still captured verbatim (its token differs).
        assert_ne!(a.articles[0].url, b.articles[0].url);
    }

    // ── comments links (Hacker News first, generic `<comments>`) ──

    /// Shape of a news.ycombinator.com/rss item, verbatim apart from ids.
    const HN_OFFICIAL: &str = r#"<rss version="2.0"><channel><title>Hacker News</title>
        <link>https://news.ycombinator.com/</link>
        <item><title>Prelude 9B open European model</title>
          <link>https://openeurollm.eu/blog/prelude-announcement</link>
          <pubDate>Thu, 03 Dec 2026 17:32:51 +0000</pubDate>
          <comments>https://news.ycombinator.com/item?id=50749376</comments>
          <description><![CDATA[<a href="https://news.ycombinator.com/item?id=50749376">Comments</a>]]></description>
        </item>
        <item><title>Ask HN: Something</title>
          <link>https://news.ycombinator.com/item?id=50749999</link>
          <pubDate>Thu, 03 Dec 2026 18:00:00 +0000</pubDate>
          <comments>https://news.ycombinator.com/item?id=50749999</comments>
          <description><![CDATA[<a href="https://news.ycombinator.com/item?id=50749999">Comments</a>]]></description>
        </item>
        </channel></rss>"#;

    /// Shape of an hnrss.org item (`https://hnrss.org/newest?points=200`).
    fn hnrss_item(with_comments_element: bool) -> String {
        let comments = if with_comments_element {
            "<comments>https://news.ycombinator.com/item?id=50751083</comments>"
        } else {
            ""
        };
        format!(
            r#"<rss version="2.0" xmlns:dc="http://purl.org/dc/elements/1.1/"><channel>
            <title>Hacker News: Newest</title><link>https://news.ycombinator.com/newest</link>
            <item><title><![CDATA[NixOS 26.11]]></title><description><![CDATA[
<p>Article URL: <a href="https://nixos.org/blog/announcements/2026/nixos-2611/">https://nixos.org/blog/announcements/2026/nixos-2611/</a></p>
<p>Comments URL: <a href="https://news.ycombinator.com/item?id=50751083">https://news.ycombinator.com/item?id=50751083</a></p>
<p>Points: 301</p>
<p># Comments: 124</p>
]]></description><pubDate>Thu, 03 Dec 2026 19:24:34 +0000</pubDate>
            <link>https://nixos.org/blog/announcements/2026/nixos-2611/</link>
            <dc:creator>lostmsu</dc:creator>{comments}
            <guid isPermaLink="false">article-50751083</guid></item>
            </channel></rss>"#
        )
    }

    #[test]
    fn rss_comments_element_becomes_the_comments_url() {
        let p = super::parse_feed(HN_OFFICIAL.as_bytes(), "https://news.ycombinator.com/rss").unwrap();
        assert_eq!(
            p.articles[0].comments_url.as_deref(),
            Some("https://news.ycombinator.com/item?id=50749376")
        );
        // An Ask HN item links to its own thread: `<comments>` equals the
        // article URL exactly, and the button stays.
        assert_eq!(
            p.articles[1].comments_url.as_deref(),
            Some("https://news.ycombinator.com/item?id=50749999")
        );
    }

    #[test]
    fn generic_comments_element_is_not_hn_specific() {
        let rss = br#"<rss version="2.0"><channel><title>Blog</title><link>https://blog.example.com/</link>
            <item><title>Post</title><link>https://blog.example.com/post</link>
              <guid>post-1</guid><comments>/forum/post-1</comments></item>
            <item><title>No comments</title><link>https://blog.example.com/quiet</link>
              <guid>post-2</guid></item>
            <item><title>Mail</title><guid>post-3</guid><comments>mailto:me@example.com</comments></item>
            <item><title>Blogger</title><link>http://blog.example.com/2026/12/post.html</link>
              <guid>post-4</guid>
              <comments>http://blog.example.com/2026/12/post.html#comment-form</comments></item>
            <item><title>Thread</title><link>https://blog.example.com/forum/t/5</link>
              <guid>post-5</guid><comments>https://blog.example.com/forum/t/5</comments></item>
            </channel></rss>"#;
        let p = super::parse_feed(rss, "https://blog.example.com/feed").unwrap();
        // Relative `<comments>` resolves against the feed's site.
        assert_eq!(
            p.articles[0].comments_url.as_deref(),
            Some("https://blog.example.com/forum/post-1")
        );
        assert_eq!(p.articles[1].comments_url, None, "an item without <comments> has none");
        assert_eq!(p.articles[2].comments_url, None, "non-http(s) links are dropped");
        // Blogger's `<comments>` is the post itself plus a fragment: no button.
        assert_eq!(p.articles[3].comments_url, None, "an anchor on the article is not a comments page");
        // `<comments>` equal to the article URL (the item *is* the thread): kept.
        assert_eq!(
            p.articles[4].comments_url.as_deref(),
            Some("https://blog.example.com/forum/t/5")
        );
    }

    #[test]
    fn hnrss_comments_element_and_description_fallback() {
        let with = super::parse_feed(hnrss_item(true).as_bytes(), "https://hnrss.org/newest").unwrap();
        assert_eq!(
            with.articles[0].comments_url.as_deref(),
            Some("https://news.ycombinator.com/item?id=50751083")
        );
        // Without the element (and with a guid that isn't an HN URL), the
        // "Comments URL:" line in the description still yields the thread.
        let without =
            super::parse_feed(hnrss_item(false).as_bytes(), "https://hnrss.org/newest").unwrap();
        assert_eq!(
            without.articles[0].comments_url.as_deref(),
            Some("https://news.ycombinator.com/item?id=50751083")
        );
    }

    #[test]
    fn atom_replies_link_is_a_comments_url() {
        let atom = br#"<?xml version="1.0"?>
            <feed xmlns="http://www.w3.org/2005/Atom"><title>A</title><id>urn:a</id>
              <updated>2026-01-01T00:00:00Z</updated>
              <entry><title>E</title><id>urn:e</id><updated>2026-01-01T00:00:00Z</updated>
                <link href="https://example.com/e"/>
                <link rel="replies" type="text/html" href="https://example.com/e/comments"/>
              </entry>
              <entry><title>F</title><id>urn:f</id><updated>2026-01-01T00:00:00Z</updated>
                <link href="https://example.com/f"/>
                <link rel="replies" type="application/atom+xml" href="https://example.com/f/comments.atom"/>
              </entry>
              <entry><title>G</title><id>urn:g</id><updated>2026-01-01T00:00:00Z</updated>
                <link href="https://example.com/g"/>
                <link rel="replies" type="text/html" href="https://example.com/g#comments"/>
              </entry>
            </feed>"#;
        let p = super::parse_feed(atom, "https://example.com/atom").unwrap();
        assert_eq!(p.articles[0].comments_url.as_deref(), Some("https://example.com/e/comments"));
        assert_eq!(p.articles[1].comments_url, None, "a comments *feed* is not a page");
        assert_eq!(p.articles[2].comments_url, None, "an anchor on the article is not a comments page");
    }

    #[test]
    fn guidless_feed_keeps_distinct_titles_distinct() {
        // Two different articles sharing a publish date must not collapse.
        let rss = r#"<?xml version="1.0"?>
            <rss version="2.0"><channel><title>CNKI</title>
              <item><title>甲文章</title>
                <link>https://kns.cnki.net/a?v=1</link>
                <pubDate>Tue, 01 Jan 2026 00:00:00 GMT</pubDate></item>
              <item><title>乙文章</title>
                <link>https://kns.cnki.net/b?v=2</link>
                <pubDate>Tue, 01 Jan 2026 00:00:00 GMT</pubDate></item>
            </channel></rss>"#;
        let p = super::parse_feed(rss.as_bytes(), "https://rss.cnki.net/x").unwrap();
        assert_ne!(p.articles[0].guid, p.articles[1].guid);
    }
}
