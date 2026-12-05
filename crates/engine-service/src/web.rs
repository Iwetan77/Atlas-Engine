//! The Atlas web app's static build (`npx expo export -p web` in the app repo, copied to `web/`),
//! served by the engine so Atlas Links open in any browser: the claim page signs the friend in
//! and claims, with no separate web hosting. Only files inside the build are ever read.
use super::*;
use axum::{
    http::{HeaderMap, HeaderValue, Uri},
    response::{IntoResponse, Response},
};
use std::path::{Component, PathBuf};

fn root() -> PathBuf {
    env::var("ATLAS_WEB_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("crates/engine-service/web"))
}

// GET /claim/{id}: the claim page (the link's id and secret are read by the page itself).
pub(super) async fn claim(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let handle = id.strip_prefix('@').filter(|handle| {
        (3..=20).contains(&handle.len())
            && handle
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    });
    let (title, description, url): (String, String, String) = if let Some(handle) = handle {
        (
            format!("@{handle} invites you to Atlas"),
            "One balance for stocks, memes and crypto. Join your friends on Atlas.".into(),
            format!("https://justatlas.xyz/invite/@{handle}"),
        )
    } else if let Ok(Some(link)) = state.links.get(&id).await {
        let sender = link
            .sender_handle
            .map(|handle| format!("@{handle}"))
            .or(link.sender_name)
            .unwrap_or_else(|| "Your friend".into());
        (
            format!("{sender} invites you to Atlas"),
            "A money gift is waiting for you. Open the link to claim it.".into(),
            format!(
                "https://justatlas.xyz/invite/{}",
                cashlinks::short_code(&link.escrow)
            ),
        )
    } else {
        (
            "You've been invited to Atlas".into(),
            "Open your private invitation to receive money with Atlas.".into(),
            "https://justatlas.xyz".into(),
        )
    };
    // This handler serves both old /claim/address and new /invite/code URLs.
    let relative = if id.starts_with('@') || !id.starts_with("0x") {
        "invite/[code].html"
    } else {
        "claim/[linkId].html"
    };
    let mut response = page_with_metadata(relative, &title, &description, &url).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
        .headers_mut()
        .insert("referrer-policy", "no-referrer".parse().unwrap());
    response
        .headers_mut()
        .insert("x-robots-tag", "noindex, nofollow".parse().unwrap());
    response
}

pub(super) async fn page_with_metadata(
    relative: &str,
    title: &str,
    description: &str,
    url: &str,
) -> Response {
    let response = file(relative).await;
    if response.status() != StatusCode::OK {
        return response;
    }
    let (parts, body) = response.into_parts();
    let Ok(body) = axum::body::to_bytes(body, 4 * 1024 * 1024).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(mut html) = String::from_utf8(body.to_vec()) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    html = asset_share::social_metadata(&html, title, description, url);
    Response::from_parts(parts, axum::body::Body::from(html))
}
// GET /: the web app's home, where "Open Atlas" lands after a claim.
pub(super) async fn index() -> Response {
    file("index.html").await
}
// Only exported page names can be opened directly; API paths and arbitrary files are not pages.
pub(super) async fn page(uri: Uri) -> Response {
    match page_file(uri.path()) {
        Some(relative) => file(relative).await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn page_file(path: &str) -> Option<&'static str> {
    let path = path.trim_end_matches('/');
    match path {
        "" => Some("index.html"),
        "/sign-in" => Some("sign-in.html"),
        "/sign-in-email" => Some("sign-in-email.html"),
        "/install" => Some("install.html"),
        "/trade" => Some("trade.html"),
        "/perps" => Some("perps.html"),
        "/send" => Some("send.html"),
        "/more" => Some("more.html"),
        "/transactions" => Some("transactions.html"),
        "/notifications" => Some("notifications.html"),
        "/earn" => Some("earn.html"),
        "/predictions" => Some("predictions.html"),
        "/predictions/cash" => Some("predictions/cash.html"),
        "/deposit" => Some("deposit.html"),
        "/add-bank" => Some("add-bank.html"),
        "/onboarding" => Some("onboarding.html"),
        "/profile" => Some("profile.html"),
        "/payment-pin" => Some("payment-pin.html"),
        "/handle" => Some("handle.html"),
        "/browse" => Some("browse.html"),
        "/send/friend" => Some("send/friend.html"),
        "/send/bank" => Some("send/bank.html"),
        "/send/link" => Some("send/link.html"),
        "/send/wallet" => Some("send/wallet.html"),
        _ => {
            let parts: Vec<_> = path.strip_prefix('/')?.split('/').collect();
            match parts.as_slice() {
                ["trade", id] if valid_id(id) => Some("trade/[assetId].html"),
                ["perps", "close", id] if valid_id(id) => Some("perps/close/[positionId].html"),
                ["predictions", id] if valid_id(id) => Some("predictions/[marketId].html"),
                ["perps", id] if valid_id(id) => Some("perps/[marketId].html"),
                ["transaction", id] if valid_id(id) => Some("transaction/[id].html"),
                ["mini", id] if valid_id(id) => Some("mini/[appId].html"),
                ["claim", id] if valid_id(id) => Some("claim/[linkId].html"),
                ["invite", id] if valid_id(id) => Some("invite/[code].html"),
                _ => None,
            }
        }
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id != "." && id != ".."
}

// GET /_expo/…, /assets/…, /favicon.ico: the build's scripts, fonts and images.
// Built files also answer byte ranges: Safari on iPhone plays a video only from a server that does.
pub(super) async fn asset(uri: Uri, headers: HeaderMap) -> Response {
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    file_part(uri.path().trim_start_matches('/'), range).await
}

async fn file(relative: &str) -> Response {
    file_part(relative, None).await
}

async fn file_part(relative: &str, range: Option<&str>) -> Response {
    // Plain names only: no "..", no absolute paths.
    let path = PathBuf::from(relative);
    if relative.is_empty() || !path.components().all(|c| matches!(c, Component::Normal(_))) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let full = root().join(&path);
    let Ok(Ok(body)) = tokio::task::spawn_blocking(move || std::fs::read(full)).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let kind = match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "webmanifest" => "application/manifest+json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        _ => "application/octet-stream",
    };
    // Built files carry a content hash in their names and never change; pages always revalidate.
    let cache = if relative.starts_with("_expo/") || relative.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    let total = body.len();
    let (status, body, content_range) = match range.map(|spec| byte_range(spec, total)) {
        Some(Ok(Some((start, end)))) => (
            StatusCode::PARTIAL_CONTENT,
            body[start..=end].to_vec(),
            Some(format!("bytes {start}-{end}/{total}")),
        ),
        Some(Err(())) => (
            StatusCode::RANGE_NOT_SATISFIABLE,
            Vec::new(),
            Some(format!("bytes */{total}")),
        ),
        // No range, or one this server doesn't split (several ranges): the whole file.
        _ => (StatusCode::OK, body, None),
    };
    let mut response = (
        status,
        [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, cache),
            (header::ACCEPT_RANGES, "bytes"),
        ],
        body,
    )
        .into_response();
    if let Some(value) = content_range.and_then(|v| HeaderValue::from_str(&v).ok()) {
        response.headers_mut().insert(header::CONTENT_RANGE, value);
    }
    response
}

// One `bytes=` range of a file `total` bytes long, as inclusive (start, end). Ok(None): not a range this
// server answers (several ranges, another unit, malformed), so the whole file goes out. Err: past the end.
fn byte_range(spec: &str, total: usize) -> Result<Option<(usize, usize)>, ()> {
    let Some(spec) = spec.trim().strip_prefix("bytes=") else {
        return Ok(None);
    };
    if spec.contains(',') {
        return Ok(None);
    }
    let Some((first, last)) = spec.trim().split_once('-') else {
        return Ok(None);
    };
    let (first, last) = (first.trim(), last.trim());
    let parsed = |text: &str| text.parse::<usize>().ok();
    let (start, end) = match (first.is_empty(), last.is_empty()) {
        // bytes=-N: the last N bytes.
        (true, false) => {
            let Some(n) = parsed(last) else {
                return Ok(None);
            };
            if n == 0 || total == 0 {
                return Err(());
            }
            (total.saturating_sub(n), total - 1)
        }
        // bytes=N-: from N to the end.
        (false, true) => {
            let Some(start) = parsed(first) else {
                return Ok(None);
            };
            (start, total.saturating_sub(1))
        }
        (false, false) => {
            let (Some(start), Some(end)) = (parsed(first), parsed(last)) else {
                return Ok(None);
            };
            if end < start {
                return Ok(None);
            }
            (start, end.min(total.saturating_sub(1)))
        }
        (true, true) => return Ok(None),
    };
    if start >= total {
        return Err(());
    }
    Ok(Some((start, end)))
}

#[cfg(test)]
mod tests {
    #[test]
    fn byte_ranges_follow_what_browsers_ask() {
        use super::byte_range;
        // Safari's first probe, then its usual chunks.
        assert_eq!(byte_range("bytes=0-1", 100), Ok(Some((0, 1))));
        assert_eq!(byte_range("bytes=10-", 100), Ok(Some((10, 99))));
        assert_eq!(byte_range("bytes=-20", 100), Ok(Some((80, 99))));
        assert_eq!(byte_range("bytes=-500", 100), Ok(Some((0, 99))));
        // An end past the file stops at its last byte.
        assert_eq!(byte_range("bytes=90-500", 100), Ok(Some((90, 99))));
        // Past the end: 416.
        assert_eq!(byte_range("bytes=100-", 100), Err(()));
        assert_eq!(byte_range("bytes=-0", 100), Err(()));
        // Not answered as a range: the whole file.
        assert_eq!(byte_range("bytes=0-1,5-9", 100), Ok(None));
        assert_eq!(byte_range("items=0-1", 100), Ok(None));
        assert_eq!(byte_range("bytes=abc", 100), Ok(None));
        assert_eq!(byte_range("bytes=9-3", 100), Ok(None));
        assert_eq!(byte_range("bytes=-", 100), Ok(None));
    }

    use super::*;

    #[test]
    fn direct_links_resolve_only_exported_pages() {
        assert_eq!(page_file("/payment-pin"), Some("payment-pin.html"));
        assert_eq!(page_file("/payment-pin/"), Some("payment-pin.html"));
        assert!(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("web/payment-pin.html")
            .is_file());
        assert_eq!(page_file("/notifications"), Some("notifications.html"));
        assert_eq!(page_file("/notifications/"), Some("notifications.html"));
        for name in ["notifications.html", "atlas-push-sw.js"] {
            assert!(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("web")
                .join(name)
                .is_file());
        }
        assert_eq!(page_file("/install"), Some("install.html"));
        assert_eq!(page_file("/install/"), Some("install.html"));
        assert_eq!(page_file("/send/wallet"), Some("send/wallet.html"));
        assert_eq!(page_file("/send/wallet/"), Some("send/wallet.html"));
        assert_eq!(page_file("/sign-in-email"), Some("sign-in-email.html"));
        assert_eq!(page_file("/onboarding"), Some("onboarding.html"));
        assert_eq!(
            page_file("/trade/near%3Acoin"),
            Some("trade/[assetId].html")
        );
        assert_eq!(
            page_file("/perps/close/123"),
            Some("perps/close/[positionId].html")
        );
        assert_eq!(page_file("/transaction/123"), Some("transaction/[id].html"));
        assert_eq!(page_file("/claim/123"), Some("claim/[linkId].html"));
        assert_eq!(
            page_file("/invite/7Ab23_example"),
            Some("invite/[code].html")
        );
        for path in [
            "/v1/me",
            "/v1/intents/123",
            "/.env",
            "/Cargo.toml",
            "/unknown",
            "/trade/../.env",
            "/trade/..",
            "/trade//bad",
            "/perps/close/../key",
        ] {
            assert_eq!(page_file(path), None, "{path}");
        }
    }
}

// The newest Android release, so an installed app can offer the update (the APK has no
// over-the-air updates). Read from the repo's latest full GitHub release, kept for half an hour;
// ATLAS_ANDROID_MIN_VERSION (optional) is the oldest app that still works with this engine.
const ANDROID_DOWNLOAD: &str =
    "https://github.com/Iwetan77/Atlas/releases/latest/download/atlas.apk";
static ANDROID_LATEST: std::sync::LazyLock<Mutex<Option<(Instant, String)>>> =
    std::sync::LazyLock::new(Default::default);

async fn latest_android() -> Option<String> {
    let held = ANDROID_LATEST.lock().ok()?.clone();
    if let Some((at, version)) = &held {
        if at.elapsed() < Duration::from_secs(30 * 60) {
            return Some(version.clone());
        }
    }
    // The release page's redirect names the newest tag; unlike GitHub's API it isn't limited per
    // address, which matters on shared hosting.
    let fetched: Option<String> = async {
        let response = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(8))
            .build()
            .ok()?
            .get("https://github.com/Iwetan77/Atlas/releases/latest")
            .header("User-Agent", "atlas-engine")
            .send()
            .await
            .ok()?;
        let location = response.headers().get("location")?.to_str().ok()?;
        let tag = location
            .strip_prefix("https://github.com/Iwetan77/Atlas/releases/tag/")?
            .trim_start_matches('v');
        is_version(tag).then(|| tag.to_owned())
    }
    .await;
    match fetched {
        Some(version) => {
            if let Ok(mut latest) = ANDROID_LATEST.lock() {
                *latest = Some((Instant::now(), version.clone()));
            }
            Some(version)
        }
        None => held.map(|(_, version)| version),
    }
}

