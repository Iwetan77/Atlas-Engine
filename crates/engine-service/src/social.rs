//! Privy-backed handles and direct Base USDC sends. Durable handle storage
//! uses Postgres or ATLAS_SOCIAL_STATE_PATH on a persistent volume.
use super::*;
use axum::extract::Query;
use engine_execution::swaps::uniswap::BASE_USDC;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
static NEXT_SEND_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub(super) struct SocialState {
    path: Option<PathBuf>,
    postgres: Option<Arc<tokio_postgres::Client>>,
    ledger: Arc<Mutex<Ledger>>,
    quotes: Arc<Mutex<HashMap<String, SendQuote>>>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
struct Ledger {
    handles: HashMap<String, HandleRecord>,
    // Profile photos by user id, as small data URLs.
    #[serde(default)]
    avatars: HashMap<String, String>,
    // Atlas Friends each user has sent to or starred, by owner (without a database).
    #[serde(default)]
    friends: HashMap<String, Vec<FriendContact>>,
}
// Someone a user has sent to or starred, by their user id so a handle change keeps them.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FriendContact {
    user_id: String,
    favorite: bool,
    last_used_at_unix_ms: u64,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HandleRecord {
    user_id: String,
    handle: String,
    display_name: Option<String>,
    evm_wallet: String,
    // Where friends can pay them on Solana (filled in when they claim a handle or open the app).
    #[serde(default)]
    solana_wallet: Option<String>,
}
#[derive(Clone)]
struct SendQuote {
    owner: String,
    sender_wallet: String,
    recipient_wallet: String,
    label: String,
    currency: String,
    // A friend paid in another currency: what they get in it, for the confirmation.
    they_get: Option<String>,
    usdc_units: u128,
    expires: u64,
    plan: Option<Value>,
    // Duplicate confirmation requests prepare one intent and one receipt at a time.
    preparation: Arc<tokio::sync::Mutex<()>>,
    // An Atlas Link: its escrow, the note, and what the claimer gets (`usdc_units` adds the claim fee).
    link: Option<(String, Option<String>, u128)>,
    // A bank withdrawal through Daya: where, the naira the bank gets, and Daya's fee on top.
    bank: Option<(daya::Payout, u128, u128)>,
    // Additional USDC charged for delivery, separately from the bank payout fee.
    network_units: u128,
    // USDC an empty gas tank is filled with first, once (it stays the user's, as ETH).
    gas_units: u128,
    // The Atlas Friend being paid (their user id), kept as a recent once the send is confirmed.
    friend: Option<String>,
    // Paid from the sender's Arc cash: one transfer on Arc, its gas (`network_units`) from the same
    // cash. A link paid this way is held on Arc.
    from_arc: bool,
}
// Sends, bank cash-outs and Atlas Links are paid from Spendable (USDC in the Base wallet) only.
// What one costs beyond its amount: (network fee, one-time gas top-up). With ETH in the wallet the
// transfer pays its own gas: nothing. An empty tank (a new user's) is filled once first, from the
// same cash: about ₦100 becomes ETH that stays theirs and pays for every later send. Only when the cash
// can't cover that too (sending nearly everything) does Relay deliver it gaslessly for a few cents.
async fn send_costs(
    state: &AppState,
    evm: &str,
    to: &str,
    usdc: u128,
) -> Result<(u128, u128), ApiError> {
    if markets::wallet_pays_gas(state, evm).await {
        return Ok((0, 0));
    }
    if markets::base_topup_fits(state, evm, usdc).await {
        return Ok((0, markets::BASE_GAS_REFILL_USDC));
    }
    let moved = markets::base_gasless_payment(state, evm, to, usdc).await?;
    Ok((
        markets::fee_room(moved.amount_in_units.saturating_sub(usdc)),
        0,
    ))
}

// What `units` of USDC are worth in a currency, in its micros.
fn in_currency(units: u128, rate: u128) -> u128 {
    units.saturating_mul(rate) / 1_000_000
}

// The quoted fee already has room for Relay's price moving a hair, and is the most a send may
// spend on it. More than that needs a fresh look; nothing is sent.
fn checked_relay_fee(quoted: u128, actual: u128) -> Result<(), ApiError> {
    if actual <= quoted {
        return Ok(());
    }
    Err((
        StatusCode::CONFLICT,
        "The network fee changed. Check a fresh quote before sending; nothing was sent.".into(),
    ))
}

// The plan that sends `usdc` to `to` from Spendable: the plain transfer when the wallet pays its
// gas, after filling an empty tank first when the cash covers it (the same confirmation), else a
// gasless Relay payment of exactly `usdc`. Returns the intent, what the app signs, the network fee
// and the gas top-up, in USDC; never more of either than quoted.
#[allow(clippy::too_many_arguments)]
async fn spend_plan(
    state: &AppState,
    owner: String,
    evm: &str,
    to: &str,
    usdc: u128,
    quoted_network: u128,
    quoted_gas: u128,
    currency: &str,
    rate: u128,
) -> Result<(String, Vec<Value>, u128, u128), ApiError> {
    if markets::wallet_pays_gas(state, evm).await
        || markets::base_topup_fits(state, evm, usdc).await
    {
        let tx = state
            .markets
            .base
            .transfer_transaction(BASE_USDC, evm, to, usdc)
            .map_err(internal)?;
        let txs = vec![(tx.to.clone(), tx.data.clone())];
        let (intent_id, transactions, fee, gas) = markets::plan_base_bank_with_cash(
            state,
            owner,
            evm.into(),
            None,
            txs,
            usdc,
            currency,
            rate,
        )
        .await?;
        let fee = fee.unwrap_or(0);
        // A tank that emptied since the quote would be a cost nobody reviewed.
        if gas > quoted_gas || fee > quoted_network {
            return Err((
                StatusCode::CONFLICT,
                "The network fee changed. Check a fresh quote before sending; nothing was sent."
                    .into(),
            ));
        }
        return Ok((intent_id, transactions, fee, gas));
    }
    let moved = markets::base_gasless_payment(state, evm, to, usdc).await?;
    let fee = moved.amount_in_units.saturating_sub(usdc);
    checked_relay_fee(quoted_network, fee)?;
    let cash = state
        .markets
        .base
        .balance_of(BASE_USDC, evm)
        .await
        .map_err(markets::unavailable)?;
    if cash < moved.amount_in_units {
        return Err(markets::not_enough_spendable(cash, 0, currency, rate));
    }
    let (intent_id, transactions) =
        markets::plan_relay_move(state, owner, evm.into(), "base", moved).await?;
    Ok((intent_id, transactions, fee, 0))
}

// Paying `gift` from Arc cash: (a link's claim reserve, the transfer's gas), when the cash covers
// both; None when it doesn't or Arc can't be priced now.
async fn arc_costs(wallet: &str, link: bool, gift: u128) -> Option<(u128, u128)> {
    let cash = app_balance::arc_cash(wallet).await.ok()?;
    if cash < gift {
        return None;
    }
    let gas = markets::arc_transfer_cost().await.ok()?;
    let reserve = if link {
        markets::arc_claim_reserve().await.ok()?
    } else {
        0
    };
    (cash >= gift + reserve + gas).then_some((reserve, gas))
}

// A send Spendable can't cover with its costs: says what it comes to with them (the fee, any network
// fee and a first send's gas fill), what Spendable holds, and the most that can be sent now.
struct Short<'a> {
    // What they asked to send, in micros of `currency`.
    amount: u128,
    cash: u128,
    trading: u128,
    // Cash on Arc, which moves into Spendable over CCTP.
    arc: u128,
    network: u128,
    gas: u128,
    currency: &'a str,
    rate: u128,
}
impl Short<'_> {
    // "Not enough in Spendable", what the send needs against what Spendable holds, then one fact:
    // what's in Trading or on Arc, else the most they can send now. `fees` is in micros of `currency`.
    // The app keys its buttons on "Not enough", "is in Trading." and "is on Arc.".
    fn error(&self, fees: u128, most: Option<String>) -> ApiError {
        let say = |micros: u128| markets::say_micros(micros, self.currency);
        let have = say(self.cash.saturating_mul(self.rate) / 1_000_000);
        let need = if fees > 0 {
            format!(
                "You need {} ({} plus {} in fees) and have {have}.",
                say(self.amount.saturating_add(fees)),
                say(self.amount),
                say(fees)
            )
        } else {
            format!("You need {} and have {have}.", say(self.amount))
        };
        let after = match (most, self.trading) {
            (_, trading) if trading > 0 => format!(
                " {} is in Trading.",
                markets::say_money(trading, self.currency, self.rate)
            ),
            _ if self.arc > 0 => format!(
                " {} is on Arc.",
                markets::say_money(self.arc, self.currency, self.rate)
            ),
            (Some(most), _) => format!(" You can send up to {most}."),
            (None, _) => String::new(),
        };
        (
            StatusCode::CONFLICT,
            format!("Not enough in Spendable. {need}{after}"),
        )
    }
    // A bank payout with Daya's `fee`: the largest that fits, costs re-checked.
    async fn bank(&self, state: &AppState, evm: &str, to: &str, fee: u128) -> ApiError {
        let naira = |units: u128| bank_network_naira(units, self.rate);
        let fee_ngn = fee + naira(self.network) + naira(self.gas);
        let mut most = None;
        let mut room = self.cash.saturating_sub(self.network + self.gas);
        // Once more at the smaller amount: its network cost (or gas fill) may differ.
        for _ in 0..2 {
            let Ok(Some(best)) = state.daya.max_payout(room).await else {
                break;
            };
            let Ok(usdc) = state.daya.payout_usdc_for(best).await else {
                break;
            };
            match send_costs(state, evm, to, usdc).await {
                Ok((network, gas)) if usdc + network + gas <= self.cash => {
                    most = Some(markets::say_micros(best, "NGN"));
                    break;
                }
                Ok((network, gas)) => room = self.cash.saturating_sub(network + gas),
                Err(_) => break,
            }
        }
        self.error(fee_ngn, most)
    }
    // A friend or a link: `extra` is what the send carries on top (a link's claim fee).
    async fn send(&self, state: &AppState, evm: &str, to: &str, extra: u128) -> ApiError {
        let fees = (extra + self.network + self.gas)
            .saturating_mul(self.rate)
            .div_ceil(1_000_000);
        let mut most = None;
        let mut room = self.cash.saturating_sub(extra + self.network + self.gas);
        for _ in 0..2 {
            if room == 0 {
                break;
            }
            match send_costs(state, evm, to, room + extra).await {
                Ok((network, gas)) if room + extra + network + gas <= self.cash => {
                    most = Some(markets::say_money(room, self.currency, self.rate));
                    break;
                }
                Ok((network, gas)) => room = self.cash.saturating_sub(extra + network + gas),
                Err(_) => break,
            }
        }
        self.error(fees, most)
    }
}

