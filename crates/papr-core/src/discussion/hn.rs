//! Hacker News threads.
//!
//! Two requests per thread, sent together:
//! - `hn.algolia.com/api/v1/items/{id}`: the whole tree in one answer, every
//!   comment's author, time and HTML. Its child order is not HN's.
//! - `hacker-news.firebaseio.com/v0/item/{id}.json`: the story alone, whose
//!   `kids` are the top-level comments in HN's ranking, plus the current
//!   score and comment count. Replies stay in Algolia's (oldest first)
//!   order: ranking them would take one request per comment.
//!
//! Without the Firebase answer the thread still shows, in Algolia's order.
//!
//! Algolia leaves out deleted and dead comments that have no replies. One
//! that has replies comes back without author or text (deleted), or with
//! `[dead]` / `[flagged]` as its text; it is kept as a placeholder so its
//! replies stay in place, and dropped if nothing under it is left.

use super::{count, Comment, Gone, Site, Thread};
use crate::error::{AppError, AppResult};
use crate::ingestion::fetch;
use crate::sanitize;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::collections::HashMap;

const ALGOLIA_ITEM: &str = "https://hn.algolia.com/api/v1/items/";
const FIREBASE_ITEM: &str = "https://hacker-news.firebaseio.com/v0/item/";
const ITEM_PAGE: &str = "https://news.ycombinator.com/item?id=";
/// Relative links in comment HTML resolve against HN itself.
const BASE: &str = "https://news.ycombinator.com/";

/// The HN item id of a comments URL (`news.ycombinator.com/item?id=…`).
pub fn thread_id(comments_url: &str) -> Option<String> {
    let canonical = crate::comments::hn_item_url(comments_url)?;
    canonical.strip_prefix(ITEM_PAGE).map(str::to_owned)
}

/// One item of Algolia's tree.
#[derive(Debug, Deserialize)]
pub(crate) struct AlgoliaItem {
    id: i64,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    created_at_i: Option<i64>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    points: Option<i64>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    children: Vec<AlgoliaItem>,
}

/// The story as Firebase has it: ranking and live counts.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct FirebaseItem {
    #[serde(default)]
    kids: Vec<i64>,
    #[serde(default)]
    score: Option<i64>,
    #[serde(default)]
    descendants: Option<i64>,
    #[serde(default)]
    by: Option<String>,
}

async fn get_json<T: DeserializeOwned>(client: &reqwest::Client, url: &str) -> AppResult<T> {
    let resp = client.get(url).send().await?.error_for_status()?;
    let bytes = fetch::read_capped(resp).await?;
    serde_json::from_slice(&bytes).map_err(|e| AppError::other(format!("{url}: {e}")))
}

/// Read thread `id` from HN.
pub async fn fetch(client: &reqwest::Client, id: &str) -> AppResult<Thread> {
    let tree_url = format!("{ALGOLIA_ITEM}{id}");
    let story_url = format!("{FIREBASE_ITEM}{id}.json");
    let (tree, story) = tokio::join!(
        get_json::<AlgoliaItem>(client, &tree_url),
        // `null` for an id Firebase doesn't know.
        get_json::<Option<FirebaseItem>>(client, &story_url),
    );
    let story = story.unwrap_or_else(|e| {
        log::info!("hn: {id}: no ranking from Firebase ({e})");
        None
    });
    Ok(build_thread(tree?, story))
}

/// The thread from Algolia's tree, its top level ranked by Firebase's `kids`.
pub(crate) fn build_thread(root: AlgoliaItem, story: Option<FirebaseItem>) -> Thread {
    let story = story.unwrap_or_default();
    let mut comments: Vec<Comment> = root.children.into_iter().filter_map(comment).collect();
    rank(&mut comments, &story.kids);
    let shown = count(&comments);
    let text_html = root
        .text
        .as_deref()
        .map(comment_html)
        .filter(|h| !h.trim().is_empty());
    Thread {
        site: Site::Hn,
        id: root.id.to_string(),
        url: format!("{ITEM_PAGE}{}", root.id),
        title: root.title,
        author: root.author.or(story.by),
        points: story.score.or(root.points),
        comment_count: story
            .descendants
            .and_then(|d| usize::try_from(d).ok())
            .unwrap_or(shown)
            .max(shown),
        text_html,
        story_url: root.url.filter(|u| !u.trim().is_empty()),
        created_at: root.created_at_i,
        comments,
    }
}

