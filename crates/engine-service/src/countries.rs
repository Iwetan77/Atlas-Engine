// The country each person picked in the app's Settings (what their balance is shown in and where
// they cash out), so HQ can show who uses Atlas where. The app sends it when it's set or changed;
// nothing else is kept with it.

use super::*;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex as AsyncMutex;

static STORE: LazyLock<AsyncMutex<Option<tokio_postgres::Client>>> =
    LazyLock::new(Default::default);

pub(super) async fn load() -> Result<(), Box<dyn std::error::Error>> {
    let Ok(url) = env::var("DATABASE_URL") else {
        return Ok(());
    };
    let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await?;
    tokio::spawn(async move {
        if connection.await.is_err() {
            eprintln!("Countries database connection ended");
        }
        database_lost();
    });
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS atlas_user_countries(
                user_id TEXT PRIMARY KEY, country TEXT NOT NULL, updated_at_ms BIGINT NOT NULL)",
        )
        .await?;
    *STORE.lock().await = Some(client);
    Ok(())
}

// Two letters, A to Z, upper-cased; anything else is refused.
fn code(country: &str) -> Option<String> {
    let c = country.trim();
    (c.len() == 2 && c.bytes().all(|b| b.is_ascii_alphabetic())).then(|| c.to_ascii_uppercase())
}

#[derive(Deserialize)]
pub(super) struct Pick {
    country: String,
}

// POST /v1/me/country {country: "KE"}
pub(super) async fn set(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(pick): Json<Pick>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let user = app_balance::verified_wallets(&state, &headers)
        .await?
        .user_id;
    let country =
        code(&pick.country).ok_or((StatusCode::BAD_REQUEST, "Choose a country.".to_string()))?;
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default();
    if let Some(client) = STORE.lock().await.as_ref() {
        client
            .execute(
                "INSERT INTO atlas_user_countries(user_id, country, updated_at_ms) VALUES ($1, $2, $3)
                 ON CONFLICT (user_id) DO UPDATE SET country = $2, updated_at_ms = $3",
                &[&user, &country, &at],
            )
            .await
            .map_err(|e| {
                eprintln!("country not saved: {e}");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Couldn't save that. Try again.".to_string(),
                )
            })?;
    }
    Ok(Json(serde_json::json!({ "country": country })))
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_two_letter_codes_count() {
        assert_eq!(super::code("ke").as_deref(), Some("KE"));
        assert_eq!(super::code(" NG ").as_deref(), Some("NG"));
        assert_eq!(super::code("NGA"), None);
        assert_eq!(super::code("1A"), None);
        assert_eq!(super::code(""), None);
    }
}
