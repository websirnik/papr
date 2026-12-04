//! In-app original-page view (issue #49).
//!
//! A child webview overlaid on the main window's reading area, so feeds that
//! only ship a summary — or sites that refuse to be framed via
//! `X-Frame-Options` (V2EX, most news/community sites) — still render inside
//! Papr. An `<iframe>` cannot do this: the remote server rejects the frame and
//! the browser gives no reliable failure signal across origins. A native child
//! webview is a real WebView, so framing headers do not apply.
//!
//! The child webview is NOT in the DOM — it floats above the main webview — so
//! the frontend measures the reading area and feeds us logical (CSS-px) bounds,
//! and re-sends them whenever the window resizes.
//!
//! Security: the `page-view` label appears in no capability (see
//! `capabilities/default.json`, scoped to `["main"]`), so even though Tauri
//! injects its IPC bridge, the ACL denies every command — remote pages cannot
//! reach the backend.
//!
//! The same view also hosts links opened from an article body and an
//! article's comments page; the frontend decides what to show and keeps its
//! address bar in sync through [`page_view_url`].
//!
//! New windows: a page's `target=_blank` link or `window.open` reaches
//! [`open_new_window_externally`], which hands a real web address to the
//! default browser and opens nothing in-app. That needs two things set
//! elsewhere: the opener plugin must not inject its link-click script here
//! (`lib.rs` turns it off; that script cancels the click and then fails its
//! IPC call in this remote page, so such links did nothing at all), and pop-ups
//! a page opens without a click are blocked ([`block_unrequested_popups`]).
//!
//! Built on Tauri's `unstable` child-webview API; see `Cargo.toml`.

use tauri::{
    webview::{NewWindowResponse, WebviewBuilder},
    AppHandle, LogicalPosition, LogicalSize, Manager, WebviewUrl,
};

/// Label of the single, reused original-page child webview.
const LABEL: &str = "page-view";

fn parse_url(url: &str) -> Result<url::Url, String> {
    url.parse().map_err(|_| format!("invalid url: {url}"))
}

/// The address a page's new-window request should open in the default
/// browser, or `None` to open nothing.
///
/// Only real web pages qualify. A script's `window.open()` that starts at
/// `about:blank` (to fill the window in later), `blob:` / `data:` documents
/// and `javascript:` URLs only make sense inside the window that asked for
/// them; handing those to a browser is what produces an empty tab.
fn external_new_window_url(url: &url::Url) -> Option<&str> {
    let web = matches!(url.scheme(), "http" | "https");
    let has_host = url.host_str().is_some_and(|h| !h.is_empty());
    (web && has_host).then_some(url.as_str())
}

/// `on_new_window` handler: open web addresses in the default browser, and
/// never create a window inside Papr.
fn open_new_window_externally(url: &url::Url) -> NewWindowResponse<tauri::Wry> {
    match external_new_window_url(url) {
        Some(target) => {
            if let Err(e) = tauri_plugin_opener::open_url(target, None::<&str>) {
                log::warn!("page view: could not open {target} in the browser: {e}");
            }
        }
        None => log::debug!("page view: ignored a new window for {url}"),
    }
    NewWindowResponse::Deny
}

/// Stop scripts from opening windows the user never asked for.
///
/// WebKit's macOS default lets a page call `window.open` with no click behind
/// it; now that new windows land in the user's browser, a page could open tabs
/// there on its own. With this off, WebKit only asks for a new window on a
/// link click or a script running inside a click, like a browser's pop-up
/// blocker. The preferences object is shared with the live view, so setting it
/// after creation applies to the page.
#[cfg(target_os = "macos")]
fn block_unrequested_popups(view: &tauri::Webview) {
    let _ = view.with_webview(|webview| unsafe {
        use objc2::msg_send;
        use objc2::runtime::AnyObject;

        let wk = webview.inner().cast::<AnyObject>();
        if wk.is_null() {
            return;
        }
        let config: *mut AnyObject = msg_send![wk, configuration];
        if config.is_null() {
            return;
        }
        let prefs: *mut AnyObject = msg_send![config, preferences];
        if !prefs.is_null() {
            let _: () = msg_send![prefs, setJavaScriptCanOpenWindowsAutomatically: false];
        }
    });
}

