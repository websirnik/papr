//! Discussion ("comments") page URLs for articles.
//!
//! The reader shows a comments button for an article that has a discussion
//! page — Hacker News first, but nothing here is HN-only. Sources, in order:
//!
//! 1. RSS 2.0 `<comments>` on the item. `feed-rs` drops this element, so
//!    [`rss_item_comments`] re-reads the raw document for it.
//! 2. Atom `<link rel="replies" type="text/html">` (RFC 4685 threading), which
//!    `feed-rs` keeps as an ordinary link.
//! 3. Hacker News fallbacks ([`hn_fallback`]) for items that carry no
//!    element of their own, and for articles stored before this existed:
//!    - a guid that is itself `news.ycombinator.com/item?id=…` (hnrss);
//!    - hnrss.org's description line `Comments URL: <a href="…">`;
//!    - news.ycombinator.com/rss's description, a lone `<a href="…item?id=…">Comments</a>`.
//!
//! The content fallbacks only take a link that is *labelled* as the comments
//! link. Digest feeds such as "Hacker News Daily" embed a dozen HN item links
//! per entry, and none of those is the entry's own discussion.
//!
//! A candidate that is the article's own page ([`is_article_page`]) is
//! skipped at every step: Blogger's `<comments>` is the post itself with
//! `#comment-form`, and an Ask HN item *is* its thread. Opening either would
//! just show the article again, and the reader's original-page button already
//! does that.

use quick_xml::events::Event;
use quick_xml::Reader;
use scraper::{Html, Node, Selector};
use std::sync::LazyLock;
use url::Url;

/// One RSS `<item>`'s `<link>` and `<comments>`, in document order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ItemComments {
    pub link: Option<String>,
    pub comments: Option<String>,
}

/// Normalise a candidate URL: trimmed, absolute, and http(s) only. Anything
/// else (`mailto:`, `javascript:`, a bare anchor, garbage) is rejected, so the
/// reader never routes a non-web address into its web view.
pub fn web_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let url = Url::parse(raw).ok()?;
    match url.scheme() {
        "http" | "https" if url.host_str().is_some() => Some(url.to_string()),
        _ => None,
    }
}