/// Order top-level comments as Firebase's `kids` lists them. Comments it
/// doesn't list (not there yet) follow, in Algolia's order.
fn rank(comments: &mut [Comment], kids: &[i64]) {
    if kids.is_empty() {
        return;
    }
    let order: HashMap<String, usize> = kids
        .iter()
        .enumerate()
        .map(|(i, k)| (k.to_string(), i))
        .collect();
    comments.sort_by_key(|c| order.get(&c.id).copied().unwrap_or(usize::MAX));
}

/// A comment with its replies, or `None` for one that is gone (deleted,
/// dead) with no replies left, or that isn't a comment at all (a poll
/// option).
fn comment(item: AlgoliaItem) -> Option<Comment> {
    if item.kind.as_deref().is_some_and(|k| k != "comment") {
        return None;
    }
    let children: Vec<Comment> = item.children.into_iter().filter_map(comment).collect();
    let text = item.text.as_deref().map(str::trim).unwrap_or("");
    let gone = if item.author.is_none() || text.is_empty() {
        Some(Gone::Deleted)
    } else if matches!(text, "[dead]" | "[flagged]") {
        Some(Gone::Dead)
    } else {
        None
    };
    if gone.is_some() && children.is_empty() {
        return None;
    }
    Some(Comment {
        id: item.id.to_string(),
        author: if gone.is_none() { item.author } else { None },
        created_at: item.created_at_i,
        html: if gone.is_none() {
            comment_html(text)
        } else {
            String::new()
        },
        gone,
        children,
    })
}

/// HN comment markup as the reader shows it. HN separates paragraphs with a
/// bare `<p>` (the first has none), marks code with `<pre><code>`, and quotes
/// by starting a paragraph with `>` (often in italics). Each paragraph
/// becomes a `<p>`, a quoting one a `<blockquote>` without its `>` (the
/// block marks it; `>>` nests one blockquote in another), and code blocks
/// stay as they are, `>` and all; then the shared allowlist sanitizer has
/// the final say.
pub(crate) fn comment_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 64);
    for segment in raw.split("<p>") {
        let segment = segment.replace("</p>", "");
        // A code block can open a paragraph and prose can follow it.
        let mut rest = segment.as_str();
        while let Some(start) = rest.find("<pre>") {
            paragraph(&mut out, &rest[..start]);
            let block = &rest[start..];
            let end = block
                .find("</pre>")
                .map_or(block.len(), |e| e + "</pre>".len());
            out.push_str(&block[..end]);
            rest = &block[end..];
        }
        paragraph(&mut out, rest);
    }
    sanitize::sanitize(&out, Some(BASE))
}

fn paragraph(out: &mut String, text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    match unquote(text) {
        Some((depth, quoted)) => {
            out.push_str(&"<blockquote>".repeat(depth));
            out.push_str(&quoted);
            out.push_str(&"</blockquote>".repeat(depth));
        }
        None => out.push_str(&format!("<p>{text}</p>")),
    }
}

/// How deep `>>` quotes nest at most; more markers still read as this deep.
const MAX_QUOTE_DEPTH: usize = 3;

