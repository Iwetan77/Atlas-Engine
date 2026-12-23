//! The Atlas Engine HTTP API. Every route checks the caller's Privy identity; a fixed local test
//! account is available only when the operator explicitly enables local demo mode.

mod app_balance;
mod asset_share;
mod asset_stats;
mod blend;
mod cashlinks;
mod celo;
mod comments;
mod countries;
mod daya;
mod earn;
mod emails;
mod gasless;
mod hl;
mod markets;
mod near_intents;
mod notifications;
mod owner;
mod pause;
mod payouts;
mod pending;
mod pin;
mod pockets;
mod positions;
mod prediction_share;
mod predictions;
mod price_alerts;
mod push;
mod social;
mod solana_fees;
mod transactions;
mod web;

use std::{
    collections::HashMap,
    env,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    routing::{get, post},
    Json, Router,
};
use engine_execution::solana::{SolanaAtaPreflight, SolanaNetwork};
use serde::{Deserialize, Serialize};
use tower_http::cors::{AllowOrigin, CorsLayer};

type ApiError = (StatusCode, String);

#[derive(Clone)]
struct AppState {
    user_id: String,
    base_wallet: String,
    solana_owner: String,
    solana_mainnet: SolanaAtaPreflight,
    auth: AuthMode,
    markets: markets::MarketState,
    near: near_intents::NearState,
    layerswap: engine_execution::layerswap::LayerswapClient,
    relay_link: engine_execution::relay_link::RelayClient,
    cow: engine_execution::cow::CowClient,
    links: cashlinks::LinkStore,
    comments: comments::CommentStore,
    emails: emails::EmailState,
    notifications: notifications::NotificationState,
    push: push::PushState,
    price_alerts: price_alerts::AlertState,
    asset_shares: asset_share::ShareState,
    prediction_shares: prediction_share::PredictionShares,
    hl: hl::HlState,
    earn: earn::EarnState,
    blend: blend::BlendState,
    social: social::SocialState,
    trades: positions::TradeBook,
    history: transactions::HistoryStore,
    daya: daya::DayaState,
    predictions: predictions::PredictionState,
    pin: pin::PinState,
    balances: app_balance::BalanceMemory,
}

