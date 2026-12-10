// The owner's emergency switch. Paused, the engine refuses every /v1 request except HQ's own
// routes and Daya's webhook (so bank events that arrive meanwhile aren't lost), and nothing can be
// quoted, planned, signed or sent until HQ resumes it. Kept in the database, so a restart stays
// paused.

use super::*;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::LazyLock;
use tokio::sync::Mutex as AsyncMutex;

static PAUSED: AtomicBool = AtomicBool::new(false);
static SINCE_MS: AtomicI64 = AtomicI64::new(0);
static STORE: LazyLock<AsyncMutex<Option<tokio_postgres::Client>>> =
    LazyLock::new(Default::default);

pub(super) const PAUSED_MESSAGE: &str =
    "Atlas is paused for a safety check. Your money stays in your own wallets. Try again soon.";

pub(super) fn paused() -> bool {
    PAUSED.load(Ordering::SeqCst)
}

pub(super) fn since_ms() -> Option<i64> {
    paused().then(|| SINCE_MS.load(Ordering::SeqCst))
}

// At start: open the switch's table and take its last setting.
pub(super) async fn load() -> Result<(), Box<dyn std::error::Error>> {
    let Ok(url) = env::var("DATABASE_URL") else {
        return Ok(());
    };
    let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await?;
    tokio::spawn(async move {
        if connection.await.is_err() {
            eprintln!("Pause switch database connection ended");
        }
        database_lost();
    });
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS atlas_service_pause(
                id INT PRIMARY KEY CHECK (id = 1), paused BOOLEAN NOT NULL, changed_at_ms BIGINT NOT NULL)",
        )
        .await?;
    if let Some(row) = client
        .query_opt(
            "SELECT paused, changed_at_ms FROM atlas_service_pause WHERE id = 1",
            &[],
        )
        .await?
    {
        let (on, at): (bool, i64) = (row.get(0), row.get(1));
        PAUSED.store(on, Ordering::SeqCst);
        SINCE_MS.store(at, Ordering::SeqCst);
        if on {
            eprintln!("Atlas starts paused (paused by HQ)");
        }
    }
    *STORE.lock().await = Some(client);
    Ok(())
}

// Saves first, then flips, so what HQ sees is what a restart would come back to.
pub(super) async fn set(on: bool, at_ms: i64) -> Result<(), String> {
    if let Some(client) = STORE.lock().await.as_ref() {
        client
            .execute(
                "INSERT INTO atlas_service_pause(id, paused, changed_at_ms) VALUES (1, $1, $2)
                 ON CONFLICT (id) DO UPDATE SET paused = $1, changed_at_ms = $2",
                &[&on, &at_ms],
            )
            .await
            .map_err(|e| e.to_string())?;
    }
    SINCE_MS.store(at_ms, Ordering::SeqCst);
    PAUSED.store(on, Ordering::SeqCst);
    Ok(())
}

fn allowed_while_paused(path: &str) -> bool {
    !path.starts_with("/v1/") || path.starts_with("/v1/owner/") || path == "/v1/daya/webhook"
}

pub(super) async fn gate(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<axum::response::Response, ApiError> {
    if paused() && !allowed_while_paused(request.uri().path()) {
        return Err((StatusCode::SERVICE_UNAVAILABLE, PAUSED_MESSAGE.into()));
    }
    Ok(next.run(request).await)
}

#[cfg(test)]
mod tests {
    #[test]
    fn hq_the_website_and_bank_events_stay_open_while_paused() {
        use super::allowed_while_paused as open;
        assert!(open("/v1/owner/pause"));
        assert!(open("/v1/owner/session"));
        assert!(open("/v1/daya/webhook"));
        assert!(open("/health"));
        assert!(open("/sign-in"));
        assert!(!open("/v1/balance"));
        assert!(!open("/v1/quotes"));
        assert!(!open("/v1/cashlinks/abc/claim"));
        assert!(!open("/v1/ownerx"));
    }
}