fn checked_bank_network_fee(quoted: u128, actual: u128) -> Result<(), ApiError> {
    if actual <= quoted {
        return Ok(());
    }
    Err((
        StatusCode::CONFLICT,
        "The network fee changed. Check a fresh quote before sending; nothing was sent.".into(),
    ))
}

fn bank_network_naira(network: u128, fx: u128) -> u128 {
    network.saturating_mul(fx).div_ceil(1_000_000)
}

#[derive(Deserialize)]
pub(super) struct HandleBody {
    handle: String,
    // The name people see when they pay this account or it pays them. Optional: older apps send none.
    #[serde(default, rename = "displayName")]
    display_name: Option<String>,
}
#[derive(Deserialize)]
pub(super) struct HandleQuery {
    handle: String,
}
#[derive(Deserialize)]
pub(super) struct BanksQuery {
    country: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct BankResolve {
    bank_code: String,
    account_number: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SendRequest {
    destination: Destination,
    amount: Money,
    // Set when a friend is paid in their country's currency: the sender's own, for the fee and what
    // leaves their balance.
    #[serde(default)]
    display_currency: Option<String>,
}
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Destination {
    Atlas {
        handle: String,
    },
    Bank {
        #[serde(rename = "bankCode")]
        bank_code: String,
        #[serde(rename = "accountNumber")]
        account_number: String,
    },
    Cashlink {
        message: Option<String>,
        // The link's escrow address, made on the sender's phone with the link's secret.
        escrow: Option<String>,
    },
}
#[derive(Deserialize)]
struct Money {
    amount: String,
    currency: String,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
fn invalid_handle(handle: &str) -> bool {
    !(3..=20).contains(&handle.len())
        || !handle
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}
// A person's name as they typed it, tidied: spaces trimmed and runs of spaces made one. None when blank.
// Up to 60 characters, letters of any language, and no control characters.
fn display_name(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(raw) = raw else { return Ok(None) };
    let name = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        return Ok(None);
    }
    if name.chars().count() > 60
        || name.chars().any(char::is_control)
        || !name.chars().any(char::is_alphabetic)
    {
        return Err(bad("name must be up to 60 characters"));
    }
    Ok(Some(name))
}
fn bad(message: &str) -> ApiError {
    (StatusCode::BAD_REQUEST, message.into())
}
fn unavailable(message: &str) -> ApiError {
    (StatusCode::SERVICE_UNAVAILABLE, message.into())
}
fn money_usdc(units: u128, currency: &str, rate: u128) -> Result<Value, ApiError> {
    let value = units
        .checked_mul(rate)
        .ok_or_else(|| bad("amount too large"))?
        / 1_000_000;
    let mut amount = format!("{}.{:06}", value / 1_000_000, value % 1_000_000);
    while amount.ends_with('0') {
        amount.pop();
    }
    if amount.ends_with('.') {
        amount.pop();
    }
    Ok(json!({"amount":amount,"currency":currency}))
}
fn parse_micros(value: &str) -> Result<u128, ApiError> {
    let (whole, frac) = value.split_once('.').unwrap_or((value, ""));
    if whole.is_empty()
        || frac.len() > 6
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(bad(
            "amount must be a positive decimal with at most six places",
        ));
    }
    let w: u128 = whole.parse().map_err(|_| bad("amount too large"))?;
    let f: u128 = format!("{:0<6}", frac)
        .parse()
        .map_err(|_| bad("invalid amount"))?;
    w.checked_mul(1_000_000)
        .and_then(|x| x.checked_add(f))
        .filter(|x| *x > 0)
        .ok_or_else(|| bad("amount must be positive"))
}
impl SocialState {
    // See markets::sweep.
    pub(super) fn sweep(&self) -> Vec<(&'static str, usize)> {
        let at = now();
        let Ok(mut quotes) = self.quotes.lock() else {
            return Vec::new();
        };
        quotes.retain(|_, q| q.expires + markets::QUOTE_KEPT_MS > at);
        vec![("send quotes", quotes.len())]
    }
}
impl SocialState {
    // /health: whether the database still answers. The client never reconnects, so once Postgres goes
    // away (an expired Render database) handles, PINs, receipts and trades all fail until the database
    // is back and the engine restarts. Only the state is reported, never the error text.
    pub(super) async fn database_health(&self) -> Value {
        let Some(pg) = &self.postgres else {
            return json!({ "configured": false, "ok": false, "state": "not configured" });
        };
        let state = if pg.is_closed() {
            "connection closed"
        } else {
            match tokio::time::timeout(Duration::from_secs(3), pg.simple_query("SELECT 1")).await {
                Ok(Ok(_)) => "ok",
                Ok(Err(_)) => "query failed",
                Err(_) => "timed out",
            }
        };
        json!({ "configured": true, "ok": state == "ok", "state": state })
    }
}
impl SocialState {
    pub(super) async fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let postgres = if let Ok(url) = env::var("DATABASE_URL") {
            let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await?;
            tokio::spawn(async move {
                if let Err(error) = connection.await {
                    eprintln!("social database connection ended: {error}");
                }
                database_lost();
            });
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS atlas_handles (
                handle TEXT PRIMARY KEY,
                user_id TEXT NOT NULL UNIQUE,
                display_name TEXT,
                evm_wallet TEXT NOT NULL
            );
            ALTER TABLE atlas_handles ADD COLUMN IF NOT EXISTS solana_wallet TEXT;
            CREATE TABLE IF NOT EXISTS atlas_avatars (
                user_id TEXT PRIMARY KEY,
                image TEXT NOT NULL,
                updated_at BIGINT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS atlas_friend_contacts (
                owner TEXT NOT NULL,
                friend TEXT NOT NULL,
                favorite BOOLEAN NOT NULL DEFAULT false,
                last_used BIGINT NOT NULL DEFAULT 0,
                PRIMARY KEY (owner, friend)
            )",
                )
                .await?;
            Some(Arc::new(client))
        } else {
            None
        };
        let path = if postgres.is_none() {
            env::var_os("ATLAS_SOCIAL_STATE_PATH").map(PathBuf::from)
        } else {
            None
        };
        let ledger = if let Some(path) = &path {
            if path.exists() {
                serde_json::from_slice(&fs::read(path)?)?
            } else {
                Ledger::default()
            }
        } else {
            Ledger::default()
        };
        Ok(Self {
            path,
            postgres,
            ledger: Arc::new(Mutex::new(ledger)),
            quotes: Arc::new(Mutex::new(HashMap::new())),
        })
    }
    fn require_storage(&self) -> Result<(), ApiError> {
        if self.path.is_some() || self.postgres.is_some() {
            Ok(())
        } else {
            Err(unavailable("permanent handle storage is not configured"))
        }
    }
    async fn avatar(&self, user_id: &str) -> Result<Option<String>, ApiError> {
        if let Some(pg) = &self.postgres {
            let row = pg
                .query_opt(
                    "SELECT image FROM atlas_avatars WHERE user_id=$1",
                    &[&user_id],
                )
                .await
                .map_err(internal)?;
            return Ok(row.map(|r| r.get("image")));
        }
        Ok(self
            .ledger
            .lock()
            .map_err(internal)?
            .avatars
            .get(user_id)
            .cloned())
    }
    async fn set_avatar(&self, user_id: &str, image: Option<&str>) -> Result<(), ApiError> {
        if let Some(pg) = &self.postgres {
            match image {
                Some(image) => {
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_err(internal)?
                        .as_millis() as i64;
                    pg.execute(
                        "INSERT INTO atlas_avatars (user_id,image,updated_at) VALUES ($1,$2,$3)
                         ON CONFLICT (user_id) DO UPDATE SET image=EXCLUDED.image, updated_at=EXCLUDED.updated_at",
                        &[&user_id, &image, &now],
                    )
                    .await
                    .map_err(internal)?;
                }
                None => {
                    pg.execute("DELETE FROM atlas_avatars WHERE user_id=$1", &[&user_id])
                        .await
                        .map_err(internal)?;
                }
            }
            return Ok(());
        }
        let mut ledger = self.ledger.lock().map_err(internal)?;
        match image {
            Some(image) => ledger.avatars.insert(user_id.into(), image.into()),
            None => ledger.avatars.remove(user_id),
        };
        if let Some(path) = &self.path {
            fs::write(path, serde_json::to_vec(&*ledger).map_err(internal)?).map_err(internal)?;
        }
        Ok(())
    }
    async fn find_user(&self, user_id: &str) -> Result<Option<HandleRecord>, ApiError> {
        if let Some(pg) = &self.postgres {
            let row = pg.query_opt("SELECT user_id, handle, display_name, evm_wallet, solana_wallet FROM atlas_handles WHERE user_id=$1", &[&user_id]).await.map_err(internal)?;
            return Ok(row.map(record_from_row));
        }
        Ok(self
            .ledger
            .lock()
            .map_err(internal)?
            .handles
            .values()
            .find(|r| r.user_id == user_id)
            .cloned())
    }
    // The user's @handle, if they've picked one (comments are signed with it).
    pub(super) async fn handle_of(&self, user_id: &str) -> Result<Option<String>, ApiError> {
        Ok(self.find_user(user_id).await?.map(|r| r.handle))
    }
    // Who has this @handle, for telling them a friend paid them.
    pub(super) async fn user_of_handle(&self, handle: &str) -> Result<Option<String>, ApiError> {
        Ok(self.find_handle(handle).await?.map(|r| r.user_id))
    }
    // An @handle's Base wallet and name, for claiming an Atlas Link to it: (handle, wallet, name).
    pub(super) async fn link_recipient(
        &self,
        handle: &str,
    ) -> Result<Option<(String, String, Option<String>)>, ApiError> {
        let handle = handle.trim().trim_start_matches('@').to_ascii_lowercase();
        if handle.is_empty() || handle.len() > 40 {
            return Ok(None);
        }
        Ok(self
            .find_handle(&handle)
            .await?
            .filter(|r| !r.evm_wallet.is_empty())
            .map(|r| (r.handle, r.evm_wallet, r.display_name)))
    }

