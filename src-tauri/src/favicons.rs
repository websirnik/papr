//! Feed favicons in the desktop app: a background worker that stores each
//! feed's website icon in the database (lookup logic: `papr_core::favicon`),
//! and the `papr-icon` URI scheme that serves the stored bytes to the main
//! window, so drawing an icon never touches the network.
//!
//! The worker runs shortly after launch (backfilling every feed without an
//! icon), again whenever it is kicked (a feed was added or imported), and every
//! few hours to retry, a week after the last attempt, feeds that had no icon.
//! A feed whose icon the user chose (`custom_favicon`) only ever has that
//! address cached, never replaced.

use crate::db;
use crate::models::Feed;
use crate::state::AppState;
use papr_core::favicon;
use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::http::{header, Request, Response, StatusCode};
use tauri::{AppHandle, Emitter, Manager, Runtime, UriSchemeContext, UriSchemeResponder};
use tokio::sync::Notify;

/// URI scheme the stored icons are served on.
pub const SCHEME: &str = "papr-icon";
/// Emitted after a pass stored at least one icon; the frontend refetches feeds.
pub const UPDATED_EVENT: &str = "feed-icons-updated";
/// A feed whose lookup found nothing is tried again after this long.
const RETRY_AFTER_SECS: i64 = 7 * 24 * 3600;
/// How often the worker wakes on its own to pick up due retries.
const TICK: Duration = Duration::from_secs(6 * 3600);
/// Let the window come up before the first backfill starts fetching.
const FIRST_RUN_DELAY: Duration = Duration::from_secs(3);

/// Managed state: wakes the worker early.
#[derive(Default)]
pub struct FaviconWorker {
    kick: Notify,
}

impl FaviconWorker {
    /// Look up icons for feeds that need one now (a feed was just added). A
    /// kick during a pass runs another pass right after it.
    pub fn kick(&self) {
        self.kick.notify_one();
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The address the main window loads a feed's stored icon from. `version`
/// changes whenever the icon does, so the webview never shows a stale cache.
pub fn icon_url(feed_id: i64, version: i64) -> String {
    if cfg!(windows) {
        format!("http://{SCHEME}.localhost/{feed_id}?v={version}")
    } else {
        format!("{SCHEME}://localhost/{feed_id}?v={version}")
    }
}

/// Point each feed's `favicon_url` at its stored icon. A feed without one gets
/// no icon address (a letter tile), so nothing is ever loaded from a remote
/// server; an inline `data:` icon needs no network and is kept.
pub fn localize(feeds: &mut [Feed], versions: &HashMap<i64, i64>) {
    for feed in feeds {
        feed.favicon_url = match versions.get(&feed.id) {
            Some(v) => Some(icon_url(feed.id, *v)),
            None => feed.favicon_url.take().filter(|u| u.starts_with("data:")),
        };
    }
}

/// What a pass fetches for one feed.
enum Lookup {
    /// The website's icon, found from this page (`None`: no web page to ask).
    Site(Option<url::Url>),
    /// Exactly the user's chosen icon address.
    Custom(Option<String>),
}

/// One pass: look up every feed that needs an icon and store what is found.
/// Returns how many feeds got an icon.
pub async fn run_once<R: Runtime>(app: &AppHandle<R>) -> usize {
    let state = app.state::<AppState>();
    let now = unix_now();
    let jobs = {
        let conn = state.read().await;
        match db::feeds_needing_icons(&conn, now, RETRY_AFTER_SECS) {
            Ok(jobs) => jobs,
            Err(e) => {
                log::warn!("favicons: listing feeds failed: {e}");
                return 0;
            }
        }
    };
    if jobs.is_empty() {
        return 0;
    }
    let client = state.http();

    let mut pages = Vec::new();
    let plan: Vec<(i64, Lookup)> = jobs
        .into_iter()
        .map(|job| {
            let lookup = if job.custom {
                // Never fetched from Google's favicon service, even if set.
                Lookup::Custom(
                    job.favicon_url
                        .filter(|u| !favicon::is_google_favicon_service(u)),
                )
            } else {
                let page = favicon::icon_page(job.site_url.as_deref(), &job.feed_url);
                pages.extend(page.clone());
                Lookup::Site(page)
            };
            (job.id, lookup)
        })
        .collect();
    let found = favicon::resolve_pages(&client, pages).await;

    let mut stored = 0;
    for (id, lookup) in plan {
        // (address recorded as the source, icon)
        let icon = match lookup {
            Lookup::Site(Some(page)) => found
                .get(&page)
                .cloned()
                .flatten()
                .map(|i| (i.source_url.clone(), i)),
            Lookup::Custom(Some(own))
                if own.starts_with("http://") || own.starts_with("https://") =>
            {
                favicon::fetch_icon(&client, &own).await.map(|i| (own, i))
            }
            Lookup::Site(None) | Lookup::Custom(_) => None,
        };
        let conn = state.db.lock().await;
        let saved = match &icon {
            Some((source, i)) => {
                db::store_feed_icon(&conn, id, source, &i.mime, &i.bytes, now).unwrap_or(false)
            }
            None => false,
        };
        if saved {
            stored += 1;
        } else if let Err(e) = db::mark_feed_icon_checked(&conn, id, now) {
            log::warn!("favicons: recording the lookup for feed {id} failed: {e}");
        }
    }
    log::info!("favicons: stored {stored} icon(s)");
    if stored > 0 {
        let _ = app.emit(UPDATED_EVENT, ());
    }
    stored
}

/// Start the background worker. Call once, after `FaviconWorker` and
/// `AppState` are managed.
pub fn spawn_worker<R: Runtime>(app: AppHandle<R>) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(FIRST_RUN_DELAY).await;
        loop {
            run_once(&app).await;
            let worker = app.state::<FaviconWorker>();
            tokio::select! {
                _ = worker.kick.notified() => {}
                _ = tokio::time::sleep(TICK) => {}
            }
        }
    });
}

