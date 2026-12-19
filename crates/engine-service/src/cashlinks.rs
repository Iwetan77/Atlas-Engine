//! Atlas Links: money anyone can claim with a link. The sender's phone makes the link's secret (an
//! EVM key) and only its address reaches the engine, until someone claims. The sender's plan funds
//! that escrow with USDC on Base, plus Relay's fee for paying it out (priced live, with room), so the
//! fee doesn't come out of the gift.
//! Whoever opens the link and signs in claims it: the bridge, given the secret they hold, signs one
//! authorization paying the escrow out through Relay to their cheapest supported cash wallet,
//! without reducing the promised gift principal. The sender
//! can take it back the same way, and after 30 days only the sender can.
//! A link paid from Arc cash is held on Arc instead: the claim is one USDC transfer from the escrow
//! to the claimer's own wallet, its gas paid from the reserve the sender added.
use super::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(super) const LINK_DAYS: u64 = 30;
// The most a link carries on top of the gift for claim delivery. It is a spending cap, not
// permission to deduct from the principal: expensive first-time Solana account setup must use
// the cheaper Base payout or fail before signing. Any unused reserve goes to the recipient.
pub(super) const CLAIM_FEE_UNITS: u128 = 60_000;
// The least a link carries: a cent.
const CLAIM_FEE_FLOOR_UNITS: u128 = 10_000;
// What a link carries on top of the gift to pay out its claim: Relay's live fee for the same Base
// payout, with half as much again for that fee moving while the link is open. Between a cent and
// the cap; the cap when Relay can't price it now.
pub(super) async fn claim_fee(state: &AppState, sender: &str, escrow: &str, gift: u128) -> u128 {
    match tokio::time::timeout(
        std::time::Duration::from_secs(4),
        state.relay_link.base_to_base(sender, escrow, gift),
    )
    .await
    {
        Ok(Ok(quote)) => claim_reserve(quote.amount_in_units.saturating_sub(gift)),
        _ => CLAIM_FEE_UNITS,
    }
}

fn claim_reserve(relay_fee: u128) -> u128 {
    if relay_fee == 0 {
        return CLAIM_FEE_UNITS;
    }
    relay_fee
        .saturating_add(relay_fee.div_ceil(2))
        .clamp(CLAIM_FEE_FLOOR_UNITS, CLAIM_FEE_UNITS)
}

// A claim that was cut off halfway (the engine restarted) can be tried again after this.
const CLAIM_STALE_MS: u64 = 10 * 60 * 1000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Link {
    // The escrow's address (lowercase), which is also the link's id.
    pub(super) escrow: String,
    pub(super) owner: String,
    pub(super) sender_name: Option<String>,
    pub(super) sender_handle: Option<String>,
    // What the claimer gets; the escrow holds CLAIM_FEE_UNITS more.
    pub(super) amount_units: u128,
    pub(super) currency: String,
    pub(super) message: Option<String>,
    // open → claiming → claimed (or cancelled, when the sender took it back).
    pub(super) state: String,
    pub(super) created_ms: u64,
    pub(super) expires_ms: u64,
    #[serde(default)]
    pub(super) claim_started_ms: u64,
    // Relay's request paying it out, and who it went to.
    #[serde(default)]
    pub(super) request_id: Option<String>,
    #[serde(default)]
    pub(super) claimer: Option<String>,
    #[serde(default)]
    pub(super) settled: bool,
    // Where the escrow holds it: "arc", or empty for Base (every link made before Arc).
    #[serde(default)]
    pub(super) chain: String,
}

#[derive(Clone)]
pub(super) struct LinkStore {
    postgres: Option<Arc<tokio_postgres::Client>>,
    memory: Arc<Mutex<HashMap<String, Link>>>,
}

