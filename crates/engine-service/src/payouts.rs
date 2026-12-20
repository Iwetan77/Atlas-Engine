//! Pay out: Nigeria to a bank (Daya, in social.rs); other countries in their own stablecoin on Celo,
//! or in USDT there for wallets that hold dollars (MiniPay and others).
//!
//! A payout abroad is one gasless authorization from Spendable. Relay carries the USDC to Celo, and
//! its receiver there swaps it through Mento straight into the recipient's wallet. The fee is
//! Relay's and comes from the user's cash; Atlas pays nothing. Mento's rates stop on weekends, so
//! quotes then say when it opens again.
use super::*;
use engine_execution::mento::{self, Coin, MentoClient, MentoError};
use engine_execution::swaps::uniswap::BASE_USDC;
use serde_json::{json, Value};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

const QUOTE_ID: &str = "payout-";
const QUOTE_MS: u64 = 30_000;
// How long the swap on Celo may wait for Relay to deliver.
const SWAP_WINDOW_SECS: u64 = 30 * 60;

/// Where Pay out goes: Nigeria to a bank, the rest to a wallet in their own currency.
struct Country {
    code: &'static str,
    name: &'static str,
    currency: &'static str,
}

const COUNTRIES: &[Country] = &[
    Country {
        code: "NG",
        name: "Nigeria",
        currency: "NGN",
    },
    Country {
        code: "KE",
        name: "Kenya",
        currency: "KES",
    },
    Country {
        code: "GH",
        name: "Ghana",
        currency: "GHS",
    },
    Country {
        code: "ZA",
        name: "South Africa",
        currency: "ZAR",
    },
    Country {
        code: "CI",
        name: "Côte d'Ivoire",
        currency: "XOF",
    },
    Country {
        code: "SN",
        name: "Senegal",
        currency: "XOF",
    },
    Country {
        code: "BJ",
        name: "Benin",
        currency: "XOF",
    },
    Country {
        code: "TG",
        name: "Togo",
        currency: "XOF",
    },
    Country {
        code: "BF",
        name: "Burkina Faso",
        currency: "XOF",
    },
    Country {
        code: "ML",
        name: "Mali",
        currency: "XOF",
    },
    Country {
        code: "NE",
        name: "Niger",
        currency: "XOF",
    },
    Country {
        code: "GW",
        name: "Guinea-Bissau",
        currency: "XOF",
    },
    Country {
        code: "PH",
        name: "Philippines",
        currency: "PHP",
    },
    Country {
        code: "BR",
        name: "Brazil",
        currency: "BRL",
    },
    Country {
        code: "CA",
        name: "Canada",
        currency: "CAD",
    },
    Country {
        code: "AU",
        name: "Australia",
        currency: "AUD",
    },
    Country {
        code: "AT",
        name: "Austria",
        currency: "EUR",
    },
    Country {
        code: "BE",
        name: "Belgium",
        currency: "EUR",
    },
    Country {
        code: "BG",
        name: "Bulgaria",
        currency: "EUR",
    },
    Country {
        code: "HR",
        name: "Croatia",
        currency: "EUR",
    },
    Country {
        code: "CY",
        name: "Cyprus",
        currency: "EUR",
    },
    Country {
        code: "EE",
        name: "Estonia",
        currency: "EUR",
    },
    Country {
        code: "FI",
        name: "Finland",
        currency: "EUR",
    },
    Country {
        code: "FR",
        name: "France",
        currency: "EUR",
    },
    Country {
        code: "DE",
        name: "Germany",
        currency: "EUR",
    },
    Country {
        code: "GR",
        name: "Greece",
        currency: "EUR",
    },
    Country {
        code: "IE",
        name: "Ireland",
        currency: "EUR",
    },
    Country {
        code: "IT",
        name: "Italy",
        currency: "EUR",
    },
    Country {
        code: "LV",
        name: "Latvia",
        currency: "EUR",
    },
    Country {
        code: "LT",
        name: "Lithuania",
        currency: "EUR",
    },
    Country {
        code: "LU",
        name: "Luxembourg",
        currency: "EUR",
    },
    Country {
        code: "MT",
        name: "Malta",
        currency: "EUR",
    },
    Country {
        code: "NL",
        name: "Netherlands",
        currency: "EUR",
    },
    Country {
        code: "PT",
        name: "Portugal",
        currency: "EUR",
    },
    Country {
        code: "SK",
        name: "Slovakia",
        currency: "EUR",
    },
    Country {
        code: "SI",
        name: "Slovenia",
        currency: "EUR",
    },
    Country {
        code: "ES",
        name: "Spain",
        currency: "EUR",
    },
    Country {
        code: "CH",
        name: "Switzerland",
        currency: "CHF",
    },
    Country {
        code: "LI",
        name: "Liechtenstein",
        currency: "CHF",
    },
    Country {
        code: "JP",
        name: "Japan",
        currency: "JPY",
    },
    Country {
        code: "GB",
        name: "United Kingdom",
        currency: "GBP",
    },
    Country {
        code: "AR",
        name: "Argentina",
        currency: "ARS",
    },
    Country {
        code: "CO",
        name: "Colombia",
        currency: "COP",
    },
];