#[derive(Clone)]
enum AuthMode {
    Privy {
        bridge_url: String,
        http: reqwest::Client,
    },
    LocalDemo,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let user_id = env::var("ATLAS_TEST_USER_ID").unwrap_or_default();
    let base_wallet = env::var("ATLAS_TEST_WALLET_ADDRESS").unwrap_or_default();
    let solana_owner = env::var("ATLAS_SOLANA_OWNER_ADDRESS").unwrap_or_default();
    let auth = if env::var("ATLAS_DEMO_AUTH_BYPASS").as_deref() == Ok("1") {
        AuthMode::LocalDemo
    } else {
        let bridge_url = env::var("PRIVY_BRIDGE_URL")?;
        let parsed = reqwest::Url::parse(&bridge_url)?;
        if parsed.scheme() != "http"
            || parsed.host_str() != Some("127.0.0.1")
            || parsed.port().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.path() != "/"
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err("PRIVY_BRIDGE_URL must be a bare loopback HTTP origin".into());
        }
        // Every signing and verification step goes through this bridge, and a stalled call used to
        // hold an app request open with no end. Bound each one so callers get an answer.
        AuthMode::Privy {
            bridge_url,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .build()?,
        }
    };
    std::sync::LazyLock::force(&STARTED);
    pause::load().await?;
    countries::load().await?;
    let notifications = notifications::NotificationState::new().await?;
    let push = push::PushState::new(notifications.pg.clone()).await?;
    let asset_shares = asset_share::ShareState::new(notifications.pg.clone()).await?;
    let prediction_shares =
        prediction_share::PredictionShares::new(notifications.pg.clone()).await?;
    let state = AppState {
        user_id,
        base_wallet,
        solana_owner,
        solana_mainnet: SolanaAtaPreflight::new(
            SolanaNetwork::Mainnet,
            env_url(
                "ATLAS_SOLANA_MAINNET_RPC_URL",
                "https://api.mainnet-beta.solana.com",
            ),
            "",
        )?,
        auth,
        markets: markets::MarketState::new()?.with_database().await?,
        near: near_intents::NearState::new().await?,
        layerswap: engine_execution::layerswap::LayerswapClient::new()?,
        relay_link: engine_execution::relay_link::RelayClient::new(env::var("RELAY_API_KEY").ok())?,
        cow: engine_execution::cow::CowClient::new()?,
        links: cashlinks::LinkStore::new().await?,
        comments: comments::CommentStore::new().await?,
        emails: emails::EmailState::new().await?,
        notifications,
        push,
        price_alerts: price_alerts::AlertState::new().await?,
        asset_shares,
        prediction_shares,
        hl: hl::HlState::new().await?,
        earn: earn::EarnState::default(),
        blend: blend::BlendState::new().await?,
        social: social::SocialState::new().await?,
        trades: positions::TradeBook::new().await?,
        history: transactions::HistoryStore::new().await?,
        daya: daya::DayaState::new().await?,
        predictions: predictions::PredictionState::new().await?,
        pin: pin::PinState::new().await?,
        balances: app_balance::BalanceMemory::new().await?,
    };
    let bind: SocketAddr = env::var("ATLAS_BALANCE_BIND")
        .unwrap_or_else(|_| "127.0.0.1:3000".into())
        .parse()?;
    if matches!(state.auth, AuthMode::LocalDemo) && !bind.ip().is_loopback() {
        return Err("demo auth bypass requires a loopback bind address".into());
    }
    // Perps run on Hyperliquid.
    hl::keep_warm(state.clone());
    markets::keep_base_trending_warm(state.clone());
    daya::keep_checked(state.clone());
    // Perps alerts by email (liquidations, take-profit and stop-loss closes, close calls).
    emails::keep_watching(state.clone());
    emails::keep_checked(state.clone());
    push::keep_delivering(state.clone());
    price_alerts::keep_watching(state.clone());
    keep_memory_in_check(state.clone());
    let perps_routes = Router::new()
        .route(
            "/v1/perps/onboarding",
            get(hl::onboarding).post(hl::onboarding),
        )
        .route("/v1/perps/markets", get(hl::markets))
        .route("/v1/perps/positions", get(hl::positions))
        .route("/v1/perps/quotes", post(hl::quote))
        .route("/v1/perps/quotes/{quote_id}/execute", post(hl::execute))
        .route(
            "/v1/perps/positions/{position_id}/close-quote",
            post(hl::close_quote),
        )
        .route(
            "/v1/perps/positions/{position_id}/tpsl",
            post(hl::update_tpsl),
        )
        .route(
            "/v1/perps/close-quotes/{quote_id}/execute",
            post(hl::execute),
        );
    let mut app = Router::new()
        .merge(perps_routes)
        .route("/health", get(health))
        .route("/v1/app/android", get(web::android_release))
        .route("/download/android", get(web::android_download))
        // The web app's build, for Atlas Links in any browser.
        .route("/", get(web::index))
        .route("/claim/{id}", get(web::claim))
        .route("/invite/{id}", get(web::claim))
        .route("/asset/{id}", get(asset_share::share))
        .route("/v1/asset-shares", post(asset_share::create))
        .route("/v1/asset-shares/{code}", get(asset_share::lookup))
        .route("/a/{code}", get(asset_share::short_share))
        .route("/a/{code}/card.png", get(asset_share::card))
        .route("/v1/prediction-shares", post(prediction_share::create))
        .route(
            "/v1/prediction-shares/{code}",
            get(prediction_share::lookup),
        )
        .route("/p/{code}", get(prediction_share::short_share))
        .route("/p/{code}/card.png", get(prediction_share::card))
        .route("/_expo/{*path}", get(web::asset))
        .route("/assets/{*path}", get(web::asset))
        // Country flags for the account setup (country-flag-icons, MIT).
        .route("/flags/{*path}", get(web::asset))
        // The landing page's own images (network logos).
        .route("/landing/{*path}", get(web::asset))
        .route("/favicon.ico", get(web::asset))
        .route("/atlas-icon.png", get(web::asset))
        .route("/atlas-push-sw.js", get(web::asset))
        .route("/manifest.webmanifest", get(web::asset))
        .route("/og.png", get(web::asset))
        .fallback_service(get(web::page))
        .route("/v1/balance", get(app_balance::balance))
        .route("/v1/notifications", get(notifications::list))
        .route("/v1/notifications/read", post(notifications::read))
        .route("/v1/notifications/config", get(push::config))
        .route("/v1/notifications/register", post(push::register))
        .route("/v1/notifications/unregister", post(push::unregister))
        .route(
            "/v1/price-alerts",
            get(price_alerts::list).post(price_alerts::create),
        )
        .route("/v1/price-alerts/{id}/cancel", post(price_alerts::cancel))
        .route("/v1/transactions", get(transactions::list))
        .route("/v1/transactions/{id}", get(transactions::detail))
        .route("/v1/assets", get(markets::assets))
        .route("/v1/assets/{asset_id}", get(markets::asset_detail))
        .route("/v1/assets/{asset_id}/chart", get(markets::chart))
        .route("/v1/assets/{asset_id}/stats", get(asset_stats::stats))
        .route("/v1/positions/spot", get(positions::spot))
        .route("/v1/me", get(social::me))
        .route("/v1/me/pin", get(pin::status).post(pin::set))
        .route("/v1/me/pin/authorize", post(pin::authorize))
        .route("/v1/me/pin/consume", post(pin::consume))
        .route("/v1/me/pin/verify", post(pin::verify))
        .route(
            "/v1/me/emails",
            get(emails::settings).post(emails::update_settings),
        )
        .route("/v1/me/handle", post(social::set_handle))
        .route("/v1/me/avatar", post(social::set_avatar))
        .route("/v1/users/resolve", get(social::resolve_user))
        .route(
            "/v1/friends",
            get(social::friends).post(social::star_friend),
        )
        .route("/v1/offramp/banks", get(social::banks))
        .route("/v1/offramp/resolve", post(social::resolve_bank))
        .route("/v1/offramp/guess", post(daya::guess))
        .route(
            "/v1/offramp/recipients",
            get(daya::recipients).post(daya::favorite),
        )
        .route("/v1/onramp/bank/quote", post(daya::onramp_quote))
        .route("/v1/onramp/bank", post(daya::onramp_open))
        .route("/v1/onramp/bank/{id}", get(daya::onramp_status))
        .route("/v1/daya/webhook", post(daya::webhook))
        .route("/v1/payouts/countries", get(payouts::countries))
        .route("/v1/payouts/quote", post(payouts::quote))
        .route(
            "/v1/payouts/quotes/{quote_id}/execute",
            post(payouts::execute),
        )
        .route("/v1/moves/quote", post(pockets::quote))
        .route(
            "/v1/moves/quotes/{quote_id}/execute",
            post(pockets::execute),
        )
        .route("/v1/sends/quote", post(social::send_quote))
        .route(
            "/v1/sends/quote/{quote_id}/execute",
            post(social::execute_send),
        )
        .route("/v1/cashlinks/{link_id}", get(cashlinks::get))
        .route("/v1/cashlinks/{link_id}/claim", post(cashlinks::claim))
        .route("/v1/cashlinks/{link_id}/banks", post(cashlinks::link_banks))
        .route("/v1/cashlinks/{link_id}/guess", post(cashlinks::link_guess))
        .route("/v1/cashlinks/{link_id}/quote", post(cashlinks::quote_to))
        .route(
            "/v1/cashlinks/{link_id}/claim-to",
            post(cashlinks::claim_to),
        )
        .route("/v1/quotes", post(markets::quote))
        .route(
            "/v1/quotes/{quote_id}/execute",
            post(markets::execute_quote),
        )
        .route("/v1/intents/pending", get(pending::list))
        .route("/v1/intents/{intent_id}/resume", post(pending::resume))
        .route("/v1/intents/{intent_id}/signed", post(emails::signed))
        .route(
            "/v1/intents/{intent_id}/sale-permission",
            post(near_intents::sale_permission),
        )
        .route(
            "/v1/intents/{intent_id}/next",
            get(markets::next_transactions),
        )
        .route("/v1/deposit/networks", get(near_intents::deposit_networks))
        .route("/v1/deposit/quote", post(near_intents::deposit_quote))
        .route("/v1/deposit/status", get(near_intents::deposit_status))
        .route(
            "/v1/withdrawals/networks",
            get(near_intents::withdraw_networks),
        )
        .route("/v1/withdrawals/quote", post(near_intents::withdraw_quote))
        .route(
            "/v1/withdrawals/quote/{quote_id}/execute",
            post(near_intents::withdraw_execute),
        )
        .route("/v1/owner/session", post(owner::sign_in))
        .route("/v1/owner/session/end", post(owner::sign_out))
        .route("/v1/owner/live", get(owner::live))
        .route("/v1/owner/metrics", get(owner::metrics))
        .route(
            "/v1/owner/pause",
            get(owner::pause_state).post(owner::pause_switch),
        )
        .route("/v1/me/country", post(countries::set))
        .route("/v1/predictions/markets", get(predictions::markets))
        .route("/v1/predictions/feed", get(predictions::feed))
        .route("/v1/predictions/markets/{id}", get(predictions::market))
        .route(
            "/v1/predictions/markets/{id}/chart",
            get(predictions::chart),
        )
        .route(
            "/v1/predictions/markets/{id}/comments",
            get(comments::list).post(comments::post),
        )
        .route(
            "/v1/predictions/comments/{id}/delete",
            post(comments::delete),
        )
        .route(
            "/v1/predictions/availability",
            get(predictions::availability),
        )
        .route("/v1/predictions/account", get(predictions::account))
        .route("/v1/predictions/quotes", post(predictions::quote))
        .route(
            "/v1/predictions/intents/{id}/device",
            post(predictions::device_request),
        )
        .route(
            "/v1/predictions/quotes/{id}/execute",
            post(predictions::execute),
        )
        .route("/v1/earn/options", get(earn::options))
        .route("/v1/earn/positions", get(earn::positions))
        .route("/v1/earn/quotes", post(earn::quote))
        .route("/v1/earn/quotes/{quote_id}/execute", post(earn::execute))
        .route("/v1/intents/{intent_id}", get(emails::intent_status))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            pin::plan_gate,
        ))
        .layer(axum::middleware::from_fn(pockets::client_gate))
        .layer(axum::middleware::from_fn(pause::gate))
        .with_state(state);
    if let Some(cors) = configured_cors()? {
        app = app.layer(cors);
    }
    watch_database();
    let listener = tokio::net::TcpListener::bind(bind).await?;
    println!("Atlas balance API listening on {bind}");
    axum::serve(listener, app).await?;
    Ok(())
}

