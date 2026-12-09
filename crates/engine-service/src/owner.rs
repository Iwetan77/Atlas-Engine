// Atlas's own numbers, for its owner only: people, volume by chain, the path from sign-up to a
// first trade, bank money, what people use. Read-only over the same tables the app writes. The
// owner is whoever's Privy id is listed in ATLAS_OWNER_IDS (comma separated); everyone else, and
// every caller when that's unset, gets 404 as if the page didn't exist.

use super::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

const DAY_MS: i64 = 86_400_000;

fn hidden() -> ApiError {
    (StatusCode::NOT_FOUND, "Not found".into())
}
fn unavailable(error: impl std::fmt::Display) -> ApiError {
    eprintln!("owner dashboard: {error}");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "The numbers couldn't load. Try again in a minute.".into(),
    )
}

async fn owner_only(state: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    let owners = env::var("ATLAS_OWNER_IDS").unwrap_or_default();
    let owners: Vec<&str> = owners
        .split(',')
        .map(str::trim)
        .filter(|o| !o.is_empty())
        .collect();
    if owners.is_empty() {
        return Err(hidden());
    }
    let user = app_balance::verified_wallets(state, headers)
        .await
        .map_err(|_| hidden())?;
    if owners.contains(&user.user_id.as_str()) {
        Ok(())
    } else {
        Err(hidden())
    }
}

// GET /v1/owner: 200 for the owner (the app shows the dashboard's menu row), else 404.
pub(super) async fn check(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    owner_only(&state, &headers).await?;
    Ok(Json(json!({"owner": true})))
}

// A read-only connection of its own, opened on first use and again if it drops.
async fn database() -> Result<Arc<tokio_postgres::Client>, ApiError> {
    static HELD: std::sync::LazyLock<tokio::sync::Mutex<Option<Arc<tokio_postgres::Client>>>> =
        std::sync::LazyLock::new(Default::default);
    let mut held = HELD.lock().await;
    if let Some(client) = held.as_ref().filter(|c| !c.is_closed()) {
        return Ok(client.clone());
    }
    let url = env::var("DATABASE_URL").map_err(|_| unavailable("no DATABASE_URL"))?;
    let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .map_err(unavailable)?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
        .batch_execute("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY")
        .await
        .map_err(unavailable)?;
    let client = Arc::new(client);
    *held = Some(client.clone());
    Ok(client)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}
// "YYYY-MM-DD" (UTC) for a moment in milliseconds.
fn day(ms: i64) -> String {
    let days = ms.div_euclid(DAY_MS);
    // Howard Hinnant's civil-from-days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}
// Timestamps in the stored payloads are milliseconds, except a few in seconds.
fn as_ms(v: &Value) -> Option<i64> {
    let n = v.as_i64().or_else(|| v.as_str()?.parse().ok())?;
    Some(if n < 100_000_000_000 { n * 1000 } else { n })
}
fn units(v: &Value) -> f64 {
    v.as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .or_else(|| v.as_f64())
        .unwrap_or_default()
        / 1_000_000.0
}
fn chain_key(chain: &str) -> &'static str {
    match chain {
        "solana" | "sol" => "solana",
        "base" => "base",
        "sui" => "sui",
        "near" => "near",
        "hyperliquid" => "hyperliquid",
        _ => "other",
    }
}

// Which chain an Atlas asset id trades on, and a symbol to show for it.
async fn chain_of(
    state: &AppState,
    catalog: &[markets::Asset],
    asset_id: &str,
) -> (String, String) {
    if let Some(asset) = catalog.iter().find(|a| a.id == asset_id) {
        return (asset.chain.clone(), asset.symbol.clone());
    }
    if asset_id.starts_with("near:") {
        if let Some(found) = near_intents::asset_chain(state, asset_id).await {
            return found;
        }
        return ("near".into(), "?".into());
    }
    if let Some(address) = asset_id.strip_prefix("base:") {
        if let Some(asset) = catalog
            .iter()
            .find(|a| a.chain == "base" && a.token.eq_ignore_ascii_case(address))
        {
            return ("base".into(), asset.symbol.clone());
        }
        return ("base".into(), short(address));
    }
    ("solana".into(), short(asset_id))
}
fn short(address: &str) -> String {
    let start = address.strip_prefix("0x").unwrap_or(address);
    format!("{}…", start.chars().take(4).collect::<String>())
}
// A pasted coin's own symbol, looked up only for the few top assets.
async fn symbol_of(state: &AppState, asset_id: &str, fallback: String) -> String {
    match tokio::time::timeout(
        Duration::from_secs(3),
        markets::find_asset(&state.markets, asset_id),
    )
    .await
    {
        Ok(Ok(asset)) => asset.symbol,
        _ => fallback,
    }
}