fn plain(status: StatusCode) -> Response<Vec<u8>> {
    Response::builder()
        .status(status)
        .body(Vec::new())
        .expect("static response")
}

/// The feed id a `papr-icon` request asks for (`/<id>`, any query ignored).
fn requested_feed(path: &str) -> Option<i64> {
    path.trim_start_matches('/').parse().ok()
}

/// `papr-icon` handler: the stored icon bytes for `/<feed id>`. Only the main
/// window may ask; a remote page in the in-app page view gets nothing, so it
/// cannot probe which sites the user follows.
pub fn serve<R: Runtime>(
    ctx: UriSchemeContext<'_, R>,
    request: Request<Vec<u8>>,
    responder: UriSchemeResponder,
) {
    if ctx.webview_label() != "main" {
        responder.respond(plain(StatusCode::FORBIDDEN));
        return;
    }
    let Some(id) = requested_feed(request.uri().path()) else {
        responder.respond(plain(StatusCode::NOT_FOUND));
        return;
    };
    let app = ctx.app_handle().clone();
    tauri::async_runtime::spawn(async move {
        // Absent only when the database failed to open at startup.
        let Some(state) = app.try_state::<AppState>() else {
            responder.respond(plain(StatusCode::SERVICE_UNAVAILABLE));
            return;
        };
        let icon = {
            let conn = state.read().await;
            db::feed_icon(&conn, id)
        };
        let response = match icon {
            Ok(Some((mime, bytes))) => Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, mime)
                // The address carries a version, so it can be cached for good.
                .header(header::CACHE_CONTROL, "max-age=31536000, immutable")
                .header("X-Content-Type-Options", "nosniff")
                .body(bytes)
                .expect("icon response"),
            Ok(None) => plain(StatusCode::NOT_FOUND),
            Err(e) => {
                log::warn!("favicons: reading the icon of feed {id} failed: {e}");
                plain(StatusCode::INTERNAL_SERVER_ERROR)
            }
        };
        responder.respond(response);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(id: i64, favicon_url: Option<&str>) -> Feed {
        Feed {
            id,
            feed_url: format!("https://e{id}.example/rss"),
            site_url: None,
            title: format!("Feed {id}"),
            description: None,
            favicon_url: favicon_url.map(str::to_owned),
            folder_id: None,
            source_type: "rss".into(),
            last_fetched_at: None,
            fetch_error: None,
            unread_count: 0,
            refresh_interval_min: None,
            auto_translate: false,
            open_mode: None,
        }
    }

    #[test]
    fn feeds_point_at_their_stored_icon_and_never_at_a_remote_one() {
        let mut feeds = vec![
            feed(1, Some("https://e1.example/favicon.ico")),
            feed(
                2,
                Some("https://www.google.com/s2/favicons?domain=e2.example&sz=64"),
            ),
            feed(3, None),
            feed(4, Some("data:image/png;base64,AAAA")),
        ];
        localize(&mut feeds, &HashMap::from([(1, 1700000000)]));
        let urls: Vec<Option<&str>> = feeds.iter().map(|f| f.favicon_url.as_deref()).collect();
        let local = icon_url(1, 1700000000);
        assert_eq!(
            urls,
            [
                Some(local.as_str()),
                None,
                None,
                Some("data:image/png;base64,AAAA")
            ]
        );
        assert!(local.contains(SCHEME) && local.contains("/1?v=1700000000"));
    }

    #[test]
    fn the_scheme_path_names_a_feed_id() {
        assert_eq!(requested_feed("/58"), Some(58));
        assert_eq!(requested_feed("58"), Some(58));
        assert_eq!(requested_feed("/"), None);
        assert_eq!(requested_feed("/../etc"), None);
    }
}