// Public and secret-free: which commit Render is serving, and which RPC hosts it reads (hosts only;
// a key in the URL never shows).
// When this server started: a request that dropped mid-way shows up as a restart here.
static STARTED: std::sync::LazyLock<std::time::SystemTime> =
    std::sync::LazyLock::new(std::time::SystemTime::now);

// Memory in this container, in MB: the engine and the Privy bridge apiece (now and at their peak),
// all processes together, and the container's limit (the free plan has 512 MB; going over
// restarts the server).
#[derive(Default)]
struct Memory {
    engine: u64,
    engine_peak: u64,
    bridge: u64,
    bridge_peak: u64,
    total: u64,
    limit: Option<u64>,
}
fn memory() -> Option<Memory> {
    let me = std::process::id().to_string();
    let mut held = Memory::default();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let pid = entry.file_name().to_string_lossy().into_owned();
        if !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(status) = std::fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        let field = |name: &str| {
            status
                .lines()
                .find_map(|l| l.strip_prefix(name))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
                .unwrap_or(0)
                / 1024
        };
        let (rss, peak) = (field("VmRSS:"), field("VmHWM:"));
        held.total += rss;
        if pid == me {
            (held.engine, held.engine_peak) = (rss, peak);
        } else if status.lines().next() == Some("Name:\tnode") && rss > held.bridge {
            (held.bridge, held.bridge_peak) = (rss, peak);
        }
    }
    held.limit = [
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ]
    .iter()
    .find_map(|f| std::fs::read_to_string(f).ok()?.trim().parse::<u64>().ok())
    .map(|bytes| bytes / 1024 / 1024)
    .filter(|mb| *mb < 1024 * 1024);
    Some(held)
}

