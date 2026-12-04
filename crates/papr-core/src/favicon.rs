//! Feed favicons: find the icon of the website a feed belongs to and fetch its
//! bytes, so the app can show it from the database and never touch the
//! network to render it.
//!
//! Resolution, per feed:
//! 1. The page to read: the feed's site link, or the feed URL's origin when the
//!    feed names none ([`icon_page`]). Every github.com feed (commits, releases,
//!    tags) reads `https://github.com/`, so they all get the GitHub icon.
//! 2. That page's `<link rel="icon" | "shortcut icon" | "apple-touch-icon" |
//!    "mask-icon">` candidates ([`icon_links`]), best first for a 16–32 px
//!    display ([`rank`]).
//! 3. `/favicon.ico` at the page's origin when no candidate yields an image.
//!
//! Every fetch follows redirects, sends a browser User-Agent, is time-boxed and
//! size-capped, and a response only counts if its bytes are an image
//! ([`sniff_image`]); an HTML error page served as `favicon.png` is skipped.
//!
//! Storage and scheduling live elsewhere: `db::store_feed_icon` and friends
//! keep the bytes on the feed row, and the desktop app runs the background
//! backfill.

use reqwest::header::{ACCEPT, CONTENT_TYPE, USER_AGENT};
use reqwest::Client;
use scraper::{Html, Selector};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

/// Sent with every favicon request. Some sites answer non-browser agents with
/// a bot wall or a stripped page that names no icons.
pub const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
     AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15";

/// Per-request time limit (connect + body).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
/// A home page is read only for its `<head>`; anything past this is ignored.
const MAX_PAGE_BYTES: usize = 2 * 1024 * 1024;
/// Larger than any sensible favicon (a 180 px PNG is ~20 KB).
const MAX_ICON_BYTES: usize = 1024 * 1024;
/// How many `<link>` candidates to try before falling back to `/favicon.ico`.
const MAX_LINK_CANDIDATES: usize = 4;
/// Icon pages resolved at once during a backfill.
const CONCURRENCY: usize = 6;
/// The edge, in pixels, an icon is ideally drawn at: 16 CSS px at 2×.
const TARGET_EDGE: u32 = 32;

/// A fetched icon, ready to store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Icon {
    /// Where the bytes came from (after redirects).
    pub source_url: String,
    /// The sniffed media type, e.g. `image/png`.
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// Which `rel` a `<link>` candidate was declared with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    /// `icon`, `shortcut icon`, `alternate icon`.
    Icon,
    /// `apple-touch-icon` (usually 180 px, often on an opaque tile).
    AppleTouch,
    /// Safari's monochrome pinned-tab `mask-icon`: an SVG meant to be tinted,
    /// so a last resort for a colour favicon.
    Mask,
}

/// A `<link>` icon candidate from a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IconLink {
    pub url: String,
    pub kind: LinkKind,
    /// Edges listed in `sizes` (`"16x16 32x32"` → `[16, 32]`).
    pub sizes: Vec<u32>,
    /// `sizes="any"`: a scalable icon.
    pub any_size: bool,
    /// The `type` attribute, lowercased.
    pub mime: Option<String>,
}

/// Whether `url` points at Google's favicon service (`google.com/s2/favicons`,
/// or the `gstatic.com/faviconV2` address it redirects to).
///
/// Papr never stores or fetches these: the address carries the feed's domain,
/// so every load tells Google which sites the user reads, and from which IP.
/// Icons come only from the feed's own site.
pub fn is_google_favicon_service(url: &str) -> bool {
    let Ok(u) = Url::parse(url.trim()) else {
        return false;
    };
    let host = u.host_str().unwrap_or_default().to_ascii_lowercase();
    let path = u.path().to_ascii_lowercase();
    let google = host.split('.').any(|label| label == "google");
    (google && path.starts_with("/s2/"))
        || ((host == "gstatic.com" || host.ends_with(".gstatic.com")) && path.contains("favicon"))
}