fn country(code: &str) -> Option<&'static Country> {
    COUNTRIES.iter().find(|c| c.code == code)
}

pub(super) static MENTO: LazyLock<Option<MentoClient>> =
    LazyLock::new(|| MentoClient::new(env::var("ATLAS_CELO_RPC_URL").ok()).ok());

#[derive(Clone)]
struct PayoutQuote {
    owner: String,
    wallet: String,
    address: String,
    // Paid to someone on Atlas by handle: "@ada". Their coin lands at their own Celo address.
    handle: Option<String>,
    country: &'static str,
    coin: Coin,
    want: u128,
    usdc: u128,
    currency: String,
    moved: engine_execution::relay_link::GaslessMove,
    expires: u64,
}

static QUOTES: LazyLock<Mutex<HashMap<String, PayoutQuote>>> = LazyLock::new(Default::default);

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
fn money(units: u128, currency: &str, rate: u128) -> Value {
    json!({"amount":markets::format_units(units.saturating_mul(rate) / 1_000_000, 6),"currency":currency})
}
fn not_now(country: &Country) -> ApiError {
    markets::unavailable(format!(
        "Paying out to {} isn't available right now. Try again shortly.",
        country.name
    ))
}
// Mento's word, in the user's.
fn mento_error(country: &Country, error: MentoError) -> ApiError {
    match error {
        MentoError::Closed => conflict(format!(
            "Paying out to {} opens again Monday.",
            country.name
        )),
        other => {
            eprintln!("payout to {}: Mento: {other}", country.code);
            not_now(country)
        }
    }
}