#[cfg(not(target_os = "macos"))]
fn block_unrequested_popups(_view: &tauri::Webview) {}

/// Show the original page at `url` over the given reading-area rectangle.
/// Reuses the existing child webview when already open (just navigate + move),
/// so switching articles doesn't flash a teardown/rebuild.
#[tauri::command]
pub async fn open_page_view(
    app: AppHandle,
    url: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> Result<(), String> {
    let parsed = parse_url(&url)?;
    let position = LogicalPosition::new(x, y);
    let size = LogicalSize::new(width, height);

    if let Some(view) = app.get_webview(LABEL) {
        view.navigate(parsed).map_err(|e| e.to_string())?;
        view.set_position(position).map_err(|e| e.to_string())?;
        view.set_size(size).map_err(|e| e.to_string())?;
        return Ok(());
    }

    // `get_window` / `add_child` are part of the `unstable` feature. The main
    // WebviewWindow's underlying Window shares its "main" label.
    let window = app.get_window("main").ok_or("main window not found")?;
    let builder = WebviewBuilder::new(LABEL, WebviewUrl::External(parsed))
        .on_new_window(|url, _features| open_new_window_externally(&url));
    let view = window
        .add_child(builder, position, size)
        .map_err(|e| e.to_string())?;
    block_unrequested_popups(&view);
    Ok(())
}

/// Reposition/resize the open page view (window resized, sidebar toggled, …).
/// No-op when the view isn't open.
#[tauri::command]
pub async fn set_page_view_bounds(
    app: AppHandle,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> Result<(), String> {
    if let Some(view) = app.get_webview(LABEL) {
        view.set_position(LogicalPosition::new(x, y))
            .map_err(|e| e.to_string())?;
        view.set_size(LogicalSize::new(width, height))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Show or hide the open page view without tearing it down. A transient
/// overlay (context menu, modal, AI drawer) only needs the native webview out
/// of the way for a moment — hiding keeps the loaded page alive, so dismissing
/// the overlay reveals it instantly instead of reloading the whole page.
/// No-op when the view isn't open.
#[tauri::command]
pub async fn set_page_view_visible(app: AppHandle, visible: bool) -> Result<(), String> {
    if let Some(view) = app.get_webview(LABEL) {
        if visible {
            view.show().map_err(|e| e.to_string())?;
        } else {
            view.hide().map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// The URL the page view is showing right now, or `None` when it isn't open.
///
/// Read live from the webview rather than remembered from `open_page_view`,
/// so it follows wherever the user went *inside* the page — a link on a
/// comments thread, a redirect, or a single-page app's History API route,
/// which fires no load event at all. The address bar polls this, and "Open in
/// browser" reads it, so both act on the page actually showing.
#[tauri::command]
pub async fn page_view_url(app: AppHandle) -> Result<Option<String>, String> {
    match app.get_webview(LABEL) {
        Some(view) => view
            .url()
            .map(|u| Some(u.to_string()))
            .map_err(|e| e.to_string()),
        None => Ok(None),
    }
}

/// Tear down the page view (left web mode, switched away, reader unmounted).
#[tauri::command]
pub async fn close_page_view(app: AppHandle) -> Result<(), String> {
    if let Some(view) = app.get_webview(LABEL) {
        view.close().map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::external_new_window_url;

    fn target(raw: &str) -> Option<String> {
        let url: url::Url = raw.parse().unwrap();
        external_new_window_url(&url).map(str::to_owned)
    }

    #[test]
    fn a_new_window_for_a_web_page_opens_that_exact_address() {
        assert_eq!(
            target("https://everydog.nyc/?at=midtown-times-square").as_deref(),
            Some("https://everydog.nyc/?at=midtown-times-square")
        );
        assert_eq!(
            target("http://humanesocietyny.org/adopt#dogs").as_deref(),
            Some("http://humanesocietyny.org/adopt#dogs")
        );
    }

    #[test]
    fn a_blank_or_in_page_window_opens_nothing() {
        for raw in [
            "about:blank",
            "about:srcdoc",
            "blob:https://everydog.nyc/3f2a",
            "data:text/html,<p>hi</p>",
            "javascript:void(0)",
            "file:///etc/hosts",
            "mailto:someone@example.com",
        ] {
            assert_eq!(target(raw), None, "{raw}");
        }
    }
}