// Every five minutes: quotes nobody confirmed and lookups long past their use leave memory, and
// what each process holds is logged, so a slow climb shows in the logs before it restarts the server.
fn keep_memory_in_check(state: AppState) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(300)).await;
            let kept = [
                state.markets.sweep(),
                state.near.sweep(),
                state.social.sweep(),
                state.hl.sweep(),
                state.earn.sweep(),
                state.blend.sweep(),
            ]
            .concat();
            let Some(m) = memory() else { continue };
            let kept: Vec<String> = kept.iter().map(|(name, n)| format!("{name} {n}")).collect();
            eprintln!(
                "memory: engine {} MB (peak {}), bridge {} MB (peak {}), all {} of {} MB; kept {}",
                m.engine,
                m.engine_peak,
                m.bridge,
                m.bridge_peak,
                m.total,
                m.limit.map_or("?".into(), |l| l.to_string()),
                kept.join(", ")
            );
        }
    });
}

// Set when any module's database connection ends. tokio_postgres never reconnects, so after even a
// short Postgres outage every database feature failed until the engine restarted (2026-12-03: a
// month of "connection closed" after the free database expired).
static DATABASE_LOST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub(crate) fn database_lost() {
    if !DATABASE_LOST.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!("database connection lost; restarting once the database answers again");
    }
}
// While the database is down the engine keeps serving what doesn't need it (the website, prices).
// Once it answers again, the engine exits and Render starts it fresh, so every part reconnects. It
// never restarts into a database that's still down, where it couldn't boot.
fn watch_database() {
    let Ok(url) = env::var("DATABASE_URL") else {
        return;
    };
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(10)).await;
            if !DATABASE_LOST.load(std::sync::atomic::Ordering::Relaxed) {
                continue;
            }
            let probe = tokio_postgres::connect(&url, tokio_postgres::NoTls);
            if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_secs(10), probe).await {
                eprintln!("database answers again; restarting so every part reconnects");
                std::process::exit(1);
            }
        }
    });
}