// GET /v1/payouts/countries → Nigeria first (bank), then every country paid in its own stablecoin.
pub(super) async fn countries() -> Json<Value> {
    Json(json!({"countries": COUNTRIES.iter().map(|c| json!({
        "code": c.code, "name": c.name, "currency": c.currency,
        "to": if c.code == "NG" { "bank" } else { "wallet" },
        "coin": mento::coin(c.currency).filter(|_| c.code != "NG").map(|coin| coin.symbol),
        "coins": if c.code == "NG" { Vec::new() } else {
            mento::coin(c.currency).into_iter().chain([mento::USDT]).map(|coin| coin.symbol).collect()
        },
    })).collect::<Vec<_>>()}))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PayoutRequest {
    country: String,
    #[serde(default)]
    address: String,
    // Someone on Atlas, instead of an address: paid at their own Celo address.
    #[serde(default)]
    handle: Option<String>,
    // "USDT" for dollars; otherwise their country's own coin.
    #[serde(default)]
    coin: Option<String>,
    // What the recipient gets: in their country's currency, or in dollars for USDT.
    amount: markets::Money,
    // The user's own display currency, for the fee and what leaves their balance.
    display_currency: String,
}

// POST /v1/payouts/quote → what they get, the fee and what leaves Spendable.
pub(super) async fn quote(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<PayoutRequest>,
) -> Result<Json<Value>, ApiError> {
    let user = app_balance::verified_wallets(&state, &headers).await?;
    let wallet = user
        .evm_wallet
        .clone()
        .filter(|w| markets::looks_like_evm_address(w))
        .ok_or_else(|| conflict("Your wallet isn't ready yet. Try again in a minute."))?;
    let place = country(&req.country).ok_or_else(|| bad("unknown country"))?;
    let handle = req
        .handle
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty());
    // A wallet in Nigeria is paid at a bank; someone on Atlas can hold naira as NGNm.
    let coin = match req.coin.as_deref() {
        Some("USDT") => Some(mento::USDT),
        None | Some("") => mento::coin(place.currency),
        Some(_) => return Err(bad("unknown coin")),
    }
    .filter(|_| place.code != "NG" || handle.is_some())
    .ok_or_else(|| bad("Nigeria pays out to a bank"))?;
    let unit = unit_of(place, &coin);
    let (address, handle) = match handle {
        // Someone on Atlas couldn't move this coin on from their wallet (Celo won't take it for fees).
        Some(_) if coin.on_uniswap() => {
            return Err(bad(&format!(
                "For someone on Atlas in {}, use Send.",
                place.name
            )))
        }
        Some(handle) => {
            let (id, handle, evm) = state.social.handle_wallet(handle).await?.ok_or((
                StatusCode::NOT_FOUND,
                "No one on Atlas has that handle.".into(),
            ))?;
            if id == user.user_id {
                return Err(bad("That's you."));
            }
            (evm, Some(format!("@{handle}")))
        }
        None => (req.address.trim().to_owned(), None),
    };
    if !markets::looks_like_evm_address(&address) {
        return Err(bad(
            "That isn't a wallet address. Check it and paste it again.",
        ));
    }
    if address.eq_ignore_ascii_case(&wallet) {
        return Err(bad("That's your own Atlas wallet."));
    }
    if req.amount.currency != unit {
        return Err(bad(&format!("Amounts in {} are in {unit}", coin.symbol)));
    }
    let currency = req.display_currency.clone();
    markets::checked_currency(&currency)?;
    let rate = app_balance::fx_rate(&currency).await?;
    // Micros of the local currency → the coin's decimals.
    let want = markets::parse_micros(&req.amount.amount)?
        .checked_mul(10u128.pow(coin.decimals.saturating_sub(6)))
        .filter(|w| *w > 0)
        .ok_or_else(|| bad("Enter an amount"))?;
    let mento = MENTO.as_ref().ok_or_else(|| not_now(place))?;
    let usdc = mento
        .usdc_for(&coin, want)
        .await
        .map_err(|e| mento_error(place, e))?;
    markets::check_limits(usdc, &currency, rate)?;
    let deadline = now() / 1000 + SWAP_WINDOW_SECS;
    let calls = mento::swap_calls(&coin, usdc, want, &address, deadline).to_vec();
    let moved = state
        .relay_link
        .base_to_celo_calls(&wallet, usdc, &calls)
        .await
        .map_err(|error| {
            eprintln!("payout to {}: Relay didn't quote ({error})", place.code);
            not_now(place)
        })?;
    let cash = state
        .markets
        .base
        .balance_of(BASE_USDC, &wallet)
        .await
        .map_err(markets::unavailable)?;
    if cash < moved.amount_in_units {
        return Err(markets::not_enough_spendable(cash, 0, &currency, rate));
    }
    let fee = moved.amount_in_units.saturating_sub(usdc);
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let quote_id = format!(
        "{QUOTE_ID}{:x}-{:x}",
        now(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let expires = now() + QUOTE_MS;
    let send = moved.amount_in_units;
    {
        let mut quotes = QUOTES.lock().map_err(internal)?;
        quotes.retain(|_, q| q.expires + 10 * 60_000 > now());
        quotes.insert(
            quote_id.clone(),
            PayoutQuote {
                owner: user.user_id,
                wallet,
                address: address.clone(),
                handle: handle.clone(),
                country: place.code,
                coin,
                want,
                usdc,
                currency: currency.clone(),
                moved,
                expires,
            },
        );
    }
    Ok(Json(json!({
        "quoteId": quote_id,
        "country": place.code,
        "address": address,
        "handle": handle,
        "receive": {"amount": markets::format_units(micros(&coin, want), 6), "currency": unit},
        "coin": coin.symbol,
        "fee": money(fee, &currency, rate),
        "send": money(send, &currency, rate),
        "rate": rate_text(&coin, unit, micros(&coin, want), usdc),
        "eta": "About a minute",
        "expiresAtUnixMs": expires,
    })))
}

// A coin amount in micros of its currency (coins have 18 decimals, or 6).
fn micros(coin: &Coin, units: u128) -> u128 {
    units / 10u128.pow(coin.decimals.saturating_sub(6))
}

// What the recipient gets is counted in: their currency, or dollars for USDT.
fn unit_of(place: &Country, coin: &Coin) -> &'static str {
    if coin.currency == "USD" {
        "USD"
    } else {
        place.currency
    }
}

// "1 USD = 129.10 KES" or "1 USD = 1.00 USDT", from what the swap pays (in micros) for the USDC it gets.
fn rate_text(coin: &Coin, unit: &str, micros: u128, usdc: u128) -> String {
    let per_dollar = micros * 1_000_000 / usdc.max(1);
    let label = if unit == "USD" { coin.symbol } else { unit };
    format!(
        "1 USD = {} {label}",
        markets::format_units(per_dollar, 6)
            .split_once('.')
            .map_or_else(
                || markets::format_units(per_dollar, 6),
                |(whole, frac)| format!("{whole}.{}", &format!("{frac}00")[..2])
            )
    )
}

// POST /v1/payouts/quotes/{id}/execute → the one authorization to sign (PIN-gated like every execute).
pub(super) async fn execute(
    State(state): State<AppState>,
    Path(quote_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let user = app_balance::verified_wallets(&state, &headers).await?;
    // A quote makes one plan, however often the app retries.
    let quote = QUOTES
        .lock()
        .map_err(internal)?
        .remove(&quote_id)
        .ok_or_else(|| conflict("This quote was used or expired. Check a fresh one."))?;
    if quote.owner != user.user_id {
        return Err((
            StatusCode::FORBIDDEN,
            "quote belongs to another user".into(),
        ));
    }
    if quote.expires < now() {
        return Err(conflict("This quote expired. Check the new amount."));
    }
    if user.evm_wallet.as_deref() != Some(quote.wallet.as_str()) {
        return Err(conflict("Your wallet changed. Check a fresh quote."));
    }
    let place = country(quote.country).ok_or_else(|| bad("unknown country"))?;
    let rate = app_balance::fx_rate(&quote.currency).await?;
    let total = quote.moved.amount_in_units;
    let fee = total.saturating_sub(quote.usdc);
    let (intent_id, transactions) = markets::plan_relay_move(
        &state,
        user.user_id.clone(),
        quote.wallet.clone(),
        "base",
        quote.moved.clone(),
    )
    .await?;
    let get = markets::format_units(micros(&quote.coin, quote.want), 6);
    let unit = unit_of(place, &quote.coin);
    let named = if unit == "USD" {
        quote.coin.symbol
    } else {
        unit
    };
    let summary = vec![
        json!({"label":"To","value":quote.handle.clone().unwrap_or_else(|| near_intents::short_address(&quote.address))}),
        json!({"label":"Country","value":place.name}),
        json!({"label":"They get","value":format!("{} {named}", money_text(&get))}),
        json!({"label":"Fee","value":markets::say_money(fee, &quote.currency, rate)}),
        json!({"label":"You pay","value":markets::say_money(total, &quote.currency, rate)}),
        json!({"label":"Rate","value":rate_text(&quote.coin, unit, micros(&quote.coin, quote.want), quote.usdc)}),
    ];
    let plan = json!({"intentId":intent_id,"kind":"withdraw","summary":summary,
        "transactions":transactions,"expiresAtUnixMs":now() + 120_000});
    let mut receipt = transactions::Receipt::plan(&user.user_id, &plan);
    receipt.symbol = quote.coin.symbol.into();
    receipt.usdc_units = Some(total.to_string());
    receipt.title = match &quote.handle {
        Some(handle) => format!("Sent {named} to {handle}"),
        None => format!("Paid out to {}", place.name),
    };
    state.history.put(&receipt).await?;
    Ok(Json(plan))
}

// "12500.000000" → "12,500.00".
fn money_text(amount: &str) -> String {
    let (whole, frac) = amount.split_once('.').unwrap_or((amount, "00"));
    let digits: Vec<char> = whole.chars().collect();
    let mut grouped = String::new();
    for (i, c) in digits.iter().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(*c);
    }
    format!("{grouped}.{}", &format!("{frac}00")[..2])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nigeria_is_first_and_goes_to_a_bank() {
        assert_eq!(COUNTRIES[0].code, "NG");
        // Every other country has a Mento coin in its own currency.
        for c in &COUNTRIES[1..] {
            assert!(mento::coin(c.currency).is_some(), "{}", c.code);
        }
        let codes: std::collections::HashSet<_> = COUNTRIES.iter().map(|c| c.code).collect();
        assert_eq!(codes.len(), COUNTRIES.len());
    }

    #[test]
    fn amounts_and_rates_read_like_money() {
        assert_eq!(money_text("12500.000000"), "12,500.00");
        assert_eq!(money_text("999.5"), "999.50");
        assert_eq!(money_text("1000000"), "1,000,000.00");
        // 1,291 KES for 10 USDC.
        let kes = mento::coin("KES").unwrap();
        assert_eq!(
            rate_text(&kes, "KES", 1_291 * 1_000_000, 10_000_000),
            "1 USD = 129.10 KES"
        );
        // 10 USDT for 10.02 USDC: counted in dollars, named as the coin.
        assert_eq!(
            rate_text(&mento::USDT, "USD", 10_000_000, 10_020_000),
            "1 USD = 0.99 USDT"
        );
        assert_eq!(unit_of(country("KE").unwrap(), &mento::USDT), "USD");
        assert_eq!(unit_of(country("KE").unwrap(), &kes), "KES");
        assert_eq!(micros(&kes, 5 * 10u128.pow(18)), 5_000_000);
        assert_eq!(micros(&mento::USDT, 5_000_000), 5_000_000);
    }

    #[tokio::test]
    async fn every_wallet_country_offers_its_own_coin_and_usdt() {
        let list = countries().await.0;
        let rows = list["countries"].as_array().unwrap();
        assert_eq!(rows[0]["coins"], json!([]));
        let kenya = rows.iter().find(|c| c["code"] == "KE").unwrap();
        assert_eq!(kenya["coins"], json!(["KESm", "USDT"]));
        let uk = rows.iter().find(|c| c["code"] == "GB").unwrap();
        assert_eq!(uk["coins"], json!(["VGBP", "USDT"]));
    }

    #[test]
    fn weekends_say_when_it_opens() {
        let (status, text) = mento_error(country("KE").unwrap(), MentoError::Closed);
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(text, "Paying out to Kenya opens again Monday.");
    }
}