    async fn find_handle(&self, handle: &str) -> Result<Option<HandleRecord>, ApiError> {
        if let Some(pg) = &self.postgres {
            let row = pg.query_opt("SELECT user_id, handle, display_name, evm_wallet, solana_wallet FROM atlas_handles WHERE handle=$1", &[&handle]).await.map_err(internal)?;
            return Ok(row.map(record_from_row));
        }
        Ok(self
            .ledger
            .lock()
            .map_err(internal)?
            .handles
            .get(handle)
            .cloned())
    }
    async fn register_postgres(&self, record: &HandleRecord) -> Result<(), ApiError> {
        let pg = self
            .postgres
            .as_ref()
            .ok_or_else(|| unavailable("database not configured"))?;
        let result = pg.execute("INSERT INTO atlas_handles (handle,user_id,display_name,evm_wallet,solana_wallet) VALUES ($1,$2,$3,$4,$5)",
            &[&record.handle,&record.user_id,&record.display_name,&record.evm_wallet,&record.solana_wallet]).await;
        match result {
            Ok(1) => Ok(()),
            Ok(_) => Err(internal("handle insert affected no rows")),
            Err(error)
                if error.code() == Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION) =>
            {
                Err((
                    StatusCode::CONFLICT,
                    "handle already taken or user already registered".into(),
                ))
            }
            Err(error) => Err(internal(error)),
        }
    }
    // Remembers a friend: `used` marks a send to them now; `favorite` stars or unstars them.
    async fn keep_friend(
        &self,
        owner: &str,
        friend: &str,
        used: bool,
        favorite: Option<bool>,
    ) -> Result<(), ApiError> {
        let at = if used { now() as i64 } else { 0 };
        if let Some(pg) = &self.postgres {
            pg.execute(
                "INSERT INTO atlas_friend_contacts (owner, friend, favorite, last_used) VALUES ($1, $2, $3, $4)
                ON CONFLICT (owner, friend) DO UPDATE SET
                    favorite = COALESCE($5, atlas_friend_contacts.favorite),
                    last_used = GREATEST(atlas_friend_contacts.last_used, $4)",
                &[&owner, &friend, &favorite.unwrap_or(false), &at, &favorite],
            )
            .await
            .map_err(internal)?;
            return Ok(());
        }
        let mut ledger = self.ledger.lock().map_err(internal)?;
        let list = ledger.friends.entry(owner.to_owned()).or_default();
        let index = match list.iter().position(|c| c.user_id == friend) {
            Some(index) => index,
            None => {
                list.push(FriendContact {
                    user_id: friend.to_owned(),
                    ..Default::default()
                });
                list.len() - 1
            }
        };
        if used {
            list[index].last_used_at_unix_ms = now();
        }
        if let Some(favorite) = favorite {
            list[index].favorite = favorite;
        }
        if self.path.is_some() {
            let copy = ledger.clone();
            drop(ledger);
            self.save(&copy)?;
        }
        Ok(())
    }
    // The user's Atlas Friends: starred ones and the 30 most recently paid, newest first, each with their
    // current handle, name and photo.
    pub(super) async fn friends(&self, owner: &str) -> Result<Vec<Value>, ApiError> {
        let mut list: Vec<FriendContact> = if let Some(pg) = &self.postgres {
            pg.query(
                "SELECT friend, favorite, last_used FROM atlas_friend_contacts WHERE owner=$1",
                &[&owner],
            )
            .await
            .map_err(internal)?
            .iter()
            .map(|row| FriendContact {
                user_id: row.get(0),
                favorite: row.get(1),
                last_used_at_unix_ms: row.get::<_, i64>(2).max(0) as u64,
            })
            .collect()
        } else {
            self.ledger
                .lock()
                .map_err(internal)?
                .friends
                .get(owner)
                .cloned()
                .unwrap_or_default()
        };
        list.retain(|c| c.favorite || c.last_used_at_unix_ms > 0);
        list.sort_by(|a, b| b.last_used_at_unix_ms.cmp(&a.last_used_at_unix_ms));
        list.truncate(30);
        let mut out = Vec::new();
        for c in list {
            let Some(record) = self.find_user(&c.user_id).await? else {
                continue;
            };
            out.push(json!({
                "handle": record.handle, "displayName": record.display_name,
                "avatar": self.avatar(&c.user_id).await?,
                "favorite": c.favorite, "lastUsedAtUnixMs": c.last_used_at_unix_ms,
            }));
        }
        Ok(out)
    }
    fn save(&self, ledger: &Ledger) -> Result<(), ApiError> {
        let path = self
            .path
            .as_ref()
            .ok_or_else(|| unavailable("permanent handle storage is not configured"))?;
        let temporary = path.with_extension("tmp");
        let bytes = serde_json::to_vec(ledger).map_err(internal)?;
        let mut file = fs::File::create(&temporary).map_err(internal)?;
        use std::io::Write;
        file.write_all(&bytes).map_err(internal)?;
        file.sync_all().map_err(internal)?;
        fs::rename(temporary, path).map_err(internal)
    }
}