// "1.0.11", or "1.0.1-beta.2": digits and dots, then an optional pre-release tag.
fn is_version(text: &str) -> bool {
    let core = text.split('-').next().unwrap_or("");
    !core.is_empty()
        && core
            .split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        && text.len() <= 32
}

// Resolve the release's APK on the server so Android opens the download, not the GitHub app.
pub(super) async fn android_download() -> Response {
    let result = async {
        let response = reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .build()
            .ok()?
            .head(ANDROID_DOWNLOAD)
            .header("User-Agent", "atlas-engine")
            .send()
            .await
            .ok()?;
        if !response.status().is_success() || !trusted_apk_url(response.url()) {
            return None;
        }
        Some(response.url().to_string())
    }
    .await;
    match result {
        Some(url) => (
            [(header::CACHE_CONTROL, "no-store")],
            axum::response::Redirect::temporary(&url),
        )
            .into_response(),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            "The update download is temporarily unavailable. Try again shortly.",
        )
            .into_response(),
    }
}
fn trusted_apk_url(url: &reqwest::Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(
            url.host_str(),
            Some("release-assets.githubusercontent.com" | "objects.githubusercontent.com")
        )
}

// GET /v1/app/android → { latestVersion, minimumVersion, downloadUrl }. Public: it only says
// which app version is newest.
pub(super) async fn android_release() -> Json<serde_json::Value> {
    let minimum = env::var("ATLAS_ANDROID_MIN_VERSION")
        .ok()
        .filter(|v| is_version(v));
    Json(serde_json::json!({
        "latestVersion": latest_android().await,
        "minimumVersion": minimum,
        "downloadUrl": "https://justatlas.xyz/download/android",
    }))
}

#[cfg(test)]
mod release_tests {
    use super::*;
    #[test]
    fn apk_downloads_only_use_github_artifact_hosts() {
        for url in [
            "https://release-assets.githubusercontent.com/artifact",
            "https://objects.githubusercontent.com/artifact",
        ] {
            assert!(trusted_apk_url(&reqwest::Url::parse(url).unwrap()));
        }
        for url in [
            "https://github.com/Iwetan77/Atlas",
            "https://release-assets.githubusercontent.com.evil.com/x",
            "http://release-assets.githubusercontent.com/x",
            "https://user@objects.githubusercontent.com/x",
        ] {
            assert!(!trusted_apk_url(&reqwest::Url::parse(url).unwrap()));
        }
    }
    #[test]
    fn only_plain_versions_are_offered() {
        assert!(is_version("1.0.11"));
        assert!(is_version("1.0.1-beta.2"));
        assert!(!is_version(""));
        assert!(!is_version("1..2"));
        assert!(!is_version("latest"));
        assert!(!is_version("<script>"));
    }
}