impl LinkStore {
    pub(super) async fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let postgres = if let Ok(url) = env::var("DATABASE_URL") {
            let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await?;
            tokio::spawn(async move {
                if let Err(error) = connection.await {
                    eprintln!("cash-link database connection ended: {error}");
                }
                database_lost();
            });
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS atlas_cashlinks (
                    escrow TEXT PRIMARY KEY,
                    owner TEXT NOT NULL,
                    state TEXT NOT NULL,
                    payload TEXT NOT NULL,
                    short_code TEXT UNIQUE
                );
                ALTER TABLE atlas_cashlinks ADD COLUMN IF NOT EXISTS short_code TEXT;
                CREATE UNIQUE INDEX IF NOT EXISTS atlas_cashlinks_short_code ON atlas_cashlinks(short_code)",
                )
                .await?;
            // Older escrow-address links remain valid and gain the same short alias.
            for row in client
                .query(
                    "SELECT escrow FROM atlas_cashlinks WHERE short_code IS NULL",
                    &[],
                )
                .await?
            {
                let escrow: String = row.get(0);
                client.execute("UPDATE atlas_cashlinks SET short_code=$2 WHERE escrow=$1 AND short_code IS NULL",
                    &[&escrow, &short_code(&escrow)]).await?;
            }
            Some(Arc::new(client))
        } else {
            None
        };
        Ok(Self {
            postgres,
            memory: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub(super) async fn get(&self, id: &str) -> Result<Option<Link>, ApiError> {
        let escrow = escrow_id(id);
        if escrow.is_none() && !valid_short_code(id) {
            return Ok(None);
        }
        if let Some(pg) = &self.postgres {
            let row = pg
                .query_opt(
                    "SELECT payload FROM atlas_cashlinks WHERE escrow=$1 OR short_code=$2",
                    &[&escrow.unwrap_or_default(), &id],
                )
                .await
                .map_err(internal)?;
            return row
                .map(|r| serde_json::from_str(r.get::<_, &str>("payload")).map_err(internal))
                .transpose();
        }
        let memory = self.memory.lock().map_err(internal)?;
        Ok(match escrow {
            Some(escrow) => memory.get(&escrow).cloned(),
            None => memory
                .values()
                .find(|link| short_code(&link.escrow) == id)
                .cloned(),
        })
    }

    // The owner's link made closest to `at_ms`, within fifteen minutes: the link an older receipt,
    // written before receipts named their link, was for.
    pub(super) async fn nearest(
        &self,
        owner: &str,
        at_ms: u64,
    ) -> Result<Option<String>, ApiError> {
        if at_ms == 0 {
            return Ok(None);
        }
        let links: Vec<Link> = if let Some(pg) = &self.postgres {
            pg.query(
                "SELECT payload FROM atlas_cashlinks WHERE owner=$1",
                &[&owner],
            )
            .await
            .map_err(internal)?
            .iter()
            .filter_map(|r| serde_json::from_str(r.get::<_, &str>("payload")).ok())
            .collect()
        } else {
            let memory = self.memory.lock().map_err(internal)?;
            memory
                .values()
                .filter(|l| l.owner == owner)
                .cloned()
                .collect()
        };
        Ok(links
            .into_iter()
            .map(|l| (l.created_ms.abs_diff(at_ms), l.escrow))
            .filter(|(gap, _)| *gap <= 15 * 60 * 1000)
            .min_by_key(|(gap, _)| *gap)
            .map(|(_, escrow)| escrow))
    }

    // A new link; false if one already uses this escrow.
    pub(super) async fn insert(&self, link: &Link) -> Result<bool, ApiError> {
        let payload = serde_json::to_string(link).map_err(internal)?;
        if let Some(pg) = &self.postgres {
            let added = pg
                .execute(
                    "INSERT INTO atlas_cashlinks (escrow, owner, state, payload, short_code) VALUES ($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
                    &[&link.escrow, &link.owner, &link.state, &payload, &short_code(&link.escrow)],
                )
                .await
                .map_err(internal)?;
            return Ok(added == 1);
        }
        let mut memory = self.memory.lock().map_err(internal)?;
        if memory.contains_key(&link.escrow)
            || memory
                .values()
                .any(|held| short_code(&held.escrow) == short_code(&link.escrow))
        {
            return Ok(false);
        }
        memory.insert(link.escrow.clone(), link.clone());
        Ok(true)
    }

    // Saves `link` only if it's still in state `from`: two claims racing, one wins.
    pub(super) async fn transition(&self, from: &Link, link: &Link) -> Result<bool, ApiError> {
        let payload = serde_json::to_string(link).map_err(internal)?;
        if let Some(pg) = &self.postgres {
            let changed = pg
                .execute(
                    "UPDATE atlas_cashlinks SET state=$2, payload=$3 WHERE escrow=$1 AND ('{\"claim_started_ms\":0,\"request_id\":null,\"claimer\":null,\"settled\":false,\"chain\":\"\"}'::jsonb || payload::jsonb)=$4::text::jsonb",
                    &[&link.escrow, &link.state, &payload, &serde_json::to_string(from).map_err(internal)?],
                )
                .await
                .map_err(internal)?;
            return Ok(changed == 1);
        }
        let mut memory = self.memory.lock().map_err(internal)?;
        match memory.get(&link.escrow) {
            Some(current) if current == from => {
                memory.insert(link.escrow.clone(), link.clone());
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

// The link id in a URL, as the escrow address: lowercase, with 0x.
pub(super) fn escrow_id(raw: &str) -> Option<String> {
    let hex = raw.trim().trim_start_matches("0x").to_ascii_lowercase();
    (hex.len() == 40 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| format!("0x{hex}"))
}

pub(super) fn short_code(escrow: &str) -> String {
    let hash = Sha256::digest(escrow.to_ascii_lowercase().as_bytes());
    URL_SAFE_NO_PAD.encode(&hash[..9])
}
fn valid_short_code(id: &str) -> bool {
    id.len() == 12
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn conflict(message: &str) -> ApiError {
    (StatusCode::CONFLICT, message.into())
}

// What the claim page shows. Mid-claim reads as claimed so nobody tries twice.
fn public_state(link: &Link, now: u64) -> &'static str {
    match link.state.as_str() {
        "claiming" => "processing",
        "claimed" if !link.settled => "processing",
        "claimed" => "claimed",
        "cancelled" => "cancelled",
        _ if now >= link.expires_ms => "expired",
        _ => "open",
    }
}

pub(super) async fn get(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let link = state
        .links
        .get(&id)
        .await?
        .ok_or((StatusCode::NOT_FOUND, "no such link".into()))?;
    let link = follow_page_claim(&state, link).await;
    let rate = app_balance::fx_rate(&link.currency).await?;
    // The amount in the sender's currency at today's rate (micros), to the cent.
    let micros = link.amount_units.saturating_mul(rate) / 1_000_000;
    let shown = public_state(&link, now_ms());
    // Claimed to a bank: what the bank was paid, once it was.
    let to_bank = link
        .claimer
        .as_deref()
        .is_some_and(|c| c.starts_with("bank:"));
    let paid = if to_bank && shown == "claimed" {
        state
            .daya
            .paid_ngn(&format!("cashlink-{}", link.escrow))
            .await
            .ok()
            .flatten()
            .map(|n| json!({"amount":decimal(n),"currency":"NGN"}))
    } else {
        None
    };
    Ok(Json(json!({
        "linkId":link.escrow,
        "shortCode":short_code(&link.escrow),
        "claimIntentId":link.request_id.as_ref().map(|_| format!("cashlink-{}", link.escrow)),
        "amount":{"amount":format!("{}.{:02}", micros / 1_000_000, micros % 1_000_000 / 10_000),
            "currency":link.currency},
        "sender":{"displayName":link.sender_name,"handle":link.sender_handle},
        "message":link.message,
        "state":shown,
        "paid":paid,
        "expiresAtUnixMs":link.expires_ms
    })))
}

#[derive(Deserialize)]
pub(super) struct ClaimBody {
    secret: String,
}

fn status_of(link: &Link, state: &str, error: Option<String>) -> markets::IntentStatus {
    markets::IntentStatus {
        intent_id: format!("cashlink-{}", link.escrow),
        stage: "settle".into(),
        state: state.into(),
        tx_ids: link.request_id.iter().cloned().collect(),
        error,
    }
}

// Claims a link into the claimer's cheapest supported cash wallet, or reclaims to the sender.
pub(super) async fn claim(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<ClaimBody>,
) -> Result<Json<markets::IntentStatus>, ApiError> {
    pin::require_action(
        &state,
        &headers,
        pin::Action::Cashlink {
            link_id: id.clone(),
            secret: body.secret.clone(),
        },
        true,
    )
    .await?;
    let user = app_balance::verified_wallets(&state, &headers).await?;
    let solana = user.solana_wallet.as_deref().filter(|w| !w.is_empty());
    let base = user.evm_wallet.as_deref().filter(|w| !w.is_empty());
    if solana.is_none() && base.is_none() {
        return Err(conflict(
            "Your account is still being set up. Try again in a moment.",
        ));
    }
    let escrow = escrow_id(&id).ok_or((StatusCode::NOT_FOUND, "no such link".into()))?;
    let link = state
        .links
        .get(&escrow)
        .await?
        .ok_or((StatusCode::NOT_FOUND, "no such link".into()))?;
    let now = now_ms();
    let sender = link.owner == user.user_id;
    // A lost acknowledgement follows the recorded Relay request, never a second payout.
    if link.request_id.is_some() && link.claimer.as_deref() == Some(user.user_id.as_str()) {
        return Ok(Json(status_of(
            &link,
            if link.settled { "filled" } else { "pending" },
            None,
        )));
    }
    let stale_claim = link.state == "claiming"
        && link.request_id.is_none()
        && now > link.claim_started_ms + CLAIM_STALE_MS;
    if link.state != "open" && !stale_claim {
        return Err(conflict(if link.state == "cancelled" {
            "The sender took this link back."
        } else {
            "This link has already been claimed."
        }));
    }
    if now >= link.expires_ms && !sender {
        return Err(conflict(
            "This link expired. The sender can take the money back.",
        ));
    }
    if link.chain == "arc" {
        return claim_on_arc(
            &state,
            &headers,
            &body.secret,
            link,
            &user.user_id,
            base,
            sender,
        )
        .await
        .map(Json);
    }
    let held = state
        .markets
        .base
        .balance_of(engine_execution::swaps::uniswap::BASE_USDC, &escrow)
        .await
        .map_err(internal)?;
    if held == 0 {
        return Err(conflict(
            "The money for this link is still on its way. Try again in a minute.",
        ));
    }
    // Quote both available wallets concurrently. A fresh Solana USDC account can cost
    // more than the entire reserve; holding the gift on Base avoids that setup cost.
    // Neither quote is signed or submitted until its minimum preserves the principal.
    let (base_quote, solana_quote) = tokio::join!(
        async {
            match base {
                Some(to) => tokio::time::timeout(
                    std::time::Duration::from_secs(4),
                    state.relay_link.base_to_base_all(&escrow, to, held),
                )
                .await
                .ok()
                .and_then(Result::ok),
                None => None,
            }
        },
        async {
            match solana {
                Some(to) => tokio::time::timeout(
                    std::time::Duration::from_secs(4),
                    state.relay_link.base_to_solana_all(&escrow, to, held),
                )
                .await
                .ok()
                .and_then(Result::ok),
                None => None,
            }
        }
    );
    let payout = cheapest_payout(
        if sender { 0 } else { link.amount_units },
        held,
        base_quote,
        solana_quote,
    )?;
    // Only one claim gets past here.
    let mut claiming = link.clone();
    claiming.state = "claiming".into();
    claiming.claim_started_ms = now;
    claiming.request_id = Some(payout.request_id.clone());
    claiming.claimer = Some(user.user_id.clone());
    claiming.settled = false;
    if !state.links.transition(&link, &claiming).await? {
        return Err(conflict("This link is already being claimed."));
    }
    let undo = |reason: String| {
        let state = state.clone();
        let (claiming, link) = (claiming.clone(), link.clone());
        async move {
            eprintln!("link {}: claim stopped: {reason}", link.escrow);
            let mut open = link;
            open.state = "open".into();
            let _ = state.links.transition(&claiming, &open).await;
        }
    };
    let signature = match sign_payout(&state, &headers, &body.secret, &payout.typed_data).await {
        Ok(signature) => signature,
        Err(reason) => {
            undo(reason).await;
            return Err((
                StatusCode::FORBIDDEN,
                "This link is incomplete or wrong. Ask the sender to share it again.".into(),
            ));
        }
    };
    if let Err(error) = state
        .relay_link
        .submit(&payout.request_id, &payout.api, &signature)
        .await
    {
        // The provider may have accepted before the connection broke. Keep its exact request
        // for status recovery instead of reopening the escrow and creating another payout.
        eprintln!(
            "link {}: payout acknowledgement unavailable: {error}",
            link.escrow
        );
        return Ok(Json(status_of(&claiming, "pending", None)));
    }
    let mut done = claiming.clone();
    done.state = if sender { "cancelled" } else { "claimed" }.into();
    done.request_id = Some(payout.request_id);
    done.claimer = Some(user.user_id);
    state.links.transition(&claiming, &done).await?;
    Ok(Json(status_of(&done, "pending", None)))
}

// A link held on Arc: the bridge, given the secret, signs one USDC transfer from the escrow to the
// signed-in person's own wallet (their Arc cash, part of Spendable), its gas paid from the claim
// reserve the sender added. The engine sends it; status follows its hash.
async fn claim_on_arc(
    state: &AppState,
    headers: &HeaderMap,
    secret: &str,
    link: Link,
    user_id: &str,
    wallet: Option<&str>,
    sender: bool,
) -> Result<markets::IntentStatus, ApiError> {
    let wallet = wallet
        .ok_or_else(|| conflict("Your account is still being set up. Try again in a moment."))?;
    if app_balance::arc_cash(&link.escrow).await? == 0 {
        return Err(conflict(
            "The money for this link is still on its way. Try again in a minute.",
        ));
    }
    let mut claiming = link.clone();
    claiming.state = "claiming".into();
    claiming.claim_started_ms = now_ms();
    claiming.request_id = None;
    claiming.claimer = Some(user_id.to_string());
    claiming.settled = false;
    if !state.links.transition(&link, &claiming).await? {
        return Err(conflict("This link is already being claimed."));
    }
    let minimum = if sender { 0 } else { link.amount_units };
    let signed = match sign_arc_payout(state, headers, secret, minimum).await {
        Ok(signed) if signed.to.eq_ignore_ascii_case(wallet) => signed,
        outcome => {
            let mut open = link.clone();
            open.state = "open".into();
            let _ = state.links.transition(&claiming, &open).await;
            return Err(match outcome {
                Err(ArcRefusal::Costly(reason)) => {
                    eprintln!("link {}: arc claim refused: {reason}", link.escrow);
                    conflict("Claiming costs too much right now. Your gift hasn't moved; try again later.")
                }
                _ => (
                    StatusCode::FORBIDDEN,
                    "This link is incomplete or wrong. Ask the sender to share it again.".into(),
                ),
            });
        }
    };
    // The hash is kept before it's sent: a lost answer follows it, never a second payout.
    let mut sent = claiming.clone();
    sent.request_id = Some(signed.hash.clone());
    if !state.links.transition(&claiming, &sent).await? {
        return Err(conflict("This link is already being claimed."));
    }
    if let Err((_, error)) = markets::arc_broadcast(&signed.raw).await {
        eprintln!("link {}: arc claim send unresolved: {error}", link.escrow);
        return Ok(status_of(&sent, "pending", None));
    }
    let mut done = sent.clone();
    done.state = if sender { "cancelled" } else { "claimed" }.into();
    state.links.transition(&sent, &done).await?;
    Ok(status_of(&done, "pending", None))
}

struct ArcPayout {
    to: String,
    raw: String,
    hash: String,
}

enum ArcRefusal {
    // The secret isn't this link's, or the bridge is unavailable.
    Refused,
    // The escrow can't pay at least the gift with its gas now.
    Costly(String),
}

async fn sign_arc_payout(
    state: &AppState,
    headers: &HeaderMap,
    secret: &str,
    minimum: u128,
) -> Result<ArcPayout, ArcRefusal> {
    let AuthMode::Privy { bridge_url, http } = &state.auth else {
        return Err(ArcRefusal::Refused);
    };
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(ArcRefusal::Refused)?;
    let response = http
        .post(format!("{bridge_url}/escrow/arc-payout"))
        .json(&json!({"accessToken":token,"secret":secret,"minimum":minimum.to_string()}))
        .send()
        .await
        .map_err(|_| ArcRefusal::Refused)?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if status == StatusCode::CONFLICT {
        return Err(ArcRefusal::Costly(
            body["error"].as_str().unwrap_or("too costly").into(),
        ));
    }
    let field = |name: &str| body[name].as_str().map(str::to_string);
    match (
        status.is_success(),
        field("to"),
        field("raw"),
        field("hash"),
    ) {
        (true, Some(to), Some(raw), Some(hash)) if hash.len() == 66 && raw.starts_with("0x") => {
            Ok(ArcPayout { to, raw, hash })
        }
        _ => Err(ArcRefusal::Refused),
    }
}

// Money received lands in Spendable (the Base wallet), so Base pays out whenever it keeps the gift
// whole; Solana (Trading) only when Base can't. Quotes always spend the full escrow so spare
// delivery reserve reaches the recipient. Principal is USDC, not the displayed local-currency
// amount, which follows FX after the link was created.
fn cheapest_payout(
    principal: u128,
    held: u128,
    base: Option<engine_execution::relay_link::GaslessMove>,
    solana: Option<engine_execution::relay_link::GaslessMove>,
) -> Result<engine_execution::relay_link::GaslessMove, ApiError> {
    let available = base.is_some() || solana.is_some();
    let keeps_gift = |quote: &engine_execution::relay_link::GaslessMove| {
        quote.amount_in_units == held
            && quote.amount_out_units > 0
            && quote.amount_out_units >= principal
    };
    base.filter(keeps_gift)
        .or_else(|| solana.filter(keeps_gift))
        .ok_or_else(|| {
            conflict(if available {
                "Claiming costs too much right now. Your gift hasn't moved; try again later."
            } else {
                "Couldn't prepare the claim. Your gift is safe; try again shortly."
            })
        })
}

// The escrow's signature over Relay's payout authorization, made by the bridge from the link's
// secret (and only for a payout to Relay's pinned receiver).
async fn sign_payout(
    state: &AppState,
    headers: &HeaderMap,
    secret: &str,
    typed_data: &Value,
) -> Result<String, String> {
    let AuthMode::Privy { bridge_url, http } = &state.auth else {
        return Err("Privy signing unavailable".into());
    };
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or("Privy access token required")?;
    let response = http
        .post(format!("{bridge_url}/escrow/sign-authorization"))
        .json(&json!({"accessToken":token,"secret":secret,"typedData":typed_data}))
        .send()
        .await
        .map_err(|_| "Privy bridge unavailable".to_string())?;
    let ok = response.status().is_success();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if !ok {
        return Err(body["error"].as_str().unwrap_or("not signed").into());
    }
    body["signature"]
        .as_str()
        .filter(|s| s.len() == 132 && s.starts_with("0x"))
        .map(str::to_string)
        .ok_or_else(|| "signature missing".into())
}

// GET /v1/intents/cashlink-{escrow}: Relay says when the payout has landed.
pub(super) async fn status(
    state: AppState,
    headers: HeaderMap,
    intent_id: String,
) -> Result<Json<markets::IntentStatus>, ApiError> {
    let user = app_balance::verified_wallets(&state, &headers).await?;
    let escrow = intent_id
        .strip_prefix("cashlink-")
        .and_then(escrow_id)
        .ok_or((StatusCode::NOT_FOUND, "intent not found".into()))?;
    let link = state
        .links
        .get(&escrow)
        .await?
        .filter(|l| l.claimer.as_deref() == Some(user.user_id.as_str()) || l.owner == user.user_id)
        .ok_or((StatusCode::NOT_FOUND, "intent not found".into()))?;
    let Some(request) = link.request_id.clone() else {
        return Ok(Json(status_of(&link, "pending", None)));
    };
    // On Arc: the claim's own transfer says. One that never reached Arc reopens the link.
    let landed = if link.chain == "arc" {
        match markets::arc_tx_landed(&request).await? {
            Some(true) => Some(true),
            Some(false) => Some(false),
            None if now_ms() > link.claim_started_ms + CLAIM_STALE_MS
                && !markets::arc_tx_known(&request).await? =>
            {
                Some(false)
            }
            None => None,
        }
    } else {
        match state.relay_link.state(&request).await {
            Ok(engine_execution::layerswap::SwapState::Completed) => Some(true),
            // Relay returns the money to the escrow.
            Ok(engine_execution::layerswap::SwapState::Failed(_)) => Some(false),
            _ => None,
        }
    };
    Ok(Json(match landed {
        Some(true) => {
            let mut done = link.clone();
            done.settled = true;
            done.state = if done.claimer.as_deref() == Some(done.owner.as_str()) {
                "cancelled"
            } else {
                "claimed"
            }
            .into();
            let _ = state.links.transition(&link, &done).await?;
            status_of(&done, "filled", None)
        }
        Some(false) => {
            // The money is still in the escrow: the link can be claimed again.
            let mut open = link.clone();
            open.state = "open".into();
            open.request_id = None;
            open.claimer = None;
            open.settled = false;
            let _ = state.links.transition(&link, &open).await;
            status_of(
                &link,
                "failed",
                Some(
                    "The claim didn't go through, so the money is still in the link. Try again."
                        .into(),
                ),
            )
        }
        None => status_of(&link, "pending", None),
    }))
}

// Claiming without signing in: whoever holds the link sends it to a Nigerian bank account or an
// Atlas @handle from the claim page. Every call carries the link's secret, checked against the
// escrow it controls, and each link answers a limited number of lookups (bank names reach Daya).
// A bank claim pays Daya's one-time USDC address through Relay, opened for the sender's Daya
// customer, exactly as a bank send from Spendable does; Daya pays the bank in naira. Links held on
// Arc go to an @handle (Daya takes USDC on Base).

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(super) enum ClaimTo {
    Bank {
        #[serde(rename = "bankCode")]
        bank_code: String,
        #[serde(rename = "accountNumber")]
        account_number: String,
    },
    Atlas {
        handle: String,
    },
}

#[derive(Deserialize)]
pub(super) struct SecretBody {
    secret: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct LinkGuessBody {
    secret: String,
    account_number: String,
}

#[derive(Deserialize)]
pub(super) struct ClaimToBody {
    secret: String,
    to: ClaimTo,
}

const WRONG_SECRET: &str = "This link is incomplete or wrong. Ask the sender to share it again.";
const ARC_BANK: &str = "This link can be claimed to an Atlas @handle.";
const LOOKUPS_PER_WINDOW: u32 = 40;
const LOOKUP_WINDOW: std::time::Duration = std::time::Duration::from_secs(600);

fn count_lookup(escrow: &str) -> Result<(), ApiError> {
    static LOOKUPS: std::sync::OnceLock<Mutex<HashMap<String, (std::time::Instant, u32)>>> =
        std::sync::OnceLock::new();
    let mut held = LOOKUPS
        .get_or_init(Default::default)
        .lock()
        .map_err(internal)?;
    let now = std::time::Instant::now();
    held.retain(|_, (at, _)| now.duration_since(*at) < LOOKUP_WINDOW);
    let entry = held.entry(escrow.to_string()).or_insert((now, 0));
    entry.1 += 1;
    if entry.1 > LOOKUPS_PER_WINDOW {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            "Too many tries. Wait a few minutes and try again.".into(),
        ));
    }
    Ok(())
}

// The bridge's loopback-only link routes.
async fn bridge(
    state: &AppState,
    path: &str,
    body: &Value,
) -> Result<(StatusCode, Value), ApiError> {
    let unavailable = || {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "Claiming isn't available right now. Try again shortly.".to_string(),
        )
    };
    let AuthMode::Privy { bridge_url, http } = &state.auth else {
        return Err(unavailable());
    };
    let response = http
        .post(format!("{bridge_url}{path}"))
        .json(body)
        .send()
        .await
        .map_err(|_| unavailable())?;
    let status = response.status();
    Ok((status, response.json().await.unwrap_or(Value::Null)))
}

// The link, still open, and the secret really its escrow's key.
async fn open_link(state: &AppState, id: &str, secret: &str) -> Result<Link, ApiError> {
    let link = state
        .links
        .get(id)
        .await?
        .ok_or((StatusCode::NOT_FOUND, "no such link".into()))?;
    match public_state(&link, now_ms()) {
        "open" => {}
        "expired" => {
            return Err(conflict(
                "This link expired. The sender can take the money back.",
            ))
        }
        "cancelled" => return Err(conflict("The sender took this link back.")),
        _ => return Err(conflict("This link has already been claimed.")),
    }
    count_lookup(&link.escrow)?;
    let (status, body) = bridge(
        state,
        "/internal/escrow/address",
        &json!({"secret": secret}),
    )
    .await?;
    let owns = status.is_success()
        && body["address"]
            .as_str()
            .is_some_and(|a| a.eq_ignore_ascii_case(&link.escrow));
    if !owns {
        return Err((StatusCode::FORBIDDEN, WRONG_SECRET.into()));
    }
    Ok(link)
}

enum Target {
    Bank(daya::Payout),
    Atlas {
        handle: String,
        wallet: String,
        name: Option<String>,
    },
}

async fn target(state: &AppState, to: &ClaimTo) -> Result<Target, ApiError> {
    match to {
        ClaimTo::Bank {
            bank_code,
            account_number,
        } => match state.daya.payout_to(bank_code, account_number).await {
            Ok(payout) => Ok(Target::Bank(payout)),
            Err((StatusCode::NOT_FOUND, _)) => Err((
                StatusCode::NOT_FOUND,
                "No account with that number at this bank.".into(),
            )),
            Err(error) => Err(error),
        },
        ClaimTo::Atlas { handle } => state
            .social
            .link_recipient(handle)
            .await?
            .map(|(handle, wallet, name)| Target::Atlas {
                handle,
                wallet,
                name,
            })
            .ok_or((
                StatusCode::NOT_FOUND,
                "No Atlas account has that @handle.".into(),
            )),
    }
}

// The naira a gift shows on its page (micros, to the kobo) less what the bank gets.
fn shown_fee(amount_units: u128, ngn_rate: u128, get: u128) -> u128 {
    let shown = amount_units.saturating_mul(ngn_rate) / 1_000_000 / 10_000 * 10_000;
    shown.saturating_sub(get)
}
fn decimal(micros: u128) -> String {
    format!("{}.{:02}", micros / 1_000_000, micros % 1_000_000 / 10_000)
}

// What the bank gets for the gift alone at Daya's rate now, and Daya's fee: (naira, fee, rate).
async fn bank_amount(state: &AppState, link: &Link) -> Result<(u128, u128, u128), ApiError> {
    state
        .daya
        .payout_from(link.amount_units)
        .await?
        .ok_or_else(|| {
            conflict("This link is under the smallest bank payout. Claim it to an @handle instead.")
        })
}

// What reaches the bank's one-time address: the escrow's whole balance less Relay's fee, so the
// unspent claim reserve arrives too. The gift alone when Relay can't price it now.
fn arriving(gift: u128, held: u128, quote: Option<(u128, u128)>) -> u128 {
    match quote {
        Some((amount_in, amount_out)) if amount_in == held => amount_out.max(gift),
        _ => gift,
    }
}
// Only for pricing: Relay's fee for moving the escrow's balance doesn't depend on who gets it.
const QUOTE_RECIPIENT: &str = "0x000000000000000000000000000000000000dEaD";
async fn bank_quote(state: &AppState, link: &Link) -> Result<(u128, u128, u128), ApiError> {
    let held = state
        .markets
        .base
        .balance_of(engine_execution::swaps::uniswap::BASE_USDC, &link.escrow)
        .await
        .unwrap_or(0);
    let quote = if held > link.amount_units {
        tokio::time::timeout(
            std::time::Duration::from_secs(6),
            state
                .relay_link
                .base_to_base_all(&link.escrow, QUOTE_RECIPIENT, held),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .map(|q| (q.amount_in_units, q.amount_out_units))
    } else {
        None
    };
    let usdc = arriving(link.amount_units, held, quote);
    state.daya.payout_from(usdc).await?.ok_or_else(|| {
        conflict("This link is under the smallest bank payout. Claim it to an @handle instead.")
    })
}

// POST /v1/cashlinks/{id}/banks { secret } → { banks }
pub(super) async fn link_banks(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<SecretBody>,
) -> Result<Json<Value>, ApiError> {
    open_link(&state, &id, &body.secret).await?;
    Ok(Json(json!({"banks": *state.daya.banks().await?})))
}

// POST /v1/cashlinks/{id}/guess { secret, accountNumber } → { banks: [{ code, name, logo, accountName }] }
pub(super) async fn link_guess(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<LinkGuessBody>,
) -> Result<Json<Value>, ApiError> {
    open_link(&state, &id, &body.secret).await?;
    Ok(Json(
        json!({"banks": state.daya.guess_banks(&body.account_number).await?}),
    ))
}

// POST /v1/cashlinks/{id}/quote { secret, to } → who it goes to and what they get.
pub(super) async fn quote_to(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<ClaimToBody>,
) -> Result<Json<Value>, ApiError> {
    let link = open_link(&state, &id, &body.secret).await?;
    Ok(Json(match target(&state, &body.to).await? {
        Target::Bank(payout) => {
            if link.chain == "arc" {
                return Err(conflict(ARC_BANK));
            }
            let (get, fee, _) = bank_quote(&state, &link).await?;
            // The gift as the page shows it (to the cent), less what the bank gets: the two lines
            // add up to the gift, rate difference and all.
            let fee = if link.currency == "NGN" {
                let rate = app_balance::fx_rate("NGN").await?;
                shown_fee(link.amount_units, rate, get)
            } else {
                fee
            };
            json!({
                "to":{"type":"bank","name":payout.holder(),"bank":payout.bank(),"label":payout.label},
                "get":{"amount":decimal(get),"currency":"NGN"},
                "fee":{"amount":decimal(fee),"currency":"NGN"}
            })
        }
        Target::Atlas { handle, name, .. } => {
            let rate = app_balance::fx_rate(&link.currency).await?;
            json!({
                "to":{"type":"atlas","name":name,"handle":handle,"label":format!("@{handle}")},
                "get":{"amount":decimal(link.amount_units.saturating_mul(rate) / 1_000_000),
                    "currency":link.currency},
                "fee":null
            })
        }
    }))
}

// POST /v1/cashlinks/{id}/claim-to { secret, to } → { state: "processing", label }
pub(super) async fn claim_to(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<ClaimToBody>,
) -> Result<Json<Value>, ApiError> {
    let link = open_link(&state, &id, &body.secret).await?;
    let target = target(&state, &body.to).await?;
    let label = match &target {
        Target::Bank(payout) => payout.label.clone(),
        Target::Atlas { handle, .. } => format!("@{handle}"),
    };
    let claimer = match &target {
        Target::Bank(_) => format!("bank:{label}"),
        Target::Atlas { handle, .. } => format!("handle:{handle}"),
    };
    let reopen = |claiming: Link, why: String| {
        let state = state.clone();
        let link = link.clone();
        async move {
            eprintln!("link {}: claim stopped: {why}", link.escrow);
            let mut open = link;
            open.state = "open".into();
            let _ = state.links.transition(&claiming, &open).await;
        }
    };
    if link.chain == "arc" {
        let Target::Atlas { wallet, .. } = &target else {
            return Err(conflict(ARC_BANK));
        };
        if app_balance::arc_cash(&link.escrow).await? == 0 {
            return Err(conflict(
                "The money for this link is still on its way. Try again in a minute.",
            ));
        }
        let mut claiming = link.clone();
        claiming.state = "claiming".into();
        claiming.claim_started_ms = now_ms();
        claiming.request_id = None;
        claiming.claimer = Some(claimer);
        claiming.settled = false;
        if !state.links.transition(&link, &claiming).await? {
            return Err(conflict("This link is already being claimed."));
        }
        let (status, paid) = bridge(
            &state,
            "/internal/escrow/arc-payout",
            &json!({"secret":body.secret,"to":wallet,"minimum":link.amount_units.to_string()}),
        )
        .await?;
        let signed = (
            paid["to"].as_str(),
            paid["raw"].as_str(),
            paid["hash"].as_str(),
        );
        let (Some(to), Some(raw), Some(hash)) = signed else {
            reopen(claiming, format!("arc payout refused: {}", paid["error"])).await;
            return Err(if status == StatusCode::CONFLICT {
                conflict(
                    "Claiming costs too much right now. Your gift hasn't moved; try again later.",
                )
            } else {
                (StatusCode::FORBIDDEN, WRONG_SECRET.into())
            });
        };
        if !status.is_success()
            || !to.eq_ignore_ascii_case(wallet)
            || hash.len() != 66
            || !raw.starts_with("0x")
        {
            reopen(claiming, "arc payout malformed".into()).await;
            return Err((StatusCode::FORBIDDEN, WRONG_SECRET.into()));
        }
        let mut sent = claiming.clone();
        sent.request_id = Some(hash.to_string());
        if !state.links.transition(&claiming, &sent).await? {
            return Err(conflict("This link is already being claimed."));
        }
        if let Err((_, error)) = markets::arc_broadcast(raw).await {
            eprintln!("link {}: arc claim send unresolved: {error}", link.escrow);
        } else {
            let mut done = sent.clone();
            done.state = "claimed".into();
            state.links.transition(&sent, &done).await?;
        }
        return Ok(Json(json!({"state":"processing","label":label})));
    }
    let held = state
        .markets
        .base
        .balance_of(engine_execution::swaps::uniswap::BASE_USDC, &link.escrow)
        .await
        .map_err(internal)?;
    if held == 0 {
        return Err(conflict(
            "The money for this link is still on its way. Try again in a minute.",
        ));
    }
    // A bank: Daya's one-time address, opened for the sender's Daya customer at the rate now.
    let (to, bank) = match target {
        Target::Atlas { wallet, .. } => (wallet, None),
        Target::Bank(payout) => {
            let (_, _, rate) = bank_amount(&state, &link).await?;
            let (status, contact) = bridge(
                &state,
                "/internal/user/contact",
                &json!({"userId": link.owner}),
            )
            .await?;
            if !status.is_success() {
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Bank claims aren't available right now. Try again shortly.".into(),
                ));
            }
            let sender = app_balance::VerifiedWallets {
                user_id: link.owner.clone(),
                evm_wallet: None,
                solana_wallet: None,
                email: contact["email"].as_str().map(str::to_string),
                name: contact["name"].as_str().map(str::to_string),
            };
            let (bank_code, account_number) = match &body.to {
                ClaimTo::Bank {
                    bank_code,
                    account_number,
                } => (bank_code.as_str(), account_number.as_str()),
                ClaimTo::Atlas { .. } => ("", ""),
            };
            let key = Sha256::digest(format!("{}:{bank_code}:{account_number}", link.escrow));
            let key = format!(
                "atlas-link-{}",
                key.iter()
                    .take(16)
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            );
            let (account, address, expires) = state
                .daya
                .open_payout(&sender, &payout.shown_at(rate), "BASE", &key)
                .await?;
            (address, Some((account, expires)))
        }
    };
    let quote = tokio::time::timeout(
        std::time::Duration::from_secs(6),
        state.relay_link.base_to_base_all(&link.escrow, &to, held),
    )
    .await
    .ok()
    .and_then(Result::ok);
    let payout = cheapest_payout(link.amount_units, held, quote, None)?;
    let mut claiming = link.clone();
    claiming.state = "claiming".into();
    claiming.claim_started_ms = now_ms();
    claiming.request_id = Some(payout.request_id.clone());
    claiming.claimer = Some(claimer);
    claiming.settled = false;
    if !state.links.transition(&link, &claiming).await? {
        return Err(conflict("This link is already being claimed."));
    }
    // Daya's updates must reach the sender's records before any money moves to its address.
    if let Some((account, expires)) = &bank {
        if let Err(error) = state
            .daya
            .record_payout(
                &link.owner,
                account,
                &format!("cashlink-{}", link.escrow),
                payout.amount_out_units,
                *expires,
            )
            .await
        {
            reopen(claiming, format!("payout not recorded: {}", error.1)).await;
            return Err(error);
        }
    }
    let (status, signed) = bridge(
        &state,
        "/internal/escrow/sign",
        &json!({"secret":body.secret,"typedData":payout.typed_data}),
    )
    .await?;
    let signature = signed["signature"]
        .as_str()
        .filter(|s| status.is_success() && s.len() == 132 && s.starts_with("0x"));
    let Some(signature) = signature else {
        reopen(claiming, format!("not signed: {}", signed["error"])).await;
        return Err((StatusCode::FORBIDDEN, WRONG_SECRET.into()));
    };
    if let Err(error) = state
        .relay_link
        .submit(&payout.request_id, &payout.api, signature)
        .await
    {
        // Relay may have taken it before the connection broke: its request stays the record.
        eprintln!(
            "link {}: payout acknowledgement unavailable: {error}",
            link.escrow
        );
        return Ok(Json(json!({"state":"processing","label":label})));
    }
    let mut done = claiming.clone();
    done.state = "claimed".into();
    state.links.transition(&claiming, &done).await?;
    Ok(Json(json!({"state":"processing","label":label})))
}

// A link claimed from the page (to a bank or an @handle) has no signed-in claimer to ask after it:
// reading the link checks its payout, so the page sees it land (or reopen if it failed).
async fn follow_page_claim(state: &AppState, link: Link) -> Link {
    let page_claim = link
        .claimer
        .as_deref()
        .is_some_and(|c| c.starts_with("bank:") || c.starts_with("handle:"));
    let Some(request) = link
        .request_id
        .clone()
        .filter(|_| page_claim && !link.settled)
    else {
        return link;
    };
    if link.state != "claimed" && link.state != "claiming" {
        return link;
    }
    let landed = if link.chain == "arc" {
        markets::arc_tx_landed(&request).await.ok().flatten()
    } else {
        match state.relay_link.state(&request).await {
            Ok(engine_execution::layerswap::SwapState::Completed) => Some(true),
            Ok(engine_execution::layerswap::SwapState::Failed(_)) => Some(false),
            _ => None,
        }
    };
    let mut next = link.clone();
    match landed {
        Some(true) => {
            next.state = "claimed".into();
            next.settled = true;
        }
        Some(false) => {
            next.state = "open".into();
            next.request_id = None;
            next.claimer = None;
        }
        None => return link,
    }
    match state.links.transition(&link, &next).await {
        Ok(true) => next,
        _ => link,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(state: &str, expires_ms: u64) -> Link {
        Link {
            escrow: "0x1111111111111111111111111111111111111111".into(),
            owner: "did:privy:sender".into(),
            sender_name: Some("Ade".into()),
            sender_handle: Some("ade".into()),
            amount_units: 5_000_000,
            currency: "NGN".into(),
            message: None,
            state: state.into(),
            created_ms: 0,
            expires_ms,
            claim_started_ms: 0,
            request_id: None,
            claimer: None,
            settled: false,
            chain: String::new(),
        }
    }

    fn payout(input: u128, output: u128, id: &str) -> engine_execution::relay_link::GaslessMove {
        engine_execution::relay_link::GaslessMove {
            request_id: id.into(),
            amount_in_units: input,
            amount_out_units: output,
            typed_data: Value::Null,
            api: "swap".into(),
        }
    }

    #[test]
    fn new_solana_account_cost_cannot_reduce_the_gift() {
        let held = 1_060_000;
        let base = payout(held, 1_034_000, "base");
        let first_solana = payout(held, 824_500, "solana-account-setup");
        let chosen = cheapest_payout(1_000_000, held, Some(base), Some(first_solana)).unwrap();
        assert_eq!(chosen.request_id, "base");
        assert_eq!(chosen.amount_out_units, 1_034_000);
        // Even the generic Relay fee ceiling is not permission to eat principal.
        assert!(
            cheapest_payout(1_000_000, held, None, Some(payout(held, 824_500, "solana"))).is_err()
        );
    }

    #[test]
    fn a_claim_lands_in_spendable_and_pins_the_escrow_spend() {
        let held = 1_060_000;
        // Received money goes to Spendable even when Trading would get a few cents more.
        let chosen = cheapest_payout(
            1_000_000,
            held,
            Some(payout(held, 1_035_000, "base")),
            Some(payout(held, 1_039_000, "solana-existing-account")),
        )
        .unwrap();
        assert_eq!(chosen.request_id, "base");
        assert!(chosen.amount_out_units > 1_000_000);
        // Base can't keep the gift whole: Solana does.
        let chosen = cheapest_payout(
            1_000_000,
            held,
            Some(payout(held, 990_000, "base-too-dear")),
            Some(payout(held, 1_039_000, "solana-existing-account")),
        )
        .unwrap();
        assert_eq!(chosen.request_id, "solana-existing-account");
        assert!(cheapest_payout(
            1_000_000,
            held,
            Some(payout(held + 1, 1_060_000, "wrong-spend")),
            None
        )
        .is_err());
        assert!(cheapest_payout(1_000_000, held, None, None).is_err());
        assert!(cheapest_payout(1_000_000, held, Some(payout(held, 0, "empty")), None).is_err());
    }

    #[test]
    fn same_guaranteed_payout_stays_on_base_and_sender_can_recover_partial_funding() {
        let chosen = cheapest_payout(
            1_000_000,
            1_060_000,
            Some(payout(1_060_000, 1_030_000, "base")),
            Some(payout(1_060_000, 1_030_000, "solana")),
        )
        .unwrap();
        assert_eq!(chosen.request_id, "base");
        // A sender reclaim is allowed even if only part of the original gift arrived.
        assert!(cheapest_payout(0, 40_000, Some(payout(40_000, 15_000, "recover")), None).is_ok());
    }

    #[test]
    fn the_claim_reserve_follows_relay_within_bounds() {
        // Relay's usual ≈2.4 cents carries ≈3.6; never under a cent or over the cap.
        assert_eq!(claim_reserve(23_738), 35_607);
        assert_eq!(claim_reserve(2_000), CLAIM_FEE_FLOOR_UNITS);
        assert_eq!(claim_reserve(90_000), CLAIM_FEE_UNITS);
        // A quote with no fee in it is not a price: carry the cap.
        assert_eq!(claim_reserve(0), CLAIM_FEE_UNITS);
    }

    #[test]
    fn a_page_claim_names_a_bank_or_a_handle() {
        let bank: ClaimToBody = serde_json::from_str(
            r#"{"secret":"0x1","to":{"type":"bank","bankCode":"999992","accountNumber":"9033935622"}}"#,
        )
        .unwrap();
        assert!(
            matches!(bank.to, ClaimTo::Bank { ref account_number, .. } if account_number == "9033935622")
        );
        let atlas: ClaimToBody =
            serde_json::from_str(r#"{"secret":"0x1","to":{"type":"atlas","handle":"@ade"}}"#)
                .unwrap();
        assert!(matches!(atlas.to, ClaimTo::Atlas { ref handle } if handle == "@ade"));
        assert!(
            serde_json::from_str::<ClaimToBody>(r#"{"secret":"0x1","to":{"type":"card"}}"#)
                .is_err()
        );
        assert_eq!(decimal(70_138_490_000), "70138.49");
        assert_eq!(decimal(5_000_000), "5.00");
    }

    #[test]
    fn a_link_answers_a_limited_number_of_lookups() {
        let escrow = "0x2222222222222222222222222222222222222222";
        for _ in 0..LOOKUPS_PER_WINDOW {
            assert!(count_lookup(escrow).is_ok());
        }
        assert_eq!(
            count_lookup(escrow).unwrap_err().0,
            StatusCode::TOO_MANY_REQUESTS
        );
        // Another link has its own count.
        assert!(count_lookup("0x3333333333333333333333333333333333333333").is_ok());
    }

    #[test]
    fn link_ids_are_escrow_addresses() {
        assert_eq!(
            escrow_id("0xAbCdEf0123456789abcdef0123456789ABCDEF01").as_deref(),
            Some("0xabcdef0123456789abcdef0123456789abcdef01")
        );
        assert_eq!(
            escrow_id("abcdef0123456789abcdef0123456789abcdef01").as_deref(),
            Some("0xabcdef0123456789abcdef0123456789abcdef01")
        );
        assert_eq!(escrow_id("0x12"), None);
        assert_eq!(escrow_id("not-a-link"), None);
    }

    #[test]
    fn the_claim_page_sees_one_simple_state() {
        assert_eq!(public_state(&link("open", 10), 5), "open");
        assert_eq!(public_state(&link("open", 10), 10), "expired");
        assert_eq!(public_state(&link("claiming", 10), 5), "processing");
        assert_eq!(public_state(&link("claimed", 10), 50), "processing");
        let mut done = link("claimed", 10);
        done.settled = true;
        assert_eq!(public_state(&done, 50), "claimed");
        assert_eq!(public_state(&link("cancelled", 10), 5), "cancelled");
    }

    #[test]
    fn a_bank_claims_lines_add_up_to_the_gift() {
        // ₦199.99 shown at ₦1,500/$; the bank gets ₦179.04: the fee line is the rest.
        let units = 133_327; // $0.133327 → ₦199.99 shown
        let fee = shown_fee(units, 1_500_000_000, 179_040_000);
        assert_eq!(decimal(fee), "20.95");
        assert_eq!(decimal(179_040_000 + fee), "199.99");
        assert_eq!(shown_fee(units, 1_500_000_000, 250_000_000), 0);
    }

    #[test]
    fn a_bank_quote_counts_the_unspent_reserve() {
        // The link that paid ₦197.85: a $0.134943 gift, and what Relay delivers from the escrow.
        assert_eq!(
            arriving(134_943, 194_943, Some((194_943, 146_796))),
            146_796
        );
        // Relay priced a different balance, or not at all: the gift, never less.
        assert_eq!(
            arriving(134_943, 194_943, Some((150_000, 146_796))),
            134_943
        );
        assert_eq!(arriving(134_943, 194_943, None), 134_943);
        assert_eq!(
            arriving(134_943, 194_943, Some((194_943, 120_000))),
            134_943
        );
    }

    #[tokio::test]
    async fn an_older_receipt_finds_the_link_it_made() {
        let store = LinkStore {
            postgres: None,
            memory: Arc::new(Mutex::new(HashMap::new())),
        };
        let mut first = link("open", u64::MAX);
        first.created_ms = 1_000_000;
        let mut second = link("open", u64::MAX);
        second.escrow = "0x00000000000000000000000000000000000000b2".into();
        second.created_ms = 1_000_000 + 10 * 60 * 1000;
        store.insert(&first).await.unwrap();
        store.insert(&second).await.unwrap();
        let near = |at| store.nearest(&first.owner, at);
        assert_eq!(
            near(1_000_000 + 60_000).await.unwrap(),
            Some(first.escrow.clone())
        );
        assert_eq!(
            near(second.created_ms + 1).await.unwrap(),
            Some(second.escrow.clone())
        );
        // Too far from any link, someone else's, or a receipt with no time: none.
        assert_eq!(
            near(second.created_ms + 16 * 60 * 1000).await.unwrap(),
            None
        );
        assert_eq!(
            store.nearest("did:privy:other", 1_000_000).await.unwrap(),
            None
        );
        assert_eq!(near(0).await.unwrap(), None);
    }

    #[tokio::test]
    async fn only_one_claim_moves_a_link() {
        let store = LinkStore {
            postgres: None,
            memory: Arc::new(Mutex::new(HashMap::new())),
        };
        let open = link("open", u64::MAX);
        assert!(store.insert(&open).await.unwrap());
        assert!(!store.insert(&open).await.unwrap());
        // New short invitations and old full-address links resolve the same funded escrow.
        assert_eq!(short_code(&open.escrow), "qKMtQ_AlrWjl");
        assert_eq!(
            store.get(&short_code(&open.escrow)).await.unwrap(),
            Some(open.clone())
        );
        assert_eq!(
            store
                .get(&open.escrow.to_uppercase().replacen("0X", "0x", 1))
                .await
                .unwrap(),
            Some(open.clone())
        );
        let mut claiming = open.clone();
        claiming.state = "claiming".into();
        assert!(store.transition(&open, &claiming).await.unwrap());
        assert!(!store.transition(&open, &claiming).await.unwrap());
        let back: Link = serde_json::from_str(&serde_json::to_string(&claiming).unwrap()).unwrap();
        assert_eq!(store.get(&open.escrow).await.unwrap(), Some(back));
    }
}