// GET /v1/owner/metrics
pub(super) async fn metrics(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    owner_only(&state, &headers).await?;
    static HELD: std::sync::LazyLock<std::sync::Mutex<Option<(Instant, Value)>>> =
        std::sync::LazyLock::new(Default::default);
    if let Some((at, value)) = HELD.lock().ok().and_then(|h| h.clone()) {
        if at.elapsed() < Duration::from_secs(60) {
            return Ok(Json(value));
        }
    }
    let value = gather(&state).await?;
    if let Ok(mut held) = HELD.lock() {
        *held = Some((Instant::now(), value.clone()));
    }
    Ok(Json(value))
}

async fn gather(state: &AppState) -> Result<Value, ApiError> {
    let pg = database().await?;
    let now = now_ms();
    let rows = |sql: &'static str| {
        let pg = pg.clone();
        async move { pg.query(sql, &[]).await.map_err(unavailable) }
    };
    let catalog = markets::catalog(&state.markets).await.unwrap_or_default();
    let signups = async {
        let AuthMode::Privy { bridge_url, http } = &state.auth else {
            return None;
        };
        let response = http
            .post(format!("{bridge_url}/internal/owner/users"))
            .json(&json!({}))
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        response.json::<Value>().await.ok()
    };
    let (trades, receipts, ramps, links, perps, cross, quotes, people, signups) = tokio::join!(
        rows("SELECT user_id, asset_id, side, usdc_units, filled_at_ms FROM atlas_trades"),
        rows("SELECT owner, payload FROM atlas_receipts"),
        rows("SELECT owner, payload FROM atlas_daya_ramps"),
        rows("SELECT owner, state, payload FROM atlas_cashlinks"),
        rows("SELECT owner, payload FROM atlas_perp_intents"),
        rows("SELECT owner, payload FROM atlas_near_intents"),
        rows("SELECT owner, payload FROM atlas_predictions"),
        rows(
            "SELECT (SELECT count(*) FROM atlas_handles), (SELECT count(*) FROM atlas_transaction_pins),
                (SELECT count(*) FILTER (WHERE enabled) FROM atlas_email_contacts),
                (SELECT count(*) FROM atlas_notification_devices), (SELECT count(*) FROM atlas_notifications),
                (SELECT count(*) FROM atlas_emails_sent), (SELECT count(*) FROM atlas_market_comments),
                (SELECT count(*) FROM atlas_price_alerts), (SELECT count(*) FROM atlas_friend_contacts),
                (SELECT count(DISTINCT user_id) FROM (SELECT user_id FROM atlas_handles UNION SELECT user_id FROM atlas_transaction_pins
                  UNION SELECT user_id FROM atlas_email_contacts UNION SELECT user_id FROM atlas_balance_memory
                  UNION SELECT user_id FROM atlas_trades) u)"
        ),
        signups,
    );
    let (trades, receipts, ramps, links, perps, cross, quotes, people) = (
        trades?, receipts?, ramps?, links?, perps?, cross?, quotes?, people?,
    );
    let parse = |raw: String| serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null);

    // Who did something with money, and when.
    let mut activity: HashMap<String, Vec<i64>> = HashMap::new();
    let mut seen = |who: String, ms: Option<i64>| {
        if let Some(ms) = ms {
            activity.entry(who).or_default().push(ms);
        }
    };

    // Volume: trades, plus perps that opened, by day and chain.
    let mut volume: BTreeMap<(String, &'static str), (f64, u32)> = BTreeMap::new();
    let mut assets: HashMap<(String, &'static str), (String, f64, u32)> = HashMap::new();
    let mut chains_of: HashMap<String, (String, String)> = HashMap::new();
    let mut traded = HashSet::new();
    for row in &trades {
        let (user, asset_id): (String, String) = (row.get(0), row.get(1));
        let usd = row.get::<_, String>(3).parse::<f64>().unwrap_or_default() / 1_000_000.0;
        let at: i64 = row.get(4);
        if !chains_of.contains_key(&asset_id) {
            let found = chain_of(state, &catalog, &asset_id).await;
            chains_of.insert(asset_id.clone(), found);
        }
        let (chain, symbol) = chains_of[&asset_id].clone();
        let chain = chain_key(&chain);
        let entry = volume.entry((day(at), chain)).or_default();
        entry.0 += usd;
        entry.1 += 1;
        let asset = assets
            .entry((asset_id.clone(), chain))
            .or_insert((symbol, 0.0, 0));
        asset.1 += usd;
        asset.2 += 1;
        traded.insert(user.clone());
        seen(user, Some(at));
    }
    let mut perp_states: HashMap<String, u32> = HashMap::new();
    let mut perp_markets: HashMap<String, u32> = HashMap::new();
    for row in &perps {
        let p = parse(row.get(1));
        let state_name = p["status"]["state"]
            .as_str()
            .unwrap_or("pending")
            .to_owned();
        *perp_states.entry(state_name.clone()).or_default() += 1;
        *perp_markets
            .entry(p["quote"]["market"].as_str().unwrap_or("?").to_owned())
            .or_default() += 1;
        if state_name == "filled" {
            let size: f64 = p["quote"]["size"]
                .as_str()
                .and_then(|v| v.parse().ok())
                .unwrap_or_default();
            let price: f64 = p["quote"]["price"]
                .as_str()
                .and_then(|v| v.parse().ok())
                .unwrap_or_default();
            if let Some(at) = as_ms(&p["quote"]["expires"]).or_else(|| as_ms(&p["expires"])) {
                let entry = volume.entry((day(at), "hyperliquid")).or_default();
                entry.0 += size * price;
                entry.1 += 1;
            }
        }
    }

    // Receipts: the activity feed, and who added money.
    let mut funded = HashSet::new();
    let mut recent = Vec::new();
    for row in &receipts {
        let owner: String = row.get(0);
        let p = parse(row.get(1));
        let at = as_ms(&p["createdAtUnixMs"]);
        let (kind, state_name) = (
            p["kind"].as_str().unwrap_or(""),
            p["state"].as_str().unwrap_or(""),
        );
        if matches!(kind, "deposit" | "onramp") && state_name == "filled" {
            funded.insert(owner.clone());
        }
        if let Some(at) = at {
            recent.push(json!({"kind":kind,"title":p["title"],"state":state_name,"usd":units(&p["usdcUnits"]),
                "atMs":at,"symbol":p["symbol"].as_str().unwrap_or("")}));
        }
        seen(owner, at);
    }
    recent.sort_by_key(|r| -r["atMs"].as_i64().unwrap_or_default());
    recent.truncate(10);

    // Bank money in and out (Daya), and Atlas Links.
    let mut ramp_states: HashMap<&'static str, HashMap<String, u32>> = HashMap::new();
    let (mut in_usd, mut out_usd, mut ngn_out) = (0.0, 0.0, 0.0);
    for row in &ramps {
        let owner: String = row.get(0);
        let p = parse(row.get(1));
        let kind = if p["kind"] == "offramp" {
            "offramp"
        } else {
            "onramp"
        };
        let status = p["status"].as_str().unwrap_or("waiting").to_owned();
        *ramp_states
            .entry(kind)
            .or_default()
            .entry(status.clone())
            .or_default() += 1;
        if status == "completed" {
            if kind == "onramp" {
                in_usd += units(&p["usdc_units"]);
                funded.insert(owner.clone());
            } else {
                out_usd += units(&p["usdc_units"]);
                ngn_out += units(&p["paid_ngn"]);
            }
        }
        seen(owner, as_ms(&p["created_ms"]));
    }
    let mut link_states: HashMap<String, u32> = HashMap::new();
    let mut link_ngn = 0.0;
    for row in &links {
        let owner: String = row.get(0);
        *link_states.entry(row.get::<_, String>(1)).or_default() += 1;
        let p = parse(row.get(2));
        link_ngn += p["amount_units"].as_f64().unwrap_or_default() / 1_000_000.0;
        seen(owner, as_ms(&p["created_ms"]));
    }
    let mut cross_chain: HashMap<(String, String), u32> = HashMap::new();
    for row in &cross {
        let p = parse(row.get(1));
        let key = (
            p["asset"]["blockchain"].as_str().unwrap_or("?").to_owned(),
            p["status"]["state"]
                .as_str()
                .unwrap_or("pending")
                .to_owned(),
        );
        *cross_chain.entry(key).or_default() += 1;
    }

    // Prediction quotes (what was asked for; fills live on Polymarket).
    let mut quoted = 0.0;
    let mut quoters = HashSet::new();
    let mut questions: HashMap<String, u32> = HashMap::new();
    for row in &quotes {
        quoters.insert(row.get::<_, String>(0));
        let p = parse(row.get(1));
        quoted += units(&p["notional"]);
        *questions
            .entry(p["question"].as_str().unwrap_or("?").to_owned())
            .or_default() += 1;
    }
    let mut top_markets: Vec<_> = questions.into_iter().collect();
    top_markets.sort_by(|a, b| b.1.cmp(&a.1));
    top_markets.truncate(5);

    // People: Privy's sign-ups when the bridge answers, else each person's first activity.
    let p = &people[0];
    let count = |i: usize| p.get::<_, i64>(i);
    let known = count(9);
    let first_seen = || {
        let mut days: BTreeMap<String, u32> = BTreeMap::new();
        for times in activity.values() {
            if let Some(first) = times.iter().min() {
                *days.entry(day(*first)).or_default() += 1;
            }
        }
        days.into_iter()
            .map(|(d, n)| json!([d, n]))
            .collect::<Vec<_>>()
    };
    let (total, signup_days, methods) = match &signups {
        Some(s) if s["total"].as_i64().is_some() => (
            s["total"].as_i64().unwrap_or_default().max(known),
            s["signups"].as_array().cloned().unwrap_or_default(),
            s["methods"].clone(),
        ),
        _ => (known.max(activity.len() as i64), first_seen(), json!({})),
    };
    let mut active_days: BTreeMap<String, HashSet<&String>> = BTreeMap::new();
    for (who, times) in &activity {
        for t in times {
            active_days.entry(day(*t)).or_default().insert(who);
        }
    }
    let active_within = |days: i64| {
        activity
            .values()
            .filter(|times| times.iter().any(|t| *t >= now - days * DAY_MS))
            .count()
    };

    let mut top: Vec<_> = assets.into_iter().collect();
    top.sort_by(|a, b| b.1 .1.total_cmp(&a.1 .1));
    top.truncate(8);
    let mut top_assets = Vec::new();
    for ((asset_id, chain), (symbol, usd, n)) in top {
        let symbol = if symbol.ends_with('…') {
            symbol_of(state, &asset_id, symbol).await
        } else {
            symbol
        };
        top_assets.push(json!({"symbol":symbol,"chain":chain,"usd":usd,"count":n}));
    }

    Ok(json!({
        "generatedAtMs": now,
        "users": {"total": total, "signups": signup_days, "methods": methods,
            "withHandle": count(0), "withPin": count(1), "emailUpdates": count(2)},
        "active": {"d7": active_within(7), "d30": active_within(30), "d90": active_within(90), "all": activity.len()},
        "activeByDay": active_days.into_iter().map(|(d, who)| json!([d, who.len()])).collect::<Vec<_>>(),
        "volume": volume.into_iter().map(|((d, chain), (usd, n))| json!({"day":d,"chain":chain,"usd":usd,"count":n})).collect::<Vec<_>>(),
        "topAssets": top_assets,
        "funnel": {"signedUp": total, "pinSet": count(1), "addedMoney": funded.len(), "traded": traded.len()},
        "predictions": {"quotes": quotes.len(), "people": quoters.len(), "quotedUsd": quoted,
            "topMarkets": top_markets.into_iter().map(|(q, n)| json!({"question":q,"count":n})).collect::<Vec<_>>()},
        "perps": {"byState": perp_states, "markets": perp_markets},
        "ramps": {"onramp": ramp_states.remove("onramp").unwrap_or_default(),
            "offramp": ramp_states.remove("offramp").unwrap_or_default(),
            "inUsd": in_usd, "outUsd": out_usd, "ngnPaidOut": ngn_out},
        "links": {"byState": link_states, "ngn": link_ngn},
        "crossChain": cross_chain.into_iter().map(|((chain, st), n)| json!({"chain":chain,"state":st,"count":n})).collect::<Vec<_>>(),
        "recent": recent,
        "engagement": {"devices": count(3), "notifications": count(4), "emailsSent": count(5),
            "comments": count(6), "priceAlerts": count(7), "friends": count(8)},
    }))
}

#[cfg(test)]
mod tests {
    #[test]
    fn days_are_utc_calendar_dates() {
        assert_eq!(super::day(0), "1970-01-01");
        assert_eq!(super::day(1_796_845_520_668), "2026-12-09");
        assert_eq!(super::day(951_782_400_000), "2000-02-29");
    }
    #[test]
    fn stored_times_read_as_milliseconds() {
        assert_eq!(
            super::as_ms(&serde_json::json!(1_790_000_000)),
            Some(1_790_000_000_000)
        );
        assert_eq!(
            super::as_ms(&serde_json::json!(1_790_000_000_000_i64)),
            Some(1_790_000_000_000)
        );
        assert_eq!(
            super::as_ms(&serde_json::json!("1790000000000")),
            Some(1_790_000_000_000)
        );
    }
    #[test]
    fn chains_fold_into_the_dashboard_set() {
        assert_eq!(super::chain_key("sol"), "solana");
        assert_eq!(super::chain_key("monad"), "other");
    }
}
