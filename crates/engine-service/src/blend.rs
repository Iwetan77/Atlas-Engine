//! Earn on Stellar: USDC lent in Blend's Fixed pool from the user's own Stellar wallet.
//!
//! In: Base cash crosses to the Stellar wallet through 1Click and is lent there. A new wallet first
//! gets a little XLM bought with the same cash (it keeps the 1.5 XLM reserve an account holding USDC
//! needs, and pays Stellar's fees), then its USDC trustline. Out: the wallet takes its USDC back and
//! pays it to a 1Click deposit that lands it on Base. Every Stellar transaction is the user's,
//! approved on their device (privy-bridge/stellar-blend.mjs). Atlas pays nothing.
use super::*;
use engine_execution::near_intents::QuoteRequest;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) const OPTION_ID: &str = "blend-usdc-stellar";
pub(super) const ICON: &str = "https://mainnet.blend.capital/favicon.ico";
const QUOTE_PREFIX: &str = "blend-q-";
const STELLAR_USDC: &str =
    "nep245:v2_1.omni.hot.tg:1100_111bzQBB65GxAPAVoxqmMcgYo5oS3txhqs1Uh1cgahKQUeTUq1TJu";
const STELLAR_XLM: &str =
    "nep245:v2_1.omni.hot.tg:1100_111bzQBB5v7AhLyPMDwS8uJgQV24KaAPXtwyVWu2KXbbfQU6NXRCz";
