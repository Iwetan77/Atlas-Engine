// Atlas's own numbers, for its owner only: people, volume by chain, the path from sign-up to a
// first trade, bank money, what people use. Read-only over the same tables the app writes.
// The owner signs in to HQ with a password. Only its argon2 hash is kept, in
// ATLAS_HQ_PASSWORD_HASH; with that unset every route here answers 404 as if it didn't exist.
// A right password gets a 12-hour session; wrong ones are slowed and limited.

use super::*;
use argon2::{
    password_hash::{PasswordHash, PasswordVerifier},
    Argon2,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const DAY_MS: i64 = 86_400_000;
const SESSION: Duration = Duration::from_secs(12 * 3600);
// Wrong passwords: 5 from one address, 20 from everyone, each per 15 minutes.
const TRIES_PER_ADDRESS: usize = 5;
const TRIES_IN_ALL: usize = 20;
const TRY_WINDOW: Duration = Duration::from_secs(15 * 60);

static SESSIONS: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Default::default);
static MISSES: LazyLock<Mutex<Vec<(Instant, String)>>> = LazyLock::new(Default::default);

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
fn password_hash() -> Option<String> {
    env::var("ATLAS_HQ_PASSWORD_HASH")
        .ok()
        .map(|h| h.trim().to_owned())
        .filter(|h| h.starts_with("$argon2"))
}
// The caller's address as Render's proxy saw it: the last X-Forwarded-For entry, the one it added.
fn address(headers: &HeaderMap) -> String {
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit(',').next())
        .map(|v| v.trim().to_owned())
        .unwrap_or_default()
}

#[derive(Deserialize)]
pub(super) struct SignIn {
    password: String,
}

// POST /v1/owner/session {password}: a session token for HQ.
pub(super) async fn sign_in(
    headers: HeaderMap,
    Json(body): Json<SignIn>,
) -> Result<Json<Value>, ApiError> {
    check_password(&headers, body.password).await?;
    let token = {
        use rand::RngCore;
        let mut bytes = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    };
    let mut sessions = SESSIONS.lock().map_err(unavailable)?;
    sessions.retain(|_, at| at.elapsed() < SESSION);
    sessions.insert(token.clone(), Instant::now());
    Ok(Json(
        json!({"token": token, "expiresInSeconds": SESSION.as_secs()}),
    ))
}

// The password, checked with the same limits as signing in: 5 misses from one address and 20 in
// all per 15 minutes, each miss slowed by a second.
async fn check_password(headers: &HeaderMap, password: String) -> Result<(), ApiError> {
    let Some(hash) = password_hash() else {
        return Err(hidden());
    };
    let from = address(headers);
    {
        let mut misses = MISSES.lock().map_err(unavailable)?;
        misses.retain(|(at, _)| at.elapsed() < TRY_WINDOW);
        if misses.len() >= TRIES_IN_ALL
            || misses.iter().filter(|(_, a)| *a == from).count() >= TRIES_PER_ADDRESS
        {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                "Too many tries. Wait 15 minutes.".into(),
            ));
        }
    }
    let right = tokio::task::spawn_blocking(move || matches(&hash, &password))
        .await
        .unwrap_or(false);
    if !right {
        MISSES
            .lock()
            .map_err(unavailable)?
            .push((Instant::now(), from));
        tokio::time::sleep(Duration::from_secs(1)).await;
        return Err((StatusCode::UNAUTHORIZED, "Wrong password".into()));
    }
    Ok(())
}

// GET /v1/owner/pause: whether Atlas is paused, and since when.
pub(super) async fn pause_state(headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    owner_only(&headers)?;
    Ok(Json(
        json!({"paused": pause::paused(), "sinceMs": pause::since_ms()}),
    ))
}

#[derive(Deserialize)]
pub(super) struct PauseSwitch {
    paused: bool,
    password: String,
}

// POST /v1/owner/pause {paused, password}: pauses or resumes every Atlas service. Needs a signed-in
// HQ session and the password typed again, so a session left open can't flip it alone.
pub(super) async fn pause_switch(
    headers: HeaderMap,
    Json(body): Json<PauseSwitch>,
) -> Result<Json<Value>, ApiError> {
    owner_only(&headers)?;
    check_password(&headers, body.password).await?;
    pause::set(body.paused, now_ms())
        .await
        .map_err(unavailable)?;
    eprintln!(
        "HQ {} Atlas",
        if body.paused { "paused" } else { "resumed" }
    );
    Ok(Json(
        json!({"paused": pause::paused(), "sinceMs": pause::since_ms()}),
    ))
}