async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    let host = |var: &str, default: &str| {
        reqwest::Url::parse(&env_url(var, default))
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
    };
    let mem = memory();
    let started = STARTED
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    // Atlas isn't OK while its database is gone: handles, PINs, receipts and trades all live there.
    // The status code stays 200 so a dead database never makes Render restart an engine that can't boot.
    let database = state.social.database_health().await;
    let database_down = database["configured"] == true && database["ok"] != true;
    Json(serde_json::json!({
        "ok": !database_down,
        "database": database,
        "commit": env::var("RENDER_GIT_COMMIT").unwrap_or_else(|_| "unknown".into()),
        "paused": pause::paused(),
        "startedAtUnixMs": started,
        "memoryMb": mem.as_ref().map(|m| m.total),
        "memory": mem.map(|m| serde_json::json!({
            "engineMb": m.engine, "enginePeakMb": m.engine_peak,
            "bridgeMb": m.bridge, "bridgePeakMb": m.bridge_peak, "limitMb": m.limit,
        })),
        "rpc": {
            "solana": host("ATLAS_SOLANA_MAINNET_RPC_URL", "https://api.mainnet-beta.solana.com"),
            "base": host("ATLAS_BASE_MAINNET_RPC_URL", "https://base-rpc.publicnode.com"),
        },
        // Which optional partner keys are set (never the keys themselves).
        "keys": {
            "paymentPin": state.pin.configured(),
            "nearIntents": env::var("NEAR_INTENTS_API_KEY").is_ok_and(|k| !k.trim().is_empty()),
            "relay": env::var("RELAY_API_KEY").is_ok_and(|k| !k.trim().is_empty()),
            // Withdrawals to a wallet take Atlas's fee into this NEAR account; off without it.
            "withdrawFeeAccount": near_intents::fee_account().is_some(),
            // Emails about money in and out, trades and perps alerts (Senviok); off without it.
            "emails": emails::configured(),
            // Jupiter data under Atlas's own key instead of the shared keyless limit.
            "jupiter": markets::jupiter_keyed(),
        },
        // This engine's own Hyperliquid requests in the last minute, how many were refused (429),
        // and whether they go through Atlas's relay.
        "hyperliquid": hl::usage(&state),
        // Bank transfers: whether Daya's key and webhook secret are set, and its last no-money check.
        "daya": daya::health(),
        // Emails: whether Senviok still counts Atlas's domain as verified, and what became of the
        // latest ones. Statuses only, never an address or a subject.
        "emails": emails::health(),
    }))
}