fn record_from_row(row: tokio_postgres::Row) -> HandleRecord {
    HandleRecord {
        user_id: row.get("user_id"),
        handle: row.get("handle"),
        display_name: row.get("display_name"),
        evm_wallet: row.get("evm_wallet"),
        solana_wallet: row.try_get("solana_wallet").ok().flatten(),
    }
}
pub(super) async fn me(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let user = app_balance::verified_wallets(&state, &headers).await?;
    // Where their money emails go (never fatal to opening the app).
    let _ = state.emails.remember(&user, None).await;
    state.social.require_storage()?;
    let record = state.social.find_user(&user.user_id).await?;
    // Handles claimed before Solana sends existed learn their Solana wallet here.
    if let (Some(r), Some(solana), Some(pg)) = (
        &record,
        user.solana_wallet.as_deref().filter(|w| !w.is_empty()),
        &state.social.postgres,
    ) {
        if r.solana_wallet.as_deref() != Some(solana) {
            pg.execute(
                "UPDATE atlas_handles SET solana_wallet=$2 WHERE user_id=$1",
                &[&user.user_id, &solana],
            )
            .await
            .map_err(internal)?;
        }
    }
    let avatar = state.social.avatar(&user.user_id).await?;

    Ok(Json(
        json!({"userId":user.user_id,"handle":record.as_ref().map(|r|&r.handle),"displayName":record.and_then(|r|r.display_name),"avatar":avatar}),
    ))
}

#[derive(Deserialize)]
pub(super) struct AvatarBody {
    image: Option<String>,
}
// Profile photos come from the app already cropped and shrunk; keep them small.
const AVATAR_MAX_CHARS: usize = 150_000;