const BASE_USDC_1CLICK: &str = "nep141:base-0x833589fcd6edb6e08f4c7c32d4f71b54bda02913.omft.near";
// XLM in stroops. A new wallet gets 3 XLM: 1.5 stays as its reserve (the user's, refundable), the
// rest pays Stellar's fees (about 0.13 XLM a savings move). Later deposits top it up a whole XLM at
// a time when what's spare above the reserve runs under 0.4.
const XLM_SETUP: u128 = 30_000_000;
const XLM_TOPUP: u128 = 10_000_000;
const XLM_LOW: u128 = 4_000_000;
const TRUST_RESERVE: u128 = 5_000_000;
// A withdrawal buys 1 XLM with its own USDC when what's spare would drop under this: its fees are
// about 0.13 XLM, so the wallet can always take its savings out again.
const REFUEL_BELOW: u128 = 5_000_000;
// Blend's pool statuses from 4 up are frozen: nothing goes in.
const FROZEN: u64 = 4;
const QUOTE_MS: u64 = 60_000;
const DEPOSIT_SECS: u64 = 30 * 60;
// Savings change only through Atlas's own steps, which clear this; interest moves slowly.
const HELD_TTL: Duration = Duration::from_secs(60);
// The pool's rate moves slowly too: Earn reads it at most every five minutes.
const RATE_TTL: Duration = Duration::from_secs(300);

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
fn conflict(message: &str) -> ApiError {
    (StatusCode::CONFLICT, message.into())
}
fn venue(error: impl std::fmt::Display) -> ApiError {
    (StatusCode::BAD_GATEWAY, error.to_string())
}
fn internal(error: impl std::fmt::Display) -> ApiError {
    (StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}
fn bad(message: &str) -> ApiError {
    (StatusCode::BAD_REQUEST, message.into())
}
fn valid_hash(hash: &str) -> bool {
    hash.len() == 66 && hash.starts_with("0x") && hash[2..].bytes().all(|b| b.is_ascii_hexdigit())
}
fn new_id(prefix: &str) -> String {
    format!(
        "{prefix}{:x}-{:x}",
        now(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    )
}
// Stellar counts USDC in 7 decimals; Atlas in 6. The 7th is dropped, never rounded up.
fn to_units(stellar: u128) -> u128 {
    stellar / 10
}

/// The Stellar wallet and its savings, as the bridge reads them. USDC and XLM in 7 decimals.
#[derive(Clone, Debug, Default, PartialEq)]
struct Wallet {
    address: Option<String>,
    exists: bool,
    xlm: u128,
    usdc: u128,
    trustline: bool,
    reserve: u128,
    supplied: u128,
    apy: f64,
    status: u64,
    // What 1 XLM costs in USDC on Stellar's exchange, with room (0 when unknown).
    xlm_cost: u128,
}

fn read_wallet(body: &Value) -> Wallet {
    let n = |k: &str| {
        body[k]
            .as_str()
            .and_then(|v| v.parse().ok())
            .or_else(|| body[k].as_u64().map(u128::from))
            .unwrap_or(0)
    };
    Wallet {
        address: body["address"].as_str().map(str::to_owned),
        exists: body["exists"].as_bool() == Some(true),
        xlm: n("xlm"),
        usdc: n("usdc"),
        trustline: body["trustline"].as_bool() == Some(true),
        reserve: n("reserve"),
        supplied: n("supplied"),
        apy: body["apyPct"].as_f64().unwrap_or(0.0),
        status: body["status"].as_u64().unwrap_or(0),
        xlm_cost: n("xlmCost"),
    }
}

/// XLM to buy before a deposit: a new wallet's setup, or a top-up when what's spare above its
/// reserve won't cover the trustline (if it needs one) and the next few fees.
fn xlm_to_buy(w: &Wallet) -> u128 {
    if !w.exists {
        return XLM_SETUP;
    }
    let spare = w.xlm.saturating_sub(w.reserve);
    let need = XLM_LOW + if w.trustline { 0 } else { TRUST_RESERVE };
    if spare >= need {
        0
    } else {
        (need - spare).div_ceil(XLM_TOPUP) * XLM_TOPUP
    }
}

/// The deposit's first step after any Base gas: XLM if it needs some, else the trustline if it has
/// none, else the USDC itself.
fn first_step(xlm: bool, trust: bool) -> Phase {
    if xlm {
        Phase::PayXlm
    } else if trust {
        Phase::Trust
    } else {
        Phase::PayUsdc
    }
}

/// What a withdrawal takes out of Blend, the XLM it buys with that first, and what it pays to Base,
/// all in Stellar units. Everything taken out pays what's lent now, less any XLM.
fn withdrawal(w: &Wallet, all: bool, units: u128) -> Result<(u128, u128, u128), ApiError> {
    let refuel = if w.xlm.saturating_sub(w.reserve) < REFUEL_BELOW {
        if w.xlm_cost == 0 {
            return Err(venue(
                "Stellar gas can't be bought right now; nothing was sent",
            ));
        }
        w.xlm_cost
    } else {
        0
    };
    let take = if all {
        w.supplied
    } else {
        (units * 10 + refuel).min(w.supplied)
    };
    if take <= refuel || units * 10 > w.supplied {
        return Err(conflict("More than your savings"));
    }
    Ok((take, refuel, take - refuel))
}

// A bridge call that failed, with its word on whether anything may have reached Stellar.
struct Failure {
    reason: String,
    maybe_sent: bool,
    tx_ids: Vec<String>,
}

async fn call(
    state: &AppState,
    headers: &HeaderMap,
    path: &str,
    mut body: Value,
) -> Result<Value, Failure> {
    let fail = |reason: &str, maybe_sent| Failure {
        reason: reason.into(),
        maybe_sent,
        tx_ids: Vec::new(),
    };
    let AuthMode::Privy { bridge_url, http } = &state.auth else {
        return Err(fail("Privy identity is required for this", false));
    };
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or_else(|| fail("Privy access token required", false))?;
    body["accessToken"] = json!(token);
    let response = http
        .post(format!("{bridge_url}{path}"))
        .timeout(Duration::from_secs(120))
        .json(&body)
        .send()
        .await
        .map_err(|_| {
            fail(
                "Stellar's answer couldn't be read",
                path.ends_with("/commit"),
            )
        })?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if status.is_success() {
        return Ok(body);
    }
    let tx_ids: Vec<String> = body["txIds"]
        .as_array()
        .map(|ids| {
            ids.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    Err(Failure {
        reason: body["error"]
            .as_str()
            .unwrap_or("Stellar savings unavailable")
            .to_owned(),
        maybe_sent: body["maybeSent"].as_bool() == Some(true),
        tx_ids,
    })
}

async fn bridge(
    state: &AppState,
    headers: &HeaderMap,
    path: &str,
    body: Value,
) -> Result<Value, ApiError> {
    call(state, headers, path, body)
        .await
        .map_err(|f| (StatusCode::BAD_GATEWAY, f.reason))
}

// The Stellar wallet and its savings. Without a wallet, the pool's rate only when `rate` asks.
async fn wallet(
    state: &AppState,
    headers: &HeaderMap,
    create: bool,
    rate: bool,
) -> Result<Wallet, ApiError> {
    let body = bridge(
        state,
        headers,
        "/stellar/blend/state",
        json!({"create":create,"rate":rate}),
    )
    .await?;
    let w = read_wallet(&body);
    if w.address.is_some() || rate {
        *state.blend.rate.lock().map_err(internal)? = Some((Instant::now(), w.apy, w.status));
    }
    Ok(w)
}

// ---- Stored intents ----

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    // Base gas being bought from the user's cash before the first transfer.
    Topup,
    // A Base transfer into 1Click, for XLM or for USDC on Stellar.
    PayXlm,
    PayUsdc,
    // 1Click delivering to Stellar.
    WaitXlm,
    WaitUsdc,
    // Device approvals: the trustline, the deposit, the withdrawal and its payout.
    Trust,
    Supply,
    Withdraw,
    // 1Click delivering the withdrawal to Base.
    WaitOut,
    Done,
}

/// One 1Click leg: where it's paid, what goes in, and the least that comes out.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Leg {
    deposit: String,
    memo: Option<String>,
    amount_in: u128,
    min_out: u128,
    deadline_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Device {
    prepare_id: String,
    transactions: Vec<Value>,
    expires: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct Intent {
    owner: String,
    evm: String,
    stellar: String,
    deposit: bool,
    units: u128,
    all: bool,
    // The withdrawal in Stellar units: taken from Blend (unused when it's everything), spent on
    // XLM, and paid out to Base.
    pay: u128,
    #[serde(default)]
    take: u128,
    #[serde(default)]
    refuel: u128,
    trust: bool,
    phase: Phase,
    // Bumped on every change, so one report can't move an intent twice.
    step: i64,
    status: markets::IntentStatus,
    topup: Option<markets::BaseTopup>,
    xlm_leg: Option<Leg>,
    usdc_leg: Option<Leg>,
    out_leg: Option<Leg>,
    device: Option<Device>,
    expires: u64,
}

impl Intent {
    fn enter(&mut self, phase: Phase) {
        self.phase = phase;
        self.device = None;
        self.status.stage = match phase {
            Phase::WaitXlm | Phase::WaitUsdc | Phase::WaitOut => "fund",
            Phase::Done => "settle",
            _ => "sign",
        }
        .into();
        self.expires = now() + 180_000;
    }
    fn fail(&mut self, reason: &str) {
        self.status.state = "failed".into();
        self.status.error = Some(reason.into());
        self.device = None;
    }
}

#[derive(Clone)]
struct Store {
    postgres: Option<Arc<tokio_postgres::Client>>,
    memory: Arc<Mutex<HashMap<String, Intent>>>,
}

impl Store {
    async fn get(&self, id: &str) -> Result<Option<Intent>, ApiError> {
        if let Some(pg) = &self.postgres {
            let row = pg
                .query_opt(
                    "SELECT payload FROM atlas_blend_intents WHERE intent_id=$1",
                    &[&id],
                )
                .await
                .map_err(internal)?;
            return row
                .map(|r| serde_json::from_str(r.get::<_, &str>("payload")).map_err(internal))
                .transpose();
        }
        Ok(self.memory.lock().map_err(internal)?.get(id).cloned())
    }
    async fn insert(&self, id: &str, intent: &Intent) -> Result<(), ApiError> {
        let payload = serde_json::to_string(intent).map_err(internal)?;
        if let Some(pg) = &self.postgres {
            pg.execute(
                "INSERT INTO atlas_blend_intents (intent_id, owner, step, payload) VALUES ($1,$2,$3,$4)",
                &[&id, &intent.owner, &intent.step, &payload],
            )
            .await
            .map_err(internal)?;
            return Ok(());
        }
        self.memory
            .lock()
            .map_err(internal)?
            .insert(id.into(), intent.clone());
        Ok(())
    }
    /// Saves `intent` only if nothing else changed it since it was read: false if something did.
    async fn advance(&self, id: &str, intent: &mut Intent) -> Result<bool, ApiError> {
        let read_at = intent.step;
        intent.step += 1;
        let payload = serde_json::to_string(intent).map_err(internal)?;
        if let Some(pg) = &self.postgres {
            let changed = pg
                .execute(
                    "UPDATE atlas_blend_intents SET step=$2, payload=$3 WHERE intent_id=$1 AND step=$4",
                    &[&id, &intent.step, &payload, &read_at],
                )
                .await
                .map_err(internal)?;
            return Ok(changed == 1);
        }
        let mut memory = self.memory.lock().map_err(internal)?;
        match memory.get(id) {
            Some(current) if current.step == read_at => {
                memory.insert(id.into(), intent.clone());
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

#[derive(Clone)]
struct Quote {
    owner: String,
    evm: String,
    stellar: String,
    deposit: bool,
    units: u128,
    all: bool,
    xlm: u128,
    xlm_cost: u128,
    fee: u128,
    trust: bool,
    currency: String,
    rate: u128,
    expires: u64,
}

#[derive(Clone)]
pub(super) struct BlendState {
    quotes: Arc<Mutex<HashMap<String, Quote>>>,
    held: Arc<Mutex<HashMap<String, (Instant, Wallet)>>>,
    // The pool's last rate and status, and when they were read.
    rate: Arc<Mutex<Option<(Instant, f64, u64)>>>,
    store: Store,
}

impl BlendState {
    pub(super) async fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let postgres = if let Ok(url) = env::var("DATABASE_URL") {
            let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await?;
            tokio::spawn(async move {
                if let Err(error) = connection.await {
                    eprintln!("blend database connection ended: {error}");
                }
                database_lost();
            });
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS atlas_blend_intents (
                    intent_id TEXT PRIMARY KEY,
                    owner TEXT NOT NULL,
                    step BIGINT NOT NULL,
                    payload TEXT NOT NULL
                )",
                )
                .await?;
            Some(Arc::new(client))
        } else {
            None
        };
        Ok(Self {
            quotes: Arc::new(Mutex::new(HashMap::new())),
            held: Arc::new(Mutex::new(HashMap::new())),
            rate: Arc::new(Mutex::new(None)),
            store: Store {
                postgres,
                memory: Arc::new(Mutex::new(HashMap::new())),
            },
        })
    }
    // See markets::sweep.
    pub(super) fn sweep(&self) -> Vec<(&'static str, usize)> {
        let at = now();
        let mut kept = Vec::new();
        if let Ok(mut quotes) = self.quotes.lock() {
            quotes.retain(|_, q| q.expires + markets::QUOTE_KEPT_MS > at);
            kept.push(("blend quotes", quotes.len()));
        }
        if let Ok(mut held) = self.held.lock() {
            held.retain(|_, (read, _)| read.elapsed() < HELD_TTL);
            kept.push(("blend savings reads", held.len()));
        }
        kept
    }
}

// ---- Earn: the option, positions, balance ----

/// The pool's rate for lenders now (reads no wallet).
pub(super) async fn option(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(f64, Value), ApiError> {
    let cached = *state.blend.rate.lock().map_err(internal)?;
    let apy = match cached {
        Some((read, apy, _)) if read.elapsed() < RATE_TTL => apy,
        _ => wallet(state, headers, false, true).await?.apy,
    };
    Ok((
        apy,
        json!({"optionId":OPTION_ID,"name":"USDC savings","venue":"Blend","chain":"stellar","asset":"USDC",
            "apyPct":format!("{apy:.2}"),"iconUrl":null,"venueIconUrl":ICON,
            "about":"Your USDC on Stellar, lent in Blend's Fixed pool. Take it out any time."}),
    ))
}

// The user's Stellar savings, read at most once a minute. Someone without a Stellar wallet costs
// one lookup, no pool reads.
async fn held(state: &AppState, headers: &HeaderMap, owner: &str) -> Result<Wallet, ApiError> {
    if let Some((read, w)) = state.blend.held.lock().map_err(internal)?.get(owner) {
        if read.elapsed() < HELD_TTL {
            return Ok(w.clone());
        }
    }
    let w = wallet(state, headers, false, false).await?;
    state
        .blend
        .held
        .lock()
        .map_err(internal)?
        .insert(owner.into(), (Instant::now(), w.clone()));
    Ok(w)
}

/// What's lent, and USDC sitting in the Stellar wallet (a withdrawal's change, or a deposit that
/// didn't go in), both in USDC units.
pub(super) async fn savings(
    state: &AppState,
    headers: &HeaderMap,
    owner: &str,
) -> Result<(u128, u128), ApiError> {
    let w = held(state, headers, owner).await?;
    Ok((to_units(w.supplied), to_units(w.usdc)))
}

pub(super) async fn position(
    state: &AppState,
    headers: &HeaderMap,
    owner: &str,
    currency: &str,
    rate: u128,
) -> Result<Option<Value>, ApiError> {
    let w = held(state, headers, owner).await?;
    let units = to_units(w.supplied);
    Ok((units > 0).then(|| {
        json!({"optionId":OPTION_ID,"name":"USDC savings","venue":"Blend","amount":earn::usdc(units),
            "value":earn::money(units,currency,rate),"apyPct":format!("{:.2}",w.apy)})
    }))
}

// ---- Quotes and plans ----

fn deadline_ms() -> u64 {
    now() + DEPOSIT_SECS * 1000
}

async fn leg(state: &AppState, req: QuoteRequest<'_>, stellar_in: bool) -> Result<Leg, ApiError> {
    let q = near_intents::one_click(state)
        .quote(&req)
        .await
        .map_err(venue)?;
    let deposit = q.deposit_address.clone().unwrap_or_default();
    let shape_ok = if stellar_in {
        engine_execution::stellar::is_account(&deposit) && q.deposit_memo.is_some()
    } else {
        deposit.len() == 42 && deposit.starts_with("0x") && q.deposit_memo.is_none()
    };
    if !req.dry && !shape_ok {
        return Err(venue("1Click returned an unsupported deposit destination"));
    }
    let parse = |v: &str| {
        v.parse::<u128>()
            .map_err(|_| venue("1Click quote unreadable"))
    };
    Ok(Leg {
        deposit,
        memo: q.deposit_memo,
        amount_in: parse(&q.amount_in)?,
        min_out: parse(q.min_amount_out.as_deref().unwrap_or(&q.amount_out))?,
        deadline_ms: deadline_ms(),
    })
}

// Base USDC → XLM in the Stellar wallet: exactly `xlm` out.
async fn xlm_leg(
    state: &AppState,
    evm: &str,
    stellar: &str,
    xlm: u128,
    dry: bool,
) -> Result<Leg, ApiError> {
    let (amount, deadline) = (xlm.to_string(), near_intents::deadline_utc(DEPOSIT_SECS));
    leg(
        state,
        QuoteRequest::exact_output(
            BASE_USDC_1CLICK,
            STELLAR_XLM,
            &amount,
            stellar,
            evm,
            &deadline,
            dry,
        ),
        false,
    )
    .await
}

// Base USDC → USDC in the Stellar wallet: exactly `units` in.
async fn usdc_leg(
    state: &AppState,
    evm: &str,
    stellar: &str,
    units: u128,
    dry: bool,
) -> Result<Leg, ApiError> {
    let (amount, deadline) = (units.to_string(), near_intents::deadline_utc(DEPOSIT_SECS));
    leg(
        state,
        QuoteRequest::exact_input(
            BASE_USDC_1CLICK,
            STELLAR_USDC,
            &amount,
            stellar,
            evm,
            &deadline,
            dry,
        ),
        false,
    )
    .await
}

// USDC from the Stellar wallet → Base: `pay` (Stellar units) in, refunds back to the Stellar wallet.
async fn out_leg(
    state: &AppState,
    evm: &str,
    stellar: &str,
    pay: u128,
    dry: bool,
) -> Result<Leg, ApiError> {
    let (amount, deadline) = (pay.to_string(), near_intents::deadline_utc(DEPOSIT_SECS));
    leg(
        state,
        QuoteRequest {
            deposit_mode: Some("MEMO"),
            ..QuoteRequest::exact_input(
                STELLAR_USDC,
                BASE_USDC_1CLICK,
                &amount,
                evm,
                stellar,
                &deadline,
                dry,
            )
        },
        true,
    )
    .await
}

pub(super) fn is_quote(quote_id: &str) -> bool {
    quote_id.starts_with(QUOTE_PREFIX)
}

pub(super) fn quoted_units(state: &AppState, quote_id: &str) -> Option<u128> {
    state
        .blend
        .quotes
        .lock()
        .ok()?
        .get(quote_id)
        .map(|q| q.units)
}

/// A quote to put `units` in, or take them out (`available` is what's lent, in USDC units).
#[allow(clippy::too_many_arguments)]
pub(super) async fn quote(
    state: &AppState,
    headers: &HeaderMap,
    owner: String,
    evm: String,
    solana: Option<String>,
    deposit: bool,
    mut units: u128,
    currency: String,
    rate: u128,
) -> Result<Value, ApiError> {
    // Putting money in makes the Stellar wallet if it isn't there yet; reading never does.
    let w = wallet(state, headers, deposit, true).await?;
    let stellar = w.address.clone().unwrap_or_default();
    let (mut all, mut xlm, mut xlm_cost) = (false, 0, 0);
    let fee = if deposit {
        if w.status >= FROZEN {
            return Err(conflict("Blend isn't taking deposits right now."));
        }
        xlm = xlm_to_buy(&w);
        let usdc = usdc_leg(state, &evm, &stellar, units, true);
        let (usdc, setup) = tokio::join!(usdc, async {
            if xlm > 0 {
                xlm_leg(state, &evm, &stellar, xlm, true).await.map(Some)
            } else {
                Ok(None)
            }
        });
        xlm_cost = setup?.map_or(0, |l| l.amount_in);
        markets::spendable_for_base(
            state,
            &evm,
            solana.as_deref(),
            units + xlm_cost,
            &currency,
            rate,
        )
        .await?;
        units.saturating_sub(to_units(usdc?.min_out))
    } else {
        let available = to_units(w.supplied);
        if available == 0 || units > available {
            return Err(conflict("More than your savings"));
        }
        all = units >= available.saturating_mul(999) / 1000;
        if all {
            units = available;
        }
        let out = out_leg(state, &evm, &stellar, units * 10, true).await?;
        units.saturating_sub(out.min_out)
    };
    let quote_id = new_id(QUOTE_PREFIX);
    let expires = now() + QUOTE_MS;
    state.blend.quotes.lock().map_err(internal)?.insert(
        quote_id.clone(),
        Quote {
            owner,
            evm,
            stellar,
            deposit,
            units,
            all,
            xlm,
            xlm_cost,
            fee,
            trust: deposit && !w.trustline,
            currency: currency.clone(),
            rate,
            expires,
        },
    );
    Ok(json!({
        "quoteId":quote_id,"optionId":OPTION_ID,"action":if deposit {"deposit"} else {"withdraw"},
        "amount":earn::money(units,&currency,rate),"usdc":earn::usdc(units),"all":all,
        "apyPct":format!("{:.2}",w.apy),"expiresAtUnixMs":expires
    }))
}

fn transfer(state: &AppState, evm: &str, leg: &Leg) -> Result<Value, ApiError> {
    let tx = state
        .markets
        .base
        .transfer_transaction(
            engine_execution::swaps::uniswap::BASE_USDC,
            evm,
            &leg.deposit,
            leg.amount_in,
        )
        .map_err(venue)?;
    Ok(json!({"chain":"base","chainId":8453,"to":tx.to,"data":tx.data,"value":"0"}))
}

// Asks the bridge for the device approval of the current Stellar step.
async fn prepare(
    state: &AppState,
    headers: &HeaderMap,
    intent: &mut Intent,
) -> Result<(), ApiError> {
    let args = match intent.phase {
        Phase::Trust => json!({"step":"trust"}),
        Phase::Supply => json!({"step":"supply",
            "minimum":intent.usdc_leg.as_ref().map(|l| l.min_out.to_string())}),
        Phase::Withdraw => {
            let out = intent
                .out_leg
                .as_ref()
                .ok_or_else(|| conflict("Withdrawal expired; request it again"))?;
            json!({"step":"withdraw",
                "withdraw":if intent.all {"all".to_string()} else {intent.take.to_string()},
                "pay":intent.pay.to_string(),"refuel":(intent.refuel > 0).then(|| intent.refuel.to_string()),
                "payTo":out.deposit,"memo":out.memo})
        }
        _ => return Err(conflict("nothing to approve for this intent")),
    };
    let body = bridge(state, headers, "/stellar/blend/prepare", args).await?;
    if body["userId"].as_str() != Some(&intent.owner)
        || body["address"].as_str() != Some(&intent.stellar)
    {
        return Err(venue("Approval wallet changed; nothing was sent"));
    }
    let requests = body["requests"]
        .as_array()
        .filter(|r| !r.is_empty())
        .ok_or_else(|| venue("Approval request unavailable; nothing was sent"))?;
    let prepare_id = body["prepareId"]
        .as_str()
        .filter(|id| id.len() == 36)
        .ok_or_else(|| venue("Approval preparation unavailable"))?;
    intent.device = Some(Device {
        prepare_id: prepare_id.into(),
        transactions: requests
            .iter()
            .map(|request| json!({"chain":"privy","request":request}))
            .collect(),
        expires: body["expiresAtUnixMs"]
            .as_u64()
            .unwrap_or_else(|| now() + 180_000),
    });
    Ok(())
}

/// The plan for a quote: what the user confirms, and the intent that follows it.
pub(super) async fn execute(
    state: &AppState,
    headers: &HeaderMap,
    quote_id: &str,
) -> Result<Json<Value>, ApiError> {
    let user = app_balance::verified_wallets(state, headers).await?;
    let q = state
        .blend
        .quotes
        .lock()
        .map_err(internal)?
        .get(quote_id)
        .cloned()
        .ok_or((StatusCode::NOT_FOUND, "earn quote not found".into()))?;
    if q.owner != user.user_id
        || user
            .evm_wallet
            .as_deref()
            .is_none_or(|w| !w.eq_ignore_ascii_case(&q.evm))
    {
        return Err((
            StatusCode::FORBIDDEN,
            "quote belongs to another user".into(),
        ));
    }
    if now() >= q.expires {
        return Err((
            StatusCode::GONE,
            "quote expired; request a fresh one".into(),
        ));
    }
    let id = new_id("blend-");
    let mut intent = Intent {
        owner: q.owner.clone(),
        evm: q.evm.clone(),
        stellar: q.stellar.clone(),
        deposit: q.deposit,
        units: q.units,
        all: q.all,
        pay: 0,
        take: 0,
        refuel: 0,
        trust: q.trust,
        phase: Phase::Done,
        step: 0,
        status: markets::IntentStatus {
            intent_id: id.clone(),
            stage: "validate".into(),
            state: "pending".into(),
            tx_ids: Vec::new(),
            error: None,
        },
        topup: None,
        xlm_leg: None,
        usdc_leg: None,
        out_leg: None,
        device: None,
        expires: now() + 180_000,
    };
    let say = |units| markets::say_money(units, &q.currency, q.rate);
    let mut summary = Vec::new();
    let transactions = if q.deposit {
        let pays_gas = markets::wallet_pays_gas(state, &q.evm).await;
        let topup =
            !pays_gas && markets::base_topup_fits(state, &q.evm, q.units + q.xlm_cost).await;
        if !pays_gas && !topup {
            return Err(markets::short_of_gas(&q.currency, q.rate));
        }
        intent.phase = first_step(q.xlm > 0, q.trust);
        let first = match intent.phase {
            Phase::PayXlm => {
                let leg = xlm_leg(state, &q.evm, &q.stellar, q.xlm, false).await?;
                intent.xlm_leg = Some(leg.clone());
                Some(leg)
            }
            Phase::PayUsdc => {
                let leg = usdc_leg(state, &q.evm, &q.stellar, q.units, false).await?;
                intent.usdc_leg = Some(leg.clone());
                Some(leg)
            }
            // The trustline is approved first; the USDC is quoted once it's in place.
            _ => None,
        };
        summary.push(json!({"label":"Put in savings","value":say(q.units)}));
        summary.push(json!({"label":"Where","value":"Blend, on Stellar"}));
        summary.push(json!({"label":"Rate","value":"Variable, set by Blend's borrowers"}));
        if q.fee > 0 {
            summary.push(json!({"label":"Fee","value":say(q.fee)}));
        }
        // What leaves the balance: the savings, and XLM and gas bought first (kept as the user's).
        let mut pays = q.units;
        if let Some(bought) = intent.xlm_leg.as_ref().map(|l| l.amount_in) {
            pays += bought;
            summary.push(
                json!({"label":if q.trust {"Stellar setup (one time)"} else {"Stellar gas top-up"},
                "value":say(bought)}),
            );
        }
        if topup {
            pays += markets::BASE_GAS_REFILL_USDC;
            summary.push(
                json!({"label":"Gas top-up (one time)","value":say(markets::BASE_GAS_REFILL_USDC)}),
            );
        }
        summary.push(json!({"label":"You pay","value":say(pays)}));
        if topup {
            let t = markets::prepare_base_topup(state, &q.evm).await?;
            let steps = markets::topup_steps(&t);
            intent.topup = Some(t);
            intent.phase = Phase::Topup;
            steps
        } else if let Some(first) = first {
            vec![transfer(state, &q.evm, &first)?]
        } else {
            prepare(state, headers, &mut intent).await?;
            intent
                .device
                .as_ref()
                .map(|d| d.transactions.clone())
                .unwrap_or_default()
        }
    } else {
        // Everything taken out pays out what's lent now; the few seconds of interest after it stay
        // in the Stellar wallet and go in with the next deposit.
        let w = wallet(state, headers, false, true).await?;
        if w.address.as_deref() != Some(&q.stellar) {
            return Err(venue("Your Stellar wallet changed; nothing was sent"));
        }
        (intent.take, intent.refuel, intent.pay) = withdrawal(&w, q.all, q.units)?;
        let leg = out_leg(state, &q.evm, &q.stellar, intent.pay, false).await?;
        let get = leg.min_out;
        intent.out_leg = Some(leg);
        intent.phase = Phase::Withdraw;
        prepare(state, headers, &mut intent).await?;
        summary.push(json!({"label":"Take out of savings",
            "value":if q.all {"Everything in savings".to_string()} else {say(q.units)}}));
        summary.push(json!({"label":"Where","value":"Blend, on Stellar"}));
        summary.push(json!({"label":"Fee","value":say(to_units(intent.pay).saturating_sub(get))}));
        if intent.refuel > 0 {
            summary
                .push(json!({"label":"Stellar gas top-up","value":say(to_units(intent.refuel))}));
        }
        summary.push(json!({"label":"You get (about)","value":say(get)}));
        intent
            .device
            .as_ref()
            .map(|d| d.transactions.clone())
            .unwrap_or_default()
    };
    state.blend.store.insert(&id, &intent).await?;
    Ok(Json(json!({
        "intentId":id,
        "kind":if q.deposit {"earn_deposit"} else {"earn_withdraw"},
        "summary":summary,
        "transactions":transactions,
        "expiresAtUnixMs":now() + 120_000
    })))
}

// ---- The intent's steps ----

async fn owned(state: &AppState, headers: &HeaderMap, id: &str) -> Result<Intent, ApiError> {
    let user = app_balance::verified_wallets(state, headers).await?;
    let intent = state
        .blend
        .store
        .get(id)
        .await?
        .ok_or((StatusCode::NOT_FOUND, "intent not found".into()))?;
    if intent.owner != user.user_id {
        return Err((
            StatusCode::FORBIDDEN,
            "intent belongs to another user".into(),
        ));
    }
    Ok(intent)
}

// Where the money is when a step can't finish, said plainly.
fn stranded(intent: &Intent) -> &'static str {
    match intent.phase {
        Phase::Trust | Phase::PayUsdc => {
            "Your Stellar wallet has its XLM but nothing went into savings. Try again."
        }
        Phase::Supply => {
            "Your USDC is in your Stellar wallet; it didn't go into savings. Try again."
        }
        Phase::Withdraw if !intent.status.tx_ids.is_empty() => {
            "Your USDC is out of savings and in your Stellar wallet. Try again to move it."
        }
        Phase::Withdraw => "Nothing left your savings.",
        _ => "Nothing was moved.",
    }
}

pub(super) async fn signed(
    state: AppState,
    headers: HeaderMap,
    id: String,
    body: markets::Submission,
) -> Result<Json<markets::IntentStatus>, ApiError> {
    let mut intent = owned(&state, &headers, &id).await?;
    if intent.status.state != "pending"
        || !matches!(intent.status.stage.as_str(), "validate" | "sign")
    {
        return Ok(Json(intent.status));
    }
    match intent.phase {
        Phase::Topup => {
            if intent.topup.as_ref().is_none_or(|t| t.uid.is_some()) {
                return Ok(Json(intent.status));
            }
            if !body.sent.is_empty() || body.signed.len() != 1 || body.signed[0].index != 0 {
                return Err(bad("Top-up approval does not match"));
            }
            intent.status.stage = "execute".into();
            if !state.blend.store.advance(&id, &mut intent).await? {
                return Ok(Json(owned(&state, &headers, &id).await?.status));
            }
            let topup = intent.topup.clone().expect("topup");
            match markets::advance_base_topup(
                &state,
                &headers,
                &intent.evm,
                topup,
                &body.signed[0].transaction,
            )
            .await
            {
                Ok(t) => {
                    intent.status.stage = if t.uid.is_some() { "fund" } else { "sign" }.into();
                    intent.topup = Some(t);
                }
                Err(reason) => intent.fail(&format!(
                    "Gas could not be prepared ({reason}); nothing was moved."
                )),
            }
        }
        Phase::PayXlm | Phase::PayUsdc => {
            if !body.signed.is_empty()
                || body.sent.len() != 1
                || body.sent[0].chain != "base"
                || !valid_hash(&body.sent[0].id)
            {
                return Err(bad("signed report does not match the deposit"));
            }
            intent.status.tx_ids.push(body.sent[0].id.clone());
            intent.enter(if intent.phase == Phase::PayXlm {
                Phase::WaitXlm
            } else {
                Phase::WaitUsdc
            });
        }
        Phase::Trust | Phase::Supply | Phase::Withdraw => {
            let device = intent
                .device
                .clone()
                .filter(|d| d.expires > now())
                .ok_or_else(|| conflict("Approval expired; request it again"))?;
            if !body.sent.is_empty()
                || body.signed.len() != device.transactions.len()
                || body.signed.iter().enumerate().any(|(i, s)| s.index != i)
            {
                return Err(bad("Approvals do not match this step"));
            }
            // Claimed before it's sent, so a repeated report can't send it twice.
            intent.status.stage = "execute".into();
            intent.device = None;
            if !state.blend.store.advance(&id, &mut intent).await? {
                return Ok(Json(owned(&state, &headers, &id).await?.status));
            }
            let signatures: Vec<_> = body.signed.iter().map(|s| s.transaction.clone()).collect();
            let sent = call(
                &state,
                &headers,
                "/stellar/blend/commit",
                json!({"prepareId":device.prepare_id,"signatures":signatures}),
            )
            .await;
            state
                .blend
                .held
                .lock()
                .map_err(internal)?
                .remove(&intent.owner);
            match sent {
                Ok(done) if done["ok"].as_bool() == Some(true) => {
                    intent.status.tx_ids.extend(
                        done["txIds"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|v| v.as_str().map(str::to_owned)),
                    );
                    match intent.phase {
                        Phase::Trust => {
                            intent.usdc_leg = None;
                            intent.enter(Phase::PayUsdc);
                        }
                        Phase::Supply => {
                            intent.enter(Phase::Done);
                            intent.status.state = "filled".into();
                        }
                        _ => intent.enter(Phase::WaitOut),
                    }
                }
                Ok(_) => intent.fail(stranded(&intent)),
                Err(failure) => {
                    eprintln!("blend intent {id}: {}", failure.reason);
                    intent.status.tx_ids.extend(failure.tx_ids);
                    if failure.maybe_sent
                        && intent.phase == Phase::Withdraw
                        && intent.status.tx_ids.len() > 1
                    {
                        // The payout went out but Stellar hadn't confirmed it: follow 1Click.
                        intent.enter(Phase::WaitOut);
                    } else if failure.maybe_sent {
                        intent.fail(
                            "Stellar hasn't confirmed this yet. Check your savings in a minute.",
                        );
                    } else {
                        intent.fail(stranded(&intent));
                    }
                }
            }
        }
        _ => return Ok(Json(intent.status)),
    }
    if !state.blend.store.advance(&id, &mut intent).await? {
        return Ok(Json(owned(&state, &headers, &id).await?.status));
    }
    Ok(Json(intent.status))
}

pub(super) async fn next(
    state: AppState,
    headers: HeaderMap,
    id: String,
) -> Result<Json<Value>, ApiError> {
    let mut intent = owned(&state, &headers, &id).await?;
    if intent.status.state != "pending" || intent.status.stage != "sign" {
        return Err(conflict("nothing to sign for this intent"));
    }
    let transactions = match intent.phase {
        Phase::Topup => {
            let t = intent
                .topup
                .as_ref()
                .ok_or_else(|| conflict("nothing to sign"))?;
            if markets::topup_expired(t) {
                intent.topup = Some(markets::prepare_base_topup(&state, &intent.evm).await?);
            }
            markets::topup_steps(intent.topup.as_ref().expect("topup"))
        }
        Phase::PayXlm => {
            let leg = intent
                .xlm_leg
                .clone()
                .ok_or_else(|| conflict("nothing to sign"))?;
            vec![transfer(&state, &intent.evm, &leg)?]
        }
        Phase::PayUsdc => {
            // Quoted when it's paid, as the XLM and trustline came first.
            if intent
                .usdc_leg
                .as_ref()
                .is_none_or(|l| l.deadline_ms <= now() + 60_000)
            {
                let cash = state
                    .markets
                    .base
                    .balance_of(engine_execution::swaps::uniswap::BASE_USDC, &intent.evm)
                    .await
                    .map_err(markets::unavailable)?;
                if cash < intent.units {
                    intent.fail("Your Stellar wallet is set up, but your cash changed. Try again.");
                    state.blend.store.advance(&id, &mut intent).await?;
                    return Err(conflict(
                        "Your Stellar wallet is set up, but your cash changed. Try again.",
                    ));
                }
                intent.usdc_leg = Some(
                    usdc_leg(&state, &intent.evm, &intent.stellar, intent.units, false).await?,
                );
            }
            vec![transfer(
                &state,
                &intent.evm,
                intent.usdc_leg.as_ref().expect("leg"),
            )?]
        }
        Phase::Trust | Phase::Supply | Phase::Withdraw => {
            if intent
                .device
                .as_ref()
                .is_none_or(|d| d.expires <= now() + 10_000)
            {
                prepare(&state, &headers, &mut intent).await?;
            }
            intent
                .device
                .as_ref()
                .map(|d| d.transactions.clone())
                .unwrap_or_default()
        }
        _ => return Err(conflict("nothing to sign for this intent")),
    };
    if !state.blend.store.advance(&id, &mut intent).await? {
        return Err(conflict("This step changed; ask again"));
    }
    Ok(Json(json!({"transactions":transactions})))
}

pub(super) async fn status(
    state: AppState,
    headers: HeaderMap,
    id: String,
) -> Result<Json<markets::IntentStatus>, ApiError> {
    let mut intent = owned(&state, &headers, &id).await?;
    if intent.status.state != "pending" {
        return Ok(Json(intent.status));
    }
    let before = (intent.phase, intent.status.stage.clone());
    match (intent.phase, intent.status.stage.as_str()) {
        (Phase::Topup, "fund") => {
            let uid = intent
                .topup
                .as_ref()
                .and_then(|t| t.uid.clone())
                .unwrap_or_default();
            match state.cow.order_state(&uid).await {
                Ok(engine_execution::layerswap::SwapState::Completed) => {
                    intent.enter(first_step(intent.xlm_leg.is_some(), intent.trust));
                }
                Ok(engine_execution::layerswap::SwapState::Failed(reason)) => {
                    eprintln!("blend intent {id}: gas top-up {reason}");
                    intent.fail(markets::GAS_NOT_READY);
                }
                _ => {}
            }
        }
        (Phase::WaitXlm | Phase::WaitUsdc | Phase::WaitOut, _) => {
            let leg = match intent.phase {
                Phase::WaitXlm => intent.xlm_leg.clone(),
                Phase::WaitUsdc => intent.usdc_leg.clone(),
                _ => intent.out_leg.clone(),
            }
            .ok_or_else(|| internal("leg missing"))?;
            let seen = near_intents::one_click(&state)
                .status(&leg.deposit, leg.memo.as_deref())
                .await
                .map(|s| s.status);
            match seen.as_deref() {
                Ok("SUCCESS") => match intent.phase {
                    Phase::WaitXlm => intent.enter(if intent.trust {
                        Phase::Trust
                    } else {
                        Phase::PayUsdc
                    }),
                    Phase::WaitUsdc => intent.enter(Phase::Supply),
                    _ => {
                        intent.enter(Phase::Done);
                        intent.status.state = "filled".into();
                    }
                },
                Ok("REFUNDED" | "FAILED") => intent.fail(if intent.phase == Phase::WaitOut {
                    "It couldn't reach Base. Your USDC is back in your Stellar wallet."
                } else {
                    "It couldn't reach Stellar. Your cash came back to your balance."
                }),
                _ => {}
            }
        }
        // Handed out and never reported: past its window nothing was sent.
        (_, "validate") if now() > intent.expires + 600_000 => intent.fail(stranded(&intent)),
        _ => {}
    }
    if (intent.phase, intent.status.stage.clone()) != before || intent.status.state != "pending" {
        if !state.blend.store.advance(&id, &mut intent).await? {
            return Ok(Json(owned(&state, &headers, &id).await?.status));
        }
    }
    Ok(Json(intent.status))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wallet(exists: bool, xlm: u128, trustline: bool) -> Wallet {
        Wallet {
            exists,
            xlm,
            trustline,
            reserve: if trustline { 15_000_000 } else { 10_000_000 },
            ..Wallet::default()
        }
    }

    #[test]
    fn a_new_wallet_buys_its_setup_and_a_low_one_tops_up_a_whole_xlm() {
        assert_eq!(xlm_to_buy(&wallet(false, 0, false)), XLM_SETUP);
        // 1.5 spare over the reserve: enough.
        assert_eq!(xlm_to_buy(&wallet(true, 30_000_000, true)), 0);
        // 0.1 spare: short 0.3, so one XLM.
        assert_eq!(xlm_to_buy(&wallet(true, 16_000_000, true)), XLM_TOPUP);
        // No trustline yet: its 0.5 reserve counts too.
        assert_eq!(xlm_to_buy(&wallet(true, 15_000_000, false)), XLM_TOPUP);
        assert_eq!(xlm_to_buy(&wallet(true, 20_000_000, false)), 0);
    }

    #[test]
    fn a_wallet_without_its_trustline_approves_it_before_any_usdc_arrives() {
        assert_eq!(first_step(true, true), Phase::PayXlm);
        assert_eq!(first_step(false, true), Phase::Trust);
        assert_eq!(first_step(false, false), Phase::PayUsdc);
    }

    #[test]
    fn a_withdrawal_buys_xlm_from_its_own_usdc_when_fees_run_low() {
        let mut w = wallet(true, 30_000_000, true);
        w.supplied = 100_000_000;
        w.xlm_cost = 1_220_000;
        // 1.5 XLM spare: nothing bought; $4 out pays $4.
        assert_eq!(
            withdrawal(&w, false, 4_000_000).unwrap(),
            (40_000_000, 0, 40_000_000)
        );
        // 0.3 spare: 1 XLM bought on top of what's taken, so the $4 still arrives in full.
        w.xlm = 18_000_000;
        assert_eq!(
            withdrawal(&w, false, 4_000_000).unwrap(),
            (41_220_000, 1_220_000, 40_000_000)
        );
        // Everything: the XLM comes out of it.
        assert_eq!(
            withdrawal(&w, true, 10_000_000).unwrap(),
            (100_000_000, 1_220_000, 98_780_000)
        );
        // Nearly everything: capped at what's lent.
        assert_eq!(withdrawal(&w, false, 9_990_000).unwrap().0, 100_000_000);
        assert!(withdrawal(&w, false, 10_000_001).is_err());
        w.xlm_cost = 0;
        assert!(withdrawal(&w, true, 1).is_err());
    }

    #[test]
    fn the_bridges_reading_keeps_stellars_units() {
        let w = read_wallet(
            &json!({"address":"G1","exists":true,"xlm":"21016943","usdc":"55978442",
            "trustline":true,"reserve":"15000000","supplied":"0","apyPct":1.94,"status":3,"xlmCost":"1216297"}),
        );
        assert_eq!(
            (w.xlm, w.usdc, w.reserve),
            (21_016_943, 55_978_442, 15_000_000)
        );
        assert_eq!(to_units(w.usdc), 5_597_844);
        assert!(w.trustline && w.exists && w.status == 3 && w.xlm_cost == 1_216_297);
        // No wallet yet: only the rate.
        let none = read_wallet(&json!({"address":null,"supplied":"0","apyPct":1.9,"status":3}));
        assert!(!none.exists && none.address.is_none());
    }

    #[test]
    fn each_phase_is_a_stage_the_app_knows() {
        let mut i = Intent {
            owner: "o".into(),
            evm: "e".into(),
            stellar: "s".into(),
            deposit: true,
            units: 1,
            all: false,
            pay: 0,
            take: 0,
            refuel: 0,
            trust: true,
            phase: Phase::PayXlm,
            step: 0,
            status: markets::IntentStatus {
                intent_id: "blend-1".into(),
                stage: "validate".into(),
                state: "pending".into(),
                tx_ids: Vec::new(),
                error: None,
            },
            topup: None,
            xlm_leg: None,
            usdc_leg: None,
            out_leg: None,
            device: None,
            expires: 0,
        };
        i.enter(Phase::WaitXlm);
        assert_eq!(i.status.stage, "fund");
        i.enter(Phase::Trust);
        assert_eq!(i.status.stage, "sign");
        assert_eq!(
            stranded(&i),
            "Your Stellar wallet has its XLM but nothing went into savings. Try again."
        );
        i.phase = Phase::Withdraw;
        assert_eq!(stranded(&i), "Nothing left your savings.");
        i.status.tx_ids.push("h".into());
        assert!(stranded(&i).contains("Stellar wallet"));
    }
}