// An RPC URL from the environment, forgiving what a dashboard paste adds (spaces, quotes, the < >
// of a placeholder). Still not a URL: the public default, logged by name only (it may hold a key).
pub(crate) fn env_url(var: &str, default: &str) -> String {
    let Ok(raw) = env::var(var) else {
        return default.into();
    };
    clean_url(&raw).unwrap_or_else(|| {
        eprintln!("{var} is not a valid URL; using the public endpoint");
        default.into()
    })
}

fn clean_url(raw: &str) -> Option<String> {
    let value = raw
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\'' | '<' | '>'))
        .trim();
    let url = reqwest::Url::parse(value).ok()?;
    (matches!(url.scheme(), "https" | "http") && url.host_str().is_some())
        .then(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_counts_this_process() {
        let m = memory().expect("/proc is readable");
        assert!(m.engine > 0 && m.engine_peak >= m.engine && m.total >= m.engine);
    }

    #[test]
    fn hosted_website_and_configured_local_tests_are_allowed_without_wildcards() {
        let origins =
            cors_origins("http://localhost:8081,http://localhost:8765,https://justatlas.xyz/")
                .unwrap();
        assert_eq!(origins.len(), 3);
        assert!(origins.contains(&HeaderValue::from_static("https://justatlas.xyz")));
        assert!(origins.contains(&HeaderValue::from_static("http://localhost:8081")));
        assert_eq!(cors_origins("").unwrap().len(), 1);
        for invalid in [
            "*",
            "http://untrusted.example",
            "https://justatlas.xyz/path",
            "https://justatlas.xyz?bad=1",
            "https://user@justatlas.xyz",
        ] {
            assert!(cors_origins(invalid).is_err());
        }
    }

    #[test]
    fn pasted_rpc_urls_are_forgiven_or_refused() {
        let helius = "https://mainnet.helius-rpc.com/?api-key=abc";
        assert_eq!(clean_url(helius).as_deref(), Some(helius));
        assert_eq!(
            clean_url(&format!(" \"{helius}\"\n")).as_deref(),
            Some(helius)
        );
        assert_eq!(clean_url(&format!("<{helius}>")).as_deref(), Some(helius));
        assert_eq!(clean_url("mainnet.helius-rpc.com/?api-key=abc"), None);
        assert_eq!(clean_url("wss://mainnet.helius-rpc.com"), None);
        assert_eq!(clean_url(""), None);
    }
}