fn valid_avatar(image: &str) -> bool {
    let Some(payload) = image
        .strip_prefix("data:image/jpeg;base64,")
        .or_else(|| image.strip_prefix("data:image/png;base64,"))
    else {
        return false;
    };
    image.len() <= AVATAR_MAX_CHARS
        && payload.len() > 100
        && payload.len() % 4 == 0
        && payload
            .trim_end_matches('=')
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

// Sets (or, with `image: null`, removes) the signed-in user's profile photo.
pub(super) async fn set_avatar(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<AvatarBody>,
) -> Result<Json<Value>, ApiError> {
    let user = app_balance::verified_wallets(&state, &headers).await?;
    state.social.require_storage()?;
    if let Some(image) = &body.image {
        if !valid_avatar(image) {
            return Err(bad("photo must be a JPEG or PNG under about 110 KB"));
        }
    }
    state
        .social
        .set_avatar(&user.user_id, body.image.as_deref())
        .await?;
    Ok(Json(json!({"avatar":body.image})))
}
pub(super) async fn set_handle(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<HandleBody>,
) -> Result<Json<Value>, ApiError> {
    let user = app_balance::verified_wallets(&state, &headers).await?;
    if invalid_handle(&body.handle) {
        return Err(bad(
            "handle must be 3–20 lowercase letters, digits, or underscores",
        ));
    }
    let name = display_name(body.display_name.as_deref())?;
    state.social.require_storage()?;
    let wallet = user.evm_wallet.filter(|w| !w.is_empty()).ok_or((
        StatusCode::CONFLICT,
        "Privy Ethereum wallet is not ready".into(),
    ))?;
    if state.social.postgres.is_some() {
        if let Some(existing) = state.social.find_user(&user.user_id).await? {
            if existing.handle == body.handle {
                return Ok(Json(
                    json!({"userId":user.user_id,"handle":existing.handle,"displayName":existing.display_name}),
                ));
            }
            return Err((StatusCode::CONFLICT, "handle is permanent".into()));
        }
        if state.social.find_handle(&body.handle).await?.is_some() {
            return Err((StatusCode::CONFLICT, "handle already taken".into()));
        }
        let record = HandleRecord {
            user_id: user.user_id.clone(),
            handle: body.handle.clone(),
            display_name: name.clone(),
            evm_wallet: wallet,
            solana_wallet: user.solana_wallet.clone().filter(|w| !w.is_empty()),
        };
        state.social.register_postgres(&record).await?;
        return Ok(Json(
            json!({"userId":user.user_id,"handle":body.handle,"displayName":name}),
        ));
    }
    let mut ledger = state.social.ledger.lock().map_err(internal)?;
    if let Some(existing) = ledger.handles.values().find(|r| r.user_id == user.user_id) {
        if existing.handle == body.handle {
            return Ok(Json(
                json!({"userId":user.user_id,"handle":existing.handle,"displayName":existing.display_name}),
            ));
        }
        return Err((StatusCode::CONFLICT, "handle is permanent".into()));
    }
    if ledger.handles.contains_key(&body.handle) {
        return Err((StatusCode::CONFLICT, "handle already taken".into()));
    }
    let record = HandleRecord {
        user_id: user.user_id.clone(),
        handle: body.handle.clone(),
        display_name: name.clone(),
        evm_wallet: wallet,
        solana_wallet: user.solana_wallet.clone().filter(|w| !w.is_empty()),
    };
    let mut next = ledger.clone();
    next.handles.insert(body.handle.clone(), record);
    state.social.save(&next)?;
    *ledger = next;
    Ok(Json(
        json!({"userId":user.user_id,"handle":body.handle,"displayName":name}),
    ))
}
pub(super) async fn resolve_user(
    State(state): State<AppState>,
    Query(q): Query<HandleQuery>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    app_balance::verified_wallets(&state, &headers).await?;
    state.social.require_storage()?;
    let record = state
        .social
        .find_handle(&q.handle)
        .await?
        .ok_or((StatusCode::NOT_FOUND, "unknown handle".into()))?;

    let avatar = state.social.avatar(&record.user_id).await?;
    Ok(Json(
        json!({"handle":record.handle,"displayName":record.display_name,"avatar":avatar}),
    ))
}
pub(super) async fn banks(
    State(state): State<AppState>,
    Query(q): Query<BanksQuery>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    app_balance::verified_wallets(&state, &headers).await?;
    if q.country.as_deref() != Some("NG") {
        return Err(bad("only NG banks are supported"));
    }
    Ok(Json(json!({"banks": *state.daya.banks().await?})))
}
pub(super) async fn resolve_bank(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<BankResolve>,
) -> Result<Json<Value>, ApiError> {
    app_balance::verified_wallets(&state, &headers).await?;
    match state
        .daya
        .account_name(&body.bank_code, &body.account_number)
        .await?
    {
        Some(name) => Ok(Json(json!({"accountName": name}))),
        None => Err((StatusCode::NOT_FOUND, "no such bank account".into())),
    }
}
pub(super) async fn send_quote(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<SendRequest>,
) -> Result<Json<Value>, ApiError> {
    let user = app_balance::verified_wallets(&state, &headers).await?;
    state.social.require_storage()?;
    let solana = user.solana_wallet.clone().filter(|w| !w.is_empty());
    let wallet = user.evm_wallet.filter(|w| !w.is_empty()).ok_or((
        StatusCode::CONFLICT,
        "Privy Ethereum wallet is not ready".into(),
    ))?;
    let mut link: Option<(String, Option<String>)> = None;
    let mut bank: Option<daya::Payout> = None;
    let mut friend: Option<String> = None;
    let (recipient, label) = match req.destination {
        Destination::Atlas { handle } => {
            let record = state
                .social
                .find_handle(&handle)
                .await?
                .ok_or((StatusCode::NOT_FOUND, "unknown handle".into()))?;

            if record.user_id == user.user_id {
                return Err(bad("cannot send to yourself"));
            }
            friend = Some(record.user_id.clone());
            (record.evm_wallet.clone(), format!("@{}", record.handle))
        }
        // Paid to Daya's one-time address, opened when the user confirms.
        Destination::Bank {
            bank_code,
            account_number,
        } => {
            let payout = state.daya.payout_to(&bank_code, &account_number).await?;
            let label = payout.label.clone();
            bank = Some(payout);
            (String::new(), label)
        }
        Destination::Cashlink { message, escrow } => {
            let escrow = escrow
                .as_deref()
                .and_then(cashlinks::escrow_id)
                .ok_or_else(|| bad("a link needs its escrow address"))?;
            if state.links.get(&escrow).await?.is_some() {
                return Err(bad("this link already exists"));
            }
            let note = message
                .map(|m| m.trim().chars().take(80).collect::<String>())
                .filter(|m| !m.is_empty());
            link = Some((escrow.clone(), note));
            (escrow, "Atlas Link".to_string())
        }
    };
    if !DISPLAY_CURRENCIES.contains(&req.amount.currency.as_str()) {
        return Err(bad("unsupported display currency"));
    }
    let rate = app_balance::fx_rate(&req.amount.currency).await?;
    let amount = parse_micros(&req.amount.amount)?;
    // A bank withdrawal names what the bank gets, in naira; Daya's fee goes on top.
    let bank = match bank {
        Some(mut payout) => {
            if req.amount.currency != "NGN" {
                return Err(bad("Bank withdrawals are in naira"));
            }
            let (usdc, fee) = state.daya.payout_cost(&mut payout, amount).await?;
            Some((payout, usdc, fee))
        }
        None => None,
    };
    let gift_units = match &bank {
        Some((_, usdc, _)) => *usdc,
        None => {
            amount
                .checked_mul(1_000_000)
                .ok_or_else(|| bad("amount too large"))?
                / rate
        }
    };
    // Paid in their currency: from here on, everything is said in the sender's own.
    let own = match req.display_currency.as_deref() {
        Some(own) if friend.is_some() && own != req.amount.currency => {
            markets::checked_currency(own)?;
            Some((own.to_owned(), app_balance::fx_rate(own).await?))
        }
        _ => None,
    };
    let receive = money_usdc(gift_units, &req.amount.currency, rate)?;
    let they_get = own
        .is_some()
        .then(|| markets::say_micros(amount, &req.amount.currency));
    let (currency, rate, amount) = match own {
        Some((own, own_rate)) => (own, own_rate, in_currency(gift_units, own_rate)),
        None => (req.amount.currency, rate, amount),
    };
    markets::check_limits(gift_units, &currency, rate)?;
    // A link also carries what paying out its claim costs, so the friend gets it all.
    let mut fee_units = match &link {
        Some((escrow, _)) => cashlinks::claim_fee(&state, &wallet, escrow, gift_units).await,
        None => 0,
    };
    let mut usdc_units = gift_units + fee_units;
    // Paid from Spendable only. Short there, the error says what Trading holds, so the app can offer
    // to move it back first.
    let base_cash = state
        .markets
        .base
        .balance_of(BASE_USDC, &wallet)
        .await
        .map_err(markets::unavailable)?;
    // The network fee: nothing when the wallet's ETH pays, else Relay's few cents. A bank payout's
    // address only exists once confirmed; Relay prices a same-chain payment the same either way.
    let fee_to = if bank.is_some() { &wallet } else { &recipient };
    let (mut network_units, mut gas_units) =
        send_costs(&state, &wallet, fee_to, usdc_units).await?;
    let mut from_arc = false;
    if base_cash < usdc_units + network_units + gas_units && bank.is_none() {
        // Arc cash pays a friend or a link directly when it covers it (a bank payout still leaves
        // from Base). A link paid this way is held on Arc and carries its own claim gas.
        if let Some((reserve, gas)) = arc_costs(&wallet, link.is_some(), gift_units).await {
            from_arc = true;
            fee_units = reserve;
            usdc_units = gift_units + reserve;
            network_units = gas;
            gas_units = 0;
        }
    }
    if !from_arc && base_cash < usdc_units + network_units + gas_units {
        let trading = match solana.as_deref() {
            Some(owner) => markets::solana_cash(&state, owner).await,
            None => 0,
        };
        let arc = app_balance::arc_cash(&wallet).await.unwrap_or(0);
        let short = Short {
            amount,
            cash: base_cash,
            trading,
            arc,
            network: network_units,
            gas: gas_units,
            currency: &currency,
            rate,
        };
        return Err(match &bank {
            Some((_, _, fee)) => short.bank(&state, &wallet, fee_to, *fee).await,
            None => short.send(&state, &wallet, fee_to, fee_units).await,
        });
    }
    let quote_id = format!(
        "send-{:x}-{:x}",
        now(),
        NEXT_SEND_ID.fetch_add(1, Ordering::Relaxed)
    );
    let expires = now() + 30_000;
    state.social.quotes.lock().map_err(internal)?.insert(
        quote_id.clone(),
        SendQuote {
            owner: user.user_id,
            sender_wallet: wallet,
            recipient_wallet: recipient,
            label: label.clone(),
            currency: currency.clone(),
            they_get,
            usdc_units,
            expires,
            plan: None,
            preparation: Arc::new(tokio::sync::Mutex::new(())),
            link: link.map(|(escrow, note)| (escrow, note, gift_units)),
            bank: bank
                .as_ref()
                .map(|(payout, _, fee)| (payout.clone(), amount, *fee)),
            network_units,
            gas_units,
            friend,
            from_arc,
        },
    );
    // One fee: the bank payout charge and any network cost together. A first send's gas top-up is
    // the one other line, and in "You pay".
    if let Some((_, _, fee)) = bank {
        let network_ngn = bank_network_naira(network_units, rate);
        let gas_ngn = bank_network_naira(gas_units, rate);
        let total_fee = fee.saturating_add(network_ngn);
        let naira = |micros: u128| money_usdc(micros, "NGN", 1_000_000);
        let mut answer = json!({"quoteId":quote_id,"destinationLabel":label,
                "send":naira(amount + total_fee + gas_ngn)?,"receive":naira(amount)?,
                "fee":naira(total_fee)?,"feeBreakdown":[],
                "eta":"Usually within minutes","expiresAtUnixMs":expires});
        if gas_ngn > 0 {
            answer["gasTopup"] = naira(gas_ngn)?;
        }
        return Ok(Json(answer));
    }
    // The network fee goes on top: in Fee and "You pay" here, as on the confirmation.
    let send = money_usdc(usdc_units + network_units + gas_units, &currency, rate)?;
    let fee = money_usdc(fee_units + network_units, &currency, rate)?;
    let mut answer = json!({"quoteId":quote_id,"destinationLabel":label,"send":send,
        "receive":receive,"fee":fee,"feeBreakdown":[],"eta":"After confirmation",
        "expiresAtUnixMs":expires});
    if gas_units > 0 {
        answer["gasTopup"] = money_usdc(gas_units, &currency, rate)?;
    }
    Ok(Json(answer))
}
async fn execute_send_inner(
    State(state): State<AppState>,
    Path(quote_id): Path<String>,
    headers: HeaderMap,
    Json(_): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let user = app_balance::verified_wallets(&state, &headers).await?;
    let quote = state
        .social
        .quotes
        .lock()
        .map_err(internal)?
        .get(&quote_id)
        .cloned()
        .ok_or((StatusCode::NOT_FOUND, "send quote not found".into()))?;
    if quote.owner != user.user_id {
        return Err((
            StatusCode::FORBIDDEN,
            "send quote belongs to another user".into(),
        ));
    }
    if let Some(plan) = &quote.plan {
        return Ok(Json(plan.clone()));
    }
    if quote.expires < now() {
        return Err((StatusCode::CONFLICT, "send quote expired".into()));
    }
    if user.evm_wallet.as_deref() != Some(quote.sender_wallet.as_str()) {
        return Err((StatusCode::CONFLICT, "Privy wallet changed".into()));
    }
    if let Some((payout, get, fee)) = &quote.bank {
        let (plan, funding_account, expires) =
            bank_plan(&state, &user, &quote_id, &quote, payout, *get, *fee).await?;
        // Tracking must be durable before this plan can leave the server and be signed. A failed
        // write aborts preparation; the user cannot send funds into an untracked payout account.
        let intent_id = plan["intentId"].as_str().unwrap_or("");
        state
            .daya
            .record_payout(
                &user.user_id,
                &funding_account,
                intent_id,
                quote.usdc_units,
                expires,
            )
            .await?;
        state
            .social
            .quotes
            .lock()
            .map_err(internal)?
            .get_mut(&quote_id)
            .ok_or((StatusCode::NOT_FOUND, "send quote not found".into()))?
            .plan = Some(plan.clone());
        // Recents are cosmetic; their write may fail after the payout itself is safely tracked.
        if let Err((_, error)) = state.daya.paid(&user.user_id, payout).await {
            eprintln!("bank recipient not kept: {error}");
        }
        return Ok(Json(plan));
    }
    let rate = app_balance::fx_rate(&quote.currency).await?;
    // A repeated execute gets the same plan back.
    if let Some(plan) = state
        .social
        .quotes
        .lock()
        .map_err(internal)?
        .get(&quote_id)
        .ok_or((StatusCode::NOT_FOUND, "send quote not found".into()))?
        .plan
        .clone()
    {
        return Ok(Json(plan));
    }
    // From Spendable only: the cash is never moved over from Trading behind the user's back.
    let (intent_id, transactions, fee, gas) = if quote.from_arc {
        let (intent_id, steps) = markets::plan_arc_transfer(
            &state,
            user.user_id.clone(),
            quote.sender_wallet.clone(),
            &quote.recipient_wallet,
            quote.usdc_units,
        )
        .await?;
        (intent_id, steps, quote.network_units, 0)
    } else {
        spend_plan(
            &state,
            user.user_id.clone(),
            &quote.sender_wallet,
            &quote.recipient_wallet,
            quote.usdc_units,
            quote.network_units,
            quote.gas_units,
            &quote.currency,
            rate,
        )
        .await?
    };
    // Relay's fee is at most the quoted one; the confirmation and receipt show exactly what leaves.
    let fee = (fee > 0).then_some(fee);
    // An Atlas Link is recorded once its plan exists (the escrow is its id; a repeat finds it).
    if let Some((escrow, note, gift)) = &quote.link {
        let sender = state.social.find_user(&user.user_id).await?;
        let created = now();
        let recorded = state
            .links
            .insert(&cashlinks::Link {
                escrow: escrow.clone(),
                owner: user.user_id.clone(),
                sender_name: sender.as_ref().and_then(|r| r.display_name.clone()),
                sender_handle: sender.map(|r| r.handle),
                amount_units: *gift,
                currency: quote.currency.clone(),
                message: note.clone(),
                state: "open".into(),
                created_ms: created,
                expires_ms: created + cashlinks::LINK_DAYS * 24 * 60 * 60 * 1000,
                claim_started_ms: 0,
                request_id: None,
                claimer: None,
                settled: false,
                chain: if quote.from_arc { "arc" } else { "" }.into(),
            })
            .await?;
        if !recorded {
            if let Some(plan) = state
                .social
                .quotes
                .lock()
                .map_err(internal)?
                .get(&quote_id)
                .and_then(|q| q.plan.clone())
            {
                return Ok(Json(plan));
            }
            return Err(bad("this link already exists"));
        }
    }
    let mut quotes = state.social.quotes.lock().map_err(internal)?;
    let stored = quotes
        .get_mut(&quote_id)
        .ok_or((StatusCode::NOT_FOUND, "send quote not found".into()))?;
    // Two executes racing: the first plan stands (the other intent is never signed).
    if let Some(plan) = &stored.plan {
        return Ok(Json(plan.clone()));
    }
    let mut summary = vec![
        json!({"label":"Send to","value":quote.label}),
        json!({"label":"Amount","value":markets::say_money(quote.usdc_units,&quote.currency,rate)}),
    ];
    if let Some(get) = &quote.they_get {
        summary.insert(1, json!({"label":"They get","value":get}));
    }
    // One fee: a cash link's claim delivery and any network cost together.
    let mut charged = fee.unwrap_or(0);
    if let Some((_, note, gift)) = &quote.link {
        summary[1] =
            json!({"label":"They get","value":markets::say_money(*gift,&quote.currency,rate)});
        charged += quote.usdc_units.saturating_sub(*gift);
        if let Some(note) = note {
            summary.push(json!({"label":"Note","value":note}));
        }
    }
    if charged > 0 {
        summary
            .push(json!({"label":"Fee","value":markets::say_money(charged,&quote.currency,rate)}));
    }
    // A first send from an empty tank fills it once; the ETH stays theirs.
    if gas > 0 {
        summary.push(json!({"label":"Gas top-up (one time)","value":markets::say_money(gas,&quote.currency,rate)}));
    }
    let extra = fee.unwrap_or(0) + gas;
    if extra > 0 {
        summary.push(json!({"label":"You pay","value":markets::say_money(quote.usdc_units + extra,&quote.currency,rate)}));
    }
    let plan = json!({"intentId":intent_id,"kind":"send","summary":summary,"transactions":transactions,"expiresAtUnixMs":now()+120_000});
    stored.plan = Some(plan.clone());
    Ok(Json(plan))
}
// A bank withdrawal from Spendable: Daya opens a one-time USDC address on Base, and the phone sends
// the USDC there. Daya's idempotency key is the quote, so a retried execute gets the same address.
async fn bank_plan(
    state: &AppState,
    user: &app_balance::VerifiedWallets,
    quote_id: &str,
    quote: &SendQuote,
    payout: &daya::Payout,
    get: u128,
    fee: u128,
) -> Result<(Value, String, u64), ApiError> {
    let rate = app_balance::fx_rate(&quote.currency).await?;
    let (funding_account, address, expires) = state
        .daya
        .open_payout(user, payout, "BASE", &format!("atlas-{quote_id}"))
        .await?;
    let (intent_id, transactions, network, gas) = spend_plan(
        state,
        user.user_id.clone(),
        &quote.sender_wallet,
        &address,
        quote.usdc_units,
        quote.network_units,
        quote.gas_units,
        &quote.currency,
        rate,
    )
    .await?;
    // Never give the phone a plan that spends more USDC for its network fee than they reviewed.
    checked_bank_network_fee(quote.network_units, network)?;
    let network_ngn = bank_network_naira(network, rate);
    let gas_ngn = bank_network_naira(gas, rate);
    let total_fee = fee.saturating_add(network_ngn);
    // One fee: the bank charge and any fresh USDC spent on the network together. A first cash-out
    // from an empty tank fills it once (the ETH stays theirs): the one other line.
    let mut summary = vec![
        json!({"label":"Send to","value":quote.label}),
        json!({"label":"Bank gets","value":markets::say_micros(get, "NGN")}),
        json!({"label":"Fee","value":markets::say_micros(total_fee, "NGN")}),
    ];
    if gas_ngn > 0 {
        summary.push(
            json!({"label":"Gas top-up (one time)","value":markets::say_micros(gas_ngn, "NGN")}),
        );
    }
    summary.extend([
        json!({"label":"You pay","value":markets::say_micros(get + total_fee + gas_ngn, "NGN")}),
        json!({"label":"Rate","value":all_in_rate(get.saturating_add(fee), quote.usdc_units)}),
        json!({"label":"Bank payout","value":"Waiting for your USDC"}),
    ]);
    eprintln!(
        "bank withdrawal {quote_id}: quoted_network_usdc={} prepared_network_usdc={network} gas_topup_usdc={gas}",
        quote.network_units
    );
    let plan = json!({"intentId":intent_id,"kind":"send","summary":summary,"transactions":transactions,"expiresAtUnixMs":now()+120_000});
    Ok((plan, funding_account, expires))
}
// Naira (micros) per dollar of USDC (units) that leaves the balance: "₦1,487.76 per $1".
fn all_in_rate(naira: u128, usdc: u128) -> String {
    format!(
        "{} per $1",
        markets::say_micros(naira.saturating_mul(1_000_000) / usdc.max(1), "NGN")
    )
}
#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn friends_remember_sends_and_stars_newest_first() {
        let social = SocialState {
            path: None,
            postgres: None,
            ledger: Arc::new(Mutex::new(Ledger::default())),
            quotes: Arc::new(Mutex::new(HashMap::new())),
        };
        for (id, handle) in [("u1", "ada"), ("u2", "tunde"), ("u3", "zee")] {
            social.ledger.lock().unwrap().handles.insert(
                handle.into(),
                HandleRecord {
                    user_id: id.into(),
                    handle: handle.into(),
                    display_name: None,
                    evm_wallet: "0x0".into(),
                    solana_wallet: None,
                },
            );
        }
        social.keep_friend("me", "u1", true, None).await.unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
        social.keep_friend("me", "u2", true, None).await.unwrap();
        social
            .keep_friend("me", "u3", false, Some(true))
            .await
            .unwrap();
        // Unstarring someone never paid drops them; starring keeps a paid one's recency.
        social
            .keep_friend("me", "u1", false, Some(true))
            .await
            .unwrap();
        let list = social.friends("me").await.unwrap();
        let handles: Vec<_> = list.iter().map(|f| f["handle"].as_str().unwrap()).collect();
        assert_eq!(handles, ["tunde", "ada", "zee"]);
        assert_eq!(list[1]["favorite"], true);
        social
            .keep_friend("me", "u3", false, Some(false))
            .await
            .unwrap();
        assert_eq!(social.friends("me").await.unwrap().len(), 2);
        assert!(social.friends("someone else").await.unwrap().is_empty());
    }
    #[test]
    fn a_send_never_spends_more_on_relay_than_the_fee_reviewed() {
        // Relay's same-chain fee was about 2.34 cents on 12 Oct.
        // Relay asked 2.34 cents; the quote shows it with room: 2.54 cents.
        let quoted = markets::fee_room(23_400);
        assert_eq!(quoted, 25_400);
        assert!(super::checked_relay_fee(quoted, 23_400).is_ok());
        assert!(super::checked_relay_fee(quoted, 25_400).is_ok());
        assert!(super::checked_relay_fee(quoted, 0).is_ok());
        // Never a hair past what they reviewed.
        assert!(super::checked_relay_fee(quoted, 25_401).is_err());
        // Quoted with the wallet's own ETH paying, then none left: a fresh look first.
        assert!(super::checked_relay_fee(0, 23_400).is_err());
    }

    #[test]
    fn a_short_send_names_its_fees_and_the_most_that_fits() {
        let short = Short {
            amount: 200_000_000,
            cash: 148_400,
            trading: 0,
            arc: 0,
            network: 31_000,
            gas: 0,
            currency: "NGN",
            rate: 1_359_000_000,
        };
        let (status, text) = short.error(52_130_000, Some("₦149.00".into()));
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            text,
            "Not enough in Spendable. You need ₦252.13 (₦200.00 plus ₦52.13 in fees) and have ₦201.67. You can send up to ₦149.00."
        );
        // The app offers Add money on "Not enough", and Move from trading on "is in Trading".
        let (_, none) = short.error(52_130_000, None);
        assert_eq!(
            none,
            "Not enough in Spendable. You need ₦252.13 (₦200.00 plus ₦52.13 in fees) and have ₦201.67."
        );
        let in_trading = Short {
            trading: 2_000_000,
            ..short
        };
        let (_, text) = in_trading.error(52_130_000, Some("₦149.00".into()));
        assert!(text.starts_with("Not enough in Spendable."));
        assert!(text.ends_with("₦2,718.00 is in Trading."));
        let (_, plain) = short.error(0, None);
        assert_eq!(
            plain,
            "Not enough in Spendable. You need ₦200.00 and have ₦201.67."
        );
        // Cash on Arc is named when Trading is empty: the app offers Move from Arc.
        let on_arc = Short {
            arc: 1_000_000,
            ..short
        };
        let (_, text) = on_arc.error(0, Some("₦149.00".into()));
        assert_eq!(
            text,
            "Not enough in Spendable. You need ₦200.00 and have ₦201.67. ₦1,359.00 is on Arc."
        );
    }

    #[test]
    fn a_friend_paid_in_their_currency_is_reviewed_in_the_senders() {
        // The app's two shapes: with the sender's own currency, and without it.
        let theirs: SendRequest = serde_json::from_value(json!({
            "destination":{"type":"atlas","handle":"ada"},
            "amount":{"amount":"50.00","currency":"CAD"},"displayCurrency":"NGN"}))
        .unwrap();
        assert_eq!(theirs.display_currency.as_deref(), Some("NGN"));
        let plain: SendRequest = serde_json::from_value(json!({
            "destination":{"type":"atlas","handle":"ada"},
            "amount":{"amount":"5000","currency":"NGN"}}))
        .unwrap();
        assert_eq!(plain.display_currency, None);
        // CA$50 at 1.40 is 35.714285 USDC, which is ₦48,535.71 at ₦1,359.
        let units = 50_000_000 * 1_000_000 / 1_400_000;
        assert_eq!(in_currency(units, 1_359_000_000), 48_535_713_315);
        // Never more than what was typed, by a hair at most.
        assert!(in_currency(units, 1_400_000) <= 50_000_000);
    }

    #[test]
    fn expensive_fallback_requires_another_fee_review() {
        assert!(checked_bank_network_fee(22_006, 300_000).is_err());
        assert!(checked_bank_network_fee(22_006, 22_007).is_err());
        assert!(checked_bank_network_fee(22_006, 22_006).is_ok());
        assert!(checked_bank_network_fee(22_006, 0).is_ok());
        assert!(checked_bank_network_fee(0, 1).is_err());
    }

    #[test]
    fn bank_network_charge_is_added_once_to_the_total() {
        let delivery = bank_network_naira(22_006, 1_560_000_000);
        assert_eq!(delivery, 34_329_360); // ₦34.32936 at ₦1,560 per USDC.
        assert_eq!(707_000_000_u128 + delivery, 741_329_360);
        assert_eq!(bank_network_naira(0, 1_560_000_000), 0);
    }

    #[test]
    fn provider_rate_is_distinct_from_network_cash_charge() {
        // ₦700 to the bank + ₦7 Daya fee = 0.453205 USDC at ₦1,560; Relay adds 0.022006.
        assert_eq!(super::all_in_rate(707_000_000, 475_211), "₦1,487.76 per $1");
        // Cash already on Base: nothing to move, so it's Daya's own rate.
        assert_eq!(super::all_in_rate(707_000_000, 453_205), "₦1,560.00 per $1");
    }
    #[test]
    fn avatars_must_be_small_images() {
        let jpeg = format!("data:image/jpeg;base64,{}", "A".repeat(400));
        assert!(valid_avatar(&jpeg));
        assert!(!valid_avatar("data:image/gif;base64,AAAA"));
        assert!(!valid_avatar(&format!(
            "data:image/png;base64,{}",
            "A".repeat(200_000)
        )));
        assert!(!valid_avatar(&format!(
            "data:image/png;base64,{}<script>",
            "A".repeat(400)
        )));
    }
    use super::*;
    #[test]
    fn handle_validation() {
        for valid in ["ade", "a_3", "abc12345678901234567"] {
            assert!(!invalid_handle(valid));
        }
        for invalid in ["ab", "ABC", "a-b", "abc12345678901234567890"] {
            assert!(invalid_handle(invalid));
        }
    }
    #[test]
    fn a_handle_claim_keeps_the_name_tidied() {
        assert_eq!(display_name(None).unwrap(), None);
        assert_eq!(display_name(Some("   ")).unwrap(), None);
        assert_eq!(
            display_name(Some("  Ada   Obi ")).unwrap().as_deref(),
            Some("Ada Obi")
        );
        assert_eq!(
            display_name(Some("Chíọmá Ẹ̀bẹ́")).unwrap().as_deref(),
            Some("Chíọmá Ẹ̀bẹ́")
        );
        assert!(display_name(Some(&"a".repeat(61))).is_err());
        assert!(display_name(Some("Ada\u{0}Obi")).is_err());
        assert!(display_name(Some("1234")).is_err());
    }
    #[test]
    fn send_amounts_are_exact_decimal() {
        assert_eq!(parse_micros("0.123456").unwrap(), 123456);
        assert!(parse_micros("0.1234567").is_err());
    }
}