/// Read every RSS `<item>`'s `<link>` and unprefixed `<comments>` from the raw
/// feed document. Works for RSS 2.0 and RSS 1.0 (`<item>` under `rdf:RDF`).
///
/// Only an *unprefixed* `<comments>` counts: `<slash:comments>` is a comment
/// count and `<wfw:commentRss>` a comments feed, neither a page to open.
///
/// Returns an empty list when the document is not well-formed enough to walk
/// to the end, so a caller aligning these with `feed-rs` entries by position
/// never pairs an item with the wrong comments link.
pub fn rss_item_comments(bytes: &[u8]) -> Vec<ItemComments> {
    let mut reader = Reader::from_reader(bytes);
    let mut buf = Vec::new();
    let mut items = Vec::new();
    // Depth of the open element stack, and the depth the current `<item>` sits at.
    let mut depth = 0usize;
    let mut item_depth: Option<usize> = None;
    let mut current = ItemComments::default();
    // The direct `<item>` child whose text is being collected, if any.
    let mut field: Option<Field> = None;
    let mut text = String::new();

    loop {
        let event = match reader.read_event_into(&mut buf) {
            Ok(e) => e,
            Err(_) => return Vec::new(),
        };
        match event {
            Event::Start(e) => {
                depth += 1;
                let name = e.name();
                match item_depth {
                    None if name.as_ref() == b"item" => {
                        item_depth = Some(depth);
                        current = ItemComments::default();
                    }
                    Some(d) if depth == d + 1 => {
                        field = match name.as_ref() {
                            b"comments" => Some(Field::Comments),
                            b"link" => Some(Field::Link),
                            _ => None,
                        };
                        text.clear();
                    }
                    _ => {}
                }
            }
            Event::Empty(e) => {
                if item_depth.is_none() && e.name().as_ref() == b"item" {
                    items.push(ItemComments::default());
                }
            }
            Event::Text(e) if field.is_some() => match e.unescape() {
                Ok(t) => text.push_str(&t),
                Err(_) => text.push_str(&String::from_utf8_lossy(&e)),
            },
            Event::CData(e) if field.is_some() => {
                text.push_str(&String::from_utf8_lossy(&e));
            }
            Event::End(e) => {
                match (item_depth, field) {
                    (Some(d), Some(f)) if depth == d + 1 => {
                        let value = text.trim();
                        let slot = match f {
                            Field::Comments => &mut current.comments,
                            Field::Link => &mut current.link,
                        };
                        // First non-empty occurrence wins.
                        if slot.is_none() && !value.is_empty() {
                            *slot = Some(value.to_string());
                        }
                        field = None;
                    }
                    (Some(d), None) if depth == d && e.name().as_ref() == b"item" => {
                        items.push(std::mem::take(&mut current));
                        item_depth = None;
                    }
                    _ => {}
                }
                depth = depth.saturating_sub(1);
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    items
}

#[derive(Debug, Clone, Copy)]
enum Field {
    Comments,
    Link,
}

/// The canonical HN discussion URL when `raw` is a Hacker News item page
/// (`https://news.ycombinator.com/item?id=123`), else `None`.
pub fn hn_item_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if !url.host_str()?.eq_ignore_ascii_case("news.ycombinator.com") || url.path() != "/item" {
        return None;
    }
    let id = url.query_pairs().find(|(k, _)| k == "id")?.1;
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(format!("https://news.ycombinator.com/item?id={id}"))
}

/// True when `comments` is the article's own page: the same URL once the
/// fragment is ignored (`post.html#comment-form` vs `post.html`). Hacker News
/// item URLs compare by item id, so `http://` vs `https://` spellings of one
/// thread still match. False when either side is missing or unparseable.
pub fn is_article_page(comments: &str, article_url: Option<&str>) -> bool {
    let Some(article) = article_url else {
        return false;
    };
    let page = |raw: &str| -> Option<Url> {
        let canonical = hn_item_url(raw).unwrap_or_else(|| raw.trim().to_string());
        let mut url = Url::parse(&canonical).ok()?;
        url.set_fragment(None);
        Some(url)
    };
    match (page(comments), page(article)) {
        (Some(c), Some(a)) => c == a,
        _ => false,
    }
}

/// Hacker News fallbacks for an item without an explicit comments element —
/// see the module docs. `url` is the article's own link, used only to skip a
/// candidate that is that same page. `content_html` may be the raw feed
/// description or the sanitized stored body; both keep the anchors these
/// checks look for.
pub fn hn_fallback(
    url: Option<&str>,
    guid: Option<&str>,
    content_html: Option<&str>,
) -> Option<String> {
    let elsewhere = |c: &String| !is_article_page(c, url);
    guid.and_then(hn_item_url).filter(elsewhere).or_else(|| {
        content_html
            .and_then(labelled_comments_link)
            .filter(elsewhere)
    })
}

/// A comments link the description itself labels as one: hnrss's
/// `Comments URL: <a href="…">`, or news.ycombinator.com/rss's
/// `<a href="…item?id=…">Comments</a>`.
fn labelled_comments_link(html: &str) -> Option<String> {
    // Cheap pre-check: skip the HTML parse for the vast majority of bodies.
    if !html.contains("Comments") {
        return None;
    }
    static ANCHOR: LazyLock<Selector> = LazyLock::new(|| Selector::parse("a[href]").unwrap());
    let doc = Html::parse_fragment(html);
    for a in doc.select(&ANCHOR) {
        let Some(href) = a.value().attr("href") else {
            continue;
        };
        // hnrss: the text node right before the anchor ends with the label.
        let labelled = a
            .prev_sibling()
            .and_then(|n| match n.value() {
                Node::Text(t) => Some(t.trim_end().ends_with("Comments URL:")),
                _ => None,
            })
            .unwrap_or(false);
        if labelled {
            if let Some(u) = web_url(href) {
                return Some(u);
            }
        }
        // news.ycombinator.com/rss: an HN item link whose text is "Comments".
        let text: String = a.text().collect();
        if text.trim() == "Comments" {
            if let Some(u) = hn_item_url(href) {
                return Some(u);
            }
        }
    }
    None
}

/// The comments URL to show for a stored article: the one recorded at
/// ingestion, else whatever the HN fallbacks can recover from the stored row.
/// This is what lets articles fetched before the column existed (or by an
/// upstream build that doesn't write it) still get their button. A stored
/// link that is the article's own page is dropped here too, so rows saved
/// before that rule existed lose a pointless button.
pub fn resolve_stored(
    stored: Option<String>,
    url: Option<&str>,
    guid: Option<&str>,
    content_html: Option<&str>,
) -> Option<String> {
    stored
        .as_deref()
        .and_then(web_url)
        .filter(|c| !is_article_page(c, url))
        .or_else(|| hn_fallback(url, guid, content_html))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_unprefixed_comments_per_item_in_order() {
        let rss = br#"<?xml version="1.0"?>
            <rss version="2.0" xmlns:slash="http://purl.org/rss/1.0/modules/slash/"
                 xmlns:wfw="http://wellformedweb.org/CommentAPI/">
            <channel><title>T</title><link>https://example.com/</link>
              <item>
                <title>One</title><link>https://example.com/1</link>
                <comments>https://example.com/1#comments</comments>
                <slash:comments>12</slash:comments>
                <wfw:commentRss>https://example.com/1/feed</wfw:commentRss>
              </item>
              <item><title>Two</title><link>https://example.com/2</link></item>
              <item>
                <title>Three</title>
                <comments><![CDATA[ https://example.com/3?a=1&b=2 ]]></comments>
              </item>
              <item><title>Four</title><comments>https://example.com/4?a=1&amp;b=2</comments></item>
            </channel></rss>"#;
        let items = rss_item_comments(rss);
        assert_eq!(items.len(), 4);
        assert_eq!(
            items[0].comments.as_deref(),
            Some("https://example.com/1#comments")
        );
        assert_eq!(items[0].link.as_deref(), Some("https://example.com/1"));
        assert_eq!(items[1].comments, None);
        assert_eq!(
            items[2].comments.as_deref(),
            Some("https://example.com/3?a=1&b=2")
        );
        assert_eq!(
            items[3].comments.as_deref(),
            Some("https://example.com/4?a=1&b=2")
        );
    }

    #[test]
    fn slash_comments_count_alone_is_not_a_comments_link() {
        let rss = br#"<rss version="2.0" xmlns:slash="http://purl.org/rss/1.0/modules/slash/">
            <channel><item><title>x</title><slash:comments>3</slash:comments></item></channel></rss>"#;
        assert_eq!(rss_item_comments(rss), vec![ItemComments::default()]);
    }

    #[test]
    fn malformed_document_yields_nothing() {
        assert!(rss_item_comments(b"<rss><channel><item><comments>x</item>").is_empty());
    }

    #[test]
    fn recognises_hn_item_urls() {
        assert_eq!(
            hn_item_url("https://news.ycombinator.com/item?id=50735572").as_deref(),
            Some("https://news.ycombinator.com/item?id=50735572")
        );
        assert_eq!(
            hn_item_url("http://news.ycombinator.com/item?id=1&p=2").as_deref(),
            Some("https://news.ycombinator.com/item?id=1")
        );
        assert_eq!(hn_item_url("https://news.ycombinator.com/"), None);
        assert_eq!(
            hn_item_url("https://news.ycombinator.com/item?id=abc"),
            None
        );
        assert_eq!(hn_item_url("https://example.com/item?id=1"), None);
    }

    #[test]
    fn hnrss_description_label_is_a_fallback() {
        // Verbatim shape of an hnrss.org item body as stored after sanitizing.
        let html = r#"<p>Article URL: <a href="https://www.dwarkesh.com/p/x" rel="noopener noreferrer nofollow">https://www.dwarkesh.com/p/x</a></p>
<p>Comments URL: <a href="https://news.ycombinator.com/item?id=50735572" rel="noopener noreferrer nofollow">https://news.ycombinator.com/item?id=50735572</a></p>
<p>Points: 849</p>
<p># Comments: 550</p>"#;
        assert_eq!(
            hn_fallback(
                Some("https://www.dwarkesh.com/p/x"),
                Some("guid-1"),
                Some(html)
            )
            .as_deref(),
            Some("https://news.ycombinator.com/item?id=50735572")
        );
    }

    #[test]
    fn official_hn_description_link_is_a_fallback() {
        let html = r#"<a href="https://news.ycombinator.com/item?id=50749376">Comments</a>"#;
        assert_eq!(
            hn_fallback(Some("https://openeurollm.eu/blog/x"), None, Some(html)).as_deref(),
            Some("https://news.ycombinator.com/item?id=50749376")
        );
    }

    #[test]
    fn hn_guid_is_the_thread_unless_the_article_is_the_thread() {
        // hnrss: the guid is the HN thread, the link the story elsewhere.
        assert_eq!(
            hn_fallback(
                Some("https://example.com/a"),
                Some("https://news.ycombinator.com/item?id=8"),
                None
            )
            .as_deref(),
            Some("https://news.ycombinator.com/item?id=8")
        );
        // Ask HN / text posts link to the thread itself: no separate page,
        // however the two are spelled and whichever fallback offers it.
        let ask = "https://news.ycombinator.com/item?id=7";
        assert_eq!(hn_fallback(Some(ask), Some(ask), None), None);
        assert_eq!(
            hn_fallback(
                Some("http://news.ycombinator.com/item?id=7"),
                Some(ask),
                None
            ),
            None
        );
        let desc = r#"<p>Comments URL: <a href="https://news.ycombinator.com/item?id=7">…</a></p>"#;
        assert_eq!(hn_fallback(Some(ask), None, Some(desc)), None);
        // An item URL alone is never its own comments page any more.
        assert_eq!(hn_fallback(Some(ask), None, None), None);
    }

    #[test]
    fn a_link_to_the_article_itself_is_not_a_comments_page() {
        let post = "http://blog.example.com/2026/12/post.html";
        // Blogger: `<comments>` is the post with a fragment.
        assert!(is_article_page(&format!("{post}#comment-form"), Some(post)));
        assert!(is_article_page(post, Some(&format!("{post}#top"))));
        // Anything else is a different page, however close.
        assert!(!is_article_page(
            &format!("{post}?showComment=1"),
            Some(post)
        ));
        assert!(!is_article_page(
            "http://blog.example.com/2026/12/other.html",
            Some(post)
        ));
        assert!(!is_article_page(&format!("{post}#comment-form"), None));
        assert!(!is_article_page("not a url", Some(post)));
        // A stored one (saved before the rule) is dropped at read time, and
        // the fallbacks still get their turn.
        assert_eq!(
            resolve_stored(Some(format!("{post}#comment-form")), Some(post), None, None),
            None
        );
        assert_eq!(
            resolve_stored(
                Some(format!("{post}#comment-form")),
                Some(post),
                Some("https://news.ycombinator.com/item?id=9"),
                None
            )
            .as_deref(),
            Some("https://news.ycombinator.com/item?id=9")
        );
    }

    #[test]
    fn unlabelled_hn_links_in_a_digest_are_ignored() {
        // "Hacker News Daily" entries link ten HN threads each; none of them
        // is the entry's own discussion.
        let html = r#"<ul><li><span><a href="https://example.com/story">Story</a></span><br>
            <span><a href="https://news.ycombinator.com/item?id=50603845">(comments)</a></span></li></ul>"#;
        assert_eq!(
            hn_fallback(
                Some("https://www.daemonology.net/hn-daily/2026-11-23.html"),
                None,
                Some(html)
            ),
            None
        );
    }

    #[test]
    fn rejects_non_web_urls() {
        assert_eq!(web_url("mailto:a@b.c"), None);
        assert_eq!(web_url("javascript:alert(1)"), None);
        assert_eq!(web_url("/relative"), None);
        assert_eq!(
            web_url(" https://example.com/x ").as_deref(),
            Some("https://example.com/x")
        );
        assert_eq!(
            resolve_stored(Some("javascript:alert(1)".into()), None, None, None),
            None
        );
    }
}