/// The page whose HTML names the feed's icon, or `None` when neither the site
/// link nor the feed URL is a web address.
pub fn icon_page(site_url: Option<&str>, feed_url: &str) -> Option<Url> {
    let web = |raw: &str| {
        Url::parse(raw.trim())
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())
    };
    let page = site_url.and_then(web).or_else(|| {
        let mut origin = web(feed_url)?;
        origin.set_path("/");
        origin.set_query(None);
        origin.set_fragment(None);
        Some(origin)
    })?;
    // One icon for all of github.com: a repo's commit, release and tag feeds
    // (and their repo pages) carry the site's own favicon.
    let host = page.host_str().unwrap_or_default().to_ascii_lowercase();
    if host == "github.com" || host == "www.github.com" {
        return Url::parse("https://github.com/").ok();
    }
    Some(page)
}

/// The `<link>` icon candidates declared in `html`, in document order, with
/// `href`s resolved against the page's `<base href>` (or `page_url`). Only
/// http(s) targets are kept.
pub fn icon_links(html: &str, page_url: &Url) -> Vec<IconLink> {
    let doc = Html::parse_document(html);
    let base_sel = Selector::parse("base[href]").expect("static selector");
    let base = doc
        .select(&base_sel)
        .next()
        .and_then(|b| b.value().attr("href"))
        .and_then(|h| page_url.join(h.trim()).ok())
        .unwrap_or_else(|| page_url.clone());

    let link_sel = Selector::parse("link[rel][href]").expect("static selector");
    let mut out = Vec::new();
    for link in doc.select(&link_sel) {
        let el = link.value();
        let rel = el.attr("rel").unwrap_or_default().to_ascii_lowercase();
        let tokens: Vec<&str> = rel.split_ascii_whitespace().collect();
        let kind = if tokens.contains(&"mask-icon") {
            LinkKind::Mask
        } else if tokens
            .iter()
            .any(|t| *t == "apple-touch-icon" || *t == "apple-touch-icon-precomposed")
        {
            LinkKind::AppleTouch
        } else if tokens.contains(&"icon") {
            LinkKind::Icon
        } else {
            continue;
        };
        let href = el.attr("href").unwrap_or_default().trim();
        let Ok(url) = base.join(href) else { continue };
        if !matches!(url.scheme(), "http" | "https") || is_google_favicon_service(url.as_str()) {
            continue;
        }
        let sizes_attr = el.attr("sizes").unwrap_or_default().to_ascii_lowercase();
        let any_size = sizes_attr.split_ascii_whitespace().any(|s| s == "any");
        let sizes = sizes_attr
            .split_ascii_whitespace()
            .filter_map(|s| {
                let (w, h) = s.split_once('x')?;
                Some(w.parse::<u32>().ok()?.max(h.parse::<u32>().ok()?))
            })
            .filter(|&e| e > 0)
            .collect();
        out.push(IconLink {
            url: url.to_string(),
            kind,
            sizes,
            any_size,
            mime: el.attr("type").map(|t| t.trim().to_ascii_lowercase()),
        });
    }
    out
}

/// Order candidates best first for a 16–32 px display.
///
/// A raster icon of 32–64 px wins (closest to 32 first), then a scalable SVG,
/// then a raster up to 256 px, then one of unknown size, then a bare
/// `apple-touch-icon` (180 px by convention), then anything under 32 px, then
/// anything huge, and the monochrome `mask-icon` last. Ties keep document
/// order.
pub fn rank(mut links: Vec<IconLink>) -> Vec<IconLink> {
    links.sort_by_key(score);
    links
}

fn score(link: &IconLink) -> (u8, u32) {
    if link.kind == LinkKind::Mask {
        return (9, 0);
    }
    let path = link
        .url
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let svg = link.mime.as_deref().is_some_and(|m| m.contains("svg")) || path.ends_with(".svg");
    if svg || link.any_size {
        return (1, 0);
    }
    // Of several listed sizes, the one that suits the target best; a size
    // under the target counts as a worse fit than one the same distance over.
    let fit = |e: u32| {
        if e >= TARGET_EDGE {
            e - TARGET_EDGE
        } else {
            (TARGET_EDGE - e) * 4
        }
    };
    match link.sizes.iter().copied().min_by_key(|&e| fit(e)) {
        Some(e) if (TARGET_EDGE..=64).contains(&e) => (0, fit(e)),
        Some(e) if e > 64 && e <= 256 => (2, fit(e)),
        Some(e) if e < TARGET_EDGE => (5, fit(e)),
        Some(e) => (6, fit(e)),
        None if link.kind == LinkKind::AppleTouch => (4, 0),
        None => (3, 0),
    }
}