// Save the confirmation's receipt before the phone signs; this does not submit an action.
pub(super) async fn execute_send(
    State(state): State<AppState>,
    Path(quote_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let owner = app_balance::verified_wallets(&state, &headers)
        .await?
        .user_id;
    let quote = state
        .social
        .quotes
        .lock()
        .map_err(internal)?
        .get(&quote_id)
        .cloned()
        .ok_or((StatusCode::NOT_FOUND, "send quote not found".into()))?;
    if quote.owner != owner {
        return Err((
            StatusCode::FORBIDDEN,
            "send quote belongs to another user".into(),
        ));
    }
    // Includes the durable receipt write: a second execute cannot race a new intent or reset a
    // progressing receipt after the first response has already been signed by the user.
    let _preparation = quote.preparation.lock().await;
    let plan =
        execute_send_inner(State(state.clone()), Path(quote_id), headers, Json(body)).await?;
    let intent_id = plan.0["intentId"]
        .as_str()
        .ok_or_else(|| internal("send plan missing intent"))?;
    if state.history.find(&owner, intent_id).await?.is_some() {
        return Ok(plan);
    }
    let mut receipt = transactions::Receipt::plan(&owner, &plan.0);
    receipt.usdc_units = Some(quote.usdc_units.to_string());
    if let Some((escrow, _, _)) = &quote.link {
        receipt.kind = "cashlink".into();
        receipt.link_escrow = Some(escrow.clone());
    }
    if quote.bank.is_some() {
        receipt.kind = "offramp".into();
    }
    receipt.title = transactions::title(&receipt.kind, &receipt.symbol);
    state.history.put(&receipt).await?;
    // A confirmed send makes them a recent friend. Remembering is a nicety: it never fails the send.
    if let Some(friend) = &quote.friend {
        if let Err(error) = state.social.keep_friend(&owner, friend, true, None).await {
            eprintln!("could not remember a recent friend: {}", error.1);
        }
    }
    Ok(plan)
}

// GET /v1/friends → { friends }: starred and recently paid Atlas Friends.
pub(super) async fn friends(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let owner = app_balance::verified_wallets(&state, &headers)
        .await?
        .user_id;
    Ok(Json(
        json!({ "friends": state.social.friends(&owner).await? }),
    ))
}
#[derive(Deserialize)]
pub(super) struct FriendStar {
    handle: String,
    favorite: bool,
}
// POST /v1/friends { handle, favorite } → { friends }: stars or unstars an Atlas Friend.
pub(super) async fn star_friend(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<FriendStar>,
) -> Result<Json<Value>, ApiError> {
    let owner = app_balance::verified_wallets(&state, &headers)
        .await?
        .user_id;
    let handle = body
        .handle
        .trim()
        .trim_start_matches('@')
        .to_ascii_lowercase();
    let record = state
        .social
        .find_handle(&handle)
        .await?
        .ok_or((StatusCode::NOT_FOUND, "unknown handle".into()))?;
    if record.user_id == owner {
        return Err(bad("You can't star yourself."));
    }
    state
        .social
        .keep_friend(&owner, &record.user_id, false, Some(body.favorite))
        .await?;
    Ok(Json(
        json!({ "friends": state.social.friends(&owner).await? }),
    ))
}