fn configured_cors() -> Result<Option<CorsLayer>, Box<dyn std::error::Error>> {
    let configured = env::var("ATLAS_ALLOWED_ORIGINS").unwrap_or_default();
    let origins = cors_origins(&configured)?;
    Ok(Some(
        CorsLayer::new()
            .allow_origin(AllowOrigin::list(origins))
            .allow_methods([Method::GET, Method::POST])
            .allow_headers([
                header::AUTHORIZATION,
                header::CONTENT_TYPE,
                header::HeaderName::from_static("privy-id-token"),
                header::HeaderName::from_static("x-atlas-pin-authorization"),
                header::HeaderName::from_static("x-atlas-payment-pin"),
                header::HeaderName::from_static(pockets::CLIENT_HEADER),
            ]),
    ))
}

// Atlas's hosted website calls this API through its Render URL.
fn cors_origins(configured: &str) -> Result<Vec<HeaderValue>, Box<dyn std::error::Error>> {
    let mut origins = vec![HeaderValue::from_static("https://justatlas.xyz")];
    for raw in configured.split(',').filter(|raw| !raw.trim().is_empty()) {
        let origin = raw.trim().trim_end_matches('/');
        let parsed = reqwest::Url::parse(origin)?;
        let is_local = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1"));
        if (parsed.scheme() != "https" && !(is_local && parsed.scheme() == "http"))
            || parsed.host_str().is_none()
            || parsed.path() != "/"
            || parsed.query().is_some()
            || parsed.fragment().is_some()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err("ATLAS_ALLOWED_ORIGINS must contain exact HTTPS origins (HTTP is allowed only for localhost)".into());
        }
        let value = HeaderValue::from_str(origin)?;
        if !origins.contains(&value) {
            origins.push(value);
        }
    }
    Ok(origins)
}

// Display currencies Atlas prices in, each with the symbol messages show before an amount. FX comes
// from Frankfurter with Coinbase as the fallback (both quote every one of these).
pub(crate) const CURRENCY_SYMBOLS: [(&str, &str); 38] = [
    ("USD", "$"),
    ("NGN", "₦"),
    ("EUR", "€"),
    ("GBP", "£"),
    ("ZAR", "R "),
    ("KES", "KSh "),
    ("GHS", "GH₵ "),
    ("CAD", "CA$"),
    ("AUD", "A$"),
    ("CHF", "CHF "),
    ("SEK", "SEK "),
    ("NOK", "NOK "),
    ("DKK", "DKK "),
    ("PLN", "zł "),
    ("TRY", "₺"),
    ("AED", "AED "),
    ("SAR", "SAR "),
    ("INR", "₹"),
    ("PKR", "Rs "),
    ("PHP", "₱"),
    ("IDR", "Rp "),
    ("JPY", "¥"),
    ("CNY", "CN¥"),
    ("SGD", "S$"),
    ("HKD", "HK$"),
    ("BRL", "R$"),
    ("MXN", "MX$"),
    ("ARS", "AR$"),
    ("COP", "COL$"),
    ("EGP", "E£"),
    ("MAD", "MAD "),
    ("XOF", "CFA "),
    ("XAF", "FCFA "),
    ("UGX", "USh "),
    ("TZS", "TSh "),
    ("RWF", "RF "),
    ("ZMW", "K "),
    ("ETB", "Br "),
];
pub(crate) const DISPLAY_CURRENCIES: [&str; 38] = {
    let mut out = [""; 38];
    let mut i = 0;
    while i < 38 {
        out[i] = CURRENCY_SYMBOLS[i].0;
        i += 1;
    }
    out
};
// "₦", "KSh "… for a display currency; the code itself for anything else.
pub(crate) fn display_symbol(currency: &str) -> &str {
    CURRENCY_SYMBOLS
        .iter()
        .find(|(code, _)| *code == currency)
        .map_or(currency, |(_, symbol)| symbol)
}

fn usd(base_units: u128) -> String {
    format!("{}.{:06}", base_units / 1_000_000, base_units % 1_000_000)
}

fn internal(error: impl std::fmt::Display) -> ApiError {
    (StatusCode::BAD_GATEWAY, error.to_string())
}