// POST /v1/owner/session/end: signs the session out.
pub(super) async fn sign_out(headers: HeaderMap) -> Json<Value> {
    if let Some(token) = bearer(&headers) {
        if let Ok(mut sessions) = SESSIONS.lock() {
            sessions.remove(&token);
        }
    }
    Json(json!({"ok": true}))
}

fn matches(hash: &str, password: &str) -> bool {
    password.len() <= 256
        && PasswordHash::new(hash).is_ok_and(|parsed| {
            Argon2::default()
                .verify_password(password.as_bytes(), &parsed)
                .is_ok()
        })
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(|t| t.trim().to_owned())
}

fn owner_only(headers: &HeaderMap) -> Result<(), ApiError> {
    if password_hash().is_none() {
        return Err(hidden());
    }
    let token = bearer(headers).ok_or((StatusCode::UNAUTHORIZED, "Sign in".to_string()))?;
    let sessions = SESSIONS.lock().map_err(unavailable)?;
    match sessions.get(&token) {
        Some(at) if at.elapsed() < SESSION => Ok(()),
        _ => Err((StatusCode::UNAUTHORIZED, "Sign in".into())),
    }
}

// A read-only connection of its own, opened on first use and again if it drops.
async fn database() -> Result<Arc<tokio_postgres::Client>, ApiError> {
    static HELD: LazyLock<tokio::sync::Mutex<Option<Arc<tokio_postgres::Client>>>> =
        LazyLock::new(Default::default);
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
// An Atlas Link's state as HQ shows it: open, claiming, claimed, cancelled, or expired once an
// open link is past its date.
fn link_state(p: &Value, now: i64) -> &str {
    let state = p["state"].as_str().unwrap_or("open");
    match state {
        "open" if as_ms(&p["expires_ms"]).is_some_and(|at| at < now) => "expired",
        "claimed" if p["settled"] == false => "claiming",
        _ => state,
    }
}
// The link a cash-link receipt made: the one it names, else the sender's link made nearest to it
// (within 15 minutes; older receipts don't name theirs).
fn receipt_link<'a>(made: &[&'a Value], escrow: Option<&str>, at: i64) -> Option<&'a Value> {
    if let Some(escrow) = escrow {
        return made
            .iter()
            .find(|p| {
                p["escrow"]
                    .as_str()
                    .is_some_and(|e| e.eq_ignore_ascii_case(escrow))
            })
            .copied();
    }
    made.iter()
        .filter_map(|p| Some((as_ms(&p["created_ms"])?.abs_diff(at), *p)))
        .filter(|(gap, _)| *gap <= 15 * 60 * 1000)
        .min_by_key(|(gap, _)| *gap)
        .map(|(_, p)| p)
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
// Every outside service HQ asks has its own limit, and they're asked together, so one that's down
// costs a name or a count, never the page (HQ gives up at 30 seconds).
async fn names_catalog(state: &AppState) -> Arc<Vec<markets::Asset>> {
    tokio::time::timeout(Duration::from_secs(8), markets::catalog(&state.markets))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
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
    owner_only(&headers)?;
    static HELD: LazyLock<Mutex<Option<(Instant, Value)>>> = LazyLock::new(Default::default);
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

// Accounts from Privy: totals by day and sign-in method, and the newest 100 (held a minute).
async fn signups(state: &AppState) -> Option<Value> {
    let AuthMode::Privy { bridge_url, http } = &state.auth else {
        return None;
    };
    let response = http
        .post(format!("{bridge_url}/internal/owner/users"))
        .json(&json!({}))
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    response.json::<Value>().await.ok()
}

// Each person's country, as they picked it in the app (empty until their app sends it).
async fn countries(pg: &tokio_postgres::Client) -> HashMap<String, String> {
    pg.query("SELECT user_id, country FROM atlas_user_countries", &[])
        .await
        .map(|rows| rows.iter().map(|r| (r.get(0), r.get(1))).collect())
        .unwrap_or_default()
}

async fn gather(state: &AppState) -> Result<Value, ApiError> {
    let pg = database().await?;
    let now = now_ms();
    let rows = |sql: &'static str| {
        let pg = pg.clone();
        async move { pg.query(sql, &[]).await.map_err(unavailable) }
    };
    let (trades, receipts, ramps, links, perps, cross, quotes, people, signups, catalog) = tokio::join!(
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
        signups(state),
        names_catalog(state),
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
    let mut trade_list: Vec<(i64, f64, &'static str)> = Vec::new();
    let mut trades_by: HashMap<String, u32> = HashMap::new();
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
        trade_list.push((at, usd, chain));
        *trades_by.entry(user.clone()).or_default() += 1;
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

    // A bank deposit or cash-out's receipt isn't updated when Daya finishes; its ramp is.
    let ramp_status: HashMap<(String, String), String> = ramps
        .iter()
        .map(|row| {
            let p = parse(row.get(1));
            let amount = p["usdc_units"].to_string().trim_matches('"').to_owned();
            (
                (row.get::<_, String>(0), amount),
                p["status"].as_str().unwrap_or("waiting").to_owned(),
            )
        })
        .collect();
    // Receipts: the activity feed, who added money, and crypto that arrived.
    let mut funded = HashSet::new();
    let (mut crypto_in, mut crypto_deposits) = (0.0, 0u32);
    let mut recent = Vec::new();
    for row in &receipts {
        let owner: String = row.get(0);
        let p = parse(row.get(1));
        let at = as_ms(&p["createdAtUnixMs"]);
        let (kind, state_name) = (
            p["kind"].as_str().unwrap_or(""),
            p["state"].as_str().unwrap_or(""),
        );
        let amount = p["usdcUnits"].to_string().trim_matches('"').to_owned();
        let state_name = match ramp_status.get(&(owner.clone(), amount)) {
            Some(status) if matches!(kind, "onramp" | "offramp") => status.as_str(),
            _ => state_name,
        };
        if matches!(kind, "deposit" | "onramp") && matches!(state_name, "filled" | "completed") {
            funded.insert(owner.clone());
        }
        if kind == "deposit" && state_name == "filled" {
            crypto_in += units(&p["usdcUnits"]);
            crypto_deposits += 1;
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

    // Retention: people grouped by the week (Monday, UTC) they first did something, and how many
    // of them did something again in each week after.
    let week_of = |ms: i64| (ms.div_euclid(DAY_MS) + 3).div_euclid(7);
    let this_week = week_of(now);
    let mut cohorts: BTreeMap<i64, (u32, Vec<u32>)> = BTreeMap::new();
    for times in activity.values() {
        let Some(first) = times.iter().min().map(|t| week_of(*t)) else {
            continue;
        };
        let weeks: HashSet<i64> = times.iter().map(|t| week_of(*t) - first).collect();
        let cohort = cohorts
            .entry(first)
            .or_insert_with(|| (0, vec![0; (this_week - first + 1).clamp(1, 13) as usize]));
        cohort.0 += 1;
        for w in weeks {
            if let Some(n) = cohort.1.get_mut(w as usize) {
                *n += 1;
            }
        }
    }
    let retention: Vec<Value> = cohorts
        .into_iter()
        .rev()
        .take(10)
        .rev()
        .map(|(week, (size, weeks))| json!({"week": day((week * 7 - 3) * DAY_MS), "size": size, "weeks": weeks}))
        .collect();
    // The last 24 hours, by hour.
    let hour_now = now.div_euclid(3_600_000);
    let mut volume_hours: BTreeMap<(i64, &'static str), (f64, u32)> = BTreeMap::new();
    for (at, usd, chain) in &trade_list {
        let hour = at.div_euclid(3_600_000);
        if hour_now - hour < 24 {
            let e = volume_hours.entry((hour * 3_600_000, chain)).or_default();
            e.0 += usd;
            e.1 += 1;
        }
    }
    let mut active_hours: BTreeMap<i64, HashSet<&String>> = BTreeMap::new();
    for (who, times) in &activity {
        for t in times {
            let hour = t.div_euclid(3_600_000);
            if hour_now - hour < 24 {
                active_hours
                    .entry(hour * 3_600_000)
                    .or_default()
                    .insert(who);
            }
        }
    }
    // Traders: how many came back, and what a trade is worth.
    let mut sizes: Vec<f64> = trade_list.iter().map(|t| t.1).collect();
    sizes.sort_by(f64::total_cmp);
    let median = match sizes.len() {
        0 => 0.0,
        n if n % 2 == 1 => sizes[n / 2],
        n => (sizes[n / 2 - 1] + sizes[n / 2]) / 2.0,
    };
    let trade_usd: f64 = sizes.iter().sum();
    let onramps = ramp_states.get("onramp").cloned().unwrap_or_default();

    let mut top: Vec<_> = assets.into_iter().collect();
    top.sort_by(|a, b| b.1 .1.total_cmp(&a.1 .1));
    top.truncate(8);
    // The names are looked up together, not one after another.
    let mut lookups = tokio::task::JoinSet::new();
    for (i, ((asset_id, _), (symbol, _, _))) in top.iter().enumerate() {
        if symbol.ends_with('…') {
            let (state, asset_id, symbol) = (state.clone(), asset_id.clone(), symbol.clone());
            lookups.spawn(async move { (i, symbol_of(&state, &asset_id, symbol).await) });
        }
    }
    while let Some(found) = lookups.join_next().await {
        if let Ok((i, symbol)) = found {
            top[i].1 .0 = symbol;
        }
    }
    let top_assets: Vec<Value> = top
        .into_iter()
        .map(|((_, chain), (symbol, usd, n))| json!({"symbol":symbol,"chain":chain,"usd":usd,"count":n}))
        .collect();

    let mut by_country: BTreeMap<String, u64> = BTreeMap::new();
    for country in countries(&pg).await.into_values() {
        *by_country.entry(country).or_default() += 1;
    }
    let known: u64 = by_country.values().sum();
    let mut by_country: Vec<(String, u64)> = by_country.into_iter().collect();
    by_country.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    Ok(json!({
        "generatedAtMs": now,
        "countries": {"people": by_country.into_iter().map(|(c, n)| json!({"country": c, "people": n})).collect::<Vec<_>>(),
            "unknown": (total as u64).saturating_sub(known)},
        "users": {"total": total, "signups": signup_days, "methods": methods,
            "withHandle": count(0), "withPin": count(1), "emailUpdates": count(2)},
        "active": {"d1": active_within(1), "d7": active_within(7), "d30": active_within(30), "d90": active_within(90), "all": activity.len()},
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
        "retention": retention,
        "volumeHours": volume_hours.into_iter().map(|((h, chain), (usd, n))| json!({"hourMs":h,"chain":chain,"usd":usd,"count":n})).collect::<Vec<_>>(),
        "activeHours": active_hours.into_iter().map(|(h, who)| json!([h, who.len()])).collect::<Vec<_>>(),
        "traders": {"count": traded.len(), "repeat": trades_by.values().filter(|n| **n > 1).count(),
            "trades": trade_list.len(), "avgUsd": if sizes.is_empty() { 0.0 } else { trade_usd / sizes.len() as f64 },
            "medianUsd": median, "biggestUsd": sizes.last().copied().unwrap_or_default()},
        "moneyIn": {"bankUsd": in_usd, "bankStarted": onramps.values().sum::<u32>(),
            "bankPaid": onramps.get("completed").copied().unwrap_or_default(),
            "cryptoUsd": crypto_in, "cryptoDeposits": crypto_deposits},
        "engagement": {"devices": count(3), "notifications": count(4), "emailsSent": count(5),
            "comments": count(6), "priceAlerts": count(7), "friends": count(8)},
    }))
}

// GET /v1/owner/live: the latest things people did, newest first, and everyone ranked by the money
// they've moved (for rewards). Names are each person's @handle and email. Held 10 seconds.
pub(super) async fn live(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    owner_only(&headers)?;
    static HELD: LazyLock<Mutex<Option<(Instant, Value)>>> = LazyLock::new(Default::default);
    if let Some((at, value)) = HELD.lock().ok().and_then(|h| h.clone()) {
        if at.elapsed() < Duration::from_secs(10) {
            return Ok(Json(value));
        }
    }
    let value = gather_live(&state).await?;
    if let Ok(mut held) = HELD.lock() {
        *held = Some((Instant::now(), value.clone()));
    }
    Ok(Json(value))
}

#[derive(Default)]
struct Mover {
    traded: f64,
    deposited: f64,
    bank_in: f64,
    bank_out: f64,
    sent: f64,
    perps: f64,
    actions: u32,
    first_ms: i64,
    last_ms: i64,
}
impl Mover {
    fn saw(&mut self, at: i64) {
        self.actions += 1;
        self.first_ms = if self.first_ms == 0 {
            at
        } else {
            self.first_ms.min(at)
        };
        self.last_ms = self.last_ms.max(at);
    }
}

// What each waiting deposit address holds now, as HQ shows it. Kept 5 minutes; a deposit that
// arrived or was refunded is kept for good. One the app shows for 2 hours and nothing came to is
// "expired" (an address people asked for and didn't use).
static DEPOSITS: LazyLock<Mutex<HashMap<String, (i64, String)>>> = LazyLock::new(Default::default);
const DEPOSIT_RECHECK_MS: i64 = 5 * 60_000;

fn deposit_state_name(status: &str, created_ms: i64, now: i64) -> &'static str {
    let window = near_intents::DEPOSIT_WINDOW_SECS as i64 * 1000;
    match status {
        "SUCCESS" => "filled",
        "REFUNDED" => "refunded",
        "PENDING_DEPOSIT" if now > created_ms + window => "expired",
        "PENDING_DEPOSIT" | "KNOWN_DEPOSIT_TX" | "PROCESSING" => "pending",
        _ => "failed",
    }
}

async fn deposits_now(
    state: &AppState,
    waiting: Vec<(String, Option<String>, i64)>,
) -> HashMap<String, String> {
    let now = now_ms();
    let mut known = HashMap::new();
    let mut checks = tokio::task::JoinSet::new();
    for (address, memo, created) in waiting {
        let held = DEPOSITS.lock().ok().and_then(|d| d.get(&address).cloned());
        match held {
            Some((at, name))
                if matches!(name.as_str(), "filled" | "refunded")
                    || now - at < DEPOSIT_RECHECK_MS =>
            {
                known.insert(address, name);
            }
            _ => {
                let state = state.clone();
                checks.spawn(async move {
                    let status = tokio::time::timeout(
                        Duration::from_secs(8),
                        near_intents::deposit_state(&state, &address, memo.as_deref()),
                    )
                    .await;
                    let name = match status {
                        Ok(Ok(s)) => Some(deposit_state_name(&s.status, created, now_ms())),
                        _ => None,
                    };
                    (address, name)
                });
            }
        }
    }
    while let Some(Ok((address, name))) = checks.join_next().await {
        if let Some(name) = name {
            if let Ok(mut held) = DEPOSITS.lock() {
                held.insert(address.clone(), (now, name.to_owned()));
            }
            known.insert(address, name.to_owned());
        }
    }
    known
}

async fn gather_live(state: &AppState) -> Result<Value, ApiError> {
    let pg = database().await?;
    let rows = |sql: &'static str| {
        let pg = pg.clone();
        async move { pg.query(sql, &[]).await.map_err(unavailable) }
    };
    let (names, trades, receipts, ramps, perps, intents, links, joined, country_of, catalog) = tokio::join!(
        rows(
            "SELECT e.user_id, h.handle, e.email FROM atlas_email_contacts e LEFT JOIN atlas_handles h USING (user_id)
             UNION SELECT h.user_id, h.handle, NULL FROM atlas_handles h
               WHERE NOT EXISTS (SELECT 1 FROM atlas_email_contacts e WHERE e.user_id = h.user_id)"
        ),
        rows("SELECT user_id, asset_id, side, usdc_units, filled_at_ms FROM atlas_trades ORDER BY filled_at_ms DESC"),
        rows("SELECT owner, payload FROM atlas_receipts"),
        rows("SELECT owner, payload FROM atlas_daya_ramps"),
        rows("SELECT owner, payload, expires_at_ms FROM atlas_perp_intents"),
        rows("SELECT intent_id, payload FROM atlas_near_intents"),
        rows("SELECT owner, payload FROM atlas_cashlinks"),
        signups(state),
        countries(&pg),
        names_catalog(state),
    );
    let (names, trades, receipts, ramps, perps, intents, links) =
        (names?, trades?, receipts?, ramps?, perps?, intents?, links?);
    let parse = |raw: String| serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null);

    let mut movers: HashMap<String, Mover> = HashMap::new();
    let mut events: Vec<Value> = Vec::new();
    let mut event =
        |who: &str, at: i64, kind: &str, title: String, usd: f64, state_name: &str, chain: &str| {
            events.push(
                json!({"who": who, "atMs": at, "kind": kind, "title": title, "usd": usd,
            "state": state_name, "chain": chain}),
            );
        };

    let mut chains_of: HashMap<String, (String, String)> = HashMap::new();
    for row in &trades {
        let (user, asset_id, side): (String, String, String) = (row.get(0), row.get(1), row.get(2));
        let usd = row.get::<_, String>(3).parse::<f64>().unwrap_or_default() / 1_000_000.0;
        let at: i64 = row.get(4);
        if !chains_of.contains_key(&asset_id) {
            let found = chain_of(state, &catalog, &asset_id).await;
            chains_of.insert(asset_id.clone(), found);
        }
        let (chain, symbol) = &chains_of[&asset_id];
        let mover = movers.entry(user.clone()).or_default();
        mover.traded += usd;
        mover.saw(at);
        let verb = if side.eq_ignore_ascii_case("sell") {
            "Sold"
        } else {
            "Bought"
        };
        event(
            &user,
            at,
            "trade",
            format!("{verb} {symbol}"),
            usd,
            "filled",
            chain_key(chain),
        );
    }

    // Receipts are written when something starts and aren't always updated after, so each row's
    // state comes from what it belongs to: a bank deposit or cash-out from its Daya ramp (by the
    // receipt it names; one still waiting past its deadline expired), a send from its intent, and a
    // deposit from what 1Click or Relay says about its address now.
    let now = now_ms();
    let ramp_status: HashMap<String, String> = ramps
        .iter()
        .filter_map(|row| {
            let p = parse(row.get(1));
            let status = p["status"].as_str().unwrap_or("waiting");
            let lapsed = as_ms(&p["expires_ms"]).is_some_and(|at| at < now);
            let status = if status == "waiting" && lapsed {
                "expired"
            } else {
                status
            };
            Some((p["receipt"].as_str()?.to_owned(), status.to_owned()))
        })
        .collect();
    // What a bank was sent for a link's claim, by the ramp's receipt.
    let ramp_usdc: HashMap<String, f64> = ramps
        .iter()
        .filter_map(|row| {
            let p = parse(row.get(1));
            Some((p["receipt"].as_str()?.to_owned(), units(&p["usdc_units"])))
        })
        .collect();
    // Atlas Links, by sender: a link's receipt isn't updated when it's claimed; the link is.
    let links: Vec<(String, Value)> = links
        .iter()
        .map(|row| (row.get(0), parse(row.get(1))))
        .collect();
    let link_status = |p: &Value| link_state(p, now).to_owned();
    let mut links_of: HashMap<&str, Vec<&Value>> = HashMap::new();
    for (owner, p) in &links {
        links_of.entry(owner.as_str()).or_default().push(p);
    }
    let intent_status: HashMap<String, String> = intents
        .iter()
        .filter_map(|row| {
            let p = parse(row.get(1));
            Some((row.get(0), p["status"]["state"].as_str()?.to_owned()))
        })
        .collect();
    let deposits = deposits_now(
        state,
        receipts
            .iter()
            .map(|row| parse(row.get(1)))
            .filter(|p| p["kind"] == "deposit" && p["state"] == "pending")
            .filter_map(|p| {
                Some((
                    p["depositAddress"].as_str()?.to_owned(),
                    p["depositMemo"].as_str().map(str::to_owned),
                    as_ms(&p["createdAtUnixMs"])?,
                ))
            })
            .collect(),
    )
    .await;
    for row in &receipts {
        let owner: String = row.get(0);
        let p = parse(row.get(1));
        let Some(at) = as_ms(&p["createdAtUnixMs"]) else {
            continue;
        };
        let kind = p["kind"].as_str().unwrap_or("");
        // Trades come from the trades themselves.
        if matches!(kind, "buy" | "sell" | "") {
            continue;
        }
        let own = p["state"].as_str().unwrap_or("").to_owned();
        let known = |held: &HashMap<String, String>, key: &str| {
            p[key].as_str().and_then(|k| held.get(k)).cloned()
        };
        let state_name = match kind {
            "onramp" | "offramp" => known(&ramp_status, "id")
                .or_else(|| known(&ramp_status, "intentId"))
                .unwrap_or(own),
            "deposit" if own == "pending" => known(&deposits, "depositAddress").unwrap_or(own),
            "cashlink" => links_of
                .get(owner.as_str())
                .and_then(|made| receipt_link(made, p["linkEscrow"].as_str(), at))
                .map(link_status)
                .unwrap_or(own),
            _ => known(&intent_status, "intentId").unwrap_or(own),
        };
        let usd = units(&p["usdcUnits"]);
        let done = matches!(state_name.as_str(), "filled" | "completed" | "claimed");
        let mover = movers.entry(owner.clone()).or_default();
        mover.saw(at);
        match kind {
            "deposit" if done => mover.deposited += usd,
            "onramp" if done => mover.bank_in += usd,
            "offramp" if done => mover.bank_out += usd,
            // Sends and links count unless they failed: their receipts don't always come back.
            "withdraw" | "cashlink"
                if !matches!(state_name.as_str(), "failed" | "expired" | "refunded") =>
            {
                mover.sent += usd
            }
            _ => {}
        }
        let title = p["title"].as_str().unwrap_or(kind).to_owned();
        event(&owner, at, kind, title, usd, &state_name, "");
    }
    // A link claimed: to a bank, as Daya paid it out; to an @handle, once it landed.
    for (owner, p) in &links {
        let Some(at) = as_ms(&p["claim_started_ms"]).filter(|at| *at > 0) else {
            continue;
        };
        let Some(claimer) = p["claimer"].as_str() else {
            continue;
        };
        let escrow = p["escrow"].as_str().unwrap_or("");
        let payout = ramp_usdc.get(&format!("cashlink-{escrow}"));
        let (title, state_name) = match claimer.strip_prefix("handle:") {
            Some(handle) => (format!("Link claimed by @{handle}"), link_status(p)),
            None => (
                "Link claimed to a bank".to_owned(),
                ramp_status
                    .get(&format!("cashlink-{escrow}"))
                    .cloned()
                    .unwrap_or_else(|| link_status(p)),
            ),
        };
        let usd = payout.copied().unwrap_or_else(|| units(&p["amount_units"]));
        event(owner, at, "cashlink", title, usd, &state_name, "base");
    }
    for row in &perps {
        let owner: String = row.get(0);
        let p = parse(row.get(1));
        let at: i64 = row.get(2);
        let state_name = p["status"]["state"]
            .as_str()
            .unwrap_or("pending")
            .to_owned();
        let notional = ["size", "price"]
            .iter()
            .map(|k| {
                p["quote"][k]
                    .as_str()
                    .and_then(|v| v.parse::<f64>().ok())
                    .unwrap_or_default()
            })
            .product::<f64>();
        let mover = movers.entry(owner.clone()).or_default();
        mover.saw(at);
        if state_name == "filled" {
            mover.perps += notional;
        }
        let market = p["quote"]["market"].as_str().unwrap_or("perps").to_owned();
        event(
            &owner,
            at,
            "perps",
            format!("Perps {market}"),
            notional,
            &state_name,
            "hyperliquid",
        );
    }

    // New accounts, from Privy: who signed up and how.
    let mut who: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
    let mut signed_up = 0;
    for user in joined
        .as_ref()
        .and_then(|j| j["recent"].as_array())
        .into_iter()
        .flatten()
    {
        let (Some(id), Some(at)) = (user["id"].as_str(), user["atMs"].as_i64()) else {
            continue;
        };
        if now_ms() - at < DAY_MS {
            signed_up += 1;
        }
        let how = match user["login"].as_str() {
            Some("google") => "Created an account with Google",
            Some("email") => "Created an account with email",
            _ => "Created an account",
        };
        event(id, at, "signup", how.to_owned(), 0.0, "new", "");
        if let Some(email) = user["email"].as_str() {
            who.insert(id.to_owned(), (None, Some(email.to_owned())));
        }
    }

    // Each person's name: @handle and email where known, else a short id; and their country.
    for row in &names {
        who.insert(row.get(0), (row.get(1), row.get(2)));
    }
    let person = |id: &str| {
        let (handle, email) = who.get(id).cloned().unwrap_or_default();
        let country = country_of.get(id).cloned();
        let tail: String = id
            .chars()
            .rev()
            .take(6)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        json!({"id": format!("…{tail}"), "handle": handle, "email": email, "country": country})
    };
    events.sort_by_key(|e| -e["atMs"].as_i64().unwrap_or_default());
    events.truncate(100);
    for e in &mut events {
        let id = e["who"].as_str().unwrap_or("").to_owned();
        e["who"] = person(&id);
    }
    let mut ranked: Vec<(String, Mover)> = movers.into_iter().collect();
    let moved = |m: &Mover| m.traded + m.deposited + m.bank_in + m.bank_out + m.sent + m.perps;
    ranked.sort_by(|a, b| {
        moved(&b.1)
            .total_cmp(&moved(&a.1))
            .then(b.1.actions.cmp(&a.1.actions))
    });
    let people: Vec<Value> = ranked
        .iter()
        .map(|(id, m)| json!({"who": person(id), "moved": moved(m), "traded": m.traded, "deposited": m.deposited,
            "bankIn": m.bank_in, "bankOut": m.bank_out, "sent": m.sent, "perps": m.perps,
            "actions": m.actions, "firstMs": m.first_ms, "lastMs": m.last_ms}))
        .collect();
    Ok(
        json!({"generatedAtMs": now_ms(), "events": events, "people": people, "signedUpToday": signed_up}),
    )
}

#[cfg(test)]
mod tests {
    use super::{deposit_state_name, link_state, receipt_link};
    use serde_json::json;

    #[test]
    fn a_link_receipt_shows_its_link() {
        const T: i64 = 1_797_699_887_317;
        const DAY: i64 = 86_400_000;
        let open = json!({"escrow":"0xAa","state":"open","created_ms":T,"expires_ms":T + DAY});
        let claimed = json!({"escrow":"0xbb","state":"claimed","settled":true,
            "created_ms":T + 20 * 60 * 1000,"expires_ms":T + DAY});
        let made = [&open, &claimed];
        assert_eq!(receipt_link(&made, Some("0xaa"), 0), Some(&open));
        assert_eq!(
            receipt_link(&made, None, T + 19 * 60 * 1000),
            Some(&claimed)
        );
        assert_eq!(receipt_link(&made, None, T + 60 * 60 * 1000), None);
        assert_eq!(link_state(&open, T + 1), "open");
        assert_eq!(link_state(&open, T + 2 * DAY), "expired");
        assert_eq!(link_state(&claimed, T + 2 * DAY), "claimed");
        let landing = json!({"state":"claimed","settled":false});
        assert_eq!(link_state(&landing, 0), "claiming");
    }

    #[test]
    fn a_deposit_shows_what_its_address_got() {
        let made = 1_000_000;
        let later = made + 3 * 3600 * 1000;
        assert_eq!(deposit_state_name("SUCCESS", made, later), "filled");
        assert_eq!(
            deposit_state_name("PENDING_DEPOSIT", made, made + 60_000),
            "pending"
        );
        // Asked for an address and sent nothing in the 2 hours it was shown.
        assert_eq!(
            deposit_state_name("PENDING_DEPOSIT", made, later),
            "expired"
        );
        assert_eq!(deposit_state_name("PROCESSING", made, later), "pending");
        assert_eq!(deposit_state_name("REFUNDED", made, later), "refunded");
        assert_eq!(
            deposit_state_name("INCOMPLETE_DEPOSIT", made, later),
            "failed"
        );
    }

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
    fn hashes_from_the_hq_script_verify() {
        // Made by atlas-hq/scripts/hash-password.mjs from a dummy password.
        let hash = "$argon2id$v=19$m=19456,t=2,p=1$nZwPOA/OUGPEzxL0rGQQpw$GbO8YAdhwbTBxHd81/4POJuXaWqhSHNTuhgFBc5IcRc";
        assert!(super::matches(hash, "dummy-test-password"));
        assert!(!super::matches(hash, "dummy-test-passworD"));
        assert!(!super::matches("not a hash", "dummy-test-password"));
    }
    #[tokio::test]
    async fn sign_in_gives_a_session_and_wrong_passwords_are_limited() {
        use axum::http::HeaderMap;
        std::env::set_var(
            "ATLAS_HQ_PASSWORD_HASH",
            "$argon2id$v=19$m=19456,t=2,p=1$nZwPOA/OUGPEzxL0rGQQpw$GbO8YAdhwbTBxHd81/4POJuXaWqhSHNTuhgFBc5IcRc",
        );
        let from = |ip: &str| {
            let mut h = HeaderMap::new();
            h.insert("x-forwarded-for", ip.parse().unwrap());
            h
        };
        let try_with = |ip: &str, password: &str| {
            super::sign_in(
                from(ip),
                axum::Json(super::SignIn {
                    password: password.into(),
                }),
            )
        };
        assert!(super::owner_only(&HeaderMap::new()).is_err());
        let wrong = try_with("2.2.2.2", "guess").await.unwrap_err();
        assert_eq!(wrong.0, axum::http::StatusCode::UNAUTHORIZED);
        let token = try_with("2.2.2.2", "dummy-test-password").await.unwrap().0["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut signed = HeaderMap::new();
        signed.insert("authorization", format!("Bearer {token}").parse().unwrap());
        assert!(super::owner_only(&signed).is_ok());
        super::sign_out(signed.clone()).await;
        assert!(super::owner_only(&signed).is_err());
        for _ in 0..5 {
            let _ = try_with("3.3.3.3", "guess").await;
        }
        // 5 misses lock 3.3.3.3 out, even with the right password; 2.2.2.2 still gets in.
        let locked = try_with("3.3.3.3", "dummy-test-password")
            .await
            .unwrap_err();
        assert_eq!(locked.0, axum::http::StatusCode::TOO_MANY_REQUESTS);
        assert!(try_with("2.2.2.2", "dummy-test-password").await.is_ok());
    }
    #[test]
    fn the_proxy_added_address_counts() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-forwarded-for", "1.1.1.1, 9.9.9.9".parse().unwrap());
        assert_eq!(super::address(&headers), "9.9.9.9");
    }
    #[test]
    fn chains_fold_into_the_dashboard_set() {
        assert_eq!(super::chain_key("sol"), "solana");
        assert_eq!(super::chain_key("monad"), "other");
    }
}
