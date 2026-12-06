//! The two balances behind the one on Home. Spendable is USDC in the user's Base wallet: what they
//! send, cash out and save. Trading is USDC in their Solana wallet: what trades, perps margin and
//! predictions are paid from. Moving between them is the user's own cash going from one of their
//! wallets to the other through Relay, a few cents and a few seconds, one confirm.
use super::*;
use engine_execution::swaps::uniswap::BASE_USDC;
use serde_json::{json, Value};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static NEXT_MOVE_ID: AtomicU64 = AtomicU64::new(1);

// Apps that know about Spendable and Trading say so on every request. An older app has no way to
// move money between them, so its money actions get an update message instead of a shortage it
// couldn't fix (the same way the payment PIN was rolled out).
pub(super) const CLIENT_HEADER: &str = "x-atlas-balances";
const UPDATE_FOR_BALANCES: &str = "Update Atlas to keep trading and sending.";

// Whether a quote request pays from Spendable or Trading: buying, sending, opening a position,
// saving and withdrawing to a wallet. Selling, prediction sales and claims, and taking savings out
// bring money in, so they work the same for every app, as do adding money, moves and closes.
fn pays_from_a_balance(path: &str, body: &Value) -> bool {
    match path {
        "/v1/sends/quote" | "/v1/perps/quotes" | "/v1/withdrawals/quote" | "/v1/payouts/quote" => {
            true
        }
        "/v1/quotes" | "/v1/predictions/quotes" => body["side"] == "buy",
        "/v1/earn/quotes" => body["action"] == "deposit",
        _ => false,
    }
}

fn gated_path(path: &str) -> bool {
    pays_from_a_balance(path, &json!({"side":"buy","action":"deposit"}))
}

pub(super) async fn client_gate(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<axum::response::Response, ApiError> {
    let knows = request
        .headers()
        .get(CLIENT_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().parse::<u32>().is_ok_and(|n| n >= 1));
    let path = request.uri().path().to_owned();
    if knows || request.method() != axum::http::Method::POST || !gated_path(&path) {
        return Ok(next.run(request).await);
    }
    // Read the request to see what it does, then hand it on unchanged.
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, 64 * 1024)
        .await
        .map_err(|_| bad("request too large"))?;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if pays_from_a_balance(&path, &value) {
        return Err((StatusCode::CONFLICT, UPDATE_FOR_BALANCES.into()));
    }
    Ok(next
        .run(axum::extract::Request::from_parts(
            parts,
            axum::body::Body::from(bytes),
        ))
        .await)
}
const QUOTE_MS: u64 = 30_000;
// A cent of room under everything in the balance, so a Max move's next quote still fits.
const ROUNDING_UNITS: u128 = 10_000;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Direction {
    ToTrading,
    ToSpendable,
    // Cash on Arc into Spendable, over CCTP.
    FromArc,
    // Everything held on Celo into Spendable, through a Relay deposit address.
    FromCelo,
}

impl Direction {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "to_trading" => Some(Self::ToTrading),
            "to_spendable" => Some(Self::ToSpendable),
            "from_arc" => Some(Self::FromArc),
            "from_celo" => Some(Self::FromCelo),
            _ => None,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::ToTrading => "to_trading",
            Self::ToSpendable => "to_spendable",
            Self::FromArc => "from_arc",
            Self::FromCelo => "from_celo",
        }
    }
    fn labels(self) -> (&'static str, &'static str) {
        match self {
            Self::ToTrading => ("Spendable balance", "Trading balance"),
            Self::ToSpendable => ("Trading balance", "Spendable balance"),
            Self::FromArc => ("Cash on Arc", "Spendable balance"),
            Self::FromCelo => ("Money on Celo", "Spendable balance"),
        }
    }
    fn eta(self) -> &'static str {
        match self {
            Self::FromArc | Self::FromCelo => "Under a minute",
            _ => "A few seconds",
        }
    }
}

#[derive(Clone)]
struct MoveQuote {
    owner: String,
    evm: String,
    solana: String,
    direction: Direction,
    currency: String,
    rate: u128,
    // What arrives in the other balance, and what leaves on top of it (Relay, any SOL top-up).
    land: u128,
    fee: u128,
    // Spendable → Trading: the exact gasless move they reviewed.
    gasless: Option<engine_execution::relay_link::GaslessMove>,
    // Arc → Spendable: Circle's part of `fee`, burned on top (the rest is Arc gas).
    cctp_fee: u128,
    // Celo → Spendable: each coin's part, and the deposit address they all pay.
    celo: Option<(Vec<celo::Leg>, String)>,
    expires: u64,
    plan: Option<Value>,
    preparation: Arc<tokio::sync::Mutex<()>>,
}