/// The media type of `bytes` if they are an image, else `None`.
///
/// The bytes decide, not the header: favicons are routinely served as
/// `application/octet-stream` or `text/plain`, and a missing one is often an
/// HTML page with status 200. A header claiming `image/*` is trusted only for
/// formats without a signature check here (AVIF, …) and never for markup.
pub fn sniff_image(bytes: &[u8], content_type: Option<&str>) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let magic: Option<&str> = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0, 0, 1, 0]) {
        Some("image/x-icon")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    };
    if let Some(m) = magic {
        return Some(m.to_string());
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(2048)]).to_ascii_lowercase();
    let markup =
        head.contains("<html") || head.contains("<!doctype html") || head.contains("<body");
    if head.contains("<svg") && !markup {
        return Some("image/svg+xml".to_string());
    }
    let declared = content_type
        .map(|c| {
            c.split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|c| c.starts_with("image/") && !c.contains("svg"));
    match declared {
        Some(c) if !markup && !head.trim_start().starts_with('<') => Some(c),
        _ => None,
    }
}

fn request(client: &Client, url: &str, accept: &'static str) -> reqwest::RequestBuilder {
    client
        .get(url)
        .header(USER_AGENT, BROWSER_USER_AGENT)
        .header(ACCEPT, accept)
        .timeout(REQUEST_TIMEOUT)
}