/// A quoting paragraph without its leading `>` markers: how many there were
/// (capped at [`MAX_QUOTE_DEPTH`]) and the text that follows them. `None`
/// for a paragraph that doesn't start with `>`, or one that is only `>`.
///
/// HN writes `>` as `&gt;`, with or without a space after it, and often
/// inside italics (`<i>&gt; quoted</i>`); `>>` and `> >` quote a quote. Only
/// the markers at the very start go: a `>` later in the text stays.
fn unquote(text: &str) -> Option<(usize, String)> {
    // Italics may open before the marker; they stay, around the rest.
    let mut rest = text;
    let mut opened = String::new();
    loop {
        rest = rest.trim_start();
        if let Some(r) = rest.strip_prefix("<i>") {
            opened.push_str("<i>");
            rest = r;
        } else if let Some(r) = rest.strip_prefix("<em>") {
            opened.push_str("<em>");
            rest = r;
        } else {
            break;
        }
    }
    let mut depth = 0;
    while let Some(r) = rest.strip_prefix("&gt;").or_else(|| rest.strip_prefix('>')) {
        depth += 1;
        rest = r.trim_start();
    }
    // ">= 5 items" compares; it doesn't quote.
    if depth == 0 || rest.starts_with('=') {
        return None;
    }
    let mut quoted = opened + rest;
    // `<i>&gt;</i> quoted`: italics that held only the marker go with it.
    while let Some(r) = quoted
        .strip_prefix("<i></i>")
        .or_else(|| quoted.strip_prefix("<em></em>"))
    {
        quoted = r.trim_start().to_string();
    }
    if quoted.is_empty() {
        return None;
    }
    Some((depth.min(MAX_QUOTE_DEPTH), quoted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tree(value: serde_json::Value) -> AlgoliaItem {
        serde_json::from_value(value).unwrap()
    }

    fn c(
        id: i64,
        author: Option<&str>,
        text: Option<&str>,
        children: Vec<serde_json::Value>,
    ) -> serde_json::Value {
        json!({
            "id": id, "author": author, "text": text, "type": "comment",
            "created_at_i": 1_796_000_000 + id, "parent_id": 1, "story_id": 1,
            "points": null, "title": null, "url": null, "options": [],
            "children": children,
        })
    }

    fn story(children: Vec<serde_json::Value>) -> serde_json::Value {
        json!({
            "id": 1, "author": "submitter", "type": "story", "title": "A story",
            "url": "https://example.com/a", "text": null, "points": 90,
            "created_at_i": 1_796_000_000, "children": children,
        })
    }

    fn ids(comments: &[Comment]) -> Vec<&str> {
        comments.iter().map(|c| c.id.as_str()).collect()
    }

    #[test]
    fn the_tree_becomes_a_thread() {
        let t = build_thread(
            tree(story(vec![
                c(
                    10,
                    Some("ann"),
                    Some("First<p>Second"),
                    vec![c(11, Some("bob"), Some("reply"), vec![])],
                ),
                c(20, Some("submitter"), Some("from OP"), vec![]),
            ])),
            None,
        );
        assert_eq!(t.site, Site::Hn);
        assert_eq!(t.id, "1");
        assert_eq!(t.url, "https://news.ycombinator.com/item?id=1");
        assert_eq!(t.title.as_deref(), Some("A story"));
        assert_eq!(t.author.as_deref(), Some("submitter"));
        assert_eq!(t.points, Some(90));
        assert_eq!(t.story_url.as_deref(), Some("https://example.com/a"));
        assert_eq!(t.text_html, None);
        assert_eq!(t.comment_count, 3, "counted from the tree without Firebase");
        // Without Firebase, Algolia's order.
        assert_eq!(ids(&t.comments), ["10", "20"]);
        let first = &t.comments[0];
        assert_eq!(first.author.as_deref(), Some("ann"));
        assert_eq!(first.created_at, Some(1_796_000_010));
        assert_eq!(first.html, "<p>First</p><p>Second</p>");
        assert_eq!(ids(&first.children), ["11"]);
        assert_eq!(first.gone, None);
    }

    #[test]
    fn firebase_ranks_the_top_level_and_has_the_live_counts() {
        let t = build_thread(
            tree(story(vec![
                c(
                    10,
                    Some("a"),
                    Some("x"),
                    vec![
                        c(13, Some("d"), Some("x"), vec![]),
                        c(12, Some("c"), Some("x"), vec![]),
                    ],
                ),
                c(20, Some("b"), Some("x"), vec![]),
                c(30, Some("c"), Some("x"), vec![]),
                c(40, Some("d"), Some("posted a moment ago"), vec![]),
            ])),
            Some(FirebaseItem {
                // 99: dead, never in Algolia's tree. 40: not ranked yet.
                kids: vec![30, 99, 10, 20],
                score: Some(321),
                descendants: Some(7),
                by: Some("submitter".into()),
            }),
        );
        assert_eq!(ids(&t.comments), ["30", "10", "20", "40"]);
        // Replies keep Algolia's order.
        assert_eq!(ids(&t.comments[1].children), ["13", "12"]);
        assert_eq!(t.points, Some(321));
        assert_eq!(t.comment_count, 7);
    }

    #[test]
    fn gone_comments_stay_only_as_placeholders_for_their_replies() {
        let t = build_thread(
            tree(story(vec![
                // Deleted with a reply: a placeholder.
                c(
                    10,
                    None,
                    None,
                    vec![c(11, Some("bob"), Some("still here"), vec![])],
                ),
                // Deleted, no replies: dropped.
                c(20, None, None, vec![]),
                // Dead with a reply: a placeholder; flagged with none: dropped.
                c(
                    30,
                    Some("troll"),
                    Some("[dead]"),
                    vec![c(31, Some("eve"), Some("answer"), vec![])],
                ),
                c(40, Some("troll"), Some("[flagged]"), vec![]),
                // A deleted chain with nothing left at the bottom: all dropped.
                c(50, None, None, vec![c(51, None, Some(""), vec![])]),
                // A poll option isn't a comment.
                json!({"id": 60, "type": "pollopt", "author": "submitter", "text": "Yes", "children": []}),
            ])),
            None,
        );
        assert_eq!(ids(&t.comments), ["10", "30"]);
        let deleted = &t.comments[0];
        assert_eq!(deleted.gone, Some(Gone::Deleted));
        assert_eq!(
            (deleted.author.as_deref(), deleted.html.as_str()),
            (None, "")
        );
        assert_eq!(ids(&deleted.children), ["11"]);
        let dead = &t.comments[1];
        assert_eq!(dead.gone, Some(Gone::Dead));
        assert_eq!(dead.author, None, "a dead comment's author isn't shown");
        assert_eq!(dead.html, "");
        assert_eq!(t.comment_count, 4);
        let json = serde_json::to_value(&t.comments[0]).unwrap();
        assert_eq!(json["gone"], "deleted");
        assert!(serde_json::to_value(&t.comments[0].children[0])
            .unwrap()
            .get("gone")
            .is_none());
    }

    #[test]
    fn a_text_post_brings_its_own_text() {
        let mut root = story(vec![]);
        root["url"] = json!(null);
        root["title"] = json!("Ask HN: How do you read feeds?");
        root["text"] = json!("I use <i>RSS</i>.<p>What about you?");
        let t = build_thread(tree(root), None);
        assert_eq!(t.story_url, None);
        assert_eq!(
            t.text_html.as_deref(),
            Some("<p>I use <i>RSS</i>.</p><p>What about you?</p>")
        );
    }

    #[test]
    fn comment_html_keeps_quotes_and_code_and_goes_through_the_sanitizer() {
        // Verbatim HN markup: italic quote, entity-escaped text, a code block
        // running into prose, and a link.
        let raw = "<i>&gt;If distributed proportionally</i><p>Why would it?<p>&gt; plain quote<p>Try:<p><pre><code>  let x = 1;\n  x &lt; 2\n</code></pre>and then <a href=\"https:&#x2F;&#x2F;example.com&#x2F;a?b=1&amp;c=2\" rel=\"nofollow\">this</a>.";
        assert_eq!(
            comment_html(raw),
            "<blockquote><i>If distributed proportionally</i></blockquote>\
             <p>Why would it?</p>\
             <blockquote>plain quote</blockquote>\
             <p>Try:</p>\
             <pre><code>  let x = 1;\n  x &lt; 2\n</code></pre>\
             <p>and then <a href=\"https://example.com/a?b=1&amp;c=2\" rel=\"noopener noreferrer nofollow\">this</a>.</p>"
        );
        // Whatever HN (or a hostile mirror) sends, nothing active survives.
        let hostile = "hi<script>alert(1)</script><p><a href=\"javascript:alert(1)\" onclick=\"x()\">x</a><img src=x onerror=alert(1)><iframe src=\"https://evil\"></iframe>";
        let clean = comment_html(hostile);
        for bad in ["<script", "javascript:", "onclick", "onerror", "<iframe"] {
            assert!(!clean.contains(bad), "{bad} in {clean}");
        }
        // Relative links resolve against HN.
        assert!(comment_html("see <a href=\"item?id=5\">this</a>")
            .contains("href=\"https://news.ycombinator.com/item?id=5\""));
    }

    #[test]
    fn quotes_lose_their_leading_markers_and_nothing_else() {
        let cases = [
            // HN's plain-text quoting, with or without a space, in italics.
            ("&gt; plain", "<blockquote>plain</blockquote>"),
            ("&gt;no space", "<blockquote>no space</blockquote>"),
            (
                "<i>&gt;in italics</i>",
                "<blockquote><i>in italics</i></blockquote>",
            ),
            (
                "<i>&gt; in italics</i>",
                "<blockquote><i>in italics</i></blockquote>",
            ),
            (
                "<i>&gt;</i> marker alone in italics",
                "<blockquote>marker alone in italics</blockquote>",
            ),
            // A quote of a quote nests, however the markers are spaced.
            (
                "&gt;&gt; nested",
                "<blockquote><blockquote>nested</blockquote></blockquote>",
            ),
            (
                "&gt; &gt;nested",
                "<blockquote><blockquote>nested</blockquote></blockquote>",
            ),
            (
                "&gt;&gt;&gt;&gt;&gt; deep",
                "<blockquote><blockquote><blockquote>deep</blockquote></blockquote></blockquote>",
            ),
            // Only the markers at the start go.
            ("&gt; a &gt; b", "<blockquote>a &gt; b</blockquote>"),
            ("a &gt; b", "<p>a &gt; b</p>"),
            ("<i>a</i> &gt; b", "<p><i>a</i> &gt; b</p>"),
            // Not quotes: a comparison, a lone marker.
            ("&gt;= 5 items", "<p>&gt;= 5 items</p>"),
            ("&gt;", "<p>&gt;</p>"),
            // Code keeps every ">", even at the start of a line or a block.
            (
                "&gt; quoted<p><pre><code>&gt; prompt\n$ ls &gt; out\n</code></pre>after",
                "<blockquote>quoted</blockquote>\
                 <pre><code>&gt; prompt\n$ ls &gt; out\n</code></pre>\
                 <p>after</p>",
            ),
        ];
        for (raw, want) in cases {
            assert_eq!(comment_html(raw), want, "for {raw:?}");
        }
    }

    #[test]
    fn only_hn_item_pages_are_hn_threads() {
        assert_eq!(
            thread_id("https://news.ycombinator.com/item?id=50761388").as_deref(),
            Some("50761388")
        );
        assert_eq!(
            thread_id("http://news.ycombinator.com/item?id=7&p=2").as_deref(),
            Some("7")
        );
        assert_eq!(thread_id("https://news.ycombinator.com/user?id=pg"), None);
        assert_eq!(thread_id("https://lobste.rs/s/x"), None);
    }

    /// Algolia's real answer for a thread parses (a trimmed sample of one,
    /// fields as served).
    #[test]
    fn a_real_algolia_answer_parses() {
        let sample = r#"{"author":"afavour","children":[{"author":"andsoitis","children":[],"created_at":"2026-12-04T14:38:12.000Z","created_at_i":1796395092,"id":50761397,"options":[],"parent_id":50761388,"points":null,"story_id":50761388,"text":"You got the title wrong. It is “their” not “the”.","title":null,"type":"comment","url":null}],"created_at":"2026-12-04T14:37:23.000Z","created_at_i":1796395043,"id":50761388,"options":[],"parent_id":null,"points":320,"story_id":50761388,"title":"Richest 0.01% of Americans now hold their largest share of wealth in US history","type":"story","url":"https://bsky.app/profile/steverattner.bsky.social/post/3n3txzafd7s2j"}"#;
        let story = r#"{"by":"afavour","descendants":216,"id":50761388,"kids":[50761397],"score":324,"time":1796395043,"title":"x","type":"story","url":"https://bsky.app/x"}"#;
        let t = build_thread(
            serde_json::from_str(sample).unwrap(),
            serde_json::from_str::<Option<FirebaseItem>>(story).unwrap(),
        );
        assert_eq!(t.comment_count, 216);
        assert_eq!(t.points, Some(324));
        assert_eq!(
            t.comments[0].html,
            "<p>You got the title wrong. It is “their” not “the”.</p>"
        );
        assert!(serde_json::from_str::<Option<FirebaseItem>>("null")
            .unwrap()
            .is_none());
    }

    /// A real thread: HN item 50745275 ("Workers' share of economic pie has
    /// slid to less than 50%"), 349 comments up to 13 levels deep, with a
    /// flagged comment kept over its replies (3, 8 in all), as Algolia and Firebase
    /// answered on 2026-12-04.
    const REAL_ALGOLIA: &str = include_str!("testdata/hn-50745275-algolia.json");
    const REAL_FIREBASE: &str = include_str!("testdata/hn-50745275-firebase.json");
    /// The thread the reader gets for it: the frontend's tests
    /// (src/lib/discussion.test.ts, src/components/CommentsSheet.test.tsx) run
    /// on this file. `PAPR_UPDATE_FIXTURES=1 cargo test` rewrites it.
    const REAL_THREAD: &str = "src/discussion/testdata/hn-50745275-thread.json";

    /// Where each comment sits in Algolia's tree, read straight off the JSON
    /// nesting: its parent (`None` at the top level) and depth. Comments the
    /// reader leaves out — gone (deleted, dead, flagged) with no reply left
    /// under them — are not listed. Each child's own `parent_id` is checked
    /// against the item it is nested in on the way.
    fn algolia_places(value: &serde_json::Value) -> HashMap<String, (Option<String>, usize)> {
        fn walk(
            item: &serde_json::Value,
            parent: Option<&str>,
            depth: usize,
            out: &mut HashMap<String, (Option<String>, usize)>,
        ) -> bool {
            let id = item["id"].as_i64().unwrap().to_string();
            assert_eq!(item["type"], "comment", "{id}");
            assert_eq!(
                item["parent_id"].as_i64().map(|p| p.to_string()).as_deref(),
                Some(parent.unwrap_or(STORY)),
                "{id}: nested under one item, parent_id names another"
            );
            let mut kept_child = false;
            for child in item["children"].as_array().unwrap() {
                kept_child |= walk(child, Some(&id), depth + 1, out);
            }
            let text = item["text"].as_str().unwrap_or("").trim();
            let gone = item["author"].is_null() || matches!(text, "" | "[dead]" | "[flagged]");
            let kept = !gone || kept_child;
            if kept {
                out.insert(id, (parent.map(str::to_string), depth));
            }
            kept
        }
        const STORY: &str = "50745275";
        let mut out = HashMap::new();
        for child in value["children"].as_array().unwrap() {
            walk(child, None, 0, &mut out);
        }
        out
    }

    fn thread_places(
        comments: &[Comment],
        parent: Option<&str>,
        depth: usize,
        out: &mut HashMap<String, (Option<String>, usize)>,
    ) {
        for c in comments {
            assert!(
                out.insert(c.id.clone(), (parent.map(str::to_string), depth))
                    .is_none(),
                "{} appears twice",
                c.id
            );
            thread_places(&c.children, Some(&c.id), depth + 1, out);
        }
    }

    fn real_thread() -> Thread {
        build_thread(
            serde_json::from_str(REAL_ALGOLIA).unwrap(),
            serde_json::from_str::<Option<FirebaseItem>>(REAL_FIREBASE).unwrap(),
        )
    }

    /// Acceptance: true threading. Every comment of a real 349-comment thread
    /// is nested under the same parent, at the same depth, as in HN's tree.
    #[test]
    fn a_real_thread_keeps_every_parent_and_depth() {
        let algolia: serde_json::Value = serde_json::from_str(REAL_ALGOLIA).unwrap();
        let expected = algolia_places(&algolia);
        let thread = real_thread();
        let mut actual = HashMap::new();
        thread_places(&thread.comments, None, 0, &mut actual);

        assert_eq!(expected.len(), 349);
        assert_eq!(count(&thread.comments), 349);
        for (id, place) in &expected {
            assert_eq!(
                actual.get(id),
                Some(place),
                "comment {id}: parent and depth"
            );
        }
        assert_eq!(
            actual.len(),
            expected.len(),
            "no comment the tree doesn't have"
        );
        assert_eq!(
            actual.values().map(|(_, d)| *d).max(),
            Some(12),
            "13 levels"
        );

        // The flagged comment stays, as a placeholder, over its 3 replies (8
        // comments in all).
        let flagged = &actual["50745681"];
        assert_eq!(flagged.1, 1);
        let parent = thread
            .comments
            .iter()
            .find(|c| Some(&c.id) == flagged.0.as_ref())
            .unwrap();
        let placeholder = parent.children.iter().find(|c| c.id == "50745681").unwrap();
        assert_eq!(placeholder.gone, Some(Gone::Dead));
        assert_eq!(placeholder.author, None);
        assert_eq!(placeholder.html, "");
        assert_eq!(placeholder.children.len(), 3);
        assert_eq!(count(&placeholder.children), 8);

        // The top level in HN's ranking (Firebase's kids, minus the dead and
        // deleted ones Algolia leaves out).
        let story: serde_json::Value = serde_json::from_str(REAL_FIREBASE).unwrap();
        let ranked: Vec<String> = story["kids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k.as_i64().unwrap().to_string())
            .filter(|k| expected.get(k).is_some_and(|(p, _)| p.is_none()))
            .collect();
        let top: Vec<&str> = ids(&thread.comments);
        assert_eq!(top, ranked.iter().map(String::as_str).collect::<Vec<_>>());
    }

    /// The thread the frontend's tests use is this adapter's output for it.
    #[test]
    fn the_frontend_fixture_is_this_adapters_thread() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(REAL_THREAD);
        let thread = serde_json::to_value(real_thread()).unwrap();
        if std::env::var_os("PAPR_UPDATE_FIXTURES").is_some() {
            std::fs::write(&path, serde_json::to_string(&thread).unwrap() + "\n").unwrap();
        }
        let fixture: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(
            fixture == thread,
            "{REAL_THREAD} is out of date: rerun with PAPR_UPDATE_FIXTURES=1"
        );
    }
}