static QUOTES: std::sync::LazyLock<Mutex<HashMap<String, MoveQuote>>> =
    std::sync::LazyLock::new(Default::default);

#[derive(Deserialize)]
pub(super) struct MoveRequest {
    direction: String,
    amount: markets::Money,
    // Everything in the balance it leaves; `amount` is then only what it's worth.
    #[serde(default)]
    all: bool,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
fn bad(message: &str) -> ApiError {
    (StatusCode::BAD_REQUEST, message.into())
}
fn conflict(message: impl Into<String>) -> ApiError {
    (StatusCode::CONFLICT, message.into())
}
fn internal(error: impl std::fmt::Display) -> ApiError {
    (StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}
fn not_moving() -> ApiError {
    markets::unavailable("Couldn't move your cash right now; try again shortly")
}
fn money(units: u128, currency: &str, rate: u128) -> Value {
    json!({"amount":markets::format_units(units.saturating_mul(rate) / 1_000_000, 6),"currency":currency})
}

// The user's own two wallets, as the server knows them. A move never goes anywhere else.
fn wallets(user: &app_balance::VerifiedWallets) -> Result<(String, String), ApiError> {
    let evm = user
        .evm_wallet
        .clone()
        .filter(|w| markets::looks_like_evm_address(w))
        .ok_or_else(|| conflict("Your wallet isn't ready yet. Try again in a moment."))?;
    let solana = user
        .solana_wallet
        .clone()
        .filter(|w| markets::looks_like_mint(w))
        .ok_or_else(|| conflict("Your wallet isn't ready yet. Try again in a moment."))?;
    Ok((evm, solana))
}

// Moving everything out of Trading: what can land once Relay's fee and any SOL top-up come out of
// it. Relay's Solana fee is a few cents and barely moves with the amount, so one more quote settles it.
async fn all_from_trading(
    state: &AppState,
    solana: &str,
    evm: &str,
    cash: u128,
) -> Result<(u128, u128), ApiError> {
    let mut land = cash;
    for _ in 0..3 {
        let (fee, topup) = markets::move_to_spendable_cost(state, solana, evm, land).await?;
        let cost = markets::fee_room(fee).saturating_add(topup);
        if land.saturating_add(cost) <= cash {
            return Ok((land, cost));
        }
        land = cash.saturating_sub(cost).saturating_sub(ROUNDING_UNITS);
        if land == 0 {
            break;
        }
    }
    Err(conflict(
        "There isn't enough in your trading balance to cover the move's fee.",
    ))
}

// POST /v1/moves/quote {direction: to_trading|to_spendable, amount, all?} → what arrives, the fee on
// top, and the total that leaves.
pub(super) async fn quote(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<MoveRequest>,
) -> Result<Json<Value>, ApiError> {
    let user = app_balance::verified_wallets(&state, &headers).await?;
    let direction = Direction::parse(&req.direction)
        .ok_or_else(|| bad("direction must be to_trading, to_spendable, from_arc or from_celo"))?;
    let (evm, solana) = wallets(&user)?;
    let currency = req.amount.currency.clone();
    markets::checked_currency(&currency)?;
    let rate = app_balance::fx_rate(&currency).await?;
    let typed = markets::parse_micros(&req.amount.amount)?
        .checked_mul(1_000_000)
        .ok_or_else(|| bad("amount too large"))?
        / rate;
    let mut cctp_fee = 0;
    let mut celo_move = None;
    let (land, fee, gasless, available) = match direction {
        Direction::ToTrading => {
            let cash = state
                .markets
                .base
                .balance_of(BASE_USDC, &evm)
                .await
                .map_err(markets::unavailable)?;
            let moved = if req.all {
                if cash == 0 {
                    return Err(conflict(
                        "Your spendable balance is empty. Add money first.",
                    ));
                }
                state
                    .relay_link
                    .base_to_solana_all(&evm, &solana, cash)
                    .await
            } else {
                markets::check_limits(typed, &currency, rate)?;
                state.relay_link.base_to_solana(&evm, &solana, typed).await
            }
            .map_err(|error| {
                eprintln!("move to trading: Relay didn't quote ({error})");
                not_moving()
            })?;
            if moved.amount_in_units > cash {
                return Err(conflict("Too much with the fee. Tap Max."));
            }
            let land = moved.amount_out_units;
            let fee = moved.amount_in_units.saturating_sub(land);
            (land, fee, Some(moved), cash)
        }
        Direction::ToSpendable => {
            let cash = markets::solana_cash(&state, &solana).await;
            let (land, fee) = if req.all {
                if cash == 0 {
                    return Err(conflict("Your trading balance is empty."));
                }
                all_from_trading(&state, &solana, &evm, cash).await?
            } else {
                markets::check_limits(typed, &currency, rate)?;
                let (fee, topup) =
                    markets::move_to_spendable_cost(&state, &solana, &evm, typed).await?;
                (typed, markets::fee_room(fee).saturating_add(topup))
            };
            if land.saturating_add(fee) > cash {
                return Err(conflict("Too much with the fee. Tap Max."));
            }
            (land, fee, None, cash)
        }
        Direction::FromArc => {
            let cash = app_balance::arc_cash(&evm).await?;
            if cash == 0 {
                return Err(conflict("There's no cash on Arc."));
            }
            let want = if req.all {
                cash
            } else {
                markets::check_limits(typed, &currency, rate)?;
                typed
            };
            let (circle, gas) = markets::arc_move_cost(want).await?;
            let land = if req.all {
                cash.saturating_sub(circle + gas + ROUNDING_UNITS)
            } else {
                want
            };
            if land.saturating_add(circle + gas) > cash {
                return Err(conflict("Too much with the fee. Tap Max."));
            }
            cctp_fee = circle;
            (land, circle + gas, None, cash)
        }
        // Always everything held there: each coin's gas comes out of the coin itself.
        Direction::FromCelo => {
            let (legs, usdc, held, _) = celo::plan(&evm).await?;
            let deposit = state
                .relay_link
                .deposit_address(
                    engine_execution::celo::CHAIN_ID,
                    engine_execution::mento::CELO_USDC,
                    &evm,
                    usdc,
                )
                .await
                .map_err(|error| {
                    eprintln!("move from celo: Relay didn't quote ({error})");
                    not_moving()
                })?;
            let land = deposit.minimum_out;
            celo_move = Some((legs, deposit.address));
            (land, held.saturating_sub(land), None, held)
        }
    };
    if land == 0 {
        return Err(conflict("That's too small to move."));
    }
    let quote_id = format!(
        "move-{:x}-{:x}",
        now(),
        NEXT_MOVE_ID.fetch_add(1, Ordering::Relaxed)
    );
    let expires = now() + QUOTE_MS;
    let mut quotes = QUOTES.lock().map_err(internal)?;
    quotes.retain(|_, q| q.expires + 10 * 60_000 > now());
    quotes.insert(
        quote_id.clone(),
        MoveQuote {
            owner: user.user_id,
            evm,
            solana,
            direction,
            currency: currency.clone(),
            rate,
            land,
            fee,
            gasless,
            cctp_fee,
            celo: celo_move,
            expires,
            plan: None,
            preparation: Arc::new(tokio::sync::Mutex::new(())),
        },
    );
    let (from, to) = direction.labels();
    Ok(Json(json!({
        "quoteId":quote_id,"direction":direction.name(),"from":from,"to":to,
        "receive":money(land,&currency,rate),"fee":money(fee,&currency,rate),
        "send":money(land + fee,&currency,rate),"available":money(available,&currency,rate),
        "eta":direction.eta(),"expiresAtUnixMs":expires
    })))
}

// POST /v1/moves/quotes/{id}/execute → the plan for the move they reviewed (PIN-gated, like every
// /execute). A repeat returns the same plan.
pub(super) async fn execute(
    State(state): State<AppState>,
    Path(quote_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let user = app_balance::verified_wallets(&state, &headers).await?;
    let quote = QUOTES
        .lock()
        .map_err(internal)?
        .get(&quote_id)
        .cloned()
        .ok_or((StatusCode::NOT_FOUND, "move quote not found".into()))?;
    if quote.owner != user.user_id {
        return Err((
            StatusCode::FORBIDDEN,
            "move quote belongs to another user".into(),
        ));
    }
    let _preparing = quote.preparation.lock().await;
    // Asked twice at once: the first plan stands.
    if let Some(plan) = QUOTES
        .lock()
        .map_err(internal)?
        .get(&quote_id)
        .and_then(|q| q.plan.clone())
    {
        return Ok(Json(plan));
    }
    if quote.expires < now() {
        return Err(conflict("This quote expired. Check the new amount."));
    }
    if wallets(&user)? != (quote.evm.clone(), quote.solana.clone()) {
        return Err(conflict("Your wallet changed. Check a fresh quote."));
    }
    let (rate, currency) = (quote.rate, quote.currency.as_str());
    let (intent_id, transactions, fee) = match quote.direction {
        Direction::ToTrading => {
            let moved = quote.gasless.clone().ok_or_else(not_moving)?;
            let (intent_id, steps) = markets::plan_relay_move(
                &state,
                user.user_id.clone(),
                quote.solana.clone(),
                "solana",
                moved,
            )
            .await?;
            (intent_id, steps, quote.fee)
        }
        Direction::ToSpendable => {
            // Never more than the fee they reviewed (it has room for Relay's price moving a hair).
            // The confirmation and receipt show the exact fee that leaves.
            markets::plan_move_to_spendable(
                &state,
                user.user_id.clone(),
                quote.solana.clone(),
                &quote.evm,
                quote.land,
                quote.fee,
            )
            .await?
        }
        Direction::FromArc => {
            let (intent_id, steps) = markets::plan_arc_move(
                &state,
                user.user_id.clone(),
                quote.evm.clone(),
                quote.land,
                quote.cctp_fee,
            )
            .await?;
            (intent_id, steps, quote.fee)
        }
        Direction::FromCelo => {
            let (legs, deposit) = quote.celo.clone().ok_or_else(not_moving)?;
            let steps = celo::steps(&legs, &deposit, now() / 1000);
            let (intent_id, steps) = markets::plan_celo_move(
                &state,
                user.user_id.clone(),
                quote.evm.clone(),
                &deposit,
                legs.len(),
                steps,
            )
            .await?;
            (intent_id, steps, quote.fee)
        }
    };
    let (from, to) = quote.direction.labels();
    let summary = vec![
        json!({"label":"You move","value":markets::say_money(quote.land + fee, currency, rate)}),
        json!({"label":"From","value":from}),
        json!({"label":"Into","value":to}),
        json!({"label":"Arrives","value":markets::say_money(quote.land, currency, rate)}),
        json!({"label":"Fee","value":markets::say_money(fee, currency, rate)}),
        json!({"label":"Time","value":quote.direction.eta()}),
    ];
    let plan = json!({"intentId":intent_id,"kind":"move","summary":summary,
        "transactions":transactions,"expiresAtUnixMs":now() + 120_000});
    let mut receipt = transactions::Receipt::plan(&user.user_id, &plan);
    receipt.kind = format!("move_{}", quote.direction.name());
    receipt.title = transactions::title(&receipt.kind, "");
    receipt.set_usdc(quote.land + fee);
    state.history.put(&receipt).await?;
    if let Some(stored) = QUOTES.lock().map_err(internal)?.get_mut(&quote_id) {
        stored.plan = Some(plan.clone());
    }
    Ok(Json(plan))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_actions_that_pay_from_a_balance_need_an_app_that_knows_both() {
        let buy = json!({"side":"buy"});
        let sell = json!({"side":"sell"});
        assert!(pays_from_a_balance("/v1/quotes", &buy));
        assert!(!pays_from_a_balance("/v1/quotes", &sell));
        assert!(pays_from_a_balance("/v1/predictions/quotes", &buy));
        for side in ["sell", "redeem", "withdraw"] {
            assert!(!pays_from_a_balance(
                "/v1/predictions/quotes",
                &json!({ "side": side })
            ));
        }
        assert!(pays_from_a_balance(
            "/v1/earn/quotes",
            &json!({"action":"deposit"})
        ));
        assert!(!pays_from_a_balance(
            "/v1/earn/quotes",
            &json!({"action":"withdraw"})
        ));
        for path in [
            "/v1/sends/quote",
            "/v1/perps/quotes",
            "/v1/withdrawals/quote",
        ] {
            assert!(pays_from_a_balance(path, &Value::Null), "{path}");
        }
        for path in [
            "/v1/moves/quote",
            "/v1/onramp/bank/quote",
            "/v1/deposit/quote",
            "/v1/quotes/q-1/execute",
            "/v1/perps/positions/p-1/close-quote",
        ] {
            assert!(!gated_path(path), "{path}");
        }
    }

    #[test]
    fn directions_round_trip_and_name_both_balances() {
        for d in [
            Direction::ToTrading,
            Direction::ToSpendable,
            Direction::FromArc,
            Direction::FromCelo,
        ] {
            assert_eq!(Direction::parse(d.name()), Some(d));
        }
        assert_eq!(Direction::parse("to_someone_else"), None);
        assert_eq!(
            Direction::ToTrading.labels(),
            ("Spendable balance", "Trading balance")
        );
        assert_eq!(
            Direction::ToSpendable.labels(),
            ("Trading balance", "Spendable balance")
        );
    }

    #[test]
    fn money_is_in_the_users_currency() {
        // $1.50 at ₦1,500 per dollar.
        assert_eq!(
            money(1_500_000, "NGN", 1_500_000_000),
            json!({"amount":"2250","currency":"NGN"})
        );
    }
}