/// Read at most `max` bytes of a body. `Err(())` when it is larger: a page is
/// cut short (its `<head>` is all we need), an icon that big is rejected.
async fn read_body(mut resp: reqwest::Response, max: usize, truncate: bool) -> Result<Vec<u8>, ()> {
    if !truncate && resp.content_length().is_some_and(|n| n > max as u64) {
        return Err(());
    }
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        if buf.len() + chunk.len() > max {
            if truncate {
                buf.extend_from_slice(&chunk[..max - buf.len()]);
                return Ok(buf);
            }
            return Err(());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Fetch `url` and keep it only if it is an image.
pub async fn fetch_icon(client: &Client, url: &str) -> Option<Icon> {
    let resp = request(
        client,
        url,
        "image/avif,image/webp,image/png,image/svg+xml,image/*;q=0.8,*/*;q=0.5",
    )
    .send()
    .await
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let source_url = resp.url().to_string();
    let content_type = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let bytes = read_body(resp, MAX_ICON_BYTES, false).await.ok()?;
    let mime = sniff_image(&bytes, content_type.as_deref())?;
    Some(Icon {
        source_url,
        mime,
        bytes,
    })
}

/// Fetch the page and return its ranked icon links and the URL it ended up at.
async fn page_links(client: &Client, page: &Url) -> (Vec<IconLink>, Url) {
    let Ok(resp) = request(
        client,
        page.as_str(),
        "text/html,application/xhtml+xml;q=0.9,*/*;q=0.5",
    )
    .send()
    .await
    else {
        return (Vec::new(), page.clone());
    };
    let final_url = resp.url().clone();
    if !resp.status().is_success() {
        return (Vec::new(), final_url);
    }
    let content_type = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let Ok(bytes) = read_body(resp, MAX_PAGE_BYTES, true).await else {
        return (Vec::new(), final_url);
    };
    let html = crate::ingestion::fetch::decode_html(&bytes, content_type.as_deref());
    (rank(icon_links(&html, &final_url)), final_url)
}

fn favicon_ico(url: &Url) -> Option<String> {
    let mut u = url.clone();
    u.set_path("/favicon.ico");
    u.set_query(None);
    u.set_fragment(None);
    matches!(u.scheme(), "http" | "https").then(|| u.to_string())
}

/// Resolve the icon for one page: its `<link>` candidates, then
/// `/favicon.ico` at its origin (and at the origin it redirected to, if
/// different).
pub async fn resolve(client: &Client, page: &Url) -> Option<Icon> {
    let (links, final_url) = page_links(client, page).await;
    for link in links.iter().take(MAX_LINK_CANDIDATES) {
        if let Some(icon) = fetch_icon(client, &link.url).await {
            return Some(icon);
        }
    }
    let mut fallbacks: Vec<String> = Vec::new();
    for u in [&final_url, page] {
        if let Some(ico) = favicon_ico(u) {
            if !fallbacks.contains(&ico) {
                fallbacks.push(ico);
            }
        }
    }
    for ico in fallbacks {
        if let Some(icon) = fetch_icon(client, &ico).await {
            return Some(icon);
        }
    }
    None
}

/// Resolve many pages at once, each distinct page only once (60 GitHub feeds
/// cost one lookup), a few at a time. Returns the icon found for each page.
pub async fn resolve_pages(client: &Client, pages: Vec<Url>) -> HashMap<Url, Option<Icon>> {
    let mut unique: Vec<Url> = Vec::new();
    for p in pages {
        if !unique.contains(&p) {
            unique.push(p);
        }
    }
    let limit = Arc::new(tokio::sync::Semaphore::new(CONCURRENCY));
    let mut set = tokio::task::JoinSet::new();
    for page in unique {
        let client = client.clone();
        let limit = limit.clone();
        set.spawn(async move {
            let _permit = limit.acquire_owned().await.ok();
            let icon = resolve(&client, &page).await;
            (page, icon)
        });
    }
    let mut out = HashMap::new();
    while let Some(joined) = set.join_next().await {
        if let Ok((page, icon)) = joined {
            out.insert(page, icon);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(url: &str, kind: LinkKind, sizes: &[u32], mime: Option<&str>) -> IconLink {
        IconLink {
            url: url.to_string(),
            kind,
            sizes: sizes.to_vec(),
            any_size: false,
            mime: mime.map(str::to_owned),
        }
    }

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
    const ICO: &[u8] = &[0, 0, 1, 0, 1, 0, 16, 16];

    #[test]
    fn icon_page_uses_the_site_link_or_the_feed_origin() {
        assert_eq!(
            icon_page(
                Some("https://yourls.org/blog"),
                "http://blog.yourls.org/feed/"
            )
            .unwrap()
            .as_str(),
            "https://yourls.org/blog"
        );
        assert_eq!(
            icon_page(None, "https://blog.example.com/feeds/posts/default?alt=rss")
                .unwrap()
                .as_str(),
            "https://blog.example.com/"
        );
        assert_eq!(
            icon_page(Some(""), "https://blog.example.com/rss.xml")
                .unwrap()
                .as_str(),
            "https://blog.example.com/"
        );
        assert!(icon_page(None, "imap://mail.example.com/INBOX").is_none());
    }

    #[test]
    fn every_github_feed_reads_the_github_home_page() {
        for (site, feed) in [
            (
                Some("https://github.com/matomo-org/matomo/releases"),
                "https://github.com/matomo-org/matomo/releases.atom",
            ),
            (
                None,
                "https://github.com/angular/angular.js/commits/master.atom",
            ),
            (
                Some("https://www.github.com/x/y/tags"),
                "https://github.com/x/y/tags.atom",
            ),
        ] {
            assert_eq!(
                icon_page(site, feed).unwrap().as_str(),
                "https://github.com/"
            );
        }
    }

    #[test]
    fn icon_links_reads_every_icon_rel_and_resolves_hrefs() {
        let page = Url::parse("https://example.com/blog/post").unwrap();
        let html = r##"<html><head>
            <link rel="stylesheet" href="/s.css">
            <link rel="shortcut icon" href="/favicon.ico">
            <link rel="icon" type="image/png" sizes="16x16 32x32" href="img/fav.png">
            <link rel="apple-touch-icon" href="https://cdn.example.com/touch.png">
            <link rel="mask-icon" href="/pin.svg" color="#000">
            <link rel="ALTERNATE ICON" type="IMAGE/SVG+XML" href="/f.svg" sizes="any">
            <link rel="icon" href="data:image/png;base64,AAAA">
            <link rel="fluid-icon" href="/fluid.png">
        </head></html>"##;
        let links = icon_links(html, &page);
        let urls: Vec<&str> = links.iter().map(|l| l.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://example.com/favicon.ico",
                "https://example.com/blog/img/fav.png",
                "https://cdn.example.com/touch.png",
                "https://example.com/pin.svg",
                "https://example.com/f.svg",
            ]
        );
        assert_eq!(links[1].sizes, [16, 32]);
        assert_eq!(links[1].mime.as_deref(), Some("image/png"));
        assert_eq!(links[2].kind, LinkKind::AppleTouch);
        assert_eq!(links[3].kind, LinkKind::Mask);
        assert!(links[4].any_size);
        assert_eq!(links[4].mime.as_deref(), Some("image/svg+xml"));
    }

    #[test]
    fn google_favicon_service_addresses_are_recognised() {
        for url in [
            "https://www.google.com/s2/favicons?domain=example.com&sz=64",
            "http://google.com/s2/favicons?domain=example.com",
            "https://www.google.co.uk/s2/favicons?domain=example.com",
            "https://t0.gstatic.com/faviconV2?client=SOCIAL&url=http://example.com",
        ] {
            assert!(is_google_favicon_service(url), "{url}");
        }
        for url in [
            "https://example.com/favicon.ico",
            "https://www.google.com/favicon.ico",
            "https://blog.google/static/favicon.png",
            "https://notgoogle.com/s2/favicons",
            "not a url",
        ] {
            assert!(!is_google_favicon_service(url), "{url}");
        }
    }

    #[test]
    fn icon_links_never_offers_a_google_favicon_service_address() {
        let page = Url::parse("https://example.com/").unwrap();
        let html = r#"<head>
            <link rel=icon href="https://www.google.com/s2/favicons?domain=example.com">
            <link rel=icon href="/own.png">
        </head>"#;
        let urls: Vec<String> = icon_links(html, &page).into_iter().map(|l| l.url).collect();
        assert_eq!(urls, ["https://example.com/own.png"]);
    }

    #[test]
    fn icon_links_honours_base_href() {
        let page = Url::parse("https://example.com/a/b").unwrap();
        let html = r#"<head><base href="https://static.example.net/assets/"><link rel=icon href="fav.png"></head>"#;
        assert_eq!(
            icon_links(html, &page)[0].url,
            "https://static.example.net/assets/fav.png"
        );
    }

    #[test]
    fn rank_prefers_a_32_to_64_px_raster_then_svg_then_larger() {
        let ranked = rank(vec![
            link(
                "https://e.com/mask.svg",
                LinkKind::Mask,
                &[],
                Some("image/svg+xml"),
            ),
            link(
                "https://e.com/16.png",
                LinkKind::Icon,
                &[16],
                Some("image/png"),
            ),
            link("https://e.com/touch.png", LinkKind::AppleTouch, &[], None),
            link(
                "https://e.com/192.png",
                LinkKind::Icon,
                &[192],
                Some("image/png"),
            ),
            link(
                "https://e.com/fav.svg",
                LinkKind::Icon,
                &[],
                Some("image/svg+xml"),
            ),
            link("https://e.com/favicon.ico", LinkKind::Icon, &[], None),
            link(
                "https://e.com/48.png",
                LinkKind::Icon,
                &[48],
                Some("image/png"),
            ),
            link(
                "https://e.com/32.png",
                LinkKind::Icon,
                &[32],
                Some("image/png"),
            ),
            link(
                "https://e.com/1024.png",
                LinkKind::Icon,
                &[1024],
                Some("image/png"),
            ),
        ]);
        let order: Vec<&str> = ranked
            .iter()
            .map(|l| l.url.rsplit('/').next().unwrap())
            .collect();
        assert_eq!(
            order,
            [
                "32.png",
                "48.png",
                "fav.svg",
                "192.png",
                "favicon.ico",
                "touch.png",
                "16.png",
                "1024.png",
                "mask.svg"
            ]
        );
    }

    #[test]
    fn rank_judges_a_multi_size_link_by_its_best_size() {
        let ranked = rank(vec![
            link("https://e.com/180.png", LinkKind::AppleTouch, &[180], None),
            link(
                "https://e.com/multi.ico",
                LinkKind::Icon,
                &[16, 32, 48],
                None,
            ),
        ]);
        assert_eq!(ranked[0].url, "https://e.com/multi.ico");
    }

    #[test]
    fn sniff_accepts_images_and_rejects_markup() {
        assert_eq!(
            sniff_image(PNG, Some("text/plain")).as_deref(),
            Some("image/png")
        );
        assert_eq!(
            sniff_image(ICO, Some("application/octet-stream")).as_deref(),
            Some("image/x-icon")
        );
        assert_eq!(
            sniff_image(
                b"<?xml version=\"1.0\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
                None
            )
            .as_deref(),
            Some("image/svg+xml")
        );
        assert_eq!(
            sniff_image(b"\0\0\0\x1cftypavif", Some("image/avif")).as_deref(),
            Some("image/avif")
        );
        // A soft-404 page, even one that claims to be an image.
        assert_eq!(
            sniff_image(
                b"<!DOCTYPE html><html><body>Not found</body></html>",
                Some("image/png")
            ),
            None
        );
        assert_eq!(
            sniff_image(b"<html><svg></svg></html>", Some("text/html")),
            None
        );
        assert_eq!(sniff_image(b"", Some("image/png")), None);
        assert_eq!(sniff_image(b"plain text", Some("text/plain")), None);
    }

    /// A tiny HTTP server answering from a fixed path → (content type, body)
    /// table (404 otherwise). Returns its base URL.
    async fn serve(routes: Vec<(&'static str, &'static str, &'static [u8])>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let routes = routes.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let (status, ct, body): (&str, &str, &[u8]) = routes
                        .iter()
                        .find(|(p, _, _)| *p == path)
                        .map(|(_, ct, body)| ("200 OK", *ct, *body))
                        .unwrap_or(("404 Not Found", "text/html", b"<html>nope</html>"));
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                });
            }
        });
        format!("http://{addr}")
    }

    fn client() -> Client {
        Client::builder().no_proxy().build().unwrap()
    }

    #[tokio::test]
    async fn resolve_takes_the_best_linked_icon() {
        let base = serve(vec![
            (
                "/",
                "text/html",
                b"<head><link rel=icon href=/favicon.ico><link rel=icon sizes=32x32 href=/i32.png></head>",
            ),
            ("/i32.png", "image/png", PNG),
            ("/favicon.ico", "image/x-icon", ICO),
        ])
        .await;
        let icon = resolve(&client(), &Url::parse(&format!("{base}/")).unwrap())
            .await
            .unwrap();
        assert_eq!(icon.source_url, format!("{base}/i32.png"));
        assert_eq!(icon.mime, "image/png");
        assert_eq!(icon.bytes, PNG);
    }

    #[tokio::test]
    async fn resolve_skips_non_images_and_falls_back_to_favicon_ico() {
        let base = serve(vec![
            // The page names an icon that is really an HTML page...
            (
                "/blog",
                "text/html",
                b"<head><link rel=icon href=/missing.png></head>",
            ),
            (
                "/missing.png",
                "text/html",
                b"<!doctype html><html><body>404</body></html>",
            ),
            // ...so the origin's /favicon.ico is used.
            ("/favicon.ico", "application/octet-stream", ICO),
        ])
        .await;
        let icon = resolve(&client(), &Url::parse(&format!("{base}/blog")).unwrap())
            .await
            .unwrap();
        assert_eq!(icon.source_url, format!("{base}/favicon.ico"));
        assert_eq!(icon.mime, "image/x-icon");
    }

    #[tokio::test]
    async fn resolve_falls_back_when_the_page_names_no_icon_or_is_down() {
        let base = serve(vec![("/favicon.ico", "image/vnd.microsoft.icon", ICO)]).await;
        // `/` is a 404 here: no page, but the origin still has a favicon.
        let icon = resolve(&client(), &Url::parse(&format!("{base}/")).unwrap())
            .await
            .unwrap();
        assert_eq!(icon.source_url, format!("{base}/favicon.ico"));
    }

    #[tokio::test]
    async fn resolve_gives_up_without_an_image() {
        let base = serve(vec![(
            "/",
            "text/html",
            b"<head><title>no icon</title></head>",
        )])
        .await;
        assert_eq!(
            resolve(&client(), &Url::parse(&format!("{base}/")).unwrap()).await,
            None
        );
    }

    #[tokio::test]
    async fn resolve_pages_looks_each_page_up_once() {
        let base = serve(vec![("/favicon.ico", "image/x-icon", ICO)]).await;
        let page = Url::parse(&format!("{base}/")).unwrap();
        let found = resolve_pages(&client(), vec![page.clone(), page.clone(), page.clone()]).await;
        assert_eq!(found.len(), 1);
        assert!(found[&page].is_some());
    }
}
