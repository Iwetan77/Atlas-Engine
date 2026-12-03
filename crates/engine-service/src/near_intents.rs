use super::*;
use base64::Engine;
use engine_execution::near_intents::{AppFee, ChainTx, Client, QuoteRequest, Token};
use engine_execution::relay_link::{HoodPay, HoodSwap, MonadPay, MonadSwap};
use engine_execution::swaps::uniswap::BASE_USDC;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
const BASE_USDC_1CLICK: &str = "nep141:base-0x833589fcd6edb6e08f4c7c32d4f71b54bda02913.omft.near";
static NEXT: AtomicU64 = AtomicU64::new(1);

// A poll or a second next request must not restore a preparation while its commit is in flight.
static STEP_LOCKS: std::sync::OnceLock<
    Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
> = std::sync::OnceLock::new();
async fn step_guard(id: &str) -> Result<tokio::sync::OwnedMutexGuard<()>, ApiError> {
    let lock = {
        let mut locks = STEP_LOCKS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .map_err(internal)?;
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = locks
            .get(id)
            .and_then(std::sync::Weak::upgrade)
            .unwrap_or_else(|| Arc::new(tokio::sync::Mutex::new(())));
        locks.insert(id.into(), Arc::downgrade(&lock));
        lock
    };
    Ok(lock.lock_owned().await)
}

#[derive(Clone)]
pub(super) struct NearState {
    client: Client,
    quotes: Arc<Mutex<HashMap<String, StoredQuote>>>,
    withdrawals: Arc<Mutex<HashMap<String, WithdrawQuote>>>,
    recoveries: Arc<Mutex<HashMap<String, SuiRecovery>>>,
    intents: Arc<Mutex<HashMap<String, StoredIntent>>>,
    tokens: Arc<Mutex<Option<(Instant, Vec<Token>)>>>,
    icons: Arc<Mutex<HashMap<String, String>>>,
    icon_http: reqwest::Client,
    // Robinhood Chain coins beyond 1Click's list, by contract, as GeckoTerminal last priced them
    // (None: not tradable here), with when.
    hood_coins: Arc<Mutex<HashMap<String, (Instant, Option<HoodCoin>)>>>,
    // The tokens CoinGecko has reviewed and lists, per chain Atlas supports (lowercase addresses),
    // refreshed daily: a token found by search counts as verified only when it's among them, so a
    // look-alike with the same name never does. Held with the time it's good until.
    listed: Arc<Mutex<Option<(Instant, Arc<Listed>)>>>,
    listed_refresh: Arc<std::sync::atomic::AtomicBool>,
    monad_rpc: reqwest::Url,
    hood_rpc: reqwest::Url,
    postgres: Option<Arc<tokio_postgres::Client>>,
}
// The EVM chains besides Base where Atlas holds coins in the user's own wallet, each read through
// its own RPC: Monad, and Robinhood Chain (1Click's "hood").
#[derive(Clone, Copy, PartialEq, Debug)]
enum EvmChain {
    Monad,
    Robinhood,
}
impl EvmChain {
    fn name(self) -> &'static str {
        match self {
            EvmChain::Monad => "Monad",
            EvmChain::Robinhood => "Robinhood Chain",
        }
    }
    // 1Click's name for the chain, on its tokens.
    fn blockchain(self) -> &'static str {
        match self {
            EvmChain::Monad => "monad",
            EvmChain::Robinhood => "hood",
        }
    }
    // What eth_chainId answers: 143 and 4663.
    fn id_hex(self) -> &'static str {
        match self {
            EvmChain::Monad => "0x8f",
            EvmChain::Robinhood => "0x1237",
        }
    }
}
#[derive(Clone)]
struct StoredQuote {
    owner: String,
    wallet: String,
    recipient: String,
    asset: Token,
    amount: u128,
    minimum_out: u128,
    currency: String,
    expires: u64,
    // An unlisted Sui coin: 1Click delivers SUI, then Cetus swaps it into this coin.
    then_swap: Option<SuiSwap>,
    sell_sui: bool,
    // Paid from Solana cash (`wallet` is the Solana wallet), and what that costs on top (USD micros).
    from_solana: bool,
    network_fee: u128,
    sale: Option<SuiSale>,
    // The Atlas asset id traded (for the trade book), and a Monad sale (the phone sends the coin).
    asset_id: String,
    monad_sale: bool,
    // Paid from Solana through Relay into 1Click's Base deposit address (see pay_from).
    relayed: bool,
    // A NEAR sale from a wallet short of NEAR for its network fee: USDC (units) swapped into NEAR
    // first, from the user's cash, before the sale itself (see sale_gas).
    gas_first: Option<u128>,
    // A Robinhood Chain buy into a wallet short of ETH there: USD micros of the payment Relay lands
    // as ETH for the coin's later sale (kept in the wallet; see HOOD_GAS_FLOOR_WEI).
    hood_gas: u128,
    // Max on the chain's own coin (SUI): the sale sends everything, and its one network fee comes out of
    // the sale, so nothing is left behind.
    everything: bool,
}
#[derive(Clone)]
struct SuiRecovery {
    intent: StoredIntent,
    input: u128,
    expected: u128,
    expires: u64,
    currency: String,
    rate: u128,
    // The swap built when the user tapped Buy, waiting for their device's approval (bridge
    // /sui/swap/prepare); /signed brings the approval and the bridge commits it.
    prepare_id: Option<String>,
}
// A paid Sui buy whose swap failed can be finished from the SUI already received, as long as
// that SUI is still in the wallet: a swap that went through would have spent it. The wallet is
// read on-chain before every resume, so the error's wording never decides it.
const NOTHING_SENT: &str = "nothing was sent";
fn recoverable_sui(i: &StoredIntent) -> bool {
    !i.sell_sui
        && i.status.state == "failed"
        && i.status.stage == "execute"
        && i.then_swap.as_ref().is_some_and(|s| s.network != "near")
}
// Privy refuses our server's request to sign as the user (both login tokens, 2026-10-01). Buys whose
// later step signs that way would strand the money halfway (a paid DEEP buy stopped as SUI), so they're
// refused up front until that step moves to the user's device approving it, as the finish-a-paid-buy
// path already does.
fn nothing_sent(reason: &str) -> bool {
    reason.contains(NOTHING_SENT) || reason.contains("nothing was signed")
}
// The reason a bridge call gave, short enough for a message ("Sui swap unavailable: " dropped).
fn short_reason(reason: &str) -> String {
    reason
        .trim_start_matches("Sui swap unavailable: ")
        .chars()
        .take(260)
        .collect()
}
// The second leg of an unlisted Sui buy.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct SuiSwap {
    #[serde(default)]
    network: String,
    coin_type: String,
    symbol: String,
    name: String,
    decimals: u32,
    icon_url: Option<String>,
    // SUI (MIST) to swap, after keeping SUI_GAS_RESERVE for gas.
    sui_in: u128,
    expected_out: u128,
    // What's kept back for gas: only what the wallet was missing of its reserve (NEAR_GAS_RESERVE or
    // SUI_GAS_RESERVE). Older plans, without it, kept the whole reserve.
    #[serde(default)]
    keep: Option<u128>,
    // The cash (USDC units) that bought `keep`, paid on top of the coin: "Gas top-up (one time)".
    #[serde(default)]
    gas_usdc: u128,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct SuiSale {
    #[serde(default)]
    network: String,
    coin_type: String,
    symbol: String,
    name: String,
    decimals: u32,
    icon_url: Option<String>,
    amount: u128,
    minimum_sui: u128,
    // What the swap's proceeds keep back for gas before the cash-out: only what the wallet is missing of
    // its reserve (NEAR_GAS_RESERVE or SUI_GAS_RESERVE), as quoted. Older sales, without it, kept the
    // whole reserve.
    #[serde(default)]
    keep: Option<u128>,
}
// A swap's proceeds left for the cash-out: what the quote said to keep for gas comes off, the same
// amount at execution (older sales, without it, keep the whole reserve).
fn cashout_after_gas(proceeds: u128, sale: Option<&SuiSale>) -> u128 {
    let reserve = if sale.is_some_and(|s| s.network == "near") {
        NEAR_GAS_RESERVE
    } else {
        SUI_GAS_RESERVE
    };
    proceeds.saturating_sub(sale.and_then(|s| s.keep).unwrap_or(reserve))
}
// How long a deposit whose broadcast timed out may stay unseen by 1Click before it counts as never sent.
const UNSURE_DEPOSIT_MS: u64 = 15 * 60_000;
// What the user reads when their deposit to 1Click didn't go out: nothing left the balance.
const NOT_SENT: &str = "The payment didn't go through, so nothing left your balance. Try again.";
// SUI kept in the Sui wallet for gas: 0.02 SUI pays for dozens of swaps.
const SUI_GAS_RESERVE: u128 = 20_000_000;
// Room for one SUI transfer's network fee (its gas budget was 0.0002 SUI on mainnet, 2026-10-23).
const SUI_SALE_GAS: u128 = 2_000_000;
// Amounts of a chain's own coin too small to sell: no more than what a sale there needs for itself.
// Home leaves them out whatever the coin's price, since they can't be sold (Agba: never show reserves).
pub(super) struct Unsellable {
    pub(super) sui: u128,
    pub(super) monad: u128,
    pub(super) near: u128,
}
pub(super) async fn unsellable(state: &AppState) -> Unsellable {
    static NEAR_ROOM: std::sync::LazyLock<Mutex<Option<(Instant, u128)>>> =
        std::sync::LazyLock::new(Default::default);
    let cached = NEAR_ROOM
        .lock()
        .ok()
        .and_then(|held| *held)
        .filter(|(at, _)| at.elapsed() < Duration::from_secs(600))
        .map(|(_, room)| room);
    let near = match cached {
        Some(room) => room,
        None => match near_prices(state).await {
            Ok(prices) => {
                // A wallet account's 182 bytes, at NEAR's live prices.
                let room = sale_room(182, prices);
                if let Ok(mut held) = NEAR_ROOM.lock() {
                    *held = Some((Instant::now(), room));
                }
                room
            }
            // Unreadable for now: the room at the prices NEAR had when this was written.
            Err(_) => sale_room(
                182,
                NearPrices {
                    gas: 100_000_000,
                    per_byte: 10_000_000_000_000_000_000,
                    purchase: 1_000_000_000,
                },
            ),
        },
    };
    Unsellable {
        sui: SUI_SALE_GAS,
        monad: MONAD_SALE_GAS,
        near,
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct StoredIntent {
    owner: String,
    wallet: String,
    expected_to: String,
    expected_data: String,
    deposit_address: String,
    deposit_memo: Option<String>,
    #[serde(default)]
    asset: Option<Token>,
    expires: u64,
    status: markets::IntentStatus,
    #[serde(default)]
    then_swap: Option<SuiSwap>,
    #[serde(default)]
    sell_sui: bool,
    #[serde(default)]
    amount: u128,
    #[serde(default)]
    minimum_out: u128,
    #[serde(default)]
    sui_wallet: Option<String>,
    // Paid from Solana cash: the engine lands the transfer (`expected_to` is 1Click's address), after
    // the gas top-up when there is one.
    #[serde(default)]
    from_solana: bool,
    #[serde(default)]
    gas_request_id: Option<String>,
    // Paid from Base with no ETH: a gasless CoW top-up first (its order once placed), then the
    // transfer is handed out by /next.
    #[serde(default)]
    gas_topup: bool,
    #[serde(default)]
    gas_order: Option<String>,
    #[serde(default)]
    topup: Option<markets::BaseTopup>,
    #[serde(default)]
    sale: Option<SuiSale>,
    #[serde(default)]
    sale_permission_used: bool,
    #[serde(default)]
    ref_wallet: Option<String>,
    // The Atlas asset id traded, so a fill goes into the trade book.
    #[serde(default)]
    asset_id: String,
    // Monad: the deposit goes out from the phone on Monad (`expected_value` wei with it), and the
    // wallet's nonce when the plan was handed out: once it moves on, the plan may have gone out.
    #[serde(default)]
    origin_chain: String,
    #[serde(default)]
    expected_value: String,
    #[serde(default)]
    handed_nonce: Option<u64>,
    #[serde(default)]
    device: Option<DeviceStep>,
    // MON goes through Relay (1Click lists it but quotes no route to or from Monad).
    #[serde(default)]
    relay: Option<RelayLeg>,
    // Cash leaving Atlas as a coin for someone else's wallet: not a buy, so nothing for the trade book.
    #[serde(default)]
    withdraw: Option<Withdrawal>,
    // A NEAR sale waiting on NEAR for its network fee: this intent first buys that NEAR from the
    // user's cash; once it lands, the intent becomes this sale (stage sign, signed via /next).
    #[serde(default)]
    then_sell: Option<PendingSale>,
    // USDC (units) a sale turned into NEAR for its fees first, for its receipt.
    #[serde(default)]
    gas_bought: u128,
    // A Robinhood trade refunded as USDG, on its way back to Trading.
    #[serde(default)]
    refund: Option<Refund>,
    // A Max sale of the chain's own coin (see StoredQuote::everything).
    #[serde(default)]
    everything: bool,
    // When a deposit's broadcast timed out (its outcome unknown), so the sale can end if 1Click never
    // sees it.
    #[serde(default)]
    unsure_since: Option<u64>,
}
#[derive(Clone, Serialize, Deserialize)]
struct PendingSale {
    // The cash wallet the sale pays into, and the NEAR wallet it sells from.
    wallet: String,
    near_wallet: String,
    asset: Token,
    asset_id: String,
    amount: u128,
    minimum_out: u128,
    sale: Option<SuiSale>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Withdrawal {
    network: String,
    address: String,
    fee: u128,
}
// A withdrawal quote, kept until its plan is made (once).
#[derive(Clone)]
struct WithdrawQuote {
    owner: String,
    wallet: String,
    from_solana: bool,
    relayed: bool,
    network_fee: u128,
    option: &'static DepositOption,
    token: Token,
    address: String,
    amount: u128,
    fee: u128,
    minimum_out: u128,
    receive: u128,
    currency: String,
    expires: u64,
}
#[derive(Clone, Serialize, Deserialize)]
struct RelayLeg {
    request_id: String,
    // Paid from Base: the authorization the phone signs, and Relay's name for the flow.
    #[serde(default)]
    typed_data: Option<Value>,
    #[serde(default)]
    api: String,
    // The quoted amount out (MON wei bought, or USDC units a sale brings), for the trade book.
    expected_out: u128,
    // The user's currency when they confirmed, for what a refund says.
    #[serde(default)]
    currency: String,
}
// A Robinhood trade Relay couldn't finish and refunded as USDG in the user's wallet there: a buy
// whose coin swap failed on arrival (the price moved), or a sale's dollars it couldn't pay out.
// Bringing it back to Trading is the trade's own last step: the phone signs one gasless USDG
// authorization under the confirmation the trade already has, and Relay lands USDC in Trading.
#[derive(Clone, Serialize, Deserialize)]
struct Refund {
    // When Relay was seen refunding (or a try came back): how long to look for the USDG before
    // calling it refunded where the trade was paid from.
    since: u64,
    // Relay's quote the phone signs (made again when stale), and whether it was handed over.
    #[serde(default)]
    moved: Option<RefundMove>,
    #[serde(default)]
    handed: bool,
}
#[derive(Clone, Serialize, Deserialize)]
struct RefundMove {
    request_id: String,
    typed_data: Value,
    api: String,
    // The USDG units taken (all the wallet held) and the USDC units that land in Trading.
    held: u128,
    back: u128,
}
#[derive(Clone, Serialize, Deserialize)]
struct DeviceStep {
    prepare_id: String,
    commit_path: String,
    transactions: Vec<Value>,
    expires: u64,
    kind: String,
}

// CoinGecko's chain names for the chains Atlas supports, keyed by Atlas's.
const LISTED_CHAINS: [(&str, &str); 8] = [
    ("sui", "sui"),
    ("near", "near-protocol"),
    ("monad", "monad"),
    ("arc", "arc"),
    ("base", "base"),
    ("solana", "solana"),
    ("ethereum", "ethereum"),
    ("arbitrum", "arbitrum-one"),
];
#[derive(Default)]
pub(super) struct Listed(HashMap<&'static str, HashSet<String>>);
impl Listed {
    fn from_coins(coins: &[Value]) -> Self {
        let mut by_chain: HashMap<&'static str, HashSet<String>> = HashMap::new();
        for coin in coins {
            for (chain, platform) in LISTED_CHAINS {
                if let Some(address) = coin["platforms"][platform]
                    .as_str()
                    .filter(|a| !a.is_empty())
                {
                    by_chain
                        .entry(chain)
                        .or_default()
                        .insert(address.to_ascii_lowercase());
                }
            }
        }
        Self(by_chain)
    }
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    // Whether CoinGecko lists this exact token on this chain.
    pub(super) fn has(&self, chain: &str, address: &str) -> bool {
        self.0
            .get(chain)
            .is_some_and(|set| set.contains(&address.to_ascii_lowercase()))
    }
}
impl NearState {
    // See markets::sweep.
    pub(super) fn sweep(&self) -> Vec<(&'static str, usize)> {
        let at = now();
        let mut kept = Vec::new();
        if let Ok(mut quotes) = self.quotes.lock() {
            quotes.retain(|_, q| q.expires + markets::QUOTE_KEPT_MS > at);
            kept.push(("near quotes", quotes.len()));
        }
        if let Ok(mut quotes) = self.withdrawals.lock() {
            quotes.retain(|_, q| q.expires + markets::QUOTE_KEPT_MS > at);
        }
        if let Ok(mut held) = self.hood_coins.lock() {
            held.retain(|_, (made, _)| made.elapsed() < markets::LOOKUP_KEPT);
            kept.push(("robinhood coins", held.len()));
        }
        kept
    }
}
impl NearState {
    pub(super) async fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let postgres = if let Ok(url) = env::var("DATABASE_URL") {
            let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await?;
            tokio::spawn(async move {
                if let Err(error) = connection.await {
                    eprintln!("near intents database connection ended: {error}");
                }
                database_lost();
            });
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS atlas_near_intents (
                intent_id TEXT PRIMARY KEY, owner TEXT NOT NULL, payload TEXT NOT NULL,
                stage TEXT NOT NULL, expires_at_ms BIGINT NOT NULL)",
                )
                .await?;
            Some(Arc::new(client))
        } else {
            None
        };
        Ok(Self {
            client: Client::new(env::var("NEAR_INTENTS_API_KEY").ok())?,
            quotes: Arc::new(Mutex::new(HashMap::new())),
            withdrawals: Arc::new(Mutex::new(HashMap::new())),
            recoveries: Arc::new(Mutex::new(HashMap::new())),
            intents: Arc::new(Mutex::new(HashMap::new())),
            tokens: Arc::new(Mutex::new(None)),
            icons: Arc::new(Mutex::new(HashMap::new())),
            hood_coins: Arc::new(Mutex::new(HashMap::new())),
            icon_http: reqwest::Client::builder()
                .timeout(Duration::from_secs(6))
                .build()?,
            listed: Arc::new(Mutex::new(None)),
            listed_refresh: Arc::default(),
            postgres,
            monad_rpc: env_url("ATLAS_MONAD_MAINNET_RPC_URL", "https://rpc.monad.xyz").parse()?,
            hood_rpc: env_url(
                "ATLAS_ROBINHOOD_RPC_URL",
                "https://rpc.mainnet.chain.robinhood.com",
            )
            .parse()?,
        })
    }
    pub(super) fn listed_for_search(&self) -> Arc<Listed> {
        let cached = self.listed.lock().ok().and_then(|held| held.clone());
        let fresh = cached
            .as_ref()
            .is_some_and(|(until, _)| Instant::now() < *until);
        if !fresh && !self.listed_refresh.swap(true, Ordering::Relaxed) {
            let state = self.clone();
            tokio::spawn(async move {
                state.listed().await;
                state.listed_refresh.store(false, Ordering::Relaxed);
            });
        }
        // A cold verification list means an honest unverified badge, not a missing coin.
        cached.map(|(_, listed)| listed).unwrap_or_default()
    }
    pub(super) async fn listed(&self) -> Arc<Listed> {
        let last = self.listed.lock().ok().and_then(|held| held.clone());
        if let Some((until, listed)) = &last {
            if Instant::now() < *until {
                return listed.clone();
            }
        }
        let fetched = async {
            let body: Value = self
                .icon_http
                .get("https://api.coingecko.com/api/v3/coins/list")
                .query(&[("include_platform", "true")])
                // CoinGecko refuses requests without one.
                .header(reqwest::header::USER_AGENT, "Atlas/1.0")
                .timeout(Duration::from_secs(30))
                .send()
                .await
                .ok()?
                .error_for_status()
                .ok()?
                .json()
                .await
                .ok()?;
            Some(Listed::from_coins(body.as_array()?))
        }
        .await;
        // Unreachable: keep the last list, however old, and try again in ten minutes.
        let (fresh_for, listed) = match fetched {
            Some(listed) if !listed.is_empty() => (24 * 60 * 60, Arc::new(listed)),
            _ => (10 * 60, last.map(|(_, listed)| listed).unwrap_or_default()),
        };
        if let Ok(mut held) = self.listed.lock() {
            *held = Some((
                Instant::now() + Duration::from_secs(fresh_for),
                listed.clone(),
            ));
        }
        listed
    }
    async fn tokens(&self) -> Result<Vec<Token>, ApiError> {
        if let Some((at, list)) = self.tokens.lock().map_err(internal)?.as_ref() {
            if at.elapsed() < Duration::from_secs(60) {
                return Ok(list.clone());
            }
        }
        let list = self.client.tokens().await.map_err(venue)?;
        *self.tokens.lock().map_err(internal)? = Some((Instant::now(), list.clone()));
        let state = self.clone();
        let image_tokens = list.clone();
        tokio::spawn(async move {
            // CoinGecko IDs are supplied by 1Click. Fetch images in one bounded request.
            let ids: Vec<String> = image_tokens
                .iter()
                .filter(|t| supported(t))
                .filter_map(|t| t.coingecko_id.clone())
                .collect();
            if !ids.is_empty() {
                if let Ok(response) = state
                    .icon_http
                    .get("https://api.coingecko.com/api/v3/coins/markets")
                    .query(&[("vs_currency", "usd"), ("ids", &ids.join(","))])
                    .send()
                    .await
                {
                    if let Ok(rows) = response.json::<Vec<Value>>().await {
                        let mut icons = state.icons.lock().unwrap_or_else(|e| e.into_inner());
                        for row in rows {
                            if let (Some(id), Some(url)) =
                                (row["id"].as_str(), row["image"].as_str())
                            {
                                if url.starts_with("https://coin-images.coingecko.com/") {
                                    icons.insert(id.into(), url.into());
                                }
                            }
                        }
                    }
                }
            }
        });
        Ok(list)
    }
    async fn insert_intent(&self, id: &str, intent: StoredIntent) -> Result<(), ApiError> {
        if let Some(pg) = &self.postgres {
            let payload = serde_json::to_string(&intent).map_err(internal)?;
            pg.execute("INSERT INTO atlas_near_intents (intent_id,owner,payload,stage,expires_at_ms) VALUES ($1,$2,$3,$4,$5)",
                &[&id,&intent.owner,&payload,&intent.status.stage,&i64::try_from(intent.expires).map_err(internal)?])
                .await.map_err(internal)?;
        } else {
            self.intents
                .lock()
                .map_err(internal)?
                .insert(id.into(), intent);
        }
        Ok(())
    }
    async fn get_intent(&self, id: &str) -> Result<Option<StoredIntent>, ApiError> {
        if let Some(pg) = &self.postgres {
            let row = pg
                .query_opt(
                    "SELECT payload FROM atlas_near_intents WHERE intent_id=$1",
                    &[&id],
                )
                .await
                .map_err(internal)?;
            return row
                .map(|r| {
                    serde_json::from_str::<StoredIntent>(r.get::<_, &str>(0)).map_err(internal)
                })
                .transpose();
        }
        Ok(self.intents.lock().map_err(internal)?.get(id).cloned())
    }
    async fn save_intent(&self, id: &str, intent: StoredIntent) -> Result<(), ApiError> {
        if let Some(pg) = &self.postgres {
            let payload = serde_json::to_string(&intent).map_err(internal)?;
            pg.execute(
                "UPDATE atlas_near_intents SET payload=$2,stage=$3 WHERE intent_id=$1",
                &[&id, &payload, &intent.status.stage],
            )
            .await
            .map_err(internal)?;
        } else {
            self.intents
                .lock()
                .map_err(internal)?
                .insert(id.into(), intent);
        }
        Ok(())
    }
    pub(super) async fn monad_holdings(
        &self,
        owner: &str,
        wallet: &str,
    ) -> Result<Vec<(Token, u128)>, ApiError> {
        self.chain_holdings(EvmChain::Monad, owner, wallet).await
    }
    // Robinhood Chain coins bought through Atlas, and with them the ETH kept there for selling's
    // network fee and any USDG a buy that couldn't finish was refunded in: the user's money too.
    pub(super) async fn hood_holdings(
        &self,
        owner: &str,
        wallet: &str,
    ) -> Result<Vec<(Token, u128)>, ApiError> {
        self.chain_holdings(EvmChain::Robinhood, owner, wallet)
            .await
    }
    async fn chain_holdings(
        &self,
        chain: EvmChain,
        owner: &str,
        wallet: &str,
    ) -> Result<Vec<(Token, u128)>, ApiError> {
        let intents: Vec<StoredIntent> = if let Some(pg) = &self.postgres {
            pg.query(
                "SELECT payload FROM atlas_near_intents WHERE owner=$1",
                &[&owner],
            )
            .await
            .map_err(internal)?
            .into_iter()
            .map(|row| {
                serde_json::from_str::<StoredIntent>(row.get::<_, &str>(0)).map_err(internal)
            })
            .collect::<Result<_, _>>()?
        } else {
            self.intents
                .lock()
                .map_err(internal)?
                .values()
                .filter(|i| i.owner == owner)
                .cloned()
                .collect()
        };
        let mut assets = HashMap::<String, Token>::new();
        let mut traded = false;
        for intent in intents {
            if let Some(asset) = intent.asset.filter(|a| a.blockchain == chain.blockchain()) {
                traded = true;
                if intent.status.state == "filled" {
                    assets.insert(asset.asset_id.clone(), asset);
                }
            }
        }
        // On Robinhood Chain any trade may have left ETH (its gas) or USDG (a refund) behind.
        let leftovers = chain == EvmChain::Robinhood && traded;
        if assets.is_empty() && !leftovers {
            return Ok(Vec::new());
        }
        let catalog = self.tokens().await?;
        for asset in assets.values_mut() {
            // A Robinhood coin beyond 1Click's list is priced from its pools.
            let fresh = match asset.asset_id.strip_prefix("hood:") {
                Some(address) => self.hood_dex_coin(address).await.map(|c| c.token),
                None => catalog
                    .iter()
                    .find(|t| t.asset_id == asset.asset_id)
                    .cloned(),
            }
            .ok_or_else(|| venue(format!("no live price for {}", asset.symbol)))?;
            *asset = fresh;
        }
        if leftovers {
            for token in catalog.iter().filter(|t| {
                t.blockchain == chain.blockchain()
                    && (t.contract_address.is_none()
                        || t.contract_address.as_deref().is_some_and(|c| {
                            c.eq_ignore_ascii_case(engine_execution::relay_link::ROBINHOOD_USDG)
                        }))
            }) {
                assets
                    .entry(token.asset_id.clone())
                    .or_insert_with(|| token.clone());
            }
        }
        let id = self.evm_call(chain, "eth_chainId", json!([])).await?;
        if id.as_str() != Some(chain.id_hex()) {
            return Err(venue(format!(
                "{} RPC returned a different chain ID",
                chain.name()
            )));
        }
        let mut result = Vec::new();
        for asset in assets.into_values() {
            let units = self.evm_balance(chain, &asset, wallet).await?;
            if units > 0 {
                result.push((asset, units));
            }
        }
        Ok(result)
    }
    // What `wallet` holds of a Monad coin (native MON, or an ERC-20), in base units.
    async fn monad_balance(&self, asset: &Token, wallet: &str) -> Result<u128, ApiError> {
        self.evm_balance(EvmChain::Monad, asset, wallet).await
    }
    // The wallet's next Monad nonce, counting what's still pending.
    async fn monad_nonce(&self, wallet: &str) -> Result<u64, ApiError> {
        self.evm_nonce(EvmChain::Monad, wallet).await
    }
    // What `wallet` holds of a coin on `chain` (its native coin, or an ERC-20), in base units.
    async fn evm_balance(
        &self,
        chain: EvmChain,
        asset: &Token,
        wallet: &str,
    ) -> Result<u128, ApiError> {
        if !is_evm(wallet) {
            return Err(venue(format!("invalid {} wallet", chain.name())));
        }
        let value = if let Some(contract) = asset.contract_address.as_deref() {
            if !is_evm(contract) {
                return Err(venue(format!("invalid {} token contract", chain.name())));
            }
            let data = format!("0x70a08231{:0>64}", &wallet[2..].to_ascii_lowercase());
            self.evm_call(
                chain,
                "eth_call",
                json!([{"to":contract,"data":data},"latest"]),
            )
            .await?
        } else {
            self.evm_call(chain, "eth_getBalance", json!([wallet, "latest"]))
                .await?
        };
        hex_units(&value).ok_or_else(|| venue(format!("{} RPC returned no balance", chain.name())))
    }
    // The wallet's next nonce on `chain`, counting what's still pending.
    async fn evm_nonce(&self, chain: EvmChain, wallet: &str) -> Result<u64, ApiError> {
        let value = self
            .evm_call(chain, "eth_getTransactionCount", json!([wallet, "pending"]))
            .await?;
        hex_units(&value)
            .and_then(|n| u64::try_from(n).ok())
            .ok_or_else(|| venue(format!("{} RPC returned no nonce", chain.name())))
    }
    async fn evm_call(
        &self,
        chain: EvmChain,
        method: &str,
        params: Value,
    ) -> Result<Value, ApiError> {
        let rpc = match chain {
            EvmChain::Monad => &self.monad_rpc,
            EvmChain::Robinhood => &self.hood_rpc,
        };
        let response = self
            .icon_http
            .post(rpc.clone())
            .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
            .send()
            .await
            .map_err(venue)?;
        if !response.status().is_success() {
            return Err(venue(format!(
                "{} RPC HTTP {}",
                chain.name(),
                response.status()
            )));
        }
        let body: Value = response.json().await.map_err(venue)?;
        if !body["error"].is_null() {
            return Err(venue(format!("{} RPC returned an error", chain.name())));
        }
        Ok(body["result"].clone())
    }
    // The USDG (6 decimals) `wallet` holds on Robinhood Chain: what a buy there that couldn't finish
    // was refunded in, until it's brought back to Trading.
    pub(super) async fn hood_usdg(&self, wallet: &str) -> Result<u128, ApiError> {
        if !is_evm(wallet) {
            return Err(venue("invalid Robinhood Chain wallet"));
        }
        let data = format!("0x70a08231{:0>64}", &wallet[2..].to_ascii_lowercase());
        let value = self
            .evm_call(
                EvmChain::Robinhood,
                "eth_call",
                json!([{"to":engine_execution::relay_link::ROBINHOOD_USDG,"data":data},"latest"]),
            )
            .await?;
        hex_units(&value).ok_or_else(|| venue("Robinhood Chain RPC returned no balance"))
    }
    // A JSON-RPC call on Robinhood Chain, for checks that need its own state.
    pub(super) async fn hood_call(&self, method: &str, params: Value) -> Result<Value, ApiError> {
        self.evm_call(EvmChain::Robinhood, method, params).await
    }
    // The ETH (wei) a wallet holds on Robinhood Chain: its gas there.
    async fn hood_eth(&self, wallet: &str) -> Result<u128, ApiError> {
        if !is_evm(wallet) {
            return Err(venue("invalid Robinhood Chain wallet"));
        }
        let value = self
            .evm_call(
                EvmChain::Robinhood,
                "eth_getBalance",
                json!([wallet, "latest"]),
            )
            .await?;
        hex_units(&value).ok_or_else(|| venue("Robinhood Chain RPC returned no balance"))
    }
    // Sui coins the user bought through Atlas (from settled intents).
    async fn sui_coins(&self, owner: &str) -> Result<Vec<SuiSwap>, ApiError> {
        let intents: Vec<StoredIntent> = if let Some(pg) = &self.postgres {
            pg.query(
                "SELECT payload FROM atlas_near_intents WHERE owner=$1",
                &[&owner],
            )
            .await
            .map_err(internal)?
            .into_iter()
            .filter_map(|row| serde_json::from_str::<StoredIntent>(row.get::<_, &str>(0)).ok())
            .collect()
        } else {
            self.intents
                .lock()
                .map_err(internal)?
                .values()
                .filter(|i| i.owner == owner)
                .cloned()
                .collect()
        };
        let mut coins = HashMap::<String, SuiSwap>::new();
        for intent in intents {
            if let Some(sale) = intent.sale.as_ref().filter(|s| s.network != "near") {
                coins.insert(
                    sale.coin_type.clone(),
                    SuiSwap {
                        network: "sui".into(),
                        coin_type: sale.coin_type.clone(),
                        symbol: sale.symbol.clone(),
                        name: sale.name.clone(),
                        decimals: sale.decimals,
                        icon_url: sale.icon_url.clone(),
                        sui_in: 0,
                        expected_out: 0,
                        keep: None,
                        gas_usdc: 0,
                    },
                );
            }
            let landed = intent.status.state == "filled"
                || intent.status.stage == "execute"
                || intent
                    .status
                    .error
                    .as_deref()
                    .is_some_and(|e| e.starts_with("Your SUI arrived"));
            if let (true, Some(swap)) = (landed, intent.then_swap.filter(|s| s.network != "near")) {
                coins.insert(swap.coin_type.clone(), swap);
            }
        }
        Ok(coins.into_values().collect())
    }

    pub(super) fn icon_for(&self, asset: &Token) -> Option<String> {
        if let Some(address) = asset.asset_id.strip_prefix("hood:") {
            let held = self.hood_coins.lock().ok()?;
            return held.get(address)?.1.as_ref()?.icon.clone();
        }
        asset.coingecko_id.as_deref()
            .and_then(|id| self.icons.lock().ok().and_then(|m|m.get(id).cloned()))
            .or_else(||match asset.coingecko_id.as_deref() {
                Some("monad")=>Some("https://coin-images.coingecko.com/coins/images/38927/small/mon.png".into()),
                Some("sui")=>Some("https://coin-images.coingecko.com/coins/images/26375/small/sui-ocean-square.png".into()),
                _=>None
            })
    }
}
fn venue(error: impl std::fmt::Display) -> ApiError {
    (StatusCode::BAD_GATEWAY, error.to_string())
}
fn bad(message: &str) -> ApiError {
    (StatusCode::BAD_REQUEST, message.into())
}
fn conflict(message: &str) -> ApiError {
    (StatusCode::CONFLICT, message.into())
}
fn internal(error: impl std::fmt::Display) -> ApiError {
    (StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
fn id(prefix: &str) -> String {
    format!(
        "near-{prefix}-{}-{}",
        now(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}
fn is_evm(address: &str) -> bool {
    address.len() == 42
        && address.starts_with("0x")
        && address[2..].bytes().all(|b| b.is_ascii_hexdigit())
}
fn hex_units(value: &Value) -> Option<u128> {
    u128::from_str_radix(value.as_str()?.strip_prefix("0x")?, 16).ok()
}
fn valid_hash(hash: &str) -> bool {
    hash.len() == 66 && hash.starts_with("0x") && hash[2..].bytes().all(|b| b.is_ascii_hexdigit())
}
// UTC civil date from Unix days; no shell clock or local timezone dependence.
pub(super) fn deadline_utc(seconds_from_now: u64) -> String {
    let unix = now() / 1000 + seconds_from_now;
    let z = (unix / 86400) as i64 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    if m <= 2 {
        y += 1;
    }
    let s = unix % 86400;
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}
fn money(amount: u128, currency: &str, rate: u128) -> Value {
    let micros = amount.saturating_mul(rate) / 1_000_000;
    json!({"amount":markets::format_units(micros,6),"currency":currency})
}
fn usd_micros(value: &str) -> Result<u128, ApiError> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(venue("1Click returned an invalid USD valuation"));
    }
    let units = whole
        .parse::<u128>()
        .ok()
        .and_then(|n| n.checked_mul(1_000_000))
        .and_then(|n| {
            format!("{:0<6}", &fraction[..fraction.len().min(6)])
                .parse::<u128>()
                .ok()
                .and_then(|part| n.checked_add(part))
        })
        .ok_or_else(|| venue("1Click USD valuation is too large"))?;
    Ok(units)
}
fn unit_price(
    amount_in: u128,
    amount_out: u128,
    decimals: u32,
    currency: &str,
    rate: u128,
) -> Value {
    let scale = 10u128.checked_pow(decimals).unwrap_or(1);
    let value = amount_in.saturating_mul(scale).saturating_mul(rate) / amount_out.max(1);
    json!({"amount":markets::format_units(value,12),"currency":currency})
}
fn supported(token: &Token) -> bool {
    sell_route(&token.blockchain).is_some()
        && !matches!(token.symbol.as_str(), "USDC" | "USDT" | "USDT0")
        && (token.blockchain != "hood" || hood_coin(token))
}
// On Robinhood Chain, Atlas trades its own coins (its memecoins): not its ETH (the gas kept there),
// WETH, or its dollars (USDG, USDe), which are cash Atlas already holds elsewhere.
fn hood_coin(token: &Token) -> bool {
    token.contract_address.as_deref().is_some_and(is_evm)
        && !matches!(token.symbol.as_str(), "WETH" | "USDG" | "USDe")
}
// How a coin on each chain goes back to cash. A chain without one isn't bought at all.
fn sell_route(blockchain: &str) -> Option<&'static str> {
    match blockchain {
        "near" => Some("1Click from the NEAR wallet, or Ref then 1Click"),
        "monad" => Some("Relay from the Monad wallet, sent by the phone"),
        "sui" => Some("1Click from the Sui wallet, after Cetus for other coins"),
        "hood" => Some("Relay from the Robinhood Chain wallet, sent by the phone"),
        _ => None,
    }
}
fn recipient<'a>(
    token: &Token,
    user: &'a app_balance::VerifiedWallets,
) -> Result<&'a str, ApiError> {
    match token.blockchain.as_str() {
        "monad" => user
            .evm_wallet
            .as_deref()
            .filter(|w| is_evm(w))
            .ok_or_else(|| conflict("Privy EVM wallet is required for Monad")),
        "hood" => user
            .evm_wallet
            .as_deref()
            .filter(|w| is_evm(w))
            .ok_or_else(|| conflict("Privy EVM wallet is required for Robinhood Chain")),
        "sui" => Err(conflict(
            "A verified Sui wallet is required before buying Sui assets",
        )),
        "near" => Err(conflict(
            "A verified NEAR wallet is required before buying NEAR assets",
        )),
        _ => Err(bad("unsupported destination chain")),
    }
}
async fn destination(
    state: &AppState,
    headers: &HeaderMap,
    token: &Token,
    user: &app_balance::VerifiedWallets,
) -> Result<String, ApiError> {
    if !matches!(token.blockchain.as_str(), "sui" | "near") {
        return recipient(token, user).map(str::to_owned);
    }
    let AuthMode::Privy { bridge_url, http } = &state.auth else {
        return Err(conflict("Privy identity is required for this destination"));
    };
    let access_token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or((
            StatusCode::UNAUTHORIZED,
            "Privy access token required".into(),
        ))?;
    let response = http
        .post(format!("{bridge_url}/wallet/ensure"))
        .json(&json!({"accessToken":access_token,"chainType":token.blockchain}))
        .send()
        .await
        .map_err(|_| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "Privy receiving wallet unavailable".into(),
            )
        })?;
    if !response.status().is_success() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "Privy receiving wallet unavailable".into(),
        ));
    }
    let body: Value = response.json().await.map_err(internal)?;
    if body["userId"].as_str() != Some(user.user_id.as_str())
        || body["chainType"].as_str() != Some(token.blockchain.as_str())
    {
        return Err(venue("Privy receiving wallet identity mismatch"));
    }
    let address = body["address"]
        .as_str()
        .ok_or_else(|| venue("Privy omitted receiving wallet"))?;
    let valid = match token.blockchain.as_str() {
        "sui" => {
            address.len() == 66
                && address.starts_with("0x")
                && address[2..].bytes().all(|b| b.is_ascii_hexdigit())
        }
        "near" => address.len() == 64 && address.bytes().all(|b| b.is_ascii_hexdigit()),
        _ => false,
    };
    if !valid {
        return Err(venue("Privy returned an invalid receiving wallet address"));
    }
    Ok(address.to_owned())
}

// A settled 1Click buy lands in the user's own NEAR account. Read the NEP-141 contract,
// not an inferred 1Click amount: later sends and partial sells must change Home immediately.
// Also returns the coins it couldn't price or read right now, by asset id, for the balance to keep at
// their last confirmed value.
pub(super) async fn near_holdings(
    state: &AppState,
    headers: &HeaderMap,
    user: &app_balance::VerifiedWallets,
) -> Result<(Vec<(Token, u128)>, Vec<String>), ApiError> {
    let intents: Vec<StoredIntent> = if let Some(pg) = &state.near.postgres {
        pg.query(
            "SELECT payload FROM atlas_near_intents WHERE owner=$1",
            &[&user.user_id],
        )
        .await
        .map_err(internal)?
        .into_iter()
        .map(|row| serde_json::from_str::<StoredIntent>(row.get::<_, &str>(0)).map_err(internal))
        .collect::<Result<_, _>>()?
    } else {
        state
            .near
            .intents
            .lock()
            .map_err(internal)?
            .values()
            .filter(|intent| intent.owner == user.user_id)
            .cloned()
            .collect()
    };
    let mut tracked = HashMap::<String, Token>::new();
    for intent in intents {
        let details = intent
            .then_swap
            .as_ref()
            .filter(|s| s.network == "near")
            .map(|s| (&s.coin_type, &s.symbol, s.decimals))
            .or_else(|| {
                intent
                    .sale
                    .as_ref()
                    .filter(|s| s.network == "near")
                    .map(|s| (&s.coin_type, &s.symbol, s.decimals))
            });
        let through_ref = details.is_some();
        if let Some((contract, symbol, decimals)) = details {
            let asset = Token {
                asset_id: format!("ref:{contract}"),
                blockchain: "near".into(),
                symbol: symbol.clone(),
                decimals,
                contract_address: Some(contract.clone()),
                price: None,
                coingecko_id: None,
            };
            tracked.insert(asset.asset_id.clone(), asset);
        }
        // A Ref swap's wNEAR (bought for it, or the proceeds of a sale) counts too, whether or not
        // the rest went through: if a step failed, that's where the money is.
        if intent.status.state == "filled" || through_ref {
            if let Some(asset) = intent.asset.filter(|asset| asset.blockchain == "near") {
                tracked.insert(asset.asset_id.clone(), asset);
            }
        }
    }
    if tracked.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let catalog = state.near.tokens().await.unwrap_or_default();
    let mut priced = HashMap::new();
    let mut unread = Vec::new();
    for (id, mut asset) in tracked {
        if let Some(contract) = asset.asset_id.strip_prefix("ref:") {
            // A Ref coin nobody can price right now keeps its last value, not the whole balance.
            let Some(fresh) = ref_assets(state, contract)
                .await
                .ok()
                .and_then(|list| list.into_iter().find(|a| a["token"] == contract))
            else {
                unread.push(format!("near:{}", asset.asset_id));
                continue;
            };
            asset.price = Some(fresh["price"].clone());
            priced.insert(id, asset);
            continue;
        }
        match catalog
            .iter()
            .find(|token| token.asset_id == asset.asset_id)
        {
            Some(fresh) => {
                priced.insert(id, fresh.clone());
            }
            None => unread.push(format!("near:{}", asset.asset_id)),
        }
    }
    let tracked = priced;
    if tracked.is_empty() {
        return Ok((Vec::new(), unread));
    }
    let wallet = destination(state, headers, tracked.values().next().unwrap(), user).await?;
    let mut held = Vec::new();
    for asset in tracked.into_values() {
        let contract = asset
            .contract_address
            .as_deref()
            .ok_or_else(|| venue("An asset balance is temporarily unavailable"))?;
        if contract
            != asset
                .asset_id
                .trim_start_matches("nep141:")
                .trim_start_matches("ref:")
        {
            return Err(venue("An asset balance is temporarily unavailable"));
        }
        match near_coin_held(state, contract, &wallet).await {
            Ok(0) => {}
            Ok(units) => held.push((asset, units)),
            Err(_) => unread.push(format!("near:{}", asset.asset_id)),
        }
    }
    Ok((held, unread))
}

// NEAR RPC: one `query`, answered as the RPC sends it (errors included, for the caller to read).
async fn near_query(state: &AppState, params: Value) -> Result<Value, ApiError> {
    near_rpc(state, "query", params).await
}
async fn near_rpc(state: &AppState, method: &str, params: Value) -> Result<Value, ApiError> {
    // rpc.mainnet.near.org is deprecated and refuses requests.
    let rpc = env_url(
        "ATLAS_NEAR_MAINNET_RPC_URL",
        "https://free.rpc.fastnear.com",
    );
    state
        .near
        .icon_http
        .post(&rpc)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
        .send()
        .await
        .map_err(venue)?
        .error_for_status()
        .map_err(venue)?
        .json()
        .await
        .map_err(venue)
}
// A NEP-141 token balance of `account`, in base units.
async fn ft_balance(state: &AppState, contract: &str, account: &str) -> Result<u128, ApiError> {
    let args = base64::engine::general_purpose::STANDARD
        .encode(serde_json::to_vec(&json!({"account_id":account})).map_err(internal)?);
    let body = near_query(
        state,
        json!({"request_type":"call_function","finality":"final","account_id":contract,
            "method_name":"ft_balance_of","args_base64":args}),
    )
    .await?;
    let bytes = body["result"]["result"]
        .as_array()
        .and_then(|raw| {
            raw.iter()
                .map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| venue("An asset balance is temporarily unavailable"))?;
    let units: String = serde_json::from_slice(&bytes).map_err(venue)?;
    units.parse::<u128>().map_err(venue)
}
// Native NEAR (yocto) in `account`; one that doesn't exist yet holds none.
async fn near_native(state: &AppState, account: &str) -> Result<u128, ApiError> {
    let body = near_query(
        state,
        json!({"request_type":"view_account","finality":"final","account_id":account}),
    )
    .await?;
    if body["error"].to_string().contains("UNKNOWN_ACCOUNT")
        || body["result"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("does not exist"))
    {
        return Ok(0);
    }
    body["result"]["amount"]
        .as_str()
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| venue("Your NEAR balance is temporarily unavailable"))
}
// What the user holds of a NEAR coin. 1Click pays NEAR out as native NEAR (it unwraps wNEAR on the
// way), so for NEAR itself the native balance counts with any wNEAR.
async fn near_coin_held(state: &AppState, contract: &str, account: &str) -> Result<u128, ApiError> {
    let tokens = ft_balance(state, contract, account).await?;
    if contract == WRAP_NEAR {
        return Ok(tokens.saturating_add(near_native(state, account).await?));
    }
    Ok(tokens)
}
const WRAP_NEAR: &str = "wrap.near";
// What the user holds on Sui from Atlas buys (SUI left for gas included), valued in USD:
// (asset id, symbol, name, decimals, units, USDC units, icon). Nothing to read, nothing asked.
pub(super) fn sui_coin_key(value: &str) -> String {
    match value.split_once("::") {
        Some((address, rest)) => format!(
            "{}::{rest}",
            address
                .trim_start_matches("0x")
                .trim_start_matches('0')
                .to_ascii_lowercase()
        ),
        None => value.into(),
    }
}
// The price from the most liquid DexScreener pair that prices this coin (not one where it's the
// quote side).
fn best_sui_price(pairs: &Value, coin: &str) -> Option<f64> {
    pairs
        .as_array()?
        .iter()
        .filter(|p| {
            p["baseToken"]["address"]
                .as_str()
                .is_some_and(|a| sui_coin_key(a) == sui_coin_key(coin))
        })
        .max_by(|a, b| {
            let l = |p: &Value| p["liquidity"]["usd"].as_f64().unwrap_or(0.0);
            l(a).total_cmp(&l(b))
        })
        .and_then(|p| p["priceUsd"].as_str()?.parse::<f64>().ok())
        .filter(|p| p.is_finite() && *p > 0.0)
}
type SuiHolding = (String, String, String, u32, u128, u128, Option<String>);
// The user's Sui coins for the balance, and the ones held but unpriced right now (the balance keeps
// those at their last confirmed value instead of dropping them).
pub(super) async fn sui_holdings(
    state: &AppState,
    headers: &HeaderMap,
    user: &app_balance::VerifiedWallets,
) -> Result<(Vec<SuiHolding>, Vec<String>), ApiError> {
    sui_holdings_now(state, headers, user).await
}
// A Sui coin's dollar price from its most liquid DexScreener pair, shared for 30 seconds. When
// DexScreener is slow or refuses, the last price from the past half hour stands: a held coin never
// drops out of the balance because one lookup failed.
async fn sui_coin_price(http: reqwest::Client, coin: String) -> Option<f64> {
    static PRICES: std::sync::LazyLock<Mutex<HashMap<String, (Instant, f64)>>> =
        std::sync::LazyLock::new(Default::default);
    let last = PRICES.lock().ok()?.get(&coin).copied();
    if let Some((at, price)) = last {
        if at.elapsed() < Duration::from_secs(30) {
            return Some(price);
        }
    }
    let pairs: Option<Value> = async {
        http.get(format!("https://api.dexscreener.com/tokens/v1/sui/{coin}"))
            .timeout(Duration::from_secs(4))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()
    }
    .await;
    match pairs.and_then(|pairs| best_sui_price(&pairs, &coin)) {
        Some(price) => {
            if let Ok(mut held) = PRICES.lock() {
                held.insert(coin, (Instant::now(), price));
            }
            Some(price)
        }
        None => last
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(30 * 60))
            .map(|(_, price)| price),
    }
}
async fn sui_holdings_now(
    state: &AppState,
    headers: &HeaderMap,
    user: &app_balance::VerifiedWallets,
) -> Result<(Vec<SuiHolding>, Vec<String>), ApiError> {
    let coins = state.near.sui_coins(&user.user_id).await?;
    let tokens = state.near.tokens().await?;
    let Some(sui) = tokens
        .iter()
        .find(|t| t.blockchain == "sui" && t.symbol == "SUI")
    else {
        return Ok((Vec::new(), Vec::new()));
    };
    let owner = destination(state, headers, sui, user).await?;
    let balances = bridge(state, headers, "/sui/balances", json!({})).await?;
    if balances["address"].as_str() != Some(&owner) {
        return Err(venue("Balance wallet did not match"));
    }
    let held = |coin: &str| -> u128 {
        balances["result"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| {
                b["coinType"]
                    .as_str()
                    .is_some_and(|t| sui_coin_key(t) == sui_coin_key(coin))
            })
            .filter_map(|b| b["totalBalance"].as_str()?.parse::<u128>().ok())
            .sum()
    };
    let price_of = |v: &Option<Value>| {
        v.as_ref()
            .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()))
            .filter(|p: &f64| p.is_finite() && *p > 0.0)
    };
    let mut out = Vec::new();
    let mut unpriced = Vec::new();
    let sui_units = held("0x2::sui::SUI");
    // The same id search and buys use, so SUI's position card lines up with the holding.
    let sui_id = format!("near:{}", sui.asset_id);
    if sui_units > 0 {
        match price_of(&sui.price) {
            Some(price) => out.push((
                sui_id,
                "SUI".into(),
                "Sui".into(),
                9,
                sui_units,
                (sui_units as f64 / 1e9 * price * 1e6) as u128,
                state.near.icon_for(sui),
            )),
            None => unpriced.push(sui_id),
        }
    }
    // Every held coin's price at once.
    let held_coins: Vec<_> = coins
        .into_iter()
        .map(|coin| (held(&coin.coin_type), coin))
        .filter(|(units, _)| *units > 0)
        .collect();
    let lookups: Vec<_> = held_coins
        .iter()
        .map(|(_, coin)| {
            tokio::spawn(sui_coin_price(
                state.near.icon_http.clone(),
                coin.coin_type.clone(),
            ))
        })
        .collect();
    let mut prices = Vec::with_capacity(lookups.len());
    for lookup in lookups {
        prices.push(lookup.await.ok().flatten());
    }
    for ((units, coin), price) in held_coins.into_iter().zip(prices) {
        let Some(price) = price else {
            unpriced.push(format!("near:sui:{}", coin.coin_type));
            continue;
        };
        let value = (units as f64 / 10f64.powi(coin.decimals as i32) * price * 1e6) as u128;
        out.push((
            format!("near:sui:{}", coin.coin_type),
            coin.symbol,
            coin.name,
            coin.decimals,
            units,
            value,
            coin.icon_url,
        ));
    }
    Ok((out, unpriced))
}

// What people can deposit besides USDC to their own Base or Solana address: each is a 1Click asset
// that becomes USDC in the user's Solana wallet (dollar coins one for one, other coins at the
// market). Logos: the coin, and the chain it's on.
struct DepositOption {
    id: &'static str,
    label: &'static str,
    network: &'static str,
    asset: &'static str,
    asset_id: &'static str,
    dollar: bool,
    asset_icon: &'static str,
    chain_icon: Option<&'static str>,
    // Shown in the first list; the rest sit under "See more".
    featured: bool,
}
const DEPOSIT_NETWORKS: &[DepositOption] = &[
    DepositOption {
        id: "tron-usdt",
        label: "USDT on Tron (TRC20)",
        network: "Tron",
        asset: "USDT",
        asset_id: "nep141:tron-d28a265909efecdcee7c5028585214ea0b96f015.omft.near",
        dollar: true,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/usdt.png",
        chain_icon: Some("https://cdn.layerswap.io/layerswap/networks/tron_mainnet.png"),
        featured: true,
    },
    DepositOption {
        id: "bsc-usdt",
        label: "USDT on BNB Chain (BEP20)",
        network: "BNB Chain",
        asset: "USDT",
        asset_id: "nep245:v2_1.omni.hot.tg:56_2CMMyVTGZkeyNZTSvS5sarzfir6g",
        dollar: true,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/usdt.png",
        chain_icon: Some("https://cdn.layerswap.io/layerswap/networks/bsc_mainnet.png"),
        featured: true,
    },
    DepositOption {
        id: "sui-usdc",
        label: "USDC on Sui",
        network: "Sui",
        asset: "USDC",
        asset_id: "nep141:sui-c1b81ecaf27933252d31a963bc5e9458f13c18ce.omft.near",
        dollar: true,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/usdc.png",
        chain_icon: Some(
            "https://coin-images.coingecko.com/coins/images/26375/large/sui-ocean-square.png",
        ),
        featured: true,
    },
    DepositOption {
        id: "sol",
        label: "SOL",
        network: "Solana",
        asset: "SOL",
        asset_id: "nep141:sol.omft.near",
        dollar: false,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/sol.png",
        chain_icon: None,
        featured: true,
    },
    DepositOption {
        id: "eth-usdt",
        label: "USDT on Ethereum (ERC20)",
        network: "Ethereum",
        asset: "USDT",
        asset_id: "nep141:eth-0xdac17f958d2ee523a2206206994597c13d831ec7.omft.near",
        dollar: true,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/usdt.png",
        chain_icon: Some("https://cdn.layerswap.io/layerswap/networks/ethereum_mainnet.png"),
        featured: false,
    },
    DepositOption {
        id: "eth-usdc",
        label: "USDC on Ethereum",
        network: "Ethereum",
        asset: "USDC",
        asset_id: "nep141:eth-0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48.omft.near",
        dollar: true,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/usdc.png",
        chain_icon: Some("https://cdn.layerswap.io/layerswap/networks/ethereum_mainnet.png"),
        featured: false,
    },
    DepositOption {
        id: "arb-usdc",
        label: "USDC on Arbitrum",
        network: "Arbitrum",
        asset: "USDC",
        asset_id: "nep141:arb-0xaf88d065e77c8cc2239327c5edb3a432268e5831.omft.near",
        dollar: true,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/usdc.png",
        chain_icon: Some("https://cdn.layerswap.io/layerswap/networks/arbitrum_mainnet.png"),
        featured: false,
    },
    DepositOption {
        id: "pol-usdt",
        label: "USDT on Polygon",
        network: "Polygon",
        asset: "USDT",
        asset_id: "nep245:v2_1.omni.hot.tg:137_3hpYoaLtt8MP1Z2GH1U473DMRKgr",
        dollar: true,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/usdt.png",
        chain_icon: Some("https://cdn.layerswap.io/layerswap/networks/polygon_mainnet.png"),
        featured: false,
    },
    DepositOption {
        id: "ton-usdt",
        label: "USDT on TON",
        network: "TON",
        asset: "USDT",
        asset_id: "nep245:v2_1.omni.hot.tg:1117_3tsdfyziyc7EJbP2aULWSKU4toBaAcN4FdTgfm5W1mC4ouR",
        dollar: true,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/usdt.png",
        chain_icon: Some("https://cdn.layerswap.io/layerswap/networks/ton_mainnet.png"),
        featured: false,
    },
    DepositOption {
        id: "sol-usdt",
        label: "USDT on Solana",
        network: "Solana",
        asset: "USDT",
        asset_id: "nep141:sol-c800a4bd850783ccb82c2b2c7e84175443606352.omft.near",
        dollar: true,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/usdt.png",
        chain_icon: Some("https://cdn.layerswap.io/layerswap/networks/solana_mainnet.png"),
        featured: false,
    },
    DepositOption {
        id: "monad-usdc",
        label: "USDC on Monad",
        network: "Monad",
        asset: "USDC",
        asset_id: "nep245:v2_1.omni.hot.tg:143_2dmLwYWkCQKyTjeUPAsGJuiVLbFx",
        dollar: true,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/usdc.png",
        chain_icon: Some("https://cdn.layerswap.io/layerswap/networks/monad_mainnet.png"),
        featured: false,
    },
    DepositOption {
        id: "near-usdc",
        label: "USDC on NEAR",
        network: "NEAR",
        asset: "USDC",
        asset_id: "nep141:17208628f84f5d6ad33f0da3bbbeb27ffcb398eac501a31bd6ad2011e36133a1",
        dollar: true,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/usdc.png",
        chain_icon: Some("https://coin-images.coingecko.com/coins/images/10365/large/near.jpg"),
        featured: false,
    },
    DepositOption {
        id: "op-usdc",
        label: "USDC on Optimism",
        network: "Optimism",
        asset: "USDC",
        asset_id: "nep245:v2_1.omni.hot.tg:10_A2ewyUyDp6qsue1jqZsGypkCxRJ",
        dollar: true,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/usdc.png",
        chain_icon: Some("https://cdn.layerswap.io/layerswap/networks/optimism_mainnet.png"),
        featured: false,
    },
    DepositOption {
        id: "avax-usdc",
        label: "USDC on Avalanche",
        network: "Avalanche",
        asset: "USDC",
        asset_id: "nep245:v2_1.omni.hot.tg:43114_3atVJH3r5c4GqiSYmg9fECvjc47o",
        dollar: true,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/usdc.png",
        chain_icon: Some("https://cdn.layerswap.io/layerswap/networks/avax_mainnet.png"),
        featured: false,
    },
    DepositOption {
        id: "eth",
        label: "ETH on Ethereum",
        network: "Ethereum",
        asset: "ETH",
        asset_id: "nep141:eth.omft.near",
        dollar: false,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/eth.png",
        chain_icon: Some("https://cdn.layerswap.io/layerswap/networks/ethereum_mainnet.png"),
        featured: false,
    },
    DepositOption {
        id: "base-eth",
        label: "ETH on Base",
        network: "Base",
        asset: "ETH",
        asset_id: "nep141:base.omft.near",
        dollar: false,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/eth.png",
        chain_icon: Some("https://cdn.layerswap.io/layerswap/networks/base_mainnet.png"),
        featured: false,
    },
    DepositOption {
        id: "arb-eth",
        label: "ETH on Arbitrum",
        network: "Arbitrum",
        asset: "ETH",
        asset_id: "nep141:arb.omft.near",
        dollar: false,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/eth.png",
        chain_icon: Some("https://cdn.layerswap.io/layerswap/networks/arbitrum_mainnet.png"),
        featured: false,
    },
    DepositOption {
        id: "btc",
        label: "BTC",
        network: "Bitcoin",
        asset: "BTC",
        asset_id: "nep141:btc.omft.near",
        dollar: false,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/btc.png",
        chain_icon: None,
        featured: false,
    },
    DepositOption {
        id: "bnb",
        label: "BNB",
        network: "BNB Chain",
        asset: "BNB",
        asset_id: "nep245:v2_1.omni.hot.tg:56_11111111111111111111",
        dollar: false,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/bnb.png",
        chain_icon: None,
        featured: false,
    },
    DepositOption {
        id: "trx",
        label: "TRX",
        network: "Tron",
        asset: "TRX",
        asset_id: "nep141:tron.omft.near",
        dollar: false,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/trx.png",
        chain_icon: None,
        featured: false,
    },
    DepositOption {
        id: "sui",
        label: "SUI",
        network: "Sui",
        asset: "SUI",
        asset_id: "nep141:sui.omft.near",
        dollar: false,
        asset_icon:
            "https://coin-images.coingecko.com/coins/images/26375/large/sui-ocean-square.png",
        chain_icon: None,
        featured: false,
    },
    DepositOption {
        id: "xrp",
        label: "XRP",
        network: "XRP Ledger",
        asset: "XRP",
        asset_id: "nep141:xrp.omft.near",
        dollar: false,
        asset_icon:
            "https://coin-images.coingecko.com/coins/images/44/large/xrp-symbol-white-128.png",
        chain_icon: None,
        featured: false,
    },
    DepositOption {
        id: "doge",
        label: "DOGE",
        network: "Dogecoin",
        asset: "DOGE",
        asset_id: "nep141:doge.omft.near",
        dollar: false,
        asset_icon: "https://coin-images.coingecko.com/coins/images/5/large/dogecoin.png",
        chain_icon: None,
        featured: false,
    },
];
// How long a deposit address waits for the money.
const DEPOSIT_WINDOW_SECS: u64 = 2 * 60 * 60;
// Deposits from other networks land as USDC on Solana, where Atlas never needs to pay gas.
const SOLANA_USDC_1CLICK: &str = "nep141:sol-5ce3bf3a31af18be40ba30f721101b4341690186.omft.near";

pub(super) async fn deposit_networks() -> Json<Value> {
    Json(json!({"networks": DEPOSIT_NETWORKS.iter().map(|o| {
        json!({"id":o.id,"label":o.label,"network":o.network,"asset":o.asset,
            "assetIcon":o.asset_icon,"chainIcon":o.chain_icon,"featured":o.featured})
    }).collect::<Vec<_>>()}))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DepositRequest {
    network_id: String,
    amount: markets::Money,
    // The amount is what should land in the balance: the coin to send carries the fees on top.
    // Older apps leave it out and get the old meaning (the value sent, fees taken out of it).
    #[serde(default)]
    receive: bool,
}

// The coin units to send so about `target` USDC units land, from a first quote: `units` sent gave
// `out`. Scaled up by what went missing, with 0.3% of room for the price moving, never down.
fn units_for(units: u128, out: u128, target: u128) -> u128 {
    if out == 0 || out >= target {
        return units;
    }
    let scaled = (units * target).div_ceil(out);
    scaled + scaled.div_ceil(333)
}

// "Temporary swap limits: minimum swap amount is $100" → 100.
fn venue_minimum_usd(message: &str) -> Option<u128> {
    let tail = message.split("minimum swap amount is $").nth(1)?;
    let digits: String = tail
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == ',')
        .filter(|c| *c != ',')
        .collect();
    digits.parse().ok()
}

pub(super) async fn deposit_quote(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<DepositRequest>,
) -> Result<Json<Value>, ApiError> {
    let user = app_balance::verified_wallets(&state, &headers).await?;
    let option = DEPOSIT_NETWORKS
        .iter()
        .find(|o| o.id == req.network_id)
        .ok_or((StatusCode::NOT_FOUND, "unknown deposit network".into()))?;
    let (label, network, asset, asset_id) =
        (option.label, option.network, option.asset, option.asset_id);
    // Deposits land in Spendable: USDC in the user's own Base wallet.
    let wallet = user
        .evm_wallet
        .clone()
        .filter(|w| is_evm(w))
        .ok_or_else(|| conflict("Your wallet is still being set up. Try again in a moment."))?;
    let tokens = state.near.tokens().await?;
    let origin = tokens
        .iter()
        .find(|t| t.asset_id == *asset_id)
        .ok_or_else(|| venue(format!("Deposits of {label} aren't available right now")))?;
    let near = tokens
        .iter()
        .find(|t| t.blockchain == "near")
        .ok_or_else(|| venue("NEAR Intents is unavailable right now"))?;
    // Refunds (a deposit below the band, or one that can't be swapped) land in their own NEAR account.
    let refund_to = destination(&state, &headers, near, &user).await?;
    let currency = req.amount.currency.clone();
    markets::checked_currency(&currency)?;
    let rate = app_balance::fx_rate(&currency).await?;
    let usd = markets::parse_micros(&req.amount.amount)?
        .checked_mul(1_000_000)
        .ok_or_else(|| bad("amount too large"))?
        / rate;
    markets::check_limits(usd, &currency, rate)?;
    // Dollar coins: the dollar amount in the coin's own decimals. Other coins: at 1Click's price.
    let units = if option.dollar {
        if origin.decimals >= 6 {
            usd.checked_mul(10u128.pow(origin.decimals - 6))
        } else {
            Some(usd / 10u128.pow(6 - origin.decimals))
        }
    } else {
        let price = origin
            .price
            .as_ref()
            .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()))
            .filter(|p: &f64| p.is_finite() && *p > 0.0)
            .ok_or_else(|| venue(format!("No price for {asset} right now")))?;
        let whole = usd as f64 / 1_000_000.0 / price;
        let units = whole * 10f64.powi(origin.decimals as i32);
        (units.is_finite() && units >= 1.0).then_some(units as u128)
    }
    .ok_or_else(|| bad("amount too large"))?;
    let deadline = deadline_utc(DEPOSIT_WINDOW_SECS);
    // What lands is what was typed: a first look at what this many coins would bring, then the
    // fees and route cost go on top of what to send. A failed first look leaves the amount as typed.
    let typed_units = units;
    let units = if req.receive {
        let units_text = units.to_string();
        let look = QuoteRequest {
            dry: true,
            ..QuoteRequest::flex_deposit(
                asset_id,
                BASE_USDC_1CLICK,
                &units_text,
                &wallet,
                &refund_to,
                &deadline,
            )
        };
        match state.near.client.quote(&look).await {
            Ok(first) => units_for(units, first.amount_out.parse().unwrap_or(0), usd),
            Err(_) => units,
        }
    } else {
        units
    };
    let amount = units.to_string();
    let request = QuoteRequest::flex_deposit(
        asset_id,
        BASE_USDC_1CLICK,
        &amount,
        &wallet,
        &refund_to,
        &deadline,
    );
    let q = match state.near.client.quote(&request).await {
        Ok(q) => q,
        Err(engine_execution::near_intents::Error::Venue(_, text)) => {
            if let Some(min) = venue_minimum_usd(&text) {
                return Err(bad(&format!(
                    "The smallest deposit from {network} right now is {} (${min}).",
                    markets::say_money(min * 1_000_000, &currency, rate)
                )));
            }
            return Err(venue(format!(
                "Deposits from {network} aren't available right now"
            )));
        }
        Err(e) => return Err(venue(e)),
    };
    let address = q
        .deposit_address
        .clone()
        .ok_or_else(|| venue("1Click omitted the deposit address"))?;
    let receive: u128 = q.amount_out.parse().map_err(internal)?;
    let minimum: u128 = q
        .min_amount_in
        .as_deref()
        .and_then(|v| v.parse().ok())
        .unwrap_or(units.saturating_mul(99) / 100);
    state
        .history
        .put(&transactions::Receipt::deposit(
            &user.user_id,
            &address,
            q.deposit_memo.clone(),
            asset,
            receive,
        ))
        .await?;
    Ok(Json(json!({
        "address": address,
        "memo": q.deposit_memo,
        "network": network,
        "label": label,
        "asset": asset,
        "sendAmount": markets::format_units(units, origin.decimals),
        // What the coin sent is worth, so the fees (it less what lands) can be shown.
        "sendValue": money(usd * units / typed_units.max(1), &currency, rate),
        "minAmount": markets::format_units(minimum, origin.decimals),
        "receive": money(receive, &currency, rate),
        "timeEstimateSec": q.time_estimate,
        "expiresAtUnixMs": now() + DEPOSIT_WINDOW_SECS * 1000,
    })))
}

#[derive(Deserialize)]
pub(super) struct DepositStatusQuery {
    address: String,
    memo: Option<String>,
}

// Where a deposit from another network stands: waiting for it, swapping, done, or refunded.
pub(super) async fn deposit_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<DepositStatusQuery>,
) -> Result<Json<Value>, ApiError> {
    let user = app_balance::verified_wallets(&state, &headers).await?;
    if q.address.is_empty() || q.address.len() > 128 {
        return Err(bad("invalid deposit address"));
    }
    let status = state
        .near
        .client
        .status(&q.address, q.memo.as_deref())
        .await
        .map_err(venue)?;
    state
        .history
        .observe_deposit(&user.user_id, &q.address, &status)
        .await?;
    emails::deposit_changed(&state, &user.user_id, &q.address, &status.status);
    let state_name = match status.status.as_str() {
        "PENDING_DEPOSIT" => "waiting",
        "KNOWN_DEPOSIT_TX" | "PROCESSING" => "processing",
        "SUCCESS" => "done",
        "INCOMPLETE_DEPOSIT" => "incomplete",
        "REFUNDED" => "refunded",
        _ => "failed",
    };
    // Each hop's transactions with links to see them: the deposit on its own chain, the swap on
    // NEAR, the payout on Base. Only https links pass.
    let details = status.swap_details.as_ref();
    let hop = |txs: &[ChainTx]| -> Vec<Value> {
        txs.iter()
            .filter(|t| t.hash.len() <= 128)
            .map(|t| {
                let url = t
                    .explorer_url
                    .as_deref()
                    .filter(|u| u.starts_with("https://") && u.len() <= 300);
                json!({"hash": t.hash, "url": url})
            })
            .collect()
    };
    let near_hop: Vec<Value> = details
        .map(|d| {
            d.near_tx_hashes
                .iter()
                .filter(|h| {
                    !h.is_empty() && h.len() <= 64 && h.bytes().all(|b| b.is_ascii_alphanumeric())
                })
                .map(|h| json!({"hash": h, "url": format!("https://nearblocks.io/txns/{h}")}))
                .collect()
        })
        .unwrap_or_default();
    Ok(Json(json!({
        "state": state_name,
        "journey": {
            "deposit": details.map(|d| hop(&d.origin_chain_tx_hashes)).unwrap_or_default(),
            "swap": near_hop,
            "payout": details.map(|d| hop(&d.destination_chain_tx_hashes)).unwrap_or_default(),
        }
    })))
}

// Withdrawing to a wallet outside Atlas: cash leaves the balance as one of these coins, sent by
// 1Click straight to the address the user pastes. USDC on Solana and Base first, then every coin
// people can deposit from, the other way round.
const WITHDRAW_FIRST: &[DepositOption] = &[
    DepositOption {
        id: "solana-usdc",
        label: "USDC on Solana",
        network: "Solana",
        asset: "USDC",
        asset_id: SOLANA_USDC_1CLICK,
        dollar: true,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/usdc.png",
        chain_icon: Some("https://cdn.layerswap.io/layerswap/networks/solana_mainnet.png"),
        featured: true,
    },
    DepositOption {
        id: "base-usdc",
        label: "USDC on Base",
        network: "Base",
        asset: "USDC",
        asset_id: BASE_USDC_1CLICK,
        dollar: true,
        asset_icon: "https://cdn.layerswap.io/layerswap/currencies/usdc.png",
        chain_icon: Some("https://cdn.layerswap.io/layerswap/networks/base_mainnet.png"),
        featured: true,
    },
];
fn withdraw_options() -> impl Iterator<Item = &'static DepositOption> {
    WITHDRAW_FIRST.iter().chain(DEPOSIT_NETWORKS.iter())
}

// The 1Click app fee is added to the deposit needed for an exact payout, never taken from the
// recipient's amount. It is collected as the swap settles, so a refunded withdrawal pays nothing.
// With Atlas's API key 1Click keeps half of it; the other half builds up as a NEAR Intents balance of ATLAS_FEE_NEAR_ACCOUNT.
// Until that account is set, withdrawals to a wallet stay off.
const WITHDRAW_FEE_BPS: u32 = 100;
pub(super) fn fee_account() -> Option<String> {
    env::var("ATLAS_FEE_NEAR_ACCOUNT")
        .ok()
        .and_then(|a| fee_recipient(&a))
}
// Who NEAR Intents can pay: a named account (atlasfees.near), an implicit one (64 hex characters) or
// an EVM address (0x…), all lowercase.
fn fee_recipient(raw: &str) -> Option<String> {
    let a = raw.trim().trim_matches('"').to_ascii_lowercase();
    let hex = |s: &str| s.bytes().all(|b| b.is_ascii_hexdigit());
    (near_account(&a) || (a.len() == 64 && hex(&a)) || is_evm(&a)).then_some(a)
}
fn withdraw_fee(amount: u128) -> u128 {
    amount * u128::from(WITHDRAW_FEE_BPS) / 10_000
}

// A first look at a pasted address, so a typo is caught before asking 1Click (which checks it fully).
fn address_fits(network: &str, address: &str) -> bool {
    let hex = |s: &str| s.bytes().all(|b| b.is_ascii_hexdigit());
    (2..=100).contains(&address.len())
        && address
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b))
        && match network {
            "Solana" => is_solana(address),
            "Base" | "Ethereum" | "Arbitrum" | "BNB Chain" | "Polygon" | "Optimism"
            | "Avalanche" | "Monad" => is_evm(address),
            "Sui" => address.len() == 66 && address.starts_with("0x") && hex(&address[2..]),
            "Tron" => address.len() == 34 && address.starts_with('T') && is_solana(address),
            "NEAR" => near_account(address) || (address.len() == 64 && hex(address)),
            _ => address.len() >= 20,
        }
}

pub(super) async fn withdraw_networks() -> Json<Value> {
    Json(json!({
        "enabled": fee_account().is_some(),
        "feePercent": format!("{}", f64::from(WITHDRAW_FEE_BPS) / 100.0),
        "networks": withdraw_options().map(|o| {
            json!({"id":o.id,"label":o.label,"network":o.network,"asset":o.asset,
                "assetIcon":o.asset_icon,"chainIcon":o.chain_icon,"featured":o.featured})
        }).collect::<Vec<_>>(),
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WithdrawRequest {
    network_id: String,
    address: String,
    amount: markets::Money,
}

// The smallest amount in 1Click's "too low" refusal (base units of what was offered).
fn least_units(message: &str) -> Option<u128> {
    let tail = message.split("try at least ").nth(1)?;
    let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok().filter(|n| *n > 0)
}

// What 1Click says about a withdrawal it won't quote, in words for the user.
fn withdraw_refused(
    option: &DepositOption,
    error: engine_execution::near_intents::Error,
    currency: &str,
    rate: u128,
) -> ApiError {
    let label = option.label;
    let engine_execution::near_intents::Error::Venue(_, text) = &error else {
        return venue(error);
    };
    if text.contains("recipient is not valid") {
        return bad(&format!(
            "That isn't a {label} address. Check it and paste it again."
        ));
    }
    if let Some(min) = venue_minimum_usd(text) {
        return bad(&format!(
            "The smallest withdrawal as {label} right now is {} (${min}).",
            markets::say_money(min * 1_000_000, currency, rate)
        ));
    }
    // "Amount is too low for bridge, try at least 7421581": USDC units, as every withdrawal pays USDC.
    if let Some(min) = least_units(text) {
        return bad(&format!(
            "The smallest withdrawal as {label} right now is about {}.",
            markets::say_money(min, currency, rate)
        ));
    }
    venue(format!(
        "Withdrawing as {label} isn't available right now. Try another coin or try again later."
    ))
}

#[allow(clippy::too_many_arguments)]
fn withdraw_request<'a>(
    origin: &'a str,
    option: &'a DepositOption,
    units: &'a str,
    address: &'a str,
    refund_to: &'a str,
    deadline: &'a str,
    fee_to: String,
    dry: bool,
) -> QuoteRequest<'a> {
    QuoteRequest {
        app_fees: vec![AppFee {
            recipient: fee_to,
            fee: WITHDRAW_FEE_BPS,
        }],
        ..QuoteRequest::exact_output(
            origin,
            option.asset_id,
            units,
            address,
            refund_to,
            deadline,
            dry,
        )
    }
}

fn withdraw_units(amount: u128, token: &Token, dollar: bool) -> Result<u128, ApiError> {
    let price = if dollar {
        1_000_000
    } else {
        let value = token
            .price
            .as_ref()
            .ok_or_else(|| venue("No price for this coin right now"))?;
        let text = value
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| value.to_string());
        let price = usd_micros(&text)?;
        if price == 0 {
            return Err(venue("No price for this coin right now"));
        }
        price
    };
    let scale = 10u128
        .checked_pow(token.decimals)
        .ok_or_else(|| bad("amount too large"))?;
    amount
        .checked_mul(scale)
        .map(|n| n.div_ceil(price))
        .filter(|n| *n > 0)
        .ok_or_else(|| bad("amount too large"))
}

// EXACT_OUTPUT fixes both the expected and minimum payout. Never accept a smaller recipient amount.
fn withdraw_input(
    q: &engine_execution::near_intents::Quote,
    output: u128,
    maximum: Option<u128>,
) -> Result<u128, ApiError> {
    if q.amount_out.parse::<u128>().ok() != Some(output)
        || q.min_amount_out
            .as_deref()
            .is_some_and(|n| n.parse::<u128>().ok() != Some(output))
    {
        return Err(venue("The withdrawal quote changed the recipient's amount"));
    }
    let input = q
        .amount_in
        .parse::<u128>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| venue("The withdrawal quote omitted its full cost"))?;
    if maximum.is_some_and(|cap| input > cap) {
        return Err(conflict(
            "The withdrawal cost increased. Request a fresh quote.",
        ));
    }
    Ok(input)
}

fn withdraw_cost(input: u128, receive: u128) -> Result<u128, ApiError> {
    input
        .checked_sub(receive)
        .ok_or_else(|| venue("The withdrawal quote returned an invalid total"))
}

// Pick cash against the full quoted debit, not just the payout. If that changes the origin, re-quote it.
#[allow(clippy::too_many_arguments)]
async fn withdraw_route(
    state: &AppState,
    user: &app_balance::VerifiedWallets,
    option: &DepositOption,
    output: u128,
    receive: u128,
    address: &str,
    fee_to: &str,
    currency: &str,
    rate: u128,
) -> Result<
    (
        String,
        bool,
        u128,
        &'static str,
        engine_execution::near_intents::Quote,
    ),
    ApiError,
> {
    let mut funding = pay_from(
        state,
        user,
        receive.saturating_add(withdraw_fee(receive)),
        currency,
        rate,
        Pocket::Spendable,
    )
    .await?;
    let units = output.to_string();
    let deadline = deadline_utc(180);
    for _ in 0..2 {
        let request = withdraw_request(
            funding.3,
            option,
            &units,
            address,
            refund_to(user, &funding.0, funding.3),
            &deadline,
            fee_to.into(),
            true,
        );
        let q = state
            .near
            .client
            .quote(&request)
            .await
            .map_err(|e| withdraw_refused(option, e, currency, rate))?;
        let input = withdraw_input(&q, output, None)?;
        withdraw_cost(input, receive)?;
        markets::check_limits(input, currency, rate)?;
        let checked = pay_from(state, user, input, currency, rate, Pocket::Spendable).await?;
        if checked.0 == funding.0 && checked.1 == funding.1 && checked.3 == funding.3 {
            return Ok((checked.0, checked.1, checked.2, checked.3, q));
        }
        funding = checked;
    }
    Err(conflict(
        "The withdrawal cost changed. Request a fresh quote.",
    ))
}

pub(super) async fn withdraw_quote(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<WithdrawRequest>,
) -> Result<Json<Value>, ApiError> {
    let fee_to = fee_account().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "Withdrawing to a wallet isn't switched on yet.".into(),
    ))?;
    let user = app_balance::verified_wallets(&state, &headers).await?;
    let option = withdraw_options()
        .find(|o| o.id == req.network_id)
        .ok_or((StatusCode::NOT_FOUND, "unknown withdrawal coin".into()))?;
    let address = req.address.trim().to_owned();
    if !address_fits(option.network, &address) {
        return Err(bad(&format!(
            "That isn't a {} address. Check it and paste it again.",
            option.label
        )));
    }
    let own = [user.solana_wallet.as_deref(), user.evm_wallet.as_deref()];
    if own
        .iter()
        .flatten()
        .any(|w| w.eq_ignore_ascii_case(&address))
    {
        return Err(bad(
            "That's your own Atlas wallet. Paste the wallet you're withdrawing to.",
        ));
    }
    let currency = req.amount.currency.clone();
    markets::checked_currency(&currency)?;
    let rate = app_balance::fx_rate(&currency).await?;
    let amount = markets::parse_micros(&req.amount.amount)?
        .checked_mul(1_000_000)
        .ok_or_else(|| bad("amount too large"))?
        .div_ceil(rate);
    markets::check_limits(amount, &currency, rate)?;
    let token = state
        .near
        .tokens()
        .await?
        .into_iter()
        .find(|t| t.asset_id == option.asset_id)
        .ok_or_else(|| {
            venue(format!(
                "Withdrawing as {} isn't available right now",
                option.label
            ))
        })?;
    let output = withdraw_units(amount, &token, option.dollar)?;
    let (wallet, from_solana, network_fee, origin, q) = withdraw_route(
        &state, &user, option, output, amount, &address, &fee_to, &currency, rate,
    )
    .await?;
    let input = withdraw_input(&q, output, None)?;
    // Includes 1Click's app fee, route cost and input buffer. Unused input is refunded.
    let fee = withdraw_cost(input, amount)?;
    let receive = req.amount;
    let quote_id = id("w");
    let expires = now() + 30_000;
    state.near.withdrawals.lock().map_err(internal)?.insert(
        quote_id.clone(),
        WithdrawQuote {
            owner: user.user_id,
            wallet,
            from_solana,
            relayed: from_solana && origin == BASE_USDC_1CLICK,
            network_fee,
            option,
            token: token.clone(),
            address: address.clone(),
            amount: input,
            fee,
            minimum_out: output,
            receive: amount,
            currency: currency.clone(),
            expires,
        },
    );
    Ok(Json(json!({
        "quoteId": quote_id,
        "networkId": option.id,
        "label": option.label,
        "network": option.network,
        "asset": option.asset,
        "address": address,
        // One Fee and one total, the network fee in both (shown on its own, it looked like extra
        // on top of "Total from cash").
        "send": money(input + network_fee, &currency, rate),
        "fee": money(fee + network_fee, &currency, rate),
        "networkFee": money(0, &currency, rate),
        "receive": {"amount": markets::format_units(output, token.decimals), "symbol": option.asset,
            "value": receive},
        "timeEstimateSec": q.time_estimate,
        "expiresAtUnixMs": expires,
    })))
}

// "0.062153" for "0.062153587": six decimals are plenty for a summary line.
fn short_units(amount: &str) -> String {
    match amount.split_once('.') {
        Some((whole, fraction)) => {
            let fraction = fraction[..fraction.len().min(6)].trim_end_matches('0');
            if fraction.is_empty() {
                whole.into()
            } else {
                format!("{whole}.{fraction}")
            }
        }
        None => amount.into(),
    }
}

// "9WzD…AWWM": an address short enough for a summary line.
fn short_address(address: &str) -> String {
    if address.len() <= 14 {
        return address.into();
    }
    format!("{}…{}", &address[..6], &address[address.len() - 4..])
}

pub(super) async fn withdraw_execute(
    State(state): State<AppState>,
    Path(quote_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let fee_to = fee_account().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "Withdrawing to a wallet isn't switched on yet.".into(),
    ))?;
    let user = app_balance::verified_wallets(&state, &headers).await?;
    let stored = state
        .near
        .withdrawals
        .lock()
        .map_err(internal)?
        .get(&quote_id)
        .cloned()
        .ok_or((StatusCode::NOT_FOUND, "quote not found".into()))?;
    if stored.owner != user.user_id {
        return Err((
            StatusCode::FORBIDDEN,
            "quote belongs to another user".into(),
        ));
    }
    if stored.expires < now() {
        return Err(conflict("quote expired; request a fresh quote"));
    }
    let paying = if stored.from_solana {
        user.solana_wallet.as_deref()
    } else {
        user.evm_wallet.as_deref()
    };
    if paying != Some(&stored.wallet) {
        return Err(conflict("Privy wallet changed; request a fresh quote"));
    }
    // A quote makes one plan, however often the app retries.
    if state
        .near
        .withdrawals
        .lock()
        .map_err(internal)?
        .remove(&quote_id)
        .is_none()
    {
        return Err(conflict("quote already used; request a fresh quote"));
    }
    let rate = app_balance::fx_rate(&stored.currency).await?;
    let gas_topup = deposit_ready(
        &state,
        &stored.wallet,
        stored.from_solana,
        stored.amount,
        &stored.currency,
    )
    .await?;
    let deadline = deadline_utc(if gas_topup { 20 * 60 } else { 240 });
    let units = stored.minimum_out.to_string();
    let origin = if stored.from_solana && !stored.relayed {
        SOLANA_USDC_1CLICK
    } else {
        BASE_USDC_1CLICK
    };
    let request = withdraw_request(
        origin,
        stored.option,
        &units,
        &stored.address,
        refund_to(&user, &stored.wallet, origin),
        &deadline,
        fee_to,
        false,
    );
    let fresh = state
        .near
        .client
        .quote(&request)
        .await
        .map_err(|e| withdraw_refused(stored.option, e, &stored.currency, rate))?;
    withdraw_input(&fresh, stored.minimum_out, Some(stored.amount))?;
    // The confirmed debit is the cap. Any spare input returns to the same wallet.
    let deposit = fresh
        .deposit_address
        .ok_or_else(|| venue("1Click omitted deposit address"))?;
    let DepositSteps {
        expected_to,
        expected_data,
        transactions: steps,
        gas_request_id,
        topup,
        sol_topup: _,
        relay_fee: _,
    } = deposit_steps(
        &state,
        &stored.wallet,
        stored.from_solana,
        stored.relayed,
        gas_topup,
        &deposit,
        fresh.deposit_memo.as_deref(),
        stored.amount,
    )
    .await?;
    let intent_id = id("intent");
    let expires = now() + 120_000;
    state
        .near
        .insert_intent(
            &intent_id,
            StoredIntent {
                owner: user.user_id.clone(),
                wallet: stored.wallet.clone(),
                expected_to,
                expected_data,
                deposit_address: deposit,
                deposit_memo: fresh.deposit_memo,
                asset: Some(stored.token.clone()),
                expires,
                status: markets::IntentStatus {
                    intent_id: intent_id.clone(),
                    stage: "validate".into(),
                    state: "pending".into(),
                    tx_ids: Vec::new(),
                    error: None,
                },
                then_swap: None,
                sell_sui: false,
                sale: None,
                amount: stored.amount,
                minimum_out: stored.minimum_out,
                sui_wallet: None,
                from_solana: stored.from_solana,
                gas_request_id,
                gas_topup,
                gas_order: None,
                topup,
                sale_permission_used: false,
                ref_wallet: None,
                asset_id: String::new(),
                origin_chain: String::new(),
                expected_value: String::new(),
                handed_nonce: None,
                device: None,
                then_sell: None,
                gas_bought: 0,
                refund: None,
                everything: false,
                unsure_since: None,
                relay: None,
                withdraw: Some(Withdrawal {
                    network: stored.option.label.into(),
                    address: stored.address.clone(),
                    fee: stored.fee,
                }),
            },
        )
        .await?;
    let get = short_units(&markets::format_units(
        fresh.amount_out.parse().map_err(internal)?,
        stored.token.decimals,
    ));
    let summary = vec![
        json!({"label":"To","value":short_address(&stored.address)}),
        json!({"label":"Network","value":stored.option.label}),
        json!({"label":"They receive","value":markets::say_money(stored.receive, &stored.currency, rate)}),
        json!({"label":"In coins","value":format!("{get} {}", stored.option.asset)}),
        json!({"label":"Fee","value":markets::say_money(stored.fee + stored.network_fee,&stored.currency,rate)}),
        json!({"label":"Total from cash","value":markets::say_money(stored.amount + stored.network_fee,&stored.currency,rate)}),
    ];
    let plan = json!({"intentId":intent_id,"kind":"withdraw","summary":summary,
        "transactions":steps,"expiresAtUnixMs":expires});
    let mut receipt = transactions::Receipt::plan(&user.user_id, &plan);
    receipt.symbol = stored.option.asset.into();
    receipt.icon_url = Some(stored.option.asset_icon.into());
    receipt.usdc_units = Some((stored.amount + stored.network_fee).to_string());
    receipt.title = transactions::title(&receipt.kind, &receipt.symbol);
    state.history.put(&receipt).await?;
    Ok(Json(plan))
}

fn sui_coin_type(value: &str) -> bool {
    let parts: Vec<_> = value.split("::").collect();
    parts.len() == 3
        && parts[0].starts_with("0x")
        && (3..=66).contains(&parts[0].len())
        && parts[0][2..].bytes().all(|b| b.is_ascii_hexdigit())
        && parts[1..].iter().all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
}

// Access tokens identify the wallet owner. Only a device approval authorizes signing.
async fn bridge(
    state: &AppState,
    headers: &HeaderMap,
    path: &str,
    mut body: Value,
) -> Result<Value, ApiError> {
    let AuthMode::Privy { bridge_url, http } = &state.auth else {
        return Err(conflict("Privy identity is required for this"));
    };
    let access_token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or((
            StatusCode::UNAUTHORIZED,
            "Privy access token required".into(),
        ))?;
    body["accessToken"] = json!(access_token);
    let response = http
        .post(format!("{bridge_url}{path}"))
        .timeout(Duration::from_secs(90))
        .json(&body)
        .send()
        .await
        .map_err(|_| venue("Privy bridge unavailable"))?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let reason = body["error"].as_str().unwrap_or("bridge error").to_owned();
        return Err((StatusCode::BAD_GATEWAY, reason));
    }
    Ok(body)
}

// A bridge step that failed, with the bridge's word on whether anything may have reached the chain
// (`maybeSent`, the hashes it already sent): a broadcast that timed out can still land.
struct BridgeFailure {
    reason: String,
    maybe_sent: bool,
    tx_ids: Vec<String>,
}
async fn bridge_step(
    state: &AppState,
    headers: &HeaderMap,
    path: &str,
    body: Value,
) -> Result<Value, BridgeFailure> {
    let AuthMode::Privy { bridge_url, http } = &state.auth else {
        return Err(BridgeFailure {
            reason: "Privy identity is required for this".into(),
            maybe_sent: false,
            tx_ids: Vec::new(),
        });
    };
    let mut body = body;
    if let Some(token) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    {
        body["accessToken"] = json!(token);
    }
    // No answer at all (the bridge died or the request timed out mid-broadcast): unknown, not failed.
    let response = http
        .post(format!("{bridge_url}{path}"))
        .timeout(Duration::from_secs(90))
        .json(&body)
        .send()
        .await
        .map_err(|_| BridgeFailure {
            reason: "the approval's outcome couldn't be read".into(),
            maybe_sent: true,
            tx_ids: Vec::new(),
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
    Err(BridgeFailure {
        reason: body["error"].as_str().unwrap_or("bridge error").to_owned(),
        maybe_sent: body["maybeSent"].as_bool() == Some(true) || !tx_ids.is_empty(),
        tx_ids,
    })
}

// A Sui coin's symbol, name, decimals and icon from Sui's own metadata.
async fn sui_meta(state: &AppState, coin: &str) -> Option<(String, String, u32, Option<String>)> {
    let graphql = json!({
        "query":"query($coinType:String!){coinMetadata(coinType:$coinType){symbol name decimals iconUrl}}",
        "variables":{"coinType":coin}
    });
    let body: Value = state
        .near
        .icon_http
        .post("https://graphql.mainnet.sui.io/graphql")
        .json(&graphql)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()?;
    let meta = &body["data"]["coinMetadata"];
    let symbol = meta["symbol"].as_str().filter(|s| !s.is_empty())?;
    let name = meta["name"].as_str().filter(|s| !s.is_empty())?;
    let decimals = u32::try_from(meta["decimals"].as_u64()?)
        .ok()
        .filter(|d| *d <= 18)?;
    let icon = meta["iconUrl"]
        .as_str()
        .filter(|url| url.starts_with("https://"))
        .map(str::to_owned);
    Some((symbol.into(), name.into(), decimals, icon))
}

// Buying an unlisted Sui coin: 1Click turns the Base USDC into SUI in the user's own Sui wallet
// (keeping a little for gas), then Cetus swaps the rest into the coin once it lands.

async fn sui_recovery_quote(
    state: &AppState,
    headers: &HeaderMap,
    req: &markets::QuoteRequest,
    user: &app_balance::VerifiedWallets,
    coin: &str,
) -> Result<Option<Value>, ApiError> {
    let intents: Vec<StoredIntent> = if let Some(pg) = &state.near.postgres {
        pg.query(
            "SELECT payload FROM atlas_near_intents WHERE owner=$1 AND stage='execute'",
            &[&user.user_id],
        )
        .await
        .map_err(internal)?
        .into_iter()
        .map(|row| serde_json::from_str(row.get::<_, &str>(0)).map_err(internal))
        .collect::<Result<_, _>>()?
    } else {
        state
            .near
            .intents
            .lock()
            .map_err(internal)?
            .values()
            .filter(|i| i.owner == user.user_id)
            .cloned()
            .collect()
    };
    let Some(intent) = intents.into_iter().find(|i| {
        i.status.stage == "execute"
            && i.status.state != "filled"
            && i.then_swap
                .as_ref()
                .is_some_and(|s| sui_coin_key(&s.coin_type) == sui_coin_key(coin))
    }) else {
        return Ok(None);
    };
    if !recoverable_sui(&intent) {
        return Err(conflict("Your previous purchase needs checking before another payment. Check your asset balance; do not pay again."));
    }
    let swap = intent
        .then_swap
        .as_ref()
        .ok_or_else(|| conflict("purchase cannot be resumed"))?;
    let balance = bridge(state, headers, "/sui/balance", json!({})).await?;
    if balance["address"].as_str()
        != intent
            .ref_wallet
            .as_deref()
            .or(intent.sui_wallet.as_deref())
    {
        return Err(conflict(
            "receiving wallet changed; purchase was not resumed",
        ));
    }
    let held = balance["result"]["totalBalance"]
        .as_str()
        .and_then(|s| s.parse::<u128>().ok())
        .ok_or_else(|| venue("Your asset balance is unavailable"))?;
    // The SUI this buy received has to still be there: if it isn't, a swap already used it.
    if held < swap.sui_in {
        return Err(conflict(&format!(
            "This purchase's SUI has already been used. Check your {} balance; don't pay again.",
            swap.symbol
        )));
    }
    let input = held.saturating_sub(SUI_GAS_RESERVE).min(swap.sui_in);
    if input == 0 {
        return Err(conflict(
            "The funds from this purchase are no longer available to finish it",
        ));
    }
    let routed = bridge(
        state,
        headers,
        "/sui/quote",
        json!({"coinType":coin,"amount":input.to_string()}),
    )
    .await?;
    let expected = routed["amountOut"]
        .as_str()
        .and_then(|s| s.parse::<u128>().ok())
        .filter(|v| *v > 0)
        .ok_or_else(|| venue("A fresh price is unavailable; nothing else was spent"))?;
    let rate = app_balance::fx_rate(&req.amount.currency).await?;
    let quote_id = id("q");
    let expires = now() + 30_000;
    let response = json!({"quoteId":quote_id,"assetId":req.asset_id,"side":"buy",
        "pay":{"amount":"0","symbol":"USDC","value":money(0,&req.amount.currency,rate)},
        "receive":{"amount":markets::format_units(expected,swap.decimals),"symbol":swap.symbol,
            "value":money(intent.amount,&req.amount.currency,rate)},
        "price":unit_price(intent.amount,expected,swap.decimals,&req.amount.currency,rate),
        "fee":money(0,&req.amount.currency,rate),"expiresAtUnixMs":expires,
        "warning":"Finish your already-paid purchase. No new cash payment; network fees come from the received funds."});
    let mut recoveries = state.near.recoveries.lock().map_err(internal)?;
    recoveries.retain(|_, r| r.expires > now());
    recoveries.insert(
        quote_id,
        SuiRecovery {
            intent,
            input,
            expected,
            expires,
            currency: req.amount.currency.clone(),
            rate,
            prepare_id: None,
        },
    );
    Ok(Some(response))
}

async fn resume_sui_buy(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
    mut current: StoredIntent,
    recovery: SuiRecovery,
    approval: String,
) -> Result<markets::IntentStatus, ApiError> {
    if current.owner != recovery.intent.owner {
        return Err((
            StatusCode::FORBIDDEN,
            "purchase belongs to another user".into(),
        ));
    }
    if !recoverable_sui(&current) {
        return Ok(current.status);
    }
    if recovery.expires <= now() {
        return Err(conflict("quote expired; request a fresh quote"));
    }
    let before = current
        .status
        .error
        .clone()
        .ok_or_else(|| conflict("purchase cannot be resumed"))?;
    // Claim before any signing; a lost response is never permission to submit another swap.
    current.status.state = "pending".into();
    current.status.error = None;
    let after = serde_json::to_string(&current).map_err(internal)?;
    let claimed = if let Some(pg) = &state.near.postgres {
        pg.execute("UPDATE atlas_near_intents SET payload=$3 WHERE intent_id=$1 AND stage='execute' AND payload::jsonb->'status'->>'state'='failed' AND payload::jsonb->'status'->>'error'=$2",
            &[&id,&before,&after]).await.map_err(internal)?==1
    } else {
        let mut intents = state.near.intents.lock().map_err(internal)?;
        if intents.get(id).is_some_and(recoverable_sui) {
            intents.insert(id.into(), current.clone());
            true
        } else {
            false
        }
    };
    if !claimed {
        return Ok(state
            .near
            .get_intent(id)
            .await?
            .ok_or_else(|| conflict("purchase changed"))?
            .status);
    }
    state.near.recoveries.lock().map_err(internal)?.remove(id);
    let swap = current
        .then_swap
        .as_ref()
        .ok_or_else(|| conflict("purchase cannot be resumed"))?;
    // The user's device approved this exact swap; the bridge passes that to Privy and sends it.
    let result = bridge(
        state,
        headers,
        "/sui/swap/commit",
        json!({"prepareId": recovery.prepare_id, "signature": approval}),
    )
    .await;
    match result {
        Ok(body)
            if body["ok"].as_bool() == Some(true)
                && body["amountOut"]
                    .as_str()
                    .and_then(|s| s.parse::<u128>().ok())
                    .is_some_and(|n| n > 0) =>
        {
            let bought = body["amountOut"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let digest = body["digest"].as_str().map(str::to_owned);
            if let Some(tx) = &digest {
                current.status.tx_ids.push(tx.clone());
            }
            current.status.stage = "settle".into();
            current.status.state = "filled".into();
            record_fill(state, id, &current, "buy", bought, current.amount, digest).await;
        }
        // Stopped before anything reached Sui (a price move, Privy refusing to sign…): the SUI is
        // untouched and the buy can be finished again.
        Err((_, reason)) if nothing_sent(&reason) => {
            eprintln!("intent {id}: Sui recovery stopped before sending: {reason}");
            current.status.state = "failed".into();
            current.status.error = Some(format!(
                "Couldn't finish yet ({}). Nothing was sent: your SUI is still in your Sui wallet. Ask for {} again to retry.",
                short_reason(&reason),
                swap.symbol
            ));
        }
        Err((_, reason)) => {
            eprintln!("intent {id}: Sui recovery may have been sent: {reason}");
            current.status.state = "failed".into();
            current.status.error = Some(format!(
                "The swap's result isn't known yet ({}). Don't pay again: check your {} balance in a minute.",
                short_reason(&reason),
                swap.symbol
            ));
        }
        Ok(body) => {
            let reason = body["error"].as_str().unwrap_or("swap failed").to_string();
            eprintln!("intent {id}: Sui recovery swap failed on Sui: {reason}");
            current.status.state = "failed".into();
            current.status.error = Some(format!(
                "The swap didn't go through on Sui ({}). Your SUI is still in your Sui wallet: ask for {} again to retry.",
                short_reason(&reason),
                swap.symbol
            ));
        }
    }
    state.near.save_intent(id, current.clone()).await?;
    Ok(current.status)
}

async fn sui_quote(
    state: AppState,
    headers: HeaderMap,
    req: markets::QuoteRequest,
    user: app_balance::VerifiedWallets,
    coin: &str,
) -> Result<Json<Value>, ApiError> {
    if !sui_coin_type(coin) {
        return Err(bad("not a Sui coin type"));
    }
    if let Some(recovery) = sui_recovery_quote(&state, &headers, &req, &user, coin).await? {
        return Ok(Json(recovery));
    }
    let sui = state
        .near
        .tokens()
        .await?
        .into_iter()
        .find(|t| t.blockchain == "sui" && t.symbol == "SUI")
        .ok_or_else(|| venue("1Click doesn't list SUI right now"))?;
    let destination = destination(&state, &headers, &sui, &user).await?;
    let rate = app_balance::fx_rate(&req.amount.currency).await?;
    let amount = markets::parse_micros(&req.amount.amount)?
        .checked_mul(1_000_000)
        .ok_or_else(|| bad("amount too large"))?
        / rate;
    markets::check_limits(amount, &req.amount.currency, rate)?;
    let (wallet, from_solana, network_fee, origin) = pay_from(
        &state,
        &user,
        amount,
        &req.amount.currency,
        rate,
        Pocket::Trading,
    )
    .await?;
    let deadline = deadline_utc(180);
    let units = amount.to_string();
    let request = QuoteRequest::exact_input(
        origin,
        &sui.asset_id,
        &units,
        &destination,
        refund_to(&user, &wallet, origin),
        &deadline,
        true,
    );
    let first = state.near.client.quote(&request).await.map_err(venue)?;
    // SUI for gas is a top-up on top of the buy: only what the wallet is missing of its reserve,
    // delivered with the coin's SUI in the same deposit, so all of `amount` still buys the coin.
    let keep = SUI_GAS_RESERVE.saturating_sub(
        sui_native(&state, &headers, &destination)
            .await
            .unwrap_or(0),
    );
    let gas_usdc = gas_cost(keep, amount, first.amount_out.parse().map_err(internal)?);
    let (wallet, from_solana, network_fee, origin, q) = if gas_usdc == 0 {
        (wallet, from_solana, network_fee, origin, first)
    } else {
        let total = amount + gas_usdc;
        let (wallet, from_solana, network_fee, origin) = pay_from(
            &state,
            &user,
            total,
            &req.amount.currency,
            rate,
            Pocket::Trading,
        )
        .await?;
        let units = total.to_string();
        let request = QuoteRequest::exact_input(
            origin,
            &sui.asset_id,
            &units,
            &destination,
            refund_to(&user, &wallet, origin),
            &deadline,
            true,
        );
        let q = state.near.client.quote(&request).await.map_err(venue)?;
        (wallet, from_solana, network_fee, origin, q)
    };
    let sui_out: u128 = q.amount_out.parse().map_err(internal)?;
    if sui_out <= keep + SUI_GAS_RESERVE {
        return Err(bad("That's too small to buy on Sui. Try a bigger amount."));
    }
    let sui_in = sui_out - keep;
    let base_gas = base_gas_topup(&state, &wallet, from_solana).await;
    let (symbol, name, decimals, icon_url) = sui_meta(&state, coin)
        .await
        .ok_or_else(|| venue("Sui coin details unavailable"))?;
    let routed = bridge(
        &state,
        &headers,
        "/sui/quote",
        json!({"coinType":coin,"amount":sui_in.to_string()}),
    )
    .await?;
    let expected_out: u128 = routed["amountOut"]
        .as_str()
        .and_then(|v| v.parse().ok())
        .filter(|v| *v > 0)
        .ok_or_else(|| venue("no Sui route for this coin"))?;
    let minimum: u128 = q
        .min_amount_out
        .as_deref()
        .unwrap_or(&q.amount_out)
        .parse()
        .map_err(internal)?;
    let sui_usd = usd_micros(&q.amount_out_usd)?;
    let value_usd = sui_usd.saturating_mul(sui_in) / sui_out;
    let quote_id = id("q");
    let expires = now() + 30_000;
    state.near.quotes.lock().map_err(internal)?.insert(
        quote_id.clone(),
        StoredQuote {
            owner: user.user_id,
            wallet,
            recipient: destination,
            asset: sui,
            amount: amount + gas_usdc,
            minimum_out: minimum,
            currency: req.amount.currency.clone(),
            expires,
            sell_sui: false,
            sale: None,
            from_solana,
            network_fee,
            then_swap: Some(SuiSwap {
                network: "sui".into(),
                coin_type: coin.into(),
                symbol: symbol.clone(),
                name,
                decimals,
                icon_url,
                sui_in,
                expected_out,
                keep: Some(keep),
                gas_usdc,
            }),
            asset_id: req.asset_id.clone(),
            monad_sale: false,
            relayed: from_solana && origin == BASE_USDC_1CLICK,
            gas_first: None,
            hood_gas: 0,
            everything: false,
        },
    );
    Ok(Json(buy_quote_json(
        &quote_id,
        &req,
        amount,
        gas_usdc + base_gas,
        network_fee,
        (expected_out, &symbol, decimals, value_usd),
        rate,
        expires,
    )))
}

async fn ref_buy_quote(
    state: AppState,
    headers: HeaderMap,
    req: markets::QuoteRequest,
    user: app_balance::VerifiedWallets,
    coin: &str,
) -> Result<Json<Value>, ApiError> {
    if !near_account(coin) {
        return Err(bad("Invalid token contract"));
    }
    let sui = state
        .near
        .tokens()
        .await?
        .into_iter()
        .find(|t| t.blockchain == "near" && t.contract_address.as_deref() == Some("wrap.near"))
        .ok_or_else(|| venue("The cash route is unavailable right now"))?;
    let destination = destination(&state, &headers, &sui, &user).await?;
    let rate = app_balance::fx_rate(&req.amount.currency).await?;
    let amount = markets::parse_micros(&req.amount.amount)?
        .checked_mul(1_000_000)
        .ok_or_else(|| bad("amount too large"))?
        / rate;
    markets::check_limits(amount, &req.amount.currency, rate)?;
    let (wallet, from_solana, network_fee, origin) = pay_from(
        &state,
        &user,
        amount,
        &req.amount.currency,
        rate,
        Pocket::Trading,
    )
    .await?;
    let deadline = deadline_utc(180);
    let units = amount.to_string();
    let request = QuoteRequest::exact_input(
        origin,
        &sui.asset_id,
        &units,
        &destination,
        refund_to(&user, &wallet, origin),
        &deadline,
        true,
    );
    let first = state.near.client.quote(&request).await.map_err(venue)?;
    // NEAR kept back for the swap here and this coin's later sale: only what the wallet is missing of
    // the reserve or the swap's room, whichever is more, so repeat buys don't pile NEAR up. It's bought
    // on top of the coin, never out of `amount`.
    let (native, room) = tokio::join!(
        near_native(&state, &destination),
        near_ref_room(&state, &destination)
    );
    let keep = room?.max(NEAR_GAS_RESERVE).saturating_sub(native?);
    let gas_usdc = gas_cost(
        keep,
        amount,
        first
            .min_amount_out
            .as_deref()
            .unwrap_or(&first.amount_out)
            .parse()
            .map_err(internal)?,
    );
    let (wallet, from_solana, network_fee, origin, q) = if gas_usdc == 0 {
        (wallet, from_solana, network_fee, origin, first)
    } else {
        let total = amount + gas_usdc;
        let (wallet, from_solana, network_fee, origin) = pay_from(
            &state,
            &user,
            total,
            &req.amount.currency,
            rate,
            Pocket::Trading,
        )
        .await?;
        let units = total.to_string();
        let request = QuoteRequest::exact_input(
            origin,
            &sui.asset_id,
            &units,
            &destination,
            refund_to(&user, &wallet, origin),
            &deadline,
            true,
        );
        let q = state.near.client.quote(&request).await.map_err(venue)?;
        (wallet, from_solana, network_fee, origin, q)
    };
    let sui_out: u128 = q.amount_out.parse().map_err(internal)?;
    let minimum: u128 = q
        .min_amount_out
        .as_deref()
        .unwrap_or(&q.amount_out)
        .parse()
        .map_err(internal)?;
    let base_gas = base_gas_topup(&state, &wallet, from_solana).await;
    if minimum <= keep + NEAR_GAS_RESERVE || minimum > sui_out {
        return Err(bad("That amount is too small to buy. Try a bigger amount."));
    }
    // The swap spends what's sure to arrive (1Click's minimum), not its estimate, less NEAR for gas.
    let sui_in = minimum - keep;
    let routed = bridge(
        &state,
        &headers,
        "/near/ref/quote",
        json!({"token":coin,"amount":sui_in.to_string(),"sell":false}),
    )
    .await?;
    let metadata = &routed["metadata"];
    let symbol = metadata["symbol"]
        .as_str()
        .ok_or_else(|| venue("Token details unavailable"))?
        .to_owned();
    let name = metadata["name"].as_str().unwrap_or(&symbol).to_owned();
    let decimals = metadata["decimals"]
        .as_u64()
        .filter(|d| *d <= 24)
        .ok_or_else(|| venue("Token decimals unavailable"))? as u32;
    let icon_url = metadata["icon"]
        .as_str()
        .filter(|v| v.starts_with("https://"))
        .map(str::to_owned);
    let expected_out: u128 = routed["amountOut"]
        .as_str()
        .and_then(|v| v.parse().ok())
        .filter(|v| *v > 0)
        .ok_or_else(|| venue("No liquid route for this token"))?;
    let sui_usd = usd_micros(&q.amount_out_usd)?;
    let value_usd = sui_usd.saturating_mul(sui_in) / sui_out;
    let quote_id = id("q");
    let expires = now() + 30_000;
    state.near.quotes.lock().map_err(internal)?.insert(
        quote_id.clone(),
        StoredQuote {
            owner: user.user_id,
            wallet,
            recipient: destination,
            asset: sui,
            amount: amount + gas_usdc,
            minimum_out: minimum,
            currency: req.amount.currency.clone(),
            expires,
            sell_sui: false,
            sale: None,
            from_solana,
            network_fee,
            then_swap: Some(SuiSwap {
                network: "near".into(),
                coin_type: coin.into(),
                symbol: symbol.clone(),
                name,
                decimals,
                icon_url,
                sui_in,
                expected_out,
                keep: Some(keep),
                gas_usdc,
            }),
            asset_id: req.asset_id.clone(),
            monad_sale: false,
            relayed: from_solana && origin == BASE_USDC_1CLICK,
            gas_first: None,
            hood_gas: 0,
            everything: false,
        },
    );
    Ok(Json(buy_quote_json(
        &quote_id,
        &req,
        amount,
        gas_usdc + base_gas,
        network_fee,
        (expected_out, &symbol, decimals, value_usd),
        rate,
        expires,
    )))
}

const NEAR_GAS_RESERVE: u128 = 50_000_000_000_000_000_000_000;
// A sale straight to cash is one transaction to the token: register the wallet on wNEAR the first time,
// wrap NEAR, register 1Click's fresh deposit address, transfer. Before running it NEAR holds back its
// prepaid gas at least at min_gas_purchase_price (0.001 NEAR per Tgas since protocol 85, ten times what
// gas costs; the difference comes back after), and the account must still keep its own storage. 100
// Tgas of prepaid gas meant 0.1 NEAR held back, so Max sales of NEAR were refused (NotEnoughBalance). The
// bridge now prepays what each call uses with room to spare (14 Tgas at most) and the room follows NEAR's
// live prices; the bridge's saleRoom is the same formula.
const NEAR_SALE_PREPAID_GAS: u128 = 14_000_000_000_000; // 3 + 3 + 3 + 5 Tgas (3 + 10 for other coins)
const NEAR_SALE_EXEC_GAS: u128 = 4_000_000_000_000; // the receipt's and calls' execution fees (about 3.3)
const NEAR_SALE_SEND_GAS: u128 = 1_000_000_000_000; // converting the transaction (about 0.9), at the gas price
                                                    // A wNEAR registration's storage (125 bytes, 0.00125 NEAR at today's price): the wallet's and 1Click's.
const NEAR_SALE_REGISTRATION_BYTES: u128 = 2 * 125;
async fn near_sale_room(state: &AppState, account: &str) -> Result<u128, ApiError> {
    let (body, prices) = tokio::join!(
        near_query(
            state,
            json!({"request_type":"view_account","finality":"final","account_id":account}),
        ),
        near_prices(state),
    );
    let storage = body?["result"]["storage_usage"]
        .as_u64()
        .ok_or_else(|| venue("Your NEAR balance is temporarily unavailable"))?;
    Ok(sale_room(storage, prices?))
}
// NEAR's live prices: gas (yoctoNEAR per gas), storage (per byte), and the least prepaid gas is held at.
#[derive(Clone, Copy)]
struct NearPrices {
    gas: u128,
    per_byte: u128,
    purchase: u128,
}
async fn near_prices(state: &AppState) -> Result<NearPrices, ApiError> {
    let unavailable = || venue("NEAR's network prices are temporarily unavailable");
    let (gas, config) = tokio::join!(
        near_rpc(state, "gas_price", json!([null])),
        near_rpc(
            state,
            "EXPERIMENTAL_protocol_config",
            json!({"finality":"final"})
        ),
    );
    let number = |v: &Value| {
        v.as_str()
            .and_then(|s| s.parse::<u128>().ok())
            .or_else(|| v.as_u64().map(u128::from))
    };
    let config = config?;
    let runtime = &config["result"]["runtime_config"];
    Ok(NearPrices {
        gas: number(&gas?["result"]["gas_price"]).ok_or_else(unavailable)?,
        per_byte: number(&runtime["storage_amount_per_byte"]).ok_or_else(unavailable)?,
        purchase: number(&runtime["min_gas_purchase_price"])
            .or_else(|| number(&config["result"]["min_gas_price"]))
            .unwrap_or(1_000_000_000),
    })
}
fn sale_room(storage_bytes: u64, p: NearPrices) -> u128 {
    (u128::from(storage_bytes) + NEAR_SALE_REGISTRATION_BYTES) * p.per_byte
        + NEAR_SALE_SEND_GAS * p.gas
        + (NEAR_SALE_PREPAID_GAS + NEAR_SALE_EXEC_GAS) * p.gas.max(p.purchase)
        + 1
}
// A Ref swap (ft_transfer_call into v2.ref-finance.near) prepays NEAR_REF_SWAP_GAS, and NEAR holds that
// back at min_gas_purchase_price until the swap ends: 0.15 NEAR at today's 0.001 NEAR per Tgas, of
// which about 0.0025 NEAR is spent and the rest comes back. At 180 Tgas against a 0.03 NEAR top-up, Ref
// sales were refused for want of NEAR. One-pool swaps on mainnet (2026-12-03): the token keeps 19 to 42
// Tgas of it, Ref's ft_on_transfer burns up to 9.7 and reserves 25 for paying out wNEAR, or 50 when it
// also updates its price oracle, so the most any of them needed was about 102 Tgas. Short of it, Ref
// refuses before swapping and the tokens go back. Must match REF_SWAP_GAS in ref-swap.mjs.
const NEAR_REF_SWAP_GAS: u128 = 150_000_000_000_000;
const NEAR_REF_SWAP_EXEC_GAS: u128 = 2_000_000_000_000; // the call's own execution fee (about 0.9 Tgas)
const NEAR_REF_SWAP_SEND_GAS: u128 = 1_000_000_000_000; // converting the transaction (about 0.3 Tgas)
                                                        // Storage the steps before a swap may pay: the coin's registration (the bridge refuses more than 0.01
                                                        // NEAR) and wNEAR's (0.00125).
const NEAR_REF_REGISTRATIONS: u128 = 11_250_000_000_000_000_000_000;
// What a wallet needs to run a Ref swap: its own storage, registrations, and the prepaid gas NEAR holds
// back. The cash-out after a sale needs less (sale_room). The bridge's refSwapRoom is the same formula.
fn ref_swap_room(storage_bytes: u64, p: NearPrices) -> u128 {
    u128::from(storage_bytes) * p.per_byte
        + NEAR_REF_REGISTRATIONS
        + NEAR_REF_SWAP_SEND_GAS * p.gas
        + (NEAR_REF_SWAP_GAS + NEAR_REF_SWAP_EXEC_GAS) * p.gas.max(p.purchase)
        + 1
}
async fn near_ref_room(state: &AppState, account: &str) -> Result<u128, ApiError> {
    let (body, prices) = tokio::join!(
        near_query(
            state,
            json!({"request_type":"view_account","finality":"final","account_id":account}),
        ),
        near_prices(state),
    );
    let storage = body?["result"]["storage_usage"]
        .as_u64()
        .ok_or_else(|| venue("Your NEAR balance is temporarily unavailable"))?;
    Ok(ref_swap_room(storage, prices?))
}
// 1Click's smallest swap into NEAR (checked 8 Oct).
const NEAR_GAS_MIN_USDC: u128 = 150_000;

// Selling a NEAR coin pays NEAR's network fee from the NEAR wallet. A wallet without `need` of it gets
// NEAR first, bought from the user's cash: never asked of them, and up to `need` or NEAR_GAS_RESERVE,
// whichever is more, enough for this sale and the next few, which stays in the balance. The USDC (units) to swap, or None when
// the wallet has enough.
async fn sale_gas(
    state: &AppState,
    near_wallet: &str,
    need: u128,
) -> Result<Option<u128>, ApiError> {
    let native = near_native(state, near_wallet).await?;
    if native >= need {
        return Ok(None);
    }
    let near_usd = state
        .near
        .tokens()
        .await?
        .into_iter()
        .find(|t| t.blockchain == "near" && t.contract_address.as_deref() == Some(WRAP_NEAR))
        .map(|t| token_usd(&t))
        .filter(|p| *p > 0.0)
        .ok_or_else(|| venue("Selling is unavailable for a moment. Try again shortly."))?;
    Ok(Some(gas_usdc(
        need.max(NEAR_GAS_RESERVE).saturating_sub(native),
        near_usd,
    )))
}
// USDC (units) that buys `missing` yoctoNEAR at `near_usd`, with room for the swap's price.
fn gas_usdc(missing: u128, near_usd: f64) -> u128 {
    let usdc = (missing as f64 / 1e24 * near_usd * 1.15 * 1e6).ceil() as u128;
    usdc.max(NEAR_GAS_MIN_USDC)
}
fn near_account(value: &str) -> bool {
    (2..=64).contains(&value.len())
        && value.ends_with(".near")
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}
async fn ref_assets(state: &AppState, query: &str) -> Result<Vec<Value>, ApiError> {
    let AuthMode::Privy { bridge_url, http } = &state.auth else {
        return Ok(vec![]);
    };
    let response: Value = http
        .post(format!("{bridge_url}/near/ref/search"))
        .timeout(Duration::from_secs(20))
        .json(&json!({"query":query}))
        .send()
        .await
        .map_err(venue)?
        .error_for_status()
        .map_err(venue)?
        .json()
        .await
        .map_err(venue)?;
    response["assets"]
        .as_array()
        .cloned()
        .ok_or_else(|| venue("Token search returned an invalid answer"))
}
async fn search_ref_unlisted(
    state: &AppState,
    query: &str,
    currency: &str,
    rate: u128,
) -> Result<SearchAssets, ApiError> {
    let found = ref_assets(state, query).await?;
    // Verified only when CoinGecko lists that exact contract on NEAR, like pasted coins elsewhere.
    let listed = state.near.listed_for_search();
    let assets = found.into_iter().filter_map(|a|{
        let token=a["token"].as_str()?;
        let price=a["price"].as_str()?.parse::<f64>().ok()?;
        if !price.is_finite() || price<=0.0 {return None}
        let display=price*rate as f64/1_000_000.0;
        Some(json!({"assetId":format!("near:ref:{token}"),"symbol":a["symbol"],"name":a["name"],"kind":"crypto",
            "price":{"amount":format!("{display:.12}").trim_end_matches('0').trim_end_matches('.'),"currency":currency},
            "iconUrl":a["icon"].as_str().filter(|v|v.starts_with("https://")),"verified":listed.has("near",token),"tradeable":a["tradeable"],"change24hPct":null}))
    }).collect();
    Ok(SearchAssets {
        assets,
        complete: true,
    })
}

// DexScreener's search for a query, shared for a minute by everything that reads it (Sui coins and
// Base coins found by name), so one search is one call.
pub(super) async fn dex_search(
    http: &reqwest::Client,
    query: &str,
) -> Result<Arc<Value>, ApiError> {
    static HELD: std::sync::LazyLock<Mutex<HashMap<String, (Instant, Arc<Value>)>>> =
        std::sync::LazyLock::new(Default::default);
    let key = query.trim().to_ascii_lowercase();
    if let Some((at, body)) = HELD.lock().ok().and_then(|held| held.get(&key).cloned()) {
        if at.elapsed() < Duration::from_secs(60) {
            return Ok(body);
        }
    }
    let body: Value = http
        .get("https://api.dexscreener.com/latest/dex/search")
        .query(&[("q", query)])
        .timeout(Duration::from_secs(4))
        .send()
        .await
        .map_err(venue)?
        .error_for_status()
        .map_err(venue)?
        .json()
        .await
        .map_err(venue)?;
    let body = Arc::new(body);
    if let Ok(mut held) = HELD.lock() {
        held.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(60));
        held.insert(key, (Instant::now(), body.clone()));
    }
    Ok(body)
}

async fn search_sui_unlisted(
    state: &NearState,
    query: &str,
    currency: &str,
    rate: u128,
) -> Result<SearchAssets, ApiError> {
    if query.len() < 2 || query.len() > 160 {
        return Ok(SearchAssets::empty());
    }
    let body = dex_search(&state.icon_http, query).await?;
    let pairs = body["pairs"]
        .as_array()
        .ok_or_else(|| venue("Token search returned an invalid answer"))?;
    let listed = state.listed_for_search();
    let mut candidates = HashMap::<String, (f64, f64)>::new();
    for pair in pairs {
        if pair["chainId"].as_str() != Some("sui") {
            continue;
        }
        let Some(coin) = pair["baseToken"]["address"].as_str() else {
            continue;
        };
        let symbol = pair["baseToken"]["symbol"].as_str().unwrap_or("");
        let name = pair["baseToken"]["name"].as_str().unwrap_or("");
        if !sui_coin_type(coin)
            || !(coin.eq_ignore_ascii_case(query)
                || symbol.eq_ignore_ascii_case(query)
                || symbol
                    .to_ascii_lowercase()
                    .contains(&query.to_ascii_lowercase())
                || name
                    .to_ascii_lowercase()
                    .contains(&query.to_ascii_lowercase()))
        {
            continue;
        }
        let liquidity = pair["liquidity"]["usd"].as_f64().unwrap_or_default();
        let price = pair["priceUsd"]
            .as_str()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or_default();
        if liquidity < 5_000.0 || !liquidity.is_finite() || price <= 0.0 || !price.is_finite() {
            continue;
        }
        let entry = candidates.entry(coin.to_owned()).or_insert((0.0, 0.0));
        if liquidity > entry.0 {
            *entry = (liquidity, price);
        }
    }
    let mut candidates: Vec<_> = candidates.into_iter().collect();
    candidates.sort_by(|a, b| b.1 .0.total_cmp(&a.1 .0));
    let mut lookups = tokio::task::JoinSet::new();
    for (rank, (coin, (_, price))) in candidates.into_iter().take(5).enumerate() {
        let (state, currency) = (state.clone(), currency.to_owned());
        let verified = listed.has("sui", &coin);
        lookups.spawn(async move {
            (
                rank,
                sui_search_row(&state, &coin, price, &currency, rate, verified).await,
            )
        });
    }
    let mut rows = Vec::new();
    let mut complete = true;
    let finished = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(found) = lookups.join_next().await {
            match found {
                Ok((rank, Ok(row))) => rows.push((rank, row)),
                _ => complete = false,
            }
        }
    })
    .await;
    complete &= finished.is_ok();
    rows.sort_by_key(|(rank, _)| *rank);
    Ok(SearchAssets {
        assets: rows.into_iter().map(|(_, row)| row).collect(),
        complete,
    })
}

async fn sui_search_row(
    state: &NearState,
    coin: &str,
    price: f64,
    currency: &str,
    rate: u128,
    verified: bool,
) -> Result<Value, ApiError> {
    let body: Value = state.icon_http
        .post("https://graphql.mainnet.sui.io/graphql")
        .json(&json!({
            "query":"query($coinType:String!){coinMetadata(coinType:$coinType){symbol name decimals iconUrl}}",
            "variables":{"coinType":coin}
        }))
        .send().await.map_err(venue)?
        .error_for_status().map_err(venue)?
        .json().await.map_err(venue)?;
    let meta = &body["data"]["coinMetadata"];
    let (Some(symbol), Some(name), Some(decimals)) = (
        meta["symbol"].as_str(),
        meta["name"].as_str(),
        meta["decimals"].as_u64(),
    ) else {
        return Err(venue("Token details couldn't load"));
    };
    if symbol.is_empty() || name.is_empty() || decimals > 18 {
        return Err(venue("Token details couldn't load"));
    }
    let display = price * (rate as f64 / 1_000_000.0);
    let icon = meta["iconUrl"]
        .as_str()
        .filter(|url| url.starts_with("https://"));
    Ok(json!({"assetId":format!("near:sui:{coin}"),"symbol":symbol,
        "name":format!("{name} on sui"),"kind":"crypto","chain":"sui",
        "price":{"amount":format!("{display:.12}").trim_end_matches('0').trim_end_matches('.'),"currency":currency},
        "change24hPct":null,"iconUrl":icon,"verified":verified,"tradeable":true}))
}

// A 1Click or Sui coin's symbol and live dollar price, for finding its chart on an exchange.
pub(super) async fn chart_quote(state: &AppState, asset_id: &str) -> Option<(String, f64)> {
    if let Some(coin) = asset_id.strip_prefix("near:sui:") {
        let (symbol, _, _, _) = sui_meta(state, coin).await?;
        let price = sui_coin_price(state.near.icon_http.clone(), coin.to_owned()).await?;
        return Some((symbol, price));
    }
    let id = asset_id.strip_prefix("near:")?;
    let token = token_by_id(state, id).await.ok()??;
    let price = token_usd(&token);
    (price > 0.0).then_some((token.symbol, price))
}
// Where a 1Click asset's price history lives on GeckoTerminal: (network, token address). None
// when the chain or the token (a native coin without a wrapped twin there) has no pools to read.
pub(super) async fn chart_token(
    state: &AppState,
    asset_id: &str,
) -> Result<Option<(&'static str, String)>, ApiError> {
    if let Some(coin) = asset_id.strip_prefix("near:sui:") {
        return Ok(sui_coin_type(coin).then(|| ("sui-network", coin.to_string())));
    }
    let Some(id) = asset_id.strip_prefix("near:") else {
        return Ok(None);
    };
    let Some(token) = token_by_id(state, id).await? else {
        return Ok(None);
    };
    let network = match token.blockchain.as_str() {
        "sui" => "sui-network",
        "near" => "near",
        "monad" => "monad",
        // GeckoTerminal's name for Robinhood Chain.
        "hood" => "robinhood",
        "eth" => "eth",
        "base" => "base",
        "arb" => "arbitrum",
        "bsc" => "bsc",
        "sol" => "solana",
        _ => return Ok(None),
    };
    let address = match (token.contract_address.clone(), token.blockchain.as_str()) {
        (Some(address), _) if !address.is_empty() => address,
        (_, "sui") => "0x2::sui::SUI".into(),
        (_, "near") => "wrap.near".into(),
        // Native MON has no address; its history comes from CoinGecko by coin id.
        (_, "monad") => markets::NATIVE_COIN.into(),
        _ => return Ok(None),
    };
    Ok(Some((network, address)))
}

pub(super) struct SearchAssets {
    pub(super) assets: Vec<Value>,
    pub(super) complete: bool,
}
impl SearchAssets {
    fn empty() -> Self {
        Self {
            assets: vec![],
            complete: true,
        }
    }
}

async fn collect_search_sources<A, B, C>(
    limit: Duration,
    listed: A,
    sui: B,
    near: C,
) -> SearchAssets
where
    A: std::future::Future<Output = Result<SearchAssets, ApiError>>,
    B: std::future::Future<Output = Result<SearchAssets, ApiError>>,
    C: std::future::Future<Output = Result<SearchAssets, ApiError>>,
{
    let found = tokio::join!(
        tokio::time::timeout(limit, listed),
        tokio::time::timeout(limit, sui),
        tokio::time::timeout(limit, near),
    );
    let mut result = SearchAssets::empty();
    for source in [found.0, found.1, found.2] {
        match source {
            Ok(Ok(found)) => {
                result.complete &= found.complete;
                result.assets.extend(found.assets);
            }
            Ok(Err(_)) | Err(_) => result.complete = false,
        }
    }
    result
}

pub(super) async fn search_assets(
    state: &AppState,
    query: &str,
    currency: &str,
    rate: u128,
) -> SearchAssets {
    let key = |source: &str| format!("{source}|{currency}|{}", query.trim().to_ascii_lowercase());
    collect_search_sources(
        Duration::from_secs(5),
        remembered(key("listed"), search_listed(state, query, currency, rate)),
        remembered(
            key("sui"),
            search_sui_unlisted(&state.near, query, currency, rate),
        ),
        remembered(
            key("ref"),
            search_ref_unlisted(state, query, currency, rate),
        ),
    )
    .await
}

// One search source's answer for a query, reused for a minute; when the source fails or is slow,
// its answer from the past ten minutes stands, so a busy DexScreener or Ref doesn't turn a search
// into "some results couldn't load".
async fn remembered(
    key: String,
    source: impl std::future::Future<Output = Result<SearchAssets, ApiError>>,
) -> Result<SearchAssets, ApiError> {
    static HELD: std::sync::LazyLock<Mutex<HashMap<String, (Instant, Vec<Value>)>>> =
        std::sync::LazyLock::new(Default::default);
    let last = HELD.lock().ok().and_then(|held| held.get(&key).cloned());
    let reuse = |max: Duration| {
        last.clone()
            .filter(|(at, _)| at.elapsed() < max)
            .map(|(_, assets)| SearchAssets {
                assets,
                complete: true,
            })
    };
    if let Some(fresh) = reuse(Duration::from_secs(60)) {
        return Ok(fresh);
    }
    match tokio::time::timeout(Duration::from_millis(4500), source).await {
        Ok(Ok(found)) if found.complete => {
            if let Ok(mut held) = HELD.lock() {
                held.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(600));
                held.insert(key, (Instant::now(), found.assets.clone()));
            }
            Ok(found)
        }
        Ok(Ok(found)) => Ok(reuse(Duration::from_secs(600)).unwrap_or(found)),
        Ok(Err(error)) => reuse(Duration::from_secs(600)).ok_or(error),
        Err(_) => reuse(Duration::from_secs(600)).ok_or_else(|| venue("Token search is slow")),
    }
}

async fn search_listed(
    state: &AppState,
    query: &str,
    currency: &str,
    rate: u128,
) -> Result<SearchAssets, ApiError> {
    let list = state.near.tokens().await?;
    let routes = near_routes(state);
    let query = query.to_ascii_lowercase();
    // Closest first: the symbol itself, then symbols starting with it, then containing it, then
    // coins that only match by their chain's name ("near" lists every NEAR coin, NEAR first).
    let mut matches: Vec<(u8, &Token, String)> = list
        .iter()
        .filter(|t| supported(t))
        .filter(|t| t.blockchain != "near" || routes.get(&t.asset_id).is_none_or(|r| r.tradeable()))
        .filter_map(|t| {
            let symbol = display_symbol(t);
            let lower = symbol.to_ascii_lowercase();
            let rank = if query.is_empty() || lower == query {
                0
            } else if lower.starts_with(&query) {
                1
            } else if lower.contains(&query) {
                2
            } else if t.blockchain.to_ascii_lowercase().contains(&query)
                || t.contract_address
                    .as_deref()
                    .unwrap_or("")
                    .eq_ignore_ascii_case(&query)
            {
                3
            } else {
                return None;
            };
            Some((rank, t, symbol))
        })
        .collect();
    matches.sort_by_key(|(rank, _, _)| *rank);
    let mut out = Vec::new();
    for (_, t, symbol) in matches {
        let Some(row) = listed_row(state, t, &symbol, currency, rate) else {
            continue;
        };
        out.push(row);
        if out.len() >= 30 {
            break;
        }
    }
    Ok(SearchAssets {
        assets: out,
        complete: true,
    })
}
// A 1Click-listed coin as a Trade row, priced live in the user's currency; None without a price.
// Robinhood Chain's coins are its memecoins, and go by the chain's name.
fn listed_row(
    state: &AppState,
    t: &Token,
    symbol: &str,
    currency: &str,
    rate: u128,
) -> Option<Value> {
    let usd = t
        .price
        .as_ref()
        .and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.as_f64().map(|p| p.to_string()))
        })
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or_default();
    if usd <= 0.0 || !usd.is_finite() {
        return None;
    }
    let display = usd * (rate as f64 / 1_000_000.0);
    let icon = state.near.icon_for(t);
    let hood = t.blockchain == "hood";
    let name = if symbol == "NEAR" {
        "NEAR".to_owned()
    } else if hood {
        format!("{} on Robinhood", t.symbol)
    } else {
        format!("{} on {}", t.symbol, t.blockchain)
    };
    let (kind, chain) = if hood {
        ("meme", "robinhood")
    } else {
        ("crypto", t.blockchain.as_str())
    };
    Some(
        json!({"assetId":format!("near:{}", t.asset_id),"symbol":symbol,
        "name":name,"kind":kind,"chain":chain,
        "price":{"amount":format!("{display:.12}").trim_end_matches('0').trim_end_matches('.'),
            "currency":currency},"change24hPct":null,"iconUrl":icon,"verified":true}),
    )
}
// Robinhood Chain coins beyond 1Click's few: any coin with real liquidity in its pools there, found
// by its contract (pasted) or its name. Relay trades them both ways like 1Click's, so they go by
// `hood:<contract>` ("near:hood:<contract>" in the app), priced from GeckoTerminal.
const GECKO_HOOD: &str = "https://api.geckoterminal.com/api/v2/networks/robinhood/";
// Pasted: tradable with at least this much in its pools and no honeypot flag, like a Base coin.
const HOOD_PASTED_LIQUIDITY_USD: f64 = 5_000.0;
// Found by name: listed by CoinGecko and at least this deep (look-alikes share the name, not this).
const HOOD_SEARCH_LIQUIDITY_USD: f64 = 25_000.0;
// Memecoins move fast: a price is kept a minute.
const HOOD_PRICE_TTL: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub(super) struct HoodCoin {
    token: Token,
    name: String,
    icon: Option<String>,
    // CoinGecko lists this exact contract: the app shows it as verified.
    listed: bool,
}
fn gecko_amount(value: &Value) -> f64 {
    value
        .as_str()
        .and_then(|v| v.parse().ok())
        .or_else(|| value.as_f64())
        .filter(|v: &f64| v.is_finite())
        .unwrap_or(0.0)
}
// A Robinhood coin from GeckoTerminal's token fields, or None for what isn't traded here: cash
// (dollars), its ETH, or no price.
fn hood_dex_coin_from(address: &str, at: &Value, price_usd: f64) -> Option<HoodCoin> {
    let symbol = at["symbol"].as_str()?.trim().to_owned();
    let upper = symbol.to_ascii_uppercase();
    let decimals = u32::try_from(at["decimals"].as_u64()?).ok()?;
    if symbol.is_empty()
        || upper.contains("USD")
        || matches!(upper.as_str(), "ETH" | "WETH")
        || address.eq_ignore_ascii_case(engine_execution::relay_link::ROBINHOOD_USDG)
        || !price_usd.is_finite()
        || price_usd <= 0.0
        || decimals > 30
    {
        return None;
    }
    let coingecko = at["coingecko_coin_id"].as_str().map(str::to_owned);
    Some(HoodCoin {
        token: Token {
            asset_id: format!("hood:{address}"),
            blockchain: "hood".into(),
            symbol,
            decimals,
            contract_address: Some(address.to_owned()),
            price: Some(json!(price_usd)),
            coingecko_id: coingecko.clone(),
        },
        name: at["name"].as_str().unwrap_or_default().trim().to_owned(),
        icon: at["image_url"]
            .as_str()
            .filter(|u| u.starts_with("https://") && !u.contains("missing"))
            .map(str::to_owned),
        listed: coingecko.is_some(),
    })
}
impl NearState {
    async fn gecko_hood(&self, path: &str) -> Option<Value> {
        self.get_json(reqwest::Url::parse(&format!("{GECKO_HOOD}{path}")).ok()?)
            .await
    }
    async fn get_json(&self, url: reqwest::Url) -> Option<Value> {
        self.icon_http
            .get(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .timeout(Duration::from_secs(6))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()
    }
    // A Robinhood Chain coin by its contract, priced now: None when it isn't tradable here (too
    // little in its pools, flagged a honeypot, cash or gas), or GeckoTerminal can't say right now.
    pub(super) async fn hood_dex_coin(&self, address: &str) -> Option<HoodCoin> {
        let address = address.trim().to_ascii_lowercase();
        if !is_evm(&address) {
            return None;
        }
        if let Some((at, coin)) = self.hood_coins.lock().ok()?.get(&address) {
            if at.elapsed() < HOOD_PRICE_TTL {
                return coin.clone();
            }
        }
        let (token_path, info_path) = (
            format!("tokens/{address}"),
            format!("tokens/{address}/info"),
        );
        let (token, info) = tokio::join!(self.gecko_hood(&token_path), self.gecko_hood(&info_path));
        // Not answered (its free limit is often spent): DexScreener says instead.
        let Some(token) = token else {
            let coin = self.hood_dexscreener_coin(&address).await;
            if let (Some(coin), Ok(mut held)) = (&coin, self.hood_coins.lock()) {
                held.insert(address, (Instant::now(), Some(coin.clone())));
            }
            return coin;
        };
        let at = &token["data"]["attributes"];
        let honeypot = info
            .as_ref()
            .is_some_and(|i| i["data"]["attributes"]["is_honeypot"].as_bool() == Some(true));
        let coin = (!honeypot
            && gecko_amount(&at["total_reserve_in_usd"]) >= HOOD_PASTED_LIQUIDITY_USD)
            .then(|| hood_dex_coin_from(&address, at, gecko_amount(&at["price_usd"])))
            .flatten();
        if let Ok(mut held) = self.hood_coins.lock() {
            held.insert(address, (Instant::now(), coin.clone()));
        }
        coin
    }
    // The coin from its deepest DexScreener pool, with its decimals read from the chain. DexScreener
    // has no honeypot flag or CoinGecko id, so it's never shown as verified this way.
    async fn hood_dexscreener_coin(&self, address: &str) -> Option<HoodCoin> {
        let url = reqwest::Url::parse(&format!(
            "https://api.dexscreener.com/tokens/v1/robinhood/{address}"
        ))
        .ok()?;
        let pairs = self.get_json(url).await?;
        let pair = pairs
            .as_array()?
            .iter()
            .filter(|p| {
                p["chainId"] == "robinhood"
                    && p["baseToken"]["address"]
                        .as_str()
                        .is_some_and(|a| a.eq_ignore_ascii_case(address))
            })
            .max_by(|a, b| {
                gecko_amount(&a["liquidity"]["usd"])
                    .total_cmp(&gecko_amount(&b["liquidity"]["usd"]))
            })?;
        if gecko_amount(&pair["liquidity"]["usd"]) < HOOD_PASTED_LIQUIDITY_USD {
            return None;
        }
        let decimals = self.hood_decimals(address).await?;
        let at = json!({"symbol":pair["baseToken"]["symbol"],"name":pair["baseToken"]["name"],
            "decimals":decimals,"image_url":pair["info"]["imageUrl"],"coingecko_coin_id":null});
        hood_dex_coin_from(address, &at, gecko_amount(&pair["priceUsd"]))
    }
    // An ERC-20's decimals on Robinhood Chain, from the contract.
    async fn hood_decimals(&self, address: &str) -> Option<u32> {
        let answer = self
            .evm_call(
                EvmChain::Robinhood,
                "eth_call",
                json!([{"to":address,"data":"0x313ce567"},"latest"]),
            )
            .await
            .ok()?;
        u32::try_from(hex_units(&answer)?).ok().filter(|d| *d <= 30)
    }
}
// Name search when GeckoTerminal is busy: DexScreener's Robinhood pools for it, only deep ones (it
// can't say which CoinGecko lists), a few at most.
async fn hood_search_dexscreener(near: &NearState, query: &str) -> Vec<HoodCoin> {
    let needle = query.trim().to_ascii_lowercase();
    let Ok(body) = dex_search(&near.icon_http, query).await else {
        return Vec::new();
    };
    let mut best: HashMap<String, (f64, &Value)> = HashMap::new();
    for pair in body["pairs"].as_array().into_iter().flatten() {
        let token = &pair["baseToken"];
        let Some(address) = token["address"].as_str().map(str::to_ascii_lowercase) else {
            continue;
        };
        let liquidity = gecko_amount(&pair["liquidity"]["usd"]);
        let matches = [&token["symbol"], &token["name"]].iter().any(|v| {
            v.as_str()
                .is_some_and(|t| t.to_ascii_lowercase().contains(&needle))
        });
        if pair["chainId"] != "robinhood" || !is_evm(&address) || liquidity < 100_000.0 || !matches
        {
            continue;
        }
        let entry = best.entry(address).or_insert((0.0, pair));
        if liquidity > entry.0 {
            *entry = (liquidity, pair);
        }
    }
    let mut found: Vec<_> = best.into_iter().collect();
    found.sort_by(|a, b| b.1 .0.total_cmp(&a.1 .0));
    let mut coins = Vec::new();
    for (address, (_, pair)) in found.into_iter().take(5) {
        let Some(decimals) = near.hood_decimals(&address).await else {
            continue;
        };
        let at = json!({"symbol":pair["baseToken"]["symbol"],"name":pair["baseToken"]["name"],
            "decimals":decimals,"image_url":pair["info"]["imageUrl"],"coingecko_coin_id":null});
        if let Some(coin) = hood_dex_coin_from(&address, &at, gecko_amount(&pair["priceUsd"])) {
            coins.push(coin);
        }
    }
    coins
}
// Robinhood coins whose name or symbol matches a search, beyond 1Click's: only ones CoinGecko lists
// with real pools (look-alikes share a name, not those), most liquid first, a few at most.
async fn hood_search_coins(near: &NearState, query: &str) -> Vec<HoodCoin> {
    let needle = query.trim().to_ascii_lowercase();
    if needle.len() < 2 {
        return Vec::new();
    }
    let Ok(url) = reqwest::Url::parse_with_params(
        "https://api.geckoterminal.com/api/v2/search/pools",
        &[
            ("query", query.trim()),
            ("network", "robinhood"),
            ("include", "base_token"),
            ("page", "1"),
        ],
    ) else {
        return Vec::new();
    };
    let Some(body) = near.get_json(url).await else {
        return hood_search_dexscreener(near, query).await;
    };
    let tokens: HashMap<&str, &Value> = body["included"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|t| Some((t["id"].as_str()?, &t["attributes"])))
                .collect()
        })
        .unwrap_or_default();
    // Each coin once: its pools' depth added up, priced from its deepest pool.
    let mut found: HashMap<String, (f64, f64, f64, &Value)> = HashMap::new();
    for pool in body["data"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
        let at = &pool["attributes"];
        let Some(token) = pool["relationships"]["base_token"]["data"]["id"]
            .as_str()
            .and_then(|id| tokens.get(id))
        else {
            continue;
        };
        let Some(address) = token["address"].as_str().map(str::to_ascii_lowercase) else {
            continue;
        };
        let reserve = gecko_amount(&at["reserve_in_usd"]);
        let entry = found.entry(address).or_insert((0.0, 0.0, 0.0, *token));
        entry.0 += reserve;
        if reserve > entry.1 {
            entry.1 = reserve;
            entry.2 = gecko_amount(&at["base_token_price_usd"]);
        }
    }
    let mut coins: Vec<(f64, HoodCoin)> = found
        .into_iter()
        .filter(|(_, (total, _, _, token))| {
            *total >= HOOD_SEARCH_LIQUIDITY_USD
                && token["coingecko_coin_id"].as_str().is_some()
                && [&token["symbol"], &token["name"]].iter().any(|v| {
                    v.as_str()
                        .is_some_and(|t| t.to_ascii_lowercase().contains(&needle))
                })
        })
        .filter_map(|(address, (total, _, price, token))| {
            Some((total, hood_dex_coin_from(&address, token, price)?))
        })
        .collect();
    coins.sort_by(|a, b| b.0.total_cmp(&a.0));
    coins.truncate(5);
    let coins: Vec<HoodCoin> = coins.into_iter().map(|(_, coin)| coin).collect();
    if let Ok(mut held) = near.hood_coins.lock() {
        for coin in &coins {
            let address = coin.token.contract_address.clone().unwrap_or_default();
            held.insert(address, (Instant::now(), Some(coin.clone())));
        }
    }
    coins
}
// A Robinhood coin as a Trade row: by its own name, flagged unless CoinGecko lists it.
fn hood_row(state: &AppState, coin: &HoodCoin, currency: &str, rate: u128) -> Option<Value> {
    let mut row = listed_row(state, &coin.token, &coin.token.symbol, currency, rate)?;
    if !coin.name.is_empty() {
        row["name"] = json!(coin.name);
    }
    row["iconUrl"] = json!(coin.icon);
    row["verified"] = json!(coin.listed);
    Some(row)
}
// 1Click's coin with this contract on Robinhood Chain: it keeps 1Click's id, so a coin is one asset.
fn hood_listed<'a>(list: &'a [Token], address: &str) -> Option<&'a Token> {
    list.iter().find(|t| {
        t.blockchain == "hood"
            && supported(t)
            && t.contract_address
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case(address))
    })
}
// A coin by its Atlas id (without "near:"): 1Click's, or a Robinhood coin by its contract, priced now.
async fn token_by_id(state: &AppState, id: &str) -> Result<Option<Token>, ApiError> {
    if let Some(address) = id.strip_prefix("hood:") {
        return Ok(state.near.hood_dex_coin(address).await.map(|c| c.token));
    }
    Ok(state
        .near
        .tokens()
        .await?
        .into_iter()
        .find(|t| t.asset_id == id && supported(t)))
}

// Robinhood Chain's memecoins Atlas trades, for the Memes list (and a search that matches them). A
// pasted contract finds that coin, listed by 1Click or not.
pub(super) async fn hood_memes(
    state: &AppState,
    query: &str,
    currency: &str,
    rate: u128,
) -> Vec<Value> {
    let Ok(list) = state.near.tokens().await else {
        return Vec::new();
    };
    let query = query.trim().to_ascii_lowercase();
    if is_evm(&query) {
        if let Some(listed) = hood_listed(&list, &query) {
            return listed_row(state, listed, &listed.symbol, currency, rate)
                .into_iter()
                .collect();
        }
        return match state.near.hood_dex_coin(&query).await {
            Some(coin) => hood_row(state, &coin, currency, rate).into_iter().collect(),
            None => Vec::new(),
        };
    }
    list.iter()
        .filter(|t| t.blockchain == "hood" && supported(t))
        .filter(|t| query.is_empty() || t.symbol.to_ascii_lowercase().contains(&query))
        .filter_map(|t| listed_row(state, t, &t.symbol, currency, rate))
        .collect()
}
// Robinhood coins found by name beyond 1Click's list, as Trade rows.
pub(super) async fn hood_search(
    state: &AppState,
    query: &str,
    currency: &str,
    rate: u128,
) -> Vec<Value> {
    let list = state.near.tokens().await.unwrap_or_default();
    hood_search_coins(&state.near, query)
        .await
        .iter()
        .filter(|c| {
            c.token
                .contract_address
                .as_deref()
                .is_none_or(|a| hood_listed(&list, a).is_none())
        })
        .filter_map(|c| hood_row(state, c, currency, rate))
        .collect()
}
// NEAR is listed as wNEAR (the token form Atlas holds); people know it as NEAR.
fn display_symbol(t: &Token) -> String {
    if t.blockchain == "near" && t.symbol.eq_ignore_ascii_case("wNEAR") {
        "NEAR".into()
    } else {
        t.symbol.clone()
    }
}
// Where every sale's cash lands: USDC in the user's own Solana wallet, or Base without one. Kept in
// this one place (and its twin `cashDestination` in the bridge) so naira payouts can follow on later.
fn cash_target(user: &app_balance::VerifiedWallets) -> Result<(&'static str, &str), ApiError> {
    if let Some(wallet) = user.solana_wallet.as_deref() {
        return Ok((SOLANA_USDC_1CLICK, wallet));
    }
    user.evm_wallet
        .as_deref()
        .filter(|w| is_evm(w))
        .map(|w| (BASE_USDC_1CLICK, w))
        .ok_or_else(|| conflict("Your cash wallet is not ready"))
}
fn sell_units(
    held: u128,
    value: u128,
    price: u128,
    decimals: u32,
    all: bool,
) -> Result<u128, ApiError> {
    if all {
        return (held > 0)
            .then_some(held)
            .ok_or_else(|| bad("No holding to sell"));
    }
    if price == 0 || decimals > 24 {
        return Err(venue("Price is unavailable"));
    }
    let units = value
        .checked_mul(10u128.pow(decimals))
        .ok_or_else(|| bad("Amount too large"))?
        / price;
    if units == 0 || units > held {
        return Err(bad("The sell amount exceeds your holding"));
    }
    Ok(units)
}
// Room for a MON sale's one network fee, which comes out of the sale: Relay's deposit costs about 0.004
// MON (37,719 gas at 113 gwei, 2026-10-23), a small fraction of a naira. No MON is kept back for gas.
const MONAD_SALE_GAS: u128 = 10_000_000_000_000_000;

// A 1Click coin's USD price, as the token list gives it (memecoins sit far below a micro-dollar).
fn token_usd(token: &Token) -> f64 {
    token
        .price
        .as_ref()
        .and_then(|p| p.as_f64().or_else(|| p.as_str()?.parse().ok()))
        .filter(|p| p.is_finite() && *p > 0.0)
        .unwrap_or(0.0)
}
// Base units of a coin worth `usd_micros`, and what base units are worth (USD micros).
fn units_worth(usd_micros: u128, price: f64, decimals: u32) -> u128 {
    if price <= 0.0 {
        return 0;
    }
    (usd_micros as f64 / 1e6 / price * 10f64.powi(decimals as i32)) as u128
}
fn worth_of(units: u128, price: f64, decimals: u32) -> u128 {
    (units as f64 / 10f64.powi(decimals as i32) * price * 1e6) as u128
}
// How much to sell: the whole holding for Max, else what the asked value buys at the coin's price.
fn sale_units(
    held: u128,
    value: u128,
    price: f64,
    decimals: u32,
    all: bool,
) -> Result<u128, ApiError> {
    if all {
        return (held > 0)
            .then_some(held)
            .ok_or_else(|| bad("No holding to sell"));
    }
    if price <= 0.0 {
        return Err(venue("Price is unavailable"));
    }
    let units = units_worth(value, price, decimals);
    if units == 0 || units > held {
        return Err(bad("The sell amount exceeds your holding"));
    }
    Ok(units)
}
// 1Click's quote for exactly `amount` of `origin` to the user's cash, refunded to `refund_to` on the
// coin's own chain if it can't go through.
async fn cash_quote(
    state: &AppState,
    user: &app_balance::VerifiedWallets,
    origin: &Token,
    amount: u128,
    refund_to: &str,
    dry: bool,
) -> Result<engine_execution::near_intents::Quote, ApiError> {
    let (cash_asset, cash_wallet) = cash_target(user)?;
    let deadline = deadline_utc(if dry { 180 } else { 240 });
    let units = amount.to_string();
    let request = QuoteRequest::exact_input(
        &origin.asset_id,
        cash_asset,
        &units,
        cash_wallet,
        refund_to,
        &deadline,
        dry,
    );
    let q = state.near.client.quote(&request).await.map_err(venue)?;
    if q.amount_in.parse::<u128>().ok() != Some(amount) {
        return Err(venue("1Click changed the exact input amount"));
    }
    Ok(q)
}
fn min_out(q: &engine_execution::near_intents::Quote) -> Result<u128, ApiError> {
    q.min_amount_out
        .as_deref()
        .unwrap_or(&q.amount_out)
        .parse()
        .map_err(internal)
}
// Whether Atlas can sell `token` back to cash right now (about `usd_micros` of it): Atlas won't buy
// a coin it can't sell.
async fn sellable(
    state: &AppState,
    headers: &HeaderMap,
    user: &app_balance::VerifiedWallets,
    token: &Token,
    usd_micros: u128,
) -> bool {
    if token.blockchain == "sui" {
        return true;
    }
    let units = units_worth(usd_micros, token_usd(token), token.decimals);
    if units == 0 {
        return false;
    }
    let Ok(refund) = destination(state, headers, token, user).await else {
        return false;
    };
    if cash_quote(state, user, token, units, &refund, true)
        .await
        .is_ok()
    {
        return true;
    }
    // A NEAR coin 1Click won't take directly can still go out through Ref.
    match token.contract_address.as_deref() {
        Some(contract) if token.blockchain == "near" && near_account(contract) => {
            ref_assets(state, contract).await.is_ok_and(|found| {
                found
                    .iter()
                    .any(|a| a["token"] == contract && a["tradeable"] == true)
            })
        }
        _ => false,
    }
}
// Which NEAR coins can really be bought and sold, checked live every 15 minutes: straight through
// 1Click's market makers, or on Ref (NEAR's own exchange, where most NEAR memes trade; Atlas reaches
// it through NEAR, which 1Click always quotes). Checked 8 Oct: of 31 NEAR coins 1Click lists, 14
// trade both ways there, 9 more only on Ref, and QTC, SWEAT and a few others nowhere. A coin with no
// way in and out isn't offered.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct NearRoute {
    direct_buy: bool,
    direct_sell: bool,
    on_ref: bool,
}
impl NearRoute {
    fn tradeable(&self) -> bool {
        (self.direct_buy || self.on_ref) && (self.direct_sell || self.on_ref)
    }
}
type NearRoutes = Arc<HashMap<String, NearRoute>>;
static NEAR_ROUTES: std::sync::LazyLock<Mutex<Option<(Instant, NearRoutes)>>> =
    std::sync::LazyLock::new(Default::default);
static NEAR_ROUTES_REFRESH: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
const NEAR_ROUTES_FRESH: Duration = Duration::from_secs(15 * 60);
// Stand-in accounts for the checks: dry quotes name a recipient and a refund address, nothing moves.
const PROBE_NEAR: &str = "61746c61732d726f7574652d636865636b2d6e6f7468696e672d6d6f7665732e";
const PROBE_SOLANA: &str = "6metVveeGpQN6YoXYmevmvtQp7k5CvCgaKBRuQUgevKR";
const PROBE_USD: u128 = 5_000_000;

// The last check (empty until the first finishes), and a fresh one started in the background when
// it's old; a search never waits for it.
fn near_routes(state: &AppState) -> NearRoutes {
    let held = NEAR_ROUTES.lock().ok().and_then(|held| held.clone());
    let stale = held
        .as_ref()
        .is_none_or(|(at, _)| at.elapsed() > NEAR_ROUTES_FRESH);
    if stale && !NEAR_ROUTES_REFRESH.swap(true, Ordering::Relaxed) {
        let state = state.clone();
        tokio::spawn(async move {
            if let Some(routes) = check_near_routes(&state).await {
                if let Ok(mut held) = NEAR_ROUTES.lock() {
                    *held = Some((Instant::now(), Arc::new(routes)));
                }
            }
            NEAR_ROUTES_REFRESH.store(false, Ordering::Relaxed);
        });
    }
    held.map(|(_, routes)| routes).unwrap_or_default()
}

async fn check_near_routes(state: &AppState) -> Option<HashMap<String, NearRoute>> {
    let tokens: Vec<Token> = state
        .near
        .tokens()
        .await
        .ok()?
        .into_iter()
        .filter(|t| t.blockchain == "near" && supported(t))
        .collect();
    let gate = Arc::new(tokio::sync::Semaphore::new(6));
    let mut checks = tokio::task::JoinSet::new();
    for token in tokens {
        let (state, gate) = (state.clone(), gate.clone());
        checks.spawn(async move {
            let _turn = gate.acquire_owned().await.ok()?;
            let route = check_near_route(&state, &token).await;
            Some((token.asset_id, route))
        });
    }
    let mut routes = HashMap::new();
    while let Some(done) = checks.join_next().await {
        if let Ok(Some((asset, route))) = done {
            routes.insert(asset, route);
        }
    }
    // A check that reached nothing (1Click down) says nothing about the coins: keep the last one.
    routes
        .values()
        .any(|r| r.direct_buy || r.direct_sell || r.on_ref)
        .then_some(routes)
}

async fn check_near_route(state: &AppState, token: &Token) -> NearRoute {
    if token.contract_address.as_deref() == Some(WRAP_NEAR) {
        return NearRoute {
            direct_buy: true,
            direct_sell: true,
            on_ref: true,
        };
    }
    let deadline = deadline_utc(180);
    let usd = PROBE_USD.to_string();
    let buy = QuoteRequest::exact_input(
        SOLANA_USDC_1CLICK,
        &token.asset_id,
        &usd,
        PROBE_NEAR,
        PROBE_SOLANA,
        &deadline,
        true,
    );
    let units = units_worth(PROBE_USD, token_usd(token), token.decimals).to_string();
    let sell = QuoteRequest::exact_input(
        &token.asset_id,
        SOLANA_USDC_1CLICK,
        &units,
        PROBE_SOLANA,
        PROBE_NEAR,
        &deadline,
        true,
    );
    let ref_check = async {
        match token.contract_address.as_deref() {
            Some(contract) if near_account(contract) => {
                ref_assets(state, contract).await.is_ok_and(|found| {
                    found
                        .iter()
                        .any(|a| a["token"] == contract && a["tradeable"] == true)
                })
            }
            _ => false,
        }
    };
    let (direct_buy, direct_sell, on_ref) = tokio::join!(
        state.near.client.quote(&buy),
        async {
            if units == "0" {
                None
            } else {
                Some(state.near.client.quote(&sell).await)
            }
        },
        ref_check,
    );
    NearRoute {
        direct_buy: direct_buy.is_ok(),
        direct_sell: matches!(direct_sell, Some(Ok(_))),
        on_ref,
    }
}

#[allow(clippy::too_many_arguments)]
fn sale_json(
    quote_id: &str,
    asset_id: &str,
    paid: (u128, u32, &str),
    value: u128,
    receive: u128,
    currency: &str,
    rate: u128,
    expires: u64,
) -> Value {
    let (amount, decimals, symbol) = paid;
    json!({"quoteId":quote_id,"assetId":asset_id,"side":"sell",
        "pay":{"amount":markets::format_units(amount,decimals),"symbol":symbol,"value":money(value,currency,rate)},
        "receive":{"amount":markets::format_units(receive,6),"symbol":"USDC","value":money(receive,currency,rate)},
        "price":unit_price(receive,amount,decimals,currency,rate),
        "fee":money(value.saturating_sub(receive),currency,rate),"expiresAtUnixMs":expires})
}

// Selling a NEAR coin Atlas bought through 1Click: straight to 1Click from the user's NEAR wallet,
// or through Ref to wNEAR first when 1Click can't take it or Ref leaves more cash. Either way the
// bridge signs once for exactly what's confirmed here (prepare → commit), and the cash lands as USDC.
async fn near_coin_sell_quote(
    state: AppState,
    headers: HeaderMap,
    req: markets::QuoteRequest,
    user: app_balance::VerifiedWallets,
    token: Token,
) -> Result<Json<Value>, ApiError> {
    let contract = token
        .contract_address
        .clone()
        .filter(|c| near_account(c))
        .ok_or_else(|| bad("Atlas can't sell this coin"))?;
    let wallet = destination(&state, &headers, &token, &user).await?;
    let room = near_sale_room(&state, &wallet).await?;
    let gas_first = if contract == WRAP_NEAR {
        // Selling NEAR itself: buying NEAR to pay for it makes no sense; there's just too little.
        if near_native(&state, &wallet).await? < room {
            return Err(bad("That's too little NEAR to sell."));
        }
        None
    } else {
        sale_gas(&state, &wallet, room).await?
    };
    let mut held = near_coin_held(&state, &contract, &wallet).await?;
    if contract == WRAP_NEAR {
        // NEAR keeps only what this sale's own transaction needs.
        held = held.saturating_sub(room);
    }
    let price = token_usd(&token);
    let rate = app_balance::fx_rate(&req.amount.currency).await?;
    let desired = markets::parse_micros(&req.amount.amount)?
        .checked_mul(1_000_000)
        .ok_or_else(|| bad("Amount too large"))?
        / rate;
    let amount = sale_units(held, desired, price, token.decimals, req.all)?;
    let value = worth_of(amount, price, token.decimals);
    markets::check_sale_limits(value, &req.amount.currency, rate, req.all)?;
    let direct = cash_quote(&state, &user, &token, amount, &wallet, true).await;
    let via_ref = if contract == WRAP_NEAR {
        None
    } else {
        let quoted = ref_sell_quote(
            state.clone(),
            headers.clone(),
            req.clone(),
            user.clone(),
            &contract,
        )
        .await
        .ok();
        quoted.and_then(|json| {
            let id = json["quoteId"].as_str()?.to_owned();
            let minimum = state.near.quotes.lock().ok()?.get(&id)?.minimum_out;
            Some((json, id, minimum))
        })
    };
    let direct_minimum = match &direct {
        Ok(q) => Some(min_out(q)?),
        Err(_) => None,
    };
    // Ref leaves more (or 1Click can't take it): Ref's quote stands as it is.
    if let Some((json, id, ref_minimum)) = via_ref {
        if direct_minimum.is_none_or(|d| ref_minimum > d) {
            return Ok(json);
        }
        state.near.quotes.lock().map_err(internal)?.remove(&id);
    }
    let (Ok(q), Some(minimum)) = (direct, direct_minimum) else {
        return Err(conflict(&format!(
            "Atlas can't sell {} to cash right now. Try again later.",
            token.symbol
        )));
    };
    let receive: u128 = q.amount_out.parse().map_err(internal)?;
    let (from_solana, paying) = match user.evm_wallet.clone() {
        Some(evm) => (false, evm),
        None => (
            true,
            user.solana_wallet
                .clone()
                .ok_or_else(|| conflict("Your cash wallet is not ready"))?,
        ),
    };
    let quote_id = id("q");
    let expires = now() + 30_000;
    state.near.quotes.lock().map_err(internal)?.insert(
        quote_id.clone(),
        StoredQuote {
            owner: user.user_id.clone(),
            wallet: paying,
            recipient: wallet,
            asset: token.clone(),
            amount,
            minimum_out: minimum,
            currency: req.amount.currency.clone(),
            expires,
            then_swap: None,
            sell_sui: true,
            from_solana,
            network_fee: value.saturating_sub(receive),
            sale: Some(SuiSale {
                network: "nearintents".into(),
                coin_type: contract,
                symbol: token.symbol.clone(),
                name: token.symbol.clone(),
                decimals: token.decimals,
                icon_url: None,
                amount,
                minimum_sui: minimum,
                keep: None,
            }),
            asset_id: req.asset_id.clone(),
            monad_sale: false,
            relayed: false,
            gas_first,
            hood_gas: 0,
            everything: false,
        },
    );
    Ok(Json(sale_json(
        &quote_id,
        &req.asset_id,
        (amount, token.decimals, &token.symbol),
        value,
        receive,
        &req.amount.currency,
        rate,
        expires,
    )))
}

// Selling MON: Relay quotes exactly this much of it into the user's cash; the phone sends it to
// Relay's depository on Monad (keeping a little MON for that send's fee).
async fn monad_sell_quote(
    state: AppState,
    req: markets::QuoteRequest,
    user: app_balance::VerifiedWallets,
    token: Token,
) -> Result<Json<Value>, ApiError> {
    if token.contract_address.is_some() {
        return Err(bad("Atlas can't sell this coin"));
    }
    let wallet = user
        .evm_wallet
        .clone()
        .filter(|w| is_evm(w))
        .ok_or_else(|| conflict("Your wallet is still being set up. Try again in a moment."))?;
    let held = state.near.monad_balance(&token, &wallet).await?;
    if held <= MONAD_SALE_GAS {
        return Err(bad("That's too little MON to sell."));
    }
    let price = token_usd(&token);
    let rate = app_balance::fx_rate(&req.amount.currency).await?;
    let desired = markets::parse_micros(&req.amount.amount)?
        .checked_mul(1_000_000)
        .ok_or_else(|| bad("Amount too large"))?
        / rate;
    // Max sends everything but the room for its own fee (what the fee doesn't use is a crumb worth well
    // under a naira).
    let amount = sale_units(
        held - MONAD_SALE_GAS,
        desired,
        price,
        token.decimals,
        req.all,
    )?;
    let value = worth_of(amount, price, token.decimals);
    markets::check_sale_limits(value, &req.amount.currency, rate, req.all)?;
    let swap = mon_cash_quote(&state, &user, &wallet, amount)
        .await
        .map_err(|_| conflict("MON can't be sold to cash right now. Try again later."))?;
    let receive = swap.expected_out_units;
    let quote_id = id("q");
    let expires = now() + 30_000;
    state.near.quotes.lock().map_err(internal)?.insert(
        quote_id.clone(),
        StoredQuote {
            owner: user.user_id.clone(),
            wallet: wallet.clone(),
            recipient: wallet,
            asset: token.clone(),
            amount,
            minimum_out: swap.minimum_out_units,
            currency: req.amount.currency.clone(),
            expires,
            then_swap: None,
            sell_sui: false,
            from_solana: false,
            network_fee: value.saturating_sub(receive),
            sale: None,
            asset_id: req.asset_id.clone(),
            monad_sale: true,
            relayed: false,
            gas_first: None,
            hood_gas: 0,
            everything: false,
        },
    );
    Ok(Json(sale_json(
        &quote_id,
        &req.asset_id,
        (amount, token.decimals, &token.symbol),
        value,
        receive,
        &req.amount.currency,
        rate,
        expires,
    )))
}
// Relay's quote for exactly `mon_in` wei of the wallet's MON into the user's cash: Solana USDC, or
// Base USDC without a Solana wallet.
async fn mon_cash_quote(
    state: &AppState,
    user: &app_balance::VerifiedWallets,
    evm: &str,
    mon_in: u128,
) -> Result<MonadSwap, ApiError> {
    match user.solana_wallet.as_deref() {
        Some(solana) => state.relay_link.mon_to_solana(evm, solana, mon_in).await,
        None => state.relay_link.mon_to_base(evm, mon_in).await,
    }
    .map_err(venue)
}
// Buying MON: through Relay (1Click lists it but quotes no route to Monad), into the user's own EVM
// wallet, where the phone can sell it back. Paid from Base cash with one gasless authorization when
// that covers it, else from Solana cash in one deposit the engine lands.
async fn mon_buy_quote(
    state: AppState,
    req: markets::QuoteRequest,
    user: app_balance::VerifiedWallets,
    token: Token,
) -> Result<Json<Value>, ApiError> {
    if token.contract_address.is_some() {
        return Err(bad("Atlas can't buy this coin"));
    }
    let evm = user
        .evm_wallet
        .clone()
        .filter(|w| is_evm(w))
        .ok_or_else(|| conflict("Your wallet is still being set up. Try again in a moment."))?;
    let rate = app_balance::fx_rate(&req.amount.currency).await?;
    let amount = markets::parse_micros(&req.amount.amount)?
        .checked_mul(1_000_000)
        .ok_or_else(|| bad("amount too large"))?
        / rate;
    markets::check_limits(amount, &req.amount.currency, rate)?;
    let price = token_usd(&token);
    // Atlas won't buy a coin it can't sell back to cash.
    let back = units_worth(amount, price, token.decimals);
    if back == 0 || mon_cash_quote(&state, &user, &evm, back).await.is_err() {
        return Err(conflict(
            "Atlas can't sell MON back to cash right now, so it won't buy it. Try again later.",
        ));
    }
    let (wallet, from_solana, swap) =
        mon_route(&state, &user, &evm, amount, &req.amount.currency, rate).await?;
    // What it costs beyond the coin itself; past a tenth of the money, the quote is refused.
    let worth = worth_of(swap.expected_out_units, price, token.decimals);
    if worth < amount * 9 / 10 {
        return Err(conflict(
            "Buying MON costs too much in fees right now. Try a bigger amount, or try later.",
        ));
    }
    // A SOL top-up the Solana deposit buys first, on the bill (0 when the wallet's SOL pays).
    let gas = base_gas_topup(&state, &wallet, from_solana).await;
    let quote_id = id("q");
    let expires = now() + 30_000;
    state.near.quotes.lock().map_err(internal)?.insert(
        quote_id.clone(),
        StoredQuote {
            owner: user.user_id.clone(),
            wallet,
            recipient: evm,
            asset: token.clone(),
            amount,
            minimum_out: swap.minimum_out_units,
            currency: req.amount.currency.clone(),
            expires,
            then_swap: None,
            sell_sui: false,
            sale: None,
            from_solana,
            network_fee: amount.saturating_sub(worth),
            asset_id: req.asset_id.clone(),
            monad_sale: false,
            relayed: false,
            gas_first: None,
            hood_gas: 0,
            everything: false,
        },
    );
    let currency = &req.amount.currency;
    let total = amount + gas;
    let mut quote = json!({"quoteId":quote_id,"assetId":req.asset_id,"side":"buy",
        "pay":{"amount":markets::format_units(total,6),"symbol":"USDC","value":money(total,currency,rate)},
        "receive":{"amount":markets::format_units(swap.expected_out_units,token.decimals),"symbol":token.symbol,
            "value":money(worth,currency,rate)},
        "price":unit_price(amount,swap.expected_out_units,token.decimals,currency,rate),
        "fee":money(amount.saturating_sub(worth) + gas,currency,rate),"expiresAtUnixMs":expires});
    if gas > 0 {
        quote["gasTopup"] = money(gas, currency, rate);
    }
    Ok(Json(quote))
}
// Where MON is paid from, and Relay's quote for it: Trading, the Solana wallet's cash, like every buy.
// Returns the paying wallet and whether it's Solana's.
async fn mon_route(
    state: &AppState,
    user: &app_balance::VerifiedWallets,
    evm: &str,
    amount: u128,
    currency: &str,
    rate: u128,
) -> Result<(String, bool, MonadSwap), ApiError> {
    let unavailable = |_| venue("Couldn't price MON right now; try again shortly");
    let solana = user.solana_wallet.as_deref().filter(|w| !w.is_empty());
    let solana_cash = match solana {
        Some(s) => markets::solana_cash(state, s).await,
        None => 0,
    };
    if let Some(s) = solana {
        let topup = markets::sol_topup_cost(state, s).await;
        if solana_cash >= amount.saturating_add(topup)
            && markets::solana_can_send(state, s, amount).await
        {
            let swap = state
                .relay_link
                .solana_to_mon(s, evm, amount)
                .await
                .map_err(unavailable)?;
            return Ok((s.into(), true, swap));
        }
    }
    Err(markets::not_enough_trading(solana_cash, currency, rate))
}

// Robinhood Chain's gas is its ETH: a sale (an approval and Relay's deposit) costs about 0.00001 ETH
// there. A buy into a wallet below the floor lands a little ETH with the coin, which stays in the
// wallet for its sales (about five of them) and shows in the balance.
const HOOD_GAS_FLOOR_WEI: u128 = 20_000_000_000_000;
const HOOD_SALE_GAS_WEI: u128 = 10_000_000_000_000;
// USD micros of such a buy that land as ETH: about 0.00004 ETH.
const HOOD_GAS_TOPUP_USDC: u128 = 100_000;

// Relay's quote for exactly `amount` of the wallet's coin on Robinhood Chain into the user's cash:
// Solana USDC, or Base USDC without a Solana wallet.
async fn hood_cash_quote(
    state: &AppState,
    user: &app_balance::VerifiedWallets,
    evm: &str,
    contract: &str,
    amount: u128,
) -> Result<HoodSwap, ApiError> {
    match user.solana_wallet.as_deref().filter(|w| !w.is_empty()) {
        Some(solana) => {
            state
                .relay_link
                .hood_to_solana(evm, solana, contract, amount)
                .await
        }
        None => state.relay_link.hood_to_base(evm, contract, amount).await,
    }
    .map_err(venue)
}
// Where a Robinhood coin is paid from, and Relay's quote for it: Trading, the Solana wallet's cash,
// like every buy. `gas` (USD micros) of it lands as ETH for later sales. The SOL top-up the deposit
// may need first has to fit in the same cash.
#[allow(clippy::too_many_arguments)]
async fn hood_route(
    state: &AppState,
    user: &app_balance::VerifiedWallets,
    evm: &str,
    contract: &str,
    amount: u128,
    gas: u128,
    currency: &str,
    rate: u128,
) -> Result<(String, bool, HoodSwap), ApiError> {
    let unavailable = |_| venue("Couldn't price this coin right now; try again shortly");
    let solana = user.solana_wallet.as_deref().filter(|w| !w.is_empty());
    let solana_cash = match solana {
        Some(s) => markets::solana_cash(state, s).await,
        None => 0,
    };
    if let Some(s) = solana {
        let topup = markets::sol_topup_cost(state, s).await;
        if solana_cash >= amount.saturating_add(topup)
            && markets::solana_can_send(state, s, amount).await
        {
            let swap = state
                .relay_link
                .solana_to_hood(s, evm, contract, amount, gas)
                .await
                .map_err(unavailable)?;
            return Ok((s.into(), true, swap));
        }
    }
    Err(markets::not_enough_trading(solana_cash, currency, rate))
}
// Buying a Robinhood Chain coin: through Relay, into the user's own EVM wallet there, where the phone
// can sell it back. A wallet without ETH there gets a little with its first buy, for those sales.
async fn hood_buy_quote(
    state: AppState,
    req: markets::QuoteRequest,
    user: app_balance::VerifiedWallets,
    token: Token,
) -> Result<Json<Value>, ApiError> {
    let contract = token
        .contract_address
        .clone()
        .filter(|c| is_evm(c))
        .ok_or_else(|| bad("Atlas can't buy this coin"))?;
    let evm = user
        .evm_wallet
        .clone()
        .filter(|w| is_evm(w))
        .ok_or_else(|| conflict("Your wallet is still being set up. Try again in a moment."))?;
    let rate = app_balance::fx_rate(&req.amount.currency).await?;
    let amount = markets::parse_micros(&req.amount.amount)?
        .checked_mul(1_000_000)
        .ok_or_else(|| bad("amount too large"))?
        / rate;
    markets::check_limits(amount, &req.amount.currency, rate)?;
    let price = token_usd(&token);
    // Atlas won't buy a coin it can't sell back to cash.
    let back = units_worth(amount, price, token.decimals);
    if back == 0
        || hood_cash_quote(&state, &user, &evm, &contract, back)
            .await
            .is_err()
    {
        return Err(conflict(&format!(
            "Atlas can't sell {} back to cash right now, so it won't buy it. Try again later.",
            token.symbol
        )));
    }
    let gas = if state.near.hood_eth(&evm).await? < HOOD_GAS_FLOOR_WEI {
        HOOD_GAS_TOPUP_USDC
    } else {
        0
    };
    // The ETH kept for selling later is a gas top-up on top of the buy: all of `amount` still buys
    // the coin, and the deposit carries both.
    let deposit = amount + gas;
    let (wallet, from_solana, swap) = hood_route(
        &state,
        &user,
        &evm,
        &contract,
        deposit,
        gas,
        &req.amount.currency,
        rate,
    )
    .await?;
    // What it costs beyond the coin; past a tenth of the money, the quote is refused.
    let worth = worth_of(swap.expected_out_units, price, token.decimals);
    if worth < amount * 9 / 10 {
        return Err(conflict(&format!(
            "Buying {} costs too much in fees right now. Try a bigger amount, or try later.",
            token.symbol
        )));
    }
    let fee = amount.saturating_sub(worth);
    // The SOL the Solana deposit may buy first for its fee (0 when the wallet's SOL pays).
    let sol_gas = base_gas_topup(&state, &wallet, from_solana).await;
    let quote_id = id("q");
    let expires = now() + 30_000;
    state.near.quotes.lock().map_err(internal)?.insert(
        quote_id.clone(),
        StoredQuote {
            owner: user.user_id.clone(),
            wallet,
            recipient: evm,
            asset: token.clone(),
            amount: deposit,
            minimum_out: swap.minimum_out_units,
            currency: req.amount.currency.clone(),
            expires,
            then_swap: None,
            sell_sui: false,
            sale: None,
            from_solana,
            network_fee: fee,
            asset_id: req.asset_id.clone(),
            monad_sale: false,
            relayed: false,
            gas_first: None,
            hood_gas: gas,
            everything: false,
        },
    );
    let currency = &req.amount.currency;
    let total = deposit + sol_gas;
    let mut answer = json!({"quoteId":quote_id,"assetId":req.asset_id,"side":"buy",
        "pay":{"amount":markets::format_units(total,6),"symbol":"USDC","value":money(total,currency,rate)},
        "receive":{"amount":markets::format_units(swap.expected_out_units,token.decimals),"symbol":token.symbol,
            "value":money(worth,currency,rate)},
        "price":unit_price(amount,swap.expected_out_units,token.decimals,currency,rate),
        "fee":money(fee + gas + sol_gas,currency,rate),"expiresAtUnixMs":expires});
    if gas + sol_gas > 0 {
        answer["gasTopup"] = money(gas + sol_gas, currency, rate);
    }
    Ok(Json(answer))
}
// Selling a Robinhood Chain coin back to cash: the phone sends it to Relay from its wallet there,
// paying the network fee in the ETH kept for it.
async fn hood_sell_quote(
    state: AppState,
    req: markets::QuoteRequest,
    user: app_balance::VerifiedWallets,
    token: Token,
) -> Result<Json<Value>, ApiError> {
    let contract = token
        .contract_address
        .clone()
        .filter(|c| is_evm(c))
        .ok_or_else(|| bad("Atlas can't sell this coin"))?;
    let wallet = user
        .evm_wallet
        .clone()
        .filter(|w| is_evm(w))
        .ok_or_else(|| conflict("Your wallet is still being set up. Try again in a moment."))?;
    let held = state
        .near
        .evm_balance(EvmChain::Robinhood, &token, &wallet)
        .await?;
    if state.near.hood_eth(&wallet).await? < HOOD_SALE_GAS_WEI {
        return Err(conflict(
            "Selling needs a little ETH on Robinhood Chain for the network fee (about 0.00001 ETH).",
        ));
    }
    let price = token_usd(&token);
    let rate = app_balance::fx_rate(&req.amount.currency).await?;
    let desired = markets::parse_micros(&req.amount.amount)?
        .checked_mul(1_000_000)
        .ok_or_else(|| bad("Amount too large"))?
        / rate;
    let amount = sale_units(held, desired, price, token.decimals, req.all)?;
    let value = worth_of(amount, price, token.decimals);
    markets::check_sale_limits(value, &req.amount.currency, rate, req.all)?;
    let swap = hood_cash_quote(&state, &user, &wallet, &contract, amount)
        .await
        .map_err(|_| {
            conflict(&format!(
                "{} can't be sold to cash right now. Try again later.",
                token.symbol
            ))
        })?;
    let receive = swap.expected_out_units;
    let quote_id = id("q");
    let expires = now() + 30_000;
    state.near.quotes.lock().map_err(internal)?.insert(
        quote_id.clone(),
        StoredQuote {
            owner: user.user_id.clone(),
            wallet: wallet.clone(),
            recipient: wallet,
            asset: token.clone(),
            amount,
            minimum_out: swap.minimum_out_units,
            currency: req.amount.currency.clone(),
            expires,
            then_swap: None,
            sell_sui: false,
            from_solana: false,
            network_fee: value.saturating_sub(receive),
            sale: None,
            asset_id: req.asset_id.clone(),
            monad_sale: true,
            relayed: false,
            gas_first: None,
            hood_gas: 0,
            everything: false,
        },
    );
    Ok(Json(sale_json(
        &quote_id,
        &req.asset_id,
        (amount, token.decimals, &token.symbol),
        value,
        receive,
        &req.amount.currency,
        rate,
        expires,
    )))
}

async fn sui_coin_sell_quote(
    state: AppState,
    headers: HeaderMap,
    req: markets::QuoteRequest,
    user: app_balance::VerifiedWallets,
    coin: &str,
) -> Result<Json<Value>, ApiError> {
    if !sui_coin_type(coin) {
        return Err(bad("Invalid asset"));
    }
    let token = state
        .near
        .tokens()
        .await?
        .into_iter()
        .find(|t| t.blockchain == "sui" && t.symbol == "SUI")
        .ok_or_else(|| venue("Cashout is unavailable"))?;
    // These don't depend on each other: asked together, a quote waits for the slowest (about a
    // second) rather than all four in a row.
    let pairs = async {
        state
            .near
            .icon_http
            .get(format!("https://api.dexscreener.com/tokens/v1/sui/{coin}"))
            .send()
            .await
            .map_err(venue)?
            .error_for_status()
            .map_err(venue)?
            .json::<Value>()
            .await
            .map_err(venue)
    };
    let (recipient, meta, body, pairs) = tokio::join!(
        destination(&state, &headers, &token, &user),
        sui_meta(&state, coin),
        bridge(&state, &headers, "/sui/balance", json!({"coinType":coin})),
        pairs,
    );
    let recipient = recipient?;
    let (symbol, name, decimals, icon_url) =
        meta.ok_or_else(|| venue("Asset details unavailable"))?;
    let body = body?;
    if body["address"].as_str() != Some(&recipient) {
        return Err(venue("Balance wallet did not match"));
    }
    let held = body["result"]["totalBalance"]
        .as_str()
        .and_then(|v| v.parse::<u128>().ok())
        .ok_or_else(|| venue("Your holding is unavailable"))?;
    let pairs = pairs?;
    let price = pairs
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["baseToken"]["address"].as_str() == Some(coin))
        .max_by(|a, b| {
            a["liquidity"]["usd"]
                .as_f64()
                .unwrap_or(0.0)
                .total_cmp(&b["liquidity"]["usd"].as_f64().unwrap_or(0.0))
        })
        .and_then(|p| p["priceUsd"].as_str())
        .map(usd_micros)
        .transpose()?
        .unwrap_or(0);
    let rate = app_balance::fx_rate(&req.amount.currency).await?;
    let desired = markets::parse_micros(&req.amount.amount)?
        .checked_mul(1_000_000)
        .ok_or_else(|| bad("Amount too large"))?
        / rate;
    let amount = sell_units(held, desired, price, decimals, req.all)?;
    let value = amount
        .checked_mul(price)
        .ok_or_else(|| bad("Amount too large"))?
        / 10u128.pow(decimals);
    markets::check_sale_limits(value, &req.amount.currency, rate, req.all)?;
    let routed = bridge(
        &state,
        &headers,
        "/sui/sale/quote",
        json!({"coinType":coin,"amount":amount.to_string()}),
    )
    .await?;
    if routed["userId"].as_str() != Some(&user.user_id)
        || routed["address"].as_str() != Some(&recipient)
    {
        return Err(venue("Sale wallet did not match"));
    }
    // The proceeds top the SUI reserve up only by what it's missing, so a sale doesn't keep 0.02 SUI of
    // them every time; execution keeps the same (`keep`).
    let sui_now = sui_native(&state, &headers, &recipient)
        .await
        .ok_or_else(|| venue("Your balance is temporarily unavailable"))?;
    let keep = SUI_GAS_RESERVE.saturating_sub(sui_now);
    let output = routed["amountOut"]
        .as_str()
        .and_then(|v| v.parse::<u128>().ok())
        .filter(|v| v * 99 / 100 > keep)
        .ok_or_else(|| bad("The sale is too small after network fees"))?;
    let min_sui = output
        .checked_mul(99)
        .ok_or_else(|| bad("Amount too large"))?
        / 100;
    // Price cashout conservatively, allowing gas; execution uses the actual net swap credit.
    let cashout = min_sui - keep;
    let (cash_asset, cash_wallet) = cash_target(&user)?;
    let deadline = deadline_utc(180);
    let units = cashout.to_string();
    let q=state.near.client.quote(&QuoteRequest::exact_input(&token.asset_id,cash_asset,&units,cash_wallet,
        &recipient,&deadline,true)).await.map_err(|_|bad("The cashout is below the available route minimum or unavailable. Try a larger amount."))?;
    let receive: u128 = q.amount_out.parse().map_err(internal)?;
    let minimum = q
        .min_amount_out
        .as_deref()
        .unwrap_or(&q.amount_out)
        .parse()
        .map_err(internal)?;
    let quote_id = id("q");
    let expires = now() + 30_000;
    let from_solana = user.evm_wallet.is_none();
    let wallet = if from_solana {
        user.solana_wallet.clone()
    } else {
        user.evm_wallet.clone()
    }
    .ok_or_else(|| conflict("Your cash wallet is not ready"))?;
    state.near.quotes.lock().map_err(internal)?.insert(
        quote_id.clone(),
        StoredQuote {
            owner: user.user_id,
            wallet,
            recipient,
            asset: token,
            amount: cashout,
            minimum_out: minimum,
            currency: req.amount.currency.clone(),
            expires,
            then_swap: None,
            sell_sui: true,
            from_solana,
            network_fee: value.saturating_sub(receive),
            sale: Some(SuiSale {
                network: "sui".into(),
                coin_type: coin.into(),
                symbol: symbol.clone(),
                name,
                decimals,
                icon_url,
                amount,
                minimum_sui: min_sui,
                keep: Some(keep),
            }),
            asset_id: req.asset_id.clone(),
            monad_sale: false,
            relayed: false,
            gas_first: None,
            hood_gas: 0,
            everything: false,
        },
    );
    Ok(Json(
        json!({"quoteId":quote_id,"assetId":req.asset_id,"side":"sell",
        "pay":{"amount":markets::format_units(amount,decimals),"symbol":symbol,"value":money(value,&req.amount.currency,rate)},
        "receive":{"amount":markets::format_units(receive,6),"symbol":"USDC","value":money(receive,&req.amount.currency,rate)},
        "price":unit_price(receive,amount,decimals,&req.amount.currency,rate),
        "fee":money(value.saturating_sub(receive),&req.amount.currency,rate),"expiresAtUnixMs":expires}),
    ))
}

async fn ref_sell_quote(
    state: AppState,
    headers: HeaderMap,
    req: markets::QuoteRequest,
    user: app_balance::VerifiedWallets,
    coin: &str,
) -> Result<Json<Value>, ApiError> {
    if !near_account(coin) {
        return Err(bad("Invalid asset"));
    }
    let token = state
        .near
        .tokens()
        .await?
        .into_iter()
        .find(|t| t.blockchain == "near" && t.contract_address.as_deref() == Some("wrap.near"))
        .ok_or_else(|| venue("Cashout is unavailable"))?;
    let recipient = destination(&state, &headers, &token, &user).await?;
    let details = ref_assets(&state, coin)
        .await?
        .into_iter()
        .find(|a| a["token"] == coin && a["tradeable"] == true)
        .ok_or_else(|| bad("This token does not have enough liquidity to trade"))?;
    let symbol = details["symbol"]
        .as_str()
        .ok_or_else(|| venue("Token details unavailable"))?
        .to_owned();
    let name = details["name"].as_str().unwrap_or(&symbol).to_owned();
    let decimals = details["decimals"]
        .as_u64()
        .filter(|d| *d <= 24)
        .ok_or_else(|| venue("Token details unavailable"))? as u32;
    let icon_url = details["icon"]
        .as_str()
        .filter(|s| s.starts_with("https://"))
        .map(str::to_owned);
    let price = usd_micros(details["price"].as_str().unwrap_or("0"))?;
    let balance = bridge(&state, &headers, "/near/ref/balance", json!({"token":coin})).await?;
    if balance["userId"] != user.user_id || balance["address"] != recipient {
        return Err(venue("Holding wallet did not match"));
    }
    let held = balance["amount"]
        .as_str()
        .and_then(|s| s.parse::<u128>().ok())
        .ok_or_else(|| venue("Your holding is unavailable"))?;
    let rate = app_balance::fx_rate(&req.amount.currency).await?;
    let desired = markets::parse_micros(&req.amount.amount)?
        .checked_mul(1_000_000)
        .ok_or_else(|| bad("Amount too large"))?
        / rate;
    let amount = sell_units(held, desired, price, decimals, req.all)?;
    let value = amount
        .checked_mul(price)
        .ok_or_else(|| bad("Amount too large"))?
        / 10u128.pow(decimals);
    markets::check_sale_limits(value, &req.amount.currency, rate, req.all)?;
    let routed = bridge(
        &state,
        &headers,
        "/near/ref/quote",
        json!({"token":coin,"amount":amount.to_string(),"sell":true}),
    )
    .await?;
    if routed["userId"].as_str() != Some(&user.user_id)
        || routed["address"].as_str() != Some(&recipient)
    {
        return Err(venue("Sale wallet did not match"));
    }
    // NEAR for the fees: bought first when the wallet is short (see sale_gas); otherwise the proceeds
    // top the reserve up only by what it's missing, so repeat sales don't pile NEAR up. Execution keeps
    // the same (`keep`).
    let gas_first = sale_gas(&state, &recipient, near_ref_room(&state, &recipient).await?).await?;
    let keep = match gas_first {
        Some(_) => 0,
        None => NEAR_GAS_RESERVE.saturating_sub(near_native(&state, &recipient).await?),
    };
    let output = routed["amountOut"]
        .as_str()
        .and_then(|v| v.parse::<u128>().ok())
        .filter(|v| v * 99 / 100 > keep)
        .ok_or_else(|| bad("The sale is too small after network fees"))?;
    let min_sui = output
        .checked_mul(99)
        .ok_or_else(|| bad("Amount too large"))?
        / 100;
    // Price cashout conservatively; execution uses the actual net swap credit.
    let cashout = min_sui - keep;
    let (cash_asset, cash_wallet) = cash_target(&user)?;
    let deadline = deadline_utc(180);
    let units = cashout.to_string();
    let request = QuoteRequest::exact_input(
        &token.asset_id,
        cash_asset,
        &units,
        cash_wallet,
        &recipient,
        &deadline,
        true,
    );
    let q = state.near.client.quote(&request).await.map_err(|_| {
        bad("The cashout is below the available route minimum or unavailable. Try a larger amount.")
    })?;
    let receive: u128 = q.amount_out.parse().map_err(internal)?;
    let minimum = q
        .min_amount_out
        .as_deref()
        .unwrap_or(&q.amount_out)
        .parse()
        .map_err(internal)?;
    let quote_id = id("q");
    let expires = now() + 30_000;
    let from_solana = user.evm_wallet.is_none();
    let wallet = if from_solana {
        user.solana_wallet.clone()
    } else {
        user.evm_wallet.clone()
    }
    .ok_or_else(|| conflict("Your cash wallet is not ready"))?;
    state.near.quotes.lock().map_err(internal)?.insert(
        quote_id.clone(),
        StoredQuote {
            owner: user.user_id,
            wallet,
            recipient,
            asset: token,
            amount: cashout,
            minimum_out: minimum,
            currency: req.amount.currency.clone(),
            expires,
            then_swap: None,
            sell_sui: true,
            from_solana,
            network_fee: value.saturating_sub(receive),
            sale: Some(SuiSale {
                network: "near".into(),
                coin_type: coin.into(),
                symbol: symbol.clone(),
                name,
                decimals,
                icon_url,
                amount,
                minimum_sui: min_sui,
                keep: Some(keep),
            }),
            asset_id: req.asset_id.clone(),
            monad_sale: false,
            relayed: false,
            gas_first,
            hood_gas: 0,
            everything: false,
        },
    );
    Ok(Json(
        json!({"quoteId":quote_id,"assetId":req.asset_id,"side":"sell",
        "pay":{"amount":markets::format_units(amount,decimals),"symbol":symbol,"value":money(value,&req.amount.currency,rate)},
        "receive":{"amount":markets::format_units(receive,6),"symbol":"USDC","value":money(receive,&req.amount.currency,rate)},
        "price":unit_price(receive,amount,decimals,&req.amount.currency,rate),
        "fee":money(value.saturating_sub(receive),&req.amount.currency,rate),"expiresAtUnixMs":expires}),
    ))
}

// Called by the bridge, with this same user's identity. The confirmed intent is the sole source
// of the coin and bounds; consuming it in the database survives bridge restarts.
pub(super) async fn sale_permission(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let user = app_balance::verified_wallets(&state, &headers).await?;
    let mut intent = state
        .near
        .get_intent(&id)
        .await?
        .ok_or((StatusCode::NOT_FOUND, "Sale not found".into()))?;
    if intent.owner != user.user_id {
        return Err((StatusCode::FORBIDDEN, "Sale belongs to another user".into()));
    }
    let ref_buy = intent
        .then_swap
        .as_ref()
        .is_some_and(|s| s.network == "near")
        && !intent.sell_sui;
    let permitted_stage = if ref_buy {
        "sign"
    } else {
        intent.status.stage.as_str()
    }
    .to_string();
    if (!intent.sell_sui && !ref_buy)
        || !matches!(permitted_stage.as_str(), "validate" | "fund" | "sign")
        || intent.status.stage != permitted_stage
        || intent.status.state != "pending"
        || intent.expires <= now()
        || intent.sale_permission_used
    {
        return Err(conflict("Sale permission expired or used"));
    }
    let sale = if ref_buy {
        let swap = intent
            .then_swap
            .as_ref()
            .ok_or_else(|| bad("Swap unavailable"))?;
        SuiSale {
            network: "near".into(),
            coin_type: swap.coin_type.clone(),
            symbol: swap.symbol.clone(),
            name: swap.name.clone(),
            decimals: swap.decimals,
            icon_url: swap.icon_url.clone(),
            amount: swap.sui_in,
            minimum_sui: swap.expected_out * 99 / 100,
            keep: None,
        }
    } else {
        intent.sale.clone().ok_or_else(|| bad("Not a coin sale"))?
    };
    intent.sale_permission_used = true;
    if let Some(pg) = &state.near.postgres {
        let payload = serde_json::to_string(&intent).map_err(internal)?;
        let changed=pg.execute("UPDATE atlas_near_intents SET payload=$2 WHERE intent_id=$1 AND owner=$3 AND stage=$4 AND NOT COALESCE((payload::jsonb->>'sale_permission_used')::boolean,false)",
            &[&id,&payload,&user.user_id,&permitted_stage]).await.map_err(internal)?;
        if changed != 1 {
            return Err(conflict("Sale permission already used"));
        }
    } else {
        let mut intents = state.near.intents.lock().map_err(internal)?;
        let current = intents
            .get_mut(&id)
            .ok_or_else(|| conflict("Sale not found"))?;
        if current.sale_permission_used || current.status.stage != permitted_stage {
            return Err(conflict("Sale permission already used"));
        }
        current.sale_permission_used = true;
    }
    Ok(Json(
        json!({"userId":user.user_id,"address":if ref_buy {intent.ref_wallet} else {intent.sui_wallet},"quoteId":id,
        "network":sale.network,"side":if ref_buy {"buy"} else {"sell"},"coinType":sale.coin_type,"amount":sale.amount.to_string(),"minimumOut":sale.minimum_sui.to_string(),
        "expiresAtUnixMs":intent.expires}),
    ))
}

async fn sui_sell_quote(
    state: AppState,
    headers: HeaderMap,
    req: markets::QuoteRequest,
    user: app_balance::VerifiedWallets,
) -> Result<Json<Value>, ApiError> {
    let token = state
        .near
        .tokens()
        .await?
        .into_iter()
        .find(|t| {
            t.blockchain == "sui"
                && t.symbol == "SUI"
                && (req.asset_id == format!("near:{}", t.asset_id)
                    || req.asset_id == "near:sui:0x2::sui::SUI")
        })
        .ok_or((
            StatusCode::SERVICE_UNAVAILABLE,
            "Selling this asset is not ready yet".into(),
        ))?;
    let wallet = user
        .evm_wallet
        .as_deref()
        .filter(|w| is_evm(w))
        .ok_or_else(|| conflict("Your cash wallet is not ready"))?;
    let sui_wallet = destination(&state, &headers, &token, &user).await?;
    let price = token
        .price
        .as_ref()
        .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()))
        .filter(|p: &f64| p.is_finite() && *p > 0.0)
        .ok_or_else(|| venue("Asset price is temporarily unavailable"))?;
    let price_micros = (price * 1_000_000.0).round() as u128;
    if price_micros == 0 {
        return Err(venue("Asset price is temporarily unavailable"));
    }
    let rate = app_balance::fx_rate(&req.amount.currency).await?;
    let value_usdc = markets::parse_micros(&req.amount.amount)?
        .checked_mul(1_000_000)
        .ok_or_else(|| bad("amount too large"))?
        / rate;
    markets::check_sale_limits(value_usdc, &req.amount.currency, rate, req.all)?;
    let mut amount = value_usdc
        .checked_mul(1_000_000_000)
        .ok_or_else(|| bad("amount too large"))?
        / price_micros;
    if amount == 0 || amount > u64::MAX as u128 {
        return Err(bad("amount is outside the supported range"));
    }
    let balance = bridge(
        &state,
        &headers,
        "/sui/balance",
        json!({"coinType":"0x2::sui::SUI"}),
    )
    .await?;
    if balance["address"].as_str() != Some(&sui_wallet) {
        return Err(venue("Balance wallet did not match"));
    }
    let held = balance["result"]["totalBalance"]
        .as_str()
        .and_then(|raw| raw.parse::<u128>().ok())
        .ok_or_else(|| venue("Your balance is temporarily unavailable"))?;
    // No SUI is kept back. Max sells every SUI: the sale's one network fee comes out of it, so the quote
    // prices what's left after at most SUI_SALE_GAS, and the deposit is everything the actual fee leaves
    // (see StoredQuote::everything). A partial sale only needs the fee on top.
    if req.all {
        amount = held.saturating_sub(SUI_SALE_GAS);
    }
    if amount == 0 || held < amount.saturating_add(SUI_SALE_GAS) {
        return Err(markets::short_of_cash());
    }
    let deadline = deadline_utc(180);
    let units = amount.to_string();
    let request = QuoteRequest::exact_input(
        &token.asset_id,
        cash_target(&user)?.0,
        &units,
        cash_target(&user)?.1,
        &sui_wallet,
        &deadline,
        true,
    );
    let q = state.near.client.quote(&request).await.map_err(venue)?;
    if q.amount_in.parse::<u128>().ok() != Some(amount) {
        return Err(venue("The route changed the sell amount"));
    }
    let output: u128 = q.amount_out.parse().map_err(internal)?;
    let minimum: u128 = q
        .min_amount_out
        .as_deref()
        .unwrap_or(&q.amount_out)
        .parse()
        .map_err(internal)?;
    let quote_id = id("q");
    let expires = now() + 30_000;
    state.near.quotes.lock().map_err(internal)?.insert(
        quote_id.clone(),
        StoredQuote {
            owner: user.user_id,
            wallet: wallet.into(),
            recipient: sui_wallet,
            asset: token.clone(),
            amount,
            minimum_out: minimum,
            currency: req.amount.currency.clone(),
            expires,
            then_swap: None,
            sell_sui: true,
            sale: None,
            from_solana: false,
            network_fee: 0,
            asset_id: req.asset_id.clone(),
            monad_sale: false,
            relayed: false,
            gas_first: None,
            hood_gas: 0,
            everything: req.all,
        },
    );
    // Max pays everything held; what it receives is priced on what's left after at most the fee, and
    // the difference (the route's cut and that fee) is the Fee.
    let (paid, paid_value) = if req.all {
        (held, held.saturating_mul(price_micros) / 1_000_000_000)
    } else {
        (amount, value_usdc)
    };
    Ok(Json(json!({
        "quoteId":quote_id,"assetId":req.asset_id,"side":"sell",
        "pay":{"amount":markets::format_units(paid,9),"symbol":"SUI",
            "value":money(paid_value,&req.amount.currency,rate)},
        "receive":{"amount":markets::format_units(output,6),"symbol":"USDC",
            "value":money(output,&req.amount.currency,rate)},
        "price":unit_price(output,amount,9,&req.amount.currency,rate),
        "fee":money(paid_value.saturating_sub(output),&req.amount.currency,rate),"expiresAtUnixMs":expires
    })))
}
// Which cash pays a 1Click buy of `amount`: Base when it covers it (a plain USDC transfer; an empty
// gas tank fills itself first), else Solana (gas topped up gaslessly, but 1Click's one-off deposit
// address needs its USDC account opened, about 0.002 SOL of rent, shown as the network fee).
// Returns the paying wallet, whether it's Solana, the network fee (USD micros) and 1Click's asset.
// What `native` more of the coin 1Click delivers costs at the rate it quoted (`paid` USDC units for
// `got`), with 5% room for the price moving before the deposit lands; 0 when nothing is missing.
fn gas_cost(native: u128, paid: u128, got: u128) -> u128 {
    if native == 0 || got == 0 {
        return 0;
    }
    native
        .saturating_mul(paid)
        .div_ceil(got)
        .saturating_mul(105)
        .div_ceil(100)
}

// The ₦100 CoW top-up a Base deposit with an empty gas tank starts with (deposit_ready), in USDC
// units; 0 when the wallet pays its own gas or the cash comes from Solana.
// The cash a deposit turns into gas first when its wallet can't pay the fee: SOL on Solana, ETH on
// Base. Shown on the quote and counted in what it costs; kept in the wallet (and the balance).
async fn base_gas_topup(state: &AppState, wallet: &str, from_solana: bool) -> u128 {
    if from_solana {
        markets::sol_topup_cost(state, wallet).await
    } else if markets::wallet_pays_gas(state, wallet).await {
        0
    } else {
        markets::BASE_GAS_REFILL_USDC
    }
}

// SUI already in the user's Sui wallet (MIST), so a buy only tops up what its gas reserve is
// missing. None when the bridge can't say; the buy then keeps the whole reserve.
async fn sui_native(state: &AppState, headers: &HeaderMap, owner: &str) -> Option<u128> {
    let balance = bridge(state, headers, "/sui/balance", json!({}))
        .await
        .ok()?;
    if balance["address"].as_str() != Some(owner) {
        return None;
    }
    balance["result"]["totalBalance"].as_str()?.parse().ok()
}

// A buy quote: "pay" is everything that leaves the balance (the coin, its gas top-up and the network
// fee), and "fee" is everything in it that isn't the coin.
#[allow(clippy::too_many_arguments)]
fn buy_quote_json(
    quote_id: &str,
    req: &markets::QuoteRequest,
    coin: u128,
    gas: u128,
    network_fee: u128,
    (out, symbol, decimals, out_usd): (u128, &str, u32, u128),
    rate: u128,
    expires: u64,
) -> Value {
    let currency = &req.amount.currency;
    let total = coin + gas + network_fee;
    let mut quote = json!({"quoteId":quote_id,"assetId":req.asset_id,"side":"buy",
        "pay":{"amount":markets::format_units(total,6),"symbol":"USDC","value":money(total,currency,rate)},
        "receive":{"amount":markets::format_units(out,decimals),"symbol":symbol,
            "value":money(out_usd,currency,rate)},
        "price":unit_price(coin,out,decimals,currency,rate),
        "fee":money(gas + network_fee,currency,rate),"expiresAtUnixMs":expires});
    if gas > 0 {
        quote["gasTopup"] = money(gas, currency, rate);
    }
    quote
}

// Which of the user's two balances pays: Spendable (USDC in the Base wallet) for sending money out,
// Trading (USDC in the Solana wallet) for buying coins.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Pocket {
    Spendable,
    Trading,
}

async fn pay_from(
    state: &AppState,
    user: &app_balance::VerifiedWallets,
    amount: u128,
    currency: &str,
    rate: u128,
    pocket: Pocket,
) -> Result<(String, bool, u128, &'static str), ApiError> {
    let evm = user.evm_wallet.as_deref().filter(|w| is_evm(w));
    let base_cash = match evm {
        Some(w) => state
            .markets
            .base
            .balance_of(BASE_USDC, w)
            .await
            .unwrap_or(0),
        None => 0,
    };
    let solana = user.solana_wallet.as_deref().filter(|w| !w.is_empty());
    let solana_cash = match solana {
        Some(s) => markets::solana_cash(state, s).await,
        None => 0,
    };
    if pocket == Pocket::Spendable {
        // Base covers it and its gas is paid (own ETH, or USDC to spare for a CoW top-up).
        if let (Some(w), true) = (evm, base_cash >= amount) {
            if markets::wallet_pays_gas(state, w).await
                || markets::base_topup_fits(state, w, amount).await
            {
                return Ok((w.into(), false, 0, BASE_USDC_1CLICK));
            }
        }
        return Err(markets::not_enough_spendable(
            base_cash,
            solana_cash,
            currency,
            rate,
        ));
    }
    if let Some(s) = solana {
        // The SOL top-up the deposit buys first when the wallet can't pay its fee comes out of the
        // same cash, so it has to fit too.
        let topup = markets::sol_topup_cost(state, s).await;
        // From Solana, Relay brings the cash to 1Click's Base deposit address: about 2 cents, where
        // a deposit straight to 1Click's Solana address opens a new account there (~25 cents of rent,
        // checked 6 Oct). The direct deposit stays as the fallback when Relay doesn't answer.
        if let (Some(e), true) = (evm, solana_cash >= amount) {
            if let Ok(moved) = state.relay_link.solana_to_base(s, e, amount, 0).await {
                if solana_cash >= moved.amount_in_units.saturating_add(topup) {
                    // With room for Relay's price moving a hair before the confirmation, which
                    // charges the exact fee and never more than this.
                    let fee = markets::fee_room(moved.amount_in_units.saturating_sub(amount));
                    return Ok((s.into(), true, fee, BASE_USDC_1CLICK));
                }
            }
        }
        if solana_cash >= amount.saturating_add(topup)
            && markets::solana_can_send(state, s, amount).await
        {
            let fee = markets::account_rent_usd(state).await;
            return Ok((s.into(), true, fee, SOLANA_USDC_1CLICK));
        }
    }
    Err(markets::not_enough_trading(solana_cash, currency, rate))
}

// Where 1Click refunds a deposit, on the deposit's own chain: the wallet that pays it, or for Solana
// cash that Relay carries into a Base deposit address, the user's own Base wallet.
fn refund_to<'a>(user: &'a app_balance::VerifiedWallets, wallet: &'a str, origin: &str) -> &'a str {
    match user.evm_wallet.as_deref() {
        Some(evm) if origin == BASE_USDC_1CLICK && is_solana(wallet) => evm,
        _ => wallet,
    }
}

// A Solana address (base58, 32 bytes).
fn is_solana(address: &str) -> bool {
    (32..=44).contains(&address.len())
        && address
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() && !b"0OIl".contains(&b))
}

pub(super) async fn quote(
    state: AppState,
    headers: HeaderMap,
    req: markets::QuoteRequest,
) -> Result<Json<Value>, ApiError> {
    markets::checked_currency(&req.amount.currency)?;
    let user = app_balance::verified_wallets(&state, &headers).await?;
    if let Some(token) = req.asset_id.strip_prefix("near:ref:").map(str::to_owned) {
        if req.side == "buy" {
            return ref_buy_quote(state, headers, req, user, &token).await;
        }
        return ref_sell_quote(state, headers, req, user, &token).await;
    }
    if req.side == "sell" {
        if let Some(coin) = req.asset_id.strip_prefix("near:sui:") {
            if coin != "0x2::sui::SUI" {
                let coin = coin.to_owned();
                return sui_coin_sell_quote(state, headers, req, user, &coin).await;
            }
            return sui_sell_quote(state, headers, req, user).await;
        }
        let token = token_by_id(
            &state,
            req.asset_id.strip_prefix("near:").unwrap_or_default(),
        )
        .await?
        .ok_or((StatusCode::NOT_FOUND, "1Click asset not found".into()))?;
        return match (token.blockchain.as_str(), sell_route(&token.blockchain)) {
            ("near", Some(_)) => near_coin_sell_quote(state, headers, req, user, token).await,
            ("monad", Some(_)) => monad_sell_quote(state, req, user, token).await,
            ("hood", Some(_)) => hood_sell_quote(state, req, user, token).await,
            ("sui", Some(_)) => sui_sell_quote(state, headers, req, user).await,
            _ => Err(bad("Atlas can't sell this coin")),
        };
    }
    if req.side != "buy" {
        return Err(bad("unsupported trade side"));
    }
    if let Some(coin) = req.asset_id.strip_prefix("near:sui:").map(str::to_owned) {
        return sui_quote(state, headers, req, user, &coin).await;
    }
    let token = token_by_id(
        &state,
        req.asset_id.strip_prefix("near:").unwrap_or_default(),
    )
    .await?
    .ok_or((StatusCode::NOT_FOUND, "1Click asset not found".into()))?;
    if token.blockchain == "monad" {
        return mon_buy_quote(state, req, user, token).await;
    }
    if token.blockchain == "hood" {
        return hood_buy_quote(state, req, user, token).await;
    }
    let destination = destination(&state, &headers, &token, &user).await?;
    let rate = app_balance::fx_rate(&req.amount.currency).await?;
    let micros = markets::parse_micros(&req.amount.amount)?;
    let amount = micros
        .checked_mul(1_000_000)
        .ok_or_else(|| bad("amount too large"))?
        / rate;
    markets::check_limits(amount, &req.amount.currency, rate)?;
    // A NEAR coin goes in through NEAR and Ref when 1Click's market makers don't take it, or when the
    // wallet has no NEAR yet: that route buys the NEAR its later sale needs (0.05, kept in the
    // balance). Otherwise straight through 1Click; nobody is ever asked to buy NEAR themselves.
    if let Some(contract) = token
        .contract_address
        .clone()
        .filter(|c| token.blockchain == "near" && c != WRAP_NEAR && near_account(c))
    {
        let direct_known_dead = near_routes(&state)
            .get(&token.asset_id)
            .is_some_and(|r| !r.direct_buy);
        if direct_known_dead || near_native(&state, &destination).await? < NEAR_GAS_RESERVE {
            match ref_buy_quote(
                state.clone(),
                headers.clone(),
                req.clone(),
                user.clone(),
                &contract,
            )
            .await
            {
                Ok(quoted) => return Ok(quoted),
                Err((_, reason)) => eprintln!("{}: no Ref route ({reason})", token.symbol),
            }
        }
    }
    // Atlas won't buy a coin it can't sell back to cash.
    if !sellable(&state, &headers, &user, &token, amount).await {
        return Err(conflict(&format!(
            "Atlas can't sell {} back to cash right now, so it won't buy it. Try again later.",
            token.symbol
        )));
    }
    let (wallet, from_solana, network_fee, origin) = pay_from(
        &state,
        &user,
        amount,
        &req.amount.currency,
        rate,
        Pocket::Trading,
    )
    .await?;
    let deadline = deadline_utc(180);
    let units = amount.to_string();
    let request = QuoteRequest::exact_input(
        origin,
        &token.asset_id,
        &units,
        &destination,
        refund_to(&user, &wallet, origin),
        &deadline,
        true,
    );
    let q = state.near.client.quote(&request).await.map_err(venue)?;
    let input: u128 = q.amount_in.parse().map_err(internal)?;
    let output: u128 = q.amount_out.parse().map_err(internal)?;
    let output_usd = usd_micros(&q.amount_out_usd)?;
    let minimum: u128 = q
        .min_amount_out
        .as_deref()
        .unwrap_or(&q.amount_out)
        .parse()
        .map_err(internal)?;
    if input != amount {
        return Err(venue("1Click changed the exact input amount"));
    }
    let base_gas = base_gas_topup(&state, &wallet, from_solana).await;
    let quote_id = id("q");
    let expires = now() + 30_000;
    state.near.quotes.lock().map_err(internal)?.insert(
        quote_id.clone(),
        StoredQuote {
            owner: user.user_id,
            wallet,
            recipient: destination,
            asset: token.clone(),
            amount,
            minimum_out: minimum,
            currency: req.amount.currency.clone(),
            expires,
            then_swap: None,
            sell_sui: false,
            sale: None,
            from_solana,
            network_fee,
            asset_id: req.asset_id.clone(),
            monad_sale: false,
            relayed: from_solana && origin == BASE_USDC_1CLICK,
            gas_first: None,
            hood_gas: 0,
            everything: false,
        },
    );
    Ok(Json(buy_quote_json(
        &quote_id,
        &req,
        input,
        base_gas,
        network_fee,
        (output, &token.symbol, token.decimals, output_usd),
        rate,
        expires,
    )))
}
// A MON sale's plan: one deposit to Relay's depository on Monad, for the phone to send. The wallet's
// nonce is noted: once it moves on, the plan may have gone out.
async fn execute_monad_sale(
    state: &AppState,
    user: &app_balance::VerifiedWallets,
    stored: StoredQuote,
) -> Result<Json<Value>, ApiError> {
    let token = stored.asset.clone();
    let held = state.near.monad_balance(&token, &stored.wallet).await?;
    if held < stored.amount.saturating_add(MONAD_SALE_GAS) {
        return Err(conflict(&format!(
            "You no longer hold that much {}.",
            token.symbol
        )));
    }
    let swap = mon_cash_quote(state, user, &stored.wallet, stored.amount).await?;
    if swap.minimum_out_units < stored.minimum_out.saturating_mul(99) / 100 {
        return Err(conflict("route price changed; request a fresh quote"));
    }
    let MonadPay::Monad { to, data, value } = swap.pay else {
        return Err(venue("Relay returned an unsupported deposit"));
    };
    let nonce = state.near.monad_nonce(&stored.wallet).await?;
    let intent_id = id("intent");
    let expires = now() + 120_000;
    state
        .near
        .insert_intent(
            &intent_id,
            StoredIntent {
                owner: user.user_id.clone(),
                wallet: stored.wallet.clone(),
                expected_to: to.clone(),
                expected_data: data.clone(),
                deposit_address: to.clone(),
                deposit_memo: None,
                asset: Some(token.clone()),
                expires,
                status: markets::IntentStatus {
                    intent_id: intent_id.clone(),
                    stage: "validate".into(),
                    state: "pending".into(),
                    tx_ids: Vec::new(),
                    error: None,
                },
                then_swap: None,
                sell_sui: false,
                amount: stored.amount,
                minimum_out: swap.minimum_out_units,
                sui_wallet: None,
                from_solana: false,
                gas_request_id: None,
                gas_topup: false,
                gas_order: None,
                topup: None,
                sale: None,
                sale_permission_used: false,
                ref_wallet: None,
                asset_id: stored.asset_id.clone(),
                origin_chain: "monad".into(),
                expected_value: format!("0x{value:x}"),
                handed_nonce: Some(nonce),
                device: None,
                then_sell: None,
                gas_bought: 0,
                refund: None,
                everything: false,
                unsure_since: None,
                withdraw: None,
                relay: Some(RelayLeg {
                    request_id: swap.request_id,
                    typed_data: None,
                    api: String::new(),
                    expected_out: swap.expected_out_units,
                    currency: String::new(),
                }),
            },
        )
        .await?;
    let rate = app_balance::fx_rate(&stored.currency).await?;
    let mut summary = vec![
        json!({"label":"You sell","value":format!("{} {}",markets::format_units(stored.amount,token.decimals),token.symbol)}),
        json!({"label":"You receive (at least)","value":markets::say_money(swap.minimum_out_units,&stored.currency,rate)}),
    ];
    if stored.network_fee > 0 {
        summary.push(json!({"label":"Fee","value":markets::say_money(stored.network_fee,&stored.currency,rate)}));
    }
    Ok(Json(
        json!({"intentId":intent_id,"kind":"sell","summary":summary,
        "transactions":[{"chain":"monad","chainId":MONAD_CHAIN_ID,"to":to,"data":data,"value":value.to_string()}],
        "expiresAtUnixMs":expires}),
    ))
}
const MONAD_CHAIN_ID: u64 = 143;
// A MON buy's plan: from Solana, [gas top-up?, Relay deposit] that the engine lands; from Base, the
// one authorization the phone signs, which the engine checks and hands to Relay.
async fn execute_mon_buy(
    state: &AppState,
    user: &app_balance::VerifiedWallets,
    stored: StoredQuote,
) -> Result<Json<Value>, ApiError> {
    let unavailable = |_| venue("Couldn't price MON right now; nothing was spent. Try again.");
    let swap = if stored.from_solana {
        state
            .relay_link
            .solana_to_mon(&stored.wallet, &stored.recipient, stored.amount)
            .await
    } else {
        state
            .relay_link
            .base_to_mon(&stored.recipient, stored.amount)
            .await
    }
    .map_err(unavailable)?;
    if swap.minimum_out_units < stored.minimum_out.saturating_mul(99) / 100 {
        return Err(conflict("route price changed; request a fresh quote"));
    }
    let balance = if stored.from_solana {
        markets::solana_cash(state, &stored.wallet).await
    } else {
        state
            .markets
            .base
            .balance_of(BASE_USDC, &stored.wallet)
            .await
            .map_err(venue)?
    };
    if balance < stored.amount {
        return Err(markets::short_of_cash());
    }
    let mut transactions = Vec::new();
    let mut gas_request_id = None;
    let mut gas_usdc: u128 = 0;
    // The Solana deposit planned (empty for a Base authorization), bound when it's signed.
    let mut planned_deposit = String::new();
    let (typed_data, api) = match &swap.pay {
        MonadPay::Solana {
            instructions,
            lookup_tables,
        } => {
            let deposit = state
                .solana_mainnet
                .v0_transaction(&stored.wallet, instructions, lookup_tables)
                .await
                .map_err(venue)?;
            // A Solana wallet with no SOL pays the transaction fee from a gasless top-up first.
            // Without one the deposit can't land, so nothing is signed.
            match markets::gas_topup_priced(state, &stored.wallet, stored.amount).await {
                Some((gas_id, gas_tx, usdc)) => {
                    transactions
                        .push(json!({"chain":"solana","transaction":gas_tx,"submit":"engine"}));
                    gas_request_id = Some(gas_id);
                    gas_usdc = usdc;
                }
                None if markets::sol_topup_cost(state, &stored.wallet).await > 0 => {
                    return Err(conflict(markets::GAS_NOT_READY));
                }
                None => {}
            }
            transactions.push(json!({"chain":"solana","transaction":deposit,"submit":"engine"}));
            planned_deposit = deposit;
            (None, String::new())
        }
        MonadPay::Base { typed_data, api } => {
            transactions.push(gasless::step(typed_data, "base"));
            (Some(typed_data.clone()), api.clone())
        }
        MonadPay::Monad { .. } => return Err(venue("Relay returned an unsupported payment")),
    };
    let intent_id = id("intent");
    let expires = now() + 120_000;
    let token = stored.asset.clone();
    state
        .near
        .insert_intent(
            &intent_id,
            StoredIntent {
                owner: user.user_id.clone(),
                wallet: stored.wallet.clone(),
                expected_to: String::new(),
                expected_data: planned_deposit,
                deposit_address: String::new(),
                deposit_memo: None,
                asset: Some(token.clone()),
                expires,
                status: markets::IntentStatus {
                    intent_id: intent_id.clone(),
                    stage: "validate".into(),
                    state: "pending".into(),
                    tx_ids: Vec::new(),
                    error: None,
                },
                then_swap: None,
                sell_sui: false,
                amount: stored.amount,
                minimum_out: swap.minimum_out_units,
                sui_wallet: None,
                from_solana: stored.from_solana,
                gas_request_id,
                gas_topup: false,
                gas_order: None,
                topup: None,
                sale: None,
                sale_permission_used: false,
                ref_wallet: Some(stored.recipient.clone()),
                asset_id: stored.asset_id.clone(),
                origin_chain: String::new(),
                expected_value: String::new(),
                handed_nonce: None,
                device: None,
                then_sell: None,
                gas_bought: 0,
                refund: None,
                everything: false,
                unsure_since: None,
                withdraw: None,
                relay: Some(RelayLeg {
                    request_id: swap.request_id,
                    typed_data,
                    api,
                    expected_out: swap.expected_out_units,
                    currency: String::new(),
                }),
            },
        )
        .await?;
    let rate = app_balance::fx_rate(&stored.currency).await?;
    let mut summary = vec![
        json!({"label":"You pay","value":markets::say_money(stored.amount + gas_usdc,&stored.currency,rate)}),
        json!({"label":"You get (about)","value":format!("{} {}",
            markets::format_units(swap.expected_out_units,token.decimals),token.symbol)}),
        json!({"label":"Lands on","value":"Monad"}),
    ];
    if stored.network_fee > 0 {
        summary.push(json!({"label":"Fee","value":markets::say_money(stored.network_fee,&stored.currency,rate)}));
    }
    if gas_usdc > 0 {
        summary.push(json!({"label":"Gas top-up (one time)","value":markets::say_money(gas_usdc,&stored.currency,rate)}));
    }
    Ok(Json(
        json!({"intentId":intent_id,"kind":"buy","summary":summary,
        "transactions":transactions,"expiresAtUnixMs":expires}),
    ))
}
// A Robinhood Chain buy's plan, as with MON: from Solana, [gas top-up?, Relay deposit] that the
// engine lands; from Base, the one authorization the phone signs, which the engine checks and hands
// to Relay. The coin (and any ETH for its gas) lands in the user's own wallet there.
async fn execute_hood_buy(
    state: &AppState,
    user: &app_balance::VerifiedWallets,
    stored: StoredQuote,
) -> Result<Json<Value>, ApiError> {
    let unavailable =
        |_| venue("Couldn't price this coin right now; nothing was spent. Try again.");
    let contract = stored
        .asset
        .contract_address
        .clone()
        .filter(|c| is_evm(c))
        .ok_or_else(|| bad("Atlas can't buy this coin"))?;
    let swap = if stored.from_solana {
        state
            .relay_link
            .solana_to_hood(
                &stored.wallet,
                &stored.recipient,
                &contract,
                stored.amount,
                stored.hood_gas,
            )
            .await
    } else {
        state
            .relay_link
            .base_to_hood(&stored.recipient, &contract, stored.amount, stored.hood_gas)
            .await
    }
    .map_err(unavailable)?;
    if swap.minimum_out_units < stored.minimum_out {
        return Err(conflict("route price changed; request a fresh quote"));
    }
    let balance = if stored.from_solana {
        markets::solana_cash(state, &stored.wallet).await
    } else {
        state
            .markets
            .base
            .balance_of(BASE_USDC, &stored.wallet)
            .await
            .map_err(venue)?
    };
    if balance < stored.amount {
        return Err(markets::short_of_cash());
    }
    let mut transactions = Vec::new();
    let mut gas_request_id = None;
    let mut sol_gas: u128 = 0;
    // The Solana deposit planned, bound when it's signed (empty for a Base authorization).
    let mut planned_deposit = String::new();
    let (typed_data, api) = match &swap.pay {
        HoodPay::Solana {
            instructions,
            lookup_tables,
        } => {
            let deposit = state
                .solana_mainnet
                .v0_transaction(&stored.wallet, instructions, lookup_tables)
                .await
                .map_err(venue)?;
            // A Solana wallet with no SOL pays the transaction fee from a gasless top-up first.
            // Without one the deposit can't land, so nothing is signed.
            match markets::gas_topup_priced(state, &stored.wallet, stored.amount).await {
                Some((gas_id, gas_tx, usdc)) => {
                    transactions
                        .push(json!({"chain":"solana","transaction":gas_tx,"submit":"engine"}));
                    gas_request_id = Some(gas_id);
                    sol_gas = usdc;
                }
                None if markets::sol_topup_cost(state, &stored.wallet).await > 0 => {
                    return Err(conflict(markets::GAS_NOT_READY));
                }
                None => {}
            }
            transactions.push(json!({"chain":"solana","transaction":deposit,"submit":"engine"}));
            planned_deposit = deposit;
            (None, String::new())
        }
        HoodPay::Base { typed_data, api } => {
            transactions.push(gasless::step(typed_data, "base"));
            (Some(typed_data.clone()), api.clone())
        }
        HoodPay::Robinhood { .. } => return Err(venue("Relay returned an unsupported payment")),
    };
    let intent_id = id("intent");
    let expires = now() + 120_000;
    let token = stored.asset.clone();
    state
        .near
        .insert_intent(
            &intent_id,
            StoredIntent {
                owner: user.user_id.clone(),
                wallet: stored.wallet.clone(),
                expected_to: String::new(),
                expected_data: planned_deposit,
                deposit_address: String::new(),
                deposit_memo: None,
                asset: Some(token.clone()),
                expires,
                status: markets::IntentStatus {
                    intent_id: intent_id.clone(),
                    stage: "validate".into(),
                    state: "pending".into(),
                    tx_ids: Vec::new(),
                    error: None,
                },
                then_swap: None,
                sell_sui: false,
                amount: stored.amount,
                minimum_out: swap.minimum_out_units,
                sui_wallet: None,
                from_solana: stored.from_solana,
                gas_request_id,
                gas_topup: false,
                gas_order: None,
                topup: None,
                sale: None,
                sale_permission_used: false,
                ref_wallet: Some(stored.recipient.clone()),
                asset_id: stored.asset_id.clone(),
                origin_chain: String::new(),
                expected_value: String::new(),
                handed_nonce: None,
                device: None,
                then_sell: None,
                gas_bought: 0,
                refund: None,
                everything: false,
                unsure_since: None,
                withdraw: None,
                relay: Some(RelayLeg {
                    request_id: swap.request_id,
                    typed_data,
                    api,
                    expected_out: swap.expected_out_units,
                    currency: stored.currency.clone(),
                }),
            },
        )
        .await?;
    let rate = app_balance::fx_rate(&stored.currency).await?;
    let mut summary = vec![
        json!({"label":"You pay","value":markets::say_money(stored.amount + sol_gas,&stored.currency,rate)}),
        json!({"label":"You get (about)","value":format!("{} {}",
            markets::format_units(swap.expected_out_units,token.decimals),token.symbol)}),
        json!({"label":"Lands on","value":"Robinhood Chain"}),
    ];
    if stored.hood_gas + sol_gas > 0 {
        summary.push(json!({"label":"Gas top-up (one time)","value":markets::say_money(stored.hood_gas + sol_gas,&stored.currency,rate)}));
    }
    if stored.network_fee > 0 {
        summary.push(json!({"label":"Fee","value":markets::say_money(stored.network_fee,&stored.currency,rate)}));
    }
    Ok(Json(
        json!({"intentId":intent_id,"kind":"buy","summary":summary,
        "transactions":transactions,"expiresAtUnixMs":expires}),
    ))
}
// A Robinhood Chain sale's plan: what the phone sends from its wallet there (an exact approval of
// Relay's router when it needs one, then the router's deposit), as with a Monad sale. The wallet's
// nonce is kept, so a plan nobody reports can still be told apart from one that went out.
async fn execute_hood_sale(
    state: &AppState,
    user: &app_balance::VerifiedWallets,
    stored: StoredQuote,
) -> Result<Json<Value>, ApiError> {
    let token = stored.asset.clone();
    let contract = token
        .contract_address
        .clone()
        .filter(|c| is_evm(c))
        .ok_or_else(|| bad("Atlas can't sell this coin"))?;
    let held = state
        .near
        .evm_balance(EvmChain::Robinhood, &token, &stored.wallet)
        .await?;
    if held < stored.amount {
        return Err(conflict(&format!(
            "You no longer hold that much {}.",
            token.symbol
        )));
    }
    if state.near.hood_eth(&stored.wallet).await? < HOOD_SALE_GAS_WEI {
        return Err(conflict(
            "Selling needs a little ETH on Robinhood Chain for the network fee (about 0.00001 ETH).",
        ));
    }
    let swap = hood_cash_quote(state, user, &stored.wallet, &contract, stored.amount).await?;
    if swap.minimum_out_units < stored.minimum_out {
        return Err(conflict("route price changed; request a fresh quote"));
    }
    let HoodPay::Robinhood { transactions } = swap.pay else {
        return Err(venue("Relay returned an unsupported deposit"));
    };
    // The deposit is the plan's last transaction; it's the one whose landing is checked.
    let deposit = transactions
        .last()
        .ok_or_else(|| venue("Relay returned no deposit"))?;
    let to = deposit["to"].as_str().unwrap_or_default().to_owned();
    let data = deposit["data"].as_str().unwrap_or_default().to_owned();
    let nonce = state
        .near
        .evm_nonce(EvmChain::Robinhood, &stored.wallet)
        .await?;
    let intent_id = id("intent");
    let expires = now() + 120_000;
    state
        .near
        .insert_intent(
            &intent_id,
            StoredIntent {
                owner: user.user_id.clone(),
                wallet: stored.wallet.clone(),
                expected_to: to.clone(),
                expected_data: data,
                deposit_address: to,
                deposit_memo: None,
                asset: Some(token.clone()),
                expires,
                status: markets::IntentStatus {
                    intent_id: intent_id.clone(),
                    stage: "validate".into(),
                    state: "pending".into(),
                    tx_ids: Vec::new(),
                    error: None,
                },
                then_swap: None,
                sell_sui: false,
                amount: stored.amount,
                minimum_out: swap.minimum_out_units,
                sui_wallet: None,
                from_solana: false,
                gas_request_id: None,
                gas_topup: false,
                gas_order: None,
                topup: None,
                sale: None,
                sale_permission_used: false,
                ref_wallet: None,
                asset_id: stored.asset_id.clone(),
                origin_chain: "robinhood".into(),
                expected_value: "0x0".into(),
                handed_nonce: Some(nonce),
                device: None,
                then_sell: None,
                gas_bought: 0,
                refund: None,
                everything: false,
                unsure_since: None,
                withdraw: None,
                relay: Some(RelayLeg {
                    request_id: swap.request_id,
                    typed_data: None,
                    api: String::new(),
                    expected_out: swap.expected_out_units,
                    currency: stored.currency.clone(),
                }),
            },
        )
        .await?;
    let rate = app_balance::fx_rate(&stored.currency).await?;
    let mut summary = vec![
        json!({"label":"You sell","value":format!("{} {}",markets::format_units(stored.amount,token.decimals),token.symbol)}),
        json!({"label":"You receive (at least)","value":markets::say_money(swap.minimum_out_units,&stored.currency,rate)}),
    ];
    if stored.network_fee > 0 {
        summary.push(json!({"label":"Fee","value":markets::say_money(stored.network_fee,&stored.currency,rate)}));
    }
    Ok(Json(
        json!({"intentId":intent_id,"kind":"sell","summary":summary,
        "transactions":transactions,"expiresAtUnixMs":expires}),
    ))
}
// A filled trade goes into the trade book, so positions and P&L follow it. Keeping it never fails
// the trade the user already made.
async fn record_fill(
    state: &AppState,
    intent_id: &str,
    intent: &StoredIntent,
    side: &str,
    token_units: u128,
    usdc_units: u128,
    tx_id: Option<String>,
) {
    if intent.asset_id.is_empty() || token_units == 0 {
        return;
    }
    let trade = positions::Trade {
        intent_id: intent_id.into(),
        user_id: intent.owner.clone(),
        asset_id: intent.asset_id.clone(),
        side: side.into(),
        token_units,
        usdc_units,
        tx_id,
        filled_at_ms: now(),
    };
    if let Err(error) = state.trades.record(&trade).await {
        eprintln!("trade {intent_id} not kept: {}", error.1);
    }
}
async fn execute_sui_sell(
    state: &AppState,
    headers: &HeaderMap,
    user: &app_balance::VerifiedWallets,
    quote: StoredQuote,
) -> Result<Json<Value>, ApiError> {
    if let Some(usdc) = quote.gas_first {
        return execute_sale_after_gas(state, user, quote, usdc).await;
    }
    let intent_id = id("intent");
    let expires = now() + 120_000;
    let rate = app_balance::fx_rate(&quote.currency).await?;
    let sell_label = quote
        .sale
        .as_ref()
        .map(|sale| {
            format!(
                "{} {}",
                markets::format_units(sale.amount, sale.decimals),
                sale.symbol
            )
        })
        .unwrap_or_else(|| format!("{} SUI", markets::format_units(quote.amount, 9)));
    let status = markets::IntentStatus {
        intent_id: intent_id.clone(),
        stage: "validate".into(),
        state: "pending".into(),
        tx_ids: Vec::new(),
        error: None,
    };
    state
        .near
        .insert_intent(
            &intent_id,
            StoredIntent {
                owner: user.user_id.clone(),
                wallet: quote.wallet,
                expected_to: String::new(),
                expected_data: String::new(),
                deposit_address: String::new(),
                deposit_memo: None,
                asset: Some(quote.asset),
                expires,
                status,
                then_swap: None,
                sell_sui: true,
                sale: quote.sale,
                amount: quote.amount,
                minimum_out: quote.minimum_out,
                sui_wallet: Some(quote.recipient),
                from_solana: false,
                gas_request_id: None,
                gas_topup: false,
                gas_order: None,
                topup: None,
                sale_permission_used: false,
                ref_wallet: None,
                asset_id: quote.asset_id.clone(),
                origin_chain: String::new(),
                expected_value: String::new(),
                handed_nonce: None,
                device: None,
                withdraw: None,
                relay: None,
                then_sell: None,
                gas_bought: 0,
                refund: None,
                everything: quote.everything,
                unsure_since: None,
            },
        )
        .await?;
    let mut current = state
        .near
        .get_intent(&intent_id)
        .await?
        .ok_or_else(|| conflict("Sale unavailable"))?;
    prepare_sell_step(state, headers, &intent_id, &mut current).await?;
    let transactions = current
        .device
        .as_ref()
        .map(|d| d.transactions.clone())
        .unwrap_or_default();
    state.near.save_intent(&intent_id, current).await?;
    Ok(Json(json!({"intentId":intent_id,"kind":"sell",
        "summary":[
            {"label":"You sell","value":sell_label},
            {"label":"You receive (at least)","value":markets::say_money(quote.minimum_out,&quote.currency,rate)}
        ],
        "transactions":transactions,"expiresAtUnixMs":expires
    })))
}
// A NEAR sale from a wallet short of NEAR for its fees: the plan first swaps `usdc` of the user's cash
// into NEAR (1Click, to the NEAR wallet: a Base transfer, or Relay from Solana); once it has landed
// the same intent becomes the sale (see become_sale), which the app signs under this confirmation
// (/next). The confirmation shows the sale; gas isn't something anyone is asked about.
async fn execute_sale_after_gas(
    state: &AppState,
    user: &app_balance::VerifiedWallets,
    quote: StoredQuote,
    usdc: u128,
) -> Result<Json<Value>, ApiError> {
    let unavailable = || venue("Selling is unavailable for a moment. Try again shortly.");
    let near = state
        .near
        .tokens()
        .await?
        .into_iter()
        .find(|t| t.blockchain == "near" && t.contract_address.as_deref() == Some(WRAP_NEAR))
        .ok_or_else(unavailable)?;
    let rate = app_balance::fx_rate(&quote.currency).await?;
    let (wallet, from_solana, _, origin) =
        pay_from(state, user, usdc, &quote.currency, rate, Pocket::Trading).await?;
    let relayed = from_solana && origin == BASE_USDC_1CLICK;
    let gas_topup = deposit_ready(state, &wallet, from_solana, usdc, &quote.currency).await?;
    let deadline = deadline_utc(if gas_topup { 20 * 60 } else { 240 });
    let units = usdc.to_string();
    let request = QuoteRequest::exact_input(
        origin,
        &near.asset_id,
        &units,
        &quote.recipient,
        refund_to(user, &wallet, origin),
        &deadline,
        false,
    );
    let fresh = state.near.client.quote(&request).await.map_err(venue)?;
    let deposit = fresh.deposit_address.clone().ok_or_else(unavailable)?;
    let minimum: u128 = fresh
        .min_amount_out
        .as_deref()
        .unwrap_or(&fresh.amount_out)
        .parse()
        .map_err(internal)?;
    let DepositSteps {
        expected_to,
        expected_data,
        transactions,
        gas_request_id,
        topup,
        sol_topup: _,
        relay_fee: _,
    } = deposit_steps(
        state,
        &wallet,
        from_solana,
        relayed,
        gas_topup,
        &deposit,
        fresh.deposit_memo.as_deref(),
        usdc,
    )
    .await?;
    let intent_id = id("intent");
    let expires = now() + 120_000;
    let sell_label = quote
        .sale
        .as_ref()
        .map(|sale| {
            format!(
                "{} {}",
                markets::format_units(sale.amount, sale.decimals),
                sale.symbol
            )
        })
        .unwrap_or_default();
    let receive = markets::say_money(quote.minimum_out, &quote.currency, rate);
    state
        .near
        .insert_intent(
            &intent_id,
            StoredIntent {
                owner: user.user_id.clone(),
                wallet,
                expected_to,
                expected_data,
                deposit_address: deposit,
                deposit_memo: fresh.deposit_memo,
                asset: Some(near),
                expires,
                status: markets::IntentStatus {
                    intent_id: intent_id.clone(),
                    stage: "validate".into(),
                    state: "pending".into(),
                    tx_ids: Vec::new(),
                    error: None,
                },
                then_swap: None,
                sell_sui: false,
                sale: None,
                amount: usdc,
                minimum_out: minimum,
                sui_wallet: None,
                from_solana,
                gas_request_id,
                gas_topup,
                gas_order: None,
                topup,
                sale_permission_used: false,
                ref_wallet: None,
                asset_id: quote.asset_id.clone(),
                origin_chain: String::new(),
                expected_value: String::new(),
                handed_nonce: None,
                device: None,
                withdraw: None,
                relay: None,
                then_sell: Some(PendingSale {
                    wallet: quote.wallet,
                    near_wallet: quote.recipient,
                    asset: quote.asset,
                    asset_id: quote.asset_id,
                    amount: quote.amount,
                    minimum_out: quote.minimum_out,
                    sale: quote.sale,
                }),
                gas_bought: 0,
                refund: None,
                everything: false,
                unsure_since: None,
            },
        )
        .await?;
    Ok(Json(json!({"intentId":intent_id,"kind":"sell",
        "summary":[
            {"label":"You sell","value":sell_label},
            {"label":"You receive (at least)","value":receive}
        ],
        "transactions":transactions,"expiresAtUnixMs":expires
    })))
}

// The NEAR for a sale's fees has landed: the intent becomes that sale, waiting for the app to sign it
// (/next prepares it, /signed commits it), as a Ref sale's cashout does. Its transaction ids start
// empty, which is how a Ref sale knows its swap comes first.
fn become_sale(current: &mut StoredIntent, sale: PendingSale) {
    current.then_sell = None;
    current.gas_bought = current.amount;
    current.sell_sui = true;
    current.wallet = sale.wallet;
    current.sui_wallet = Some(sale.near_wallet);
    current.asset = Some(sale.asset);
    current.asset_id = sale.asset_id;
    current.amount = sale.amount;
    current.minimum_out = sale.minimum_out;
    current.sale = sale.sale;
    current.deposit_address = String::new();
    current.deposit_memo = None;
    current.expected_to = String::new();
    current.expected_data = String::new();
    current.from_solana = false;
    current.gas_request_id = None;
    current.gas_topup = false;
    current.gas_order = None;
    current.topup = None;
    current.sale_permission_used = false;
    current.device = None;
    current.ref_wallet = None;
    current.expires = now() + 180_000;
    current.status.stage = "sign".into();
    current.status.state = "pending".into();
    current.status.tx_ids.clear();
    current.status.error = None;
}

// Before a deposit to 1Click: the cash is still there, and Base can pay its gas. True when an empty
// Base tank tops itself up first (a gasless CoW order), which gives the deposit more time.
async fn deposit_ready(
    state: &AppState,
    wallet: &str,
    from_solana: bool,
    amount: u128,
    currency: &str,
) -> Result<bool, ApiError> {
    let balance = if from_solana {
        markets::solana_cash(state, wallet).await
    } else {
        state
            .markets
            .base
            .balance_of(BASE_USDC, wallet)
            .await
            .map_err(venue)?
    };
    // Short in the balance that pays (Trading for Solana cash, Spendable for Base): it says which.
    let short = |held: u128| async move {
        let rate = app_balance::fx_rate(currency).await?;
        Ok::<ApiError, ApiError>(if from_solana {
            markets::not_enough_trading(held, currency, rate)
        } else {
            markets::not_enough_spendable(held, 0, currency, rate)
        })
    };
    if balance < amount {
        return Err(short(balance).await?);
    }
    let gas_topup = !from_solana && markets::base_topup_fits(state, wallet, amount).await;
    if !from_solana && !gas_topup && !markets::wallet_pays_gas(state, wallet).await {
        return Err(short(balance).await?);
    }
    Ok(gas_topup)
}

struct DepositSteps {
    expected_to: String,
    expected_data: String,
    transactions: Vec<Value>,
    gas_request_id: Option<String>,
    topup: Option<markets::BaseTopup>,
    // Cash a Solana deposit turns into SOL first for its fee (kept as SOL), 0 without.
    sol_topup: u128,
    relay_fee: Option<u128>,
}

// What the app signs to pay `amount` of USDC into a 1Click deposit address: from Solana, [gas
// top-up?, transfer] that the engine lands; from Base, the transfer (nothing yet when the tank tops
// up first; /next hands it out).
#[allow(clippy::too_many_arguments)]
async fn deposit_steps(
    state: &AppState,
    wallet: &str,
    from_solana: bool,
    relayed: bool,
    gas_topup: bool,
    deposit: &str,
    memo: Option<&str>,
    amount: u128,
) -> Result<DepositSteps, ApiError> {
    let expected_chain = if from_solana && !relayed {
        is_solana(deposit)
    } else {
        is_evm(deposit)
    };
    if !expected_chain || memo.is_some() {
        return Err(venue("1Click returned an unsupported deposit destination"));
    }
    if from_solana {
        // Relay carries the cash from the Solana wallet into 1Click's Base deposit address (one
        // Solana transaction the engine lands); else a plain transfer to a Solana deposit address.
        let (gas, transfer, sol_topup, relay_fee) = if relayed {
            let (gas, transaction, fee, topup) =
                markets::solana_relay_transfer(state, wallet, deposit, amount).await?;
            (gas, transaction, topup, Some(fee))
        } else {
            let (gas, transaction, topup) =
                markets::solana_usdc_transfer(state, wallet, deposit, amount).await?;
            (gas, transaction, topup, None)
        };
        let mut transactions = Vec::new();
        if let Some((_, gas_tx)) = &gas {
            transactions.push(json!({"chain":"solana","transaction":gas_tx,"submit":"engine"}));
        }
        transactions.push(json!({"chain":"solana","transaction":transfer,"submit":"engine"}));
        // The exact transaction planned, so only it (signed by this wallet) is ever sent.
        return Ok(DepositSteps {
            expected_to: deposit.into(),
            expected_data: transfer,
            transactions,
            gas_request_id: gas.map(|(id, _)| id),
            topup: None,
            sol_topup,
            relay_fee,
        });
    }
    let tx = state
        .markets
        .base
        .transfer_transaction(BASE_USDC, wallet, deposit, amount)
        .map_err(venue)?;
    let topup = if gas_topup {
        Some(markets::prepare_base_topup(state, wallet).await?)
    } else {
        None
    };
    let transactions = match &topup {
        Some(t) => markets::topup_steps(t),
        None => vec![json!({"chain":"base","chainId":8453,"to":tx.to,"data":tx.data,"value":"0"})],
    };
    Ok(DepositSteps {
        expected_to: tx.to.to_ascii_lowercase(),
        expected_data: tx.data.to_ascii_lowercase(),
        transactions,
        gas_request_id: None,
        topup,
        sol_topup: 0,
        relay_fee: None,
    })
}

pub(super) async fn execute(
    state: AppState,
    headers: HeaderMap,
    quote_id: String,
) -> Result<Json<Value>, ApiError> {
    let user = app_balance::verified_wallets(&state, &headers).await?;
    let recovery = state
        .near
        .recoveries
        .lock()
        .map_err(internal)?
        .get(&quote_id)
        .cloned();
    if let Some(r) = recovery {
        if r.intent.owner != user.user_id {
            return Err((
                StatusCode::FORBIDDEN,
                "quote belongs to another user".into(),
            ));
        }
        if r.expires <= now() {
            return Err(conflict("quote expired; request a fresh quote"));
        }
        let intent_id = r.intent.status.intent_id.clone();
        let swap = r
            .intent
            .then_swap
            .as_ref()
            .ok_or_else(|| conflict("purchase cannot be resumed"))?;
        // Build the swap now; the user's device approves this exact Privy request in the confirm.
        let prepared = bridge(
            &state,
            &headers,
            "/sui/swap/prepare",
            json!({"coinType":swap.coin_type,"amount":r.input.to_string(),
                "reserve":SUI_GAS_RESERVE.to_string(),"minimumOut":(r.expected * 97 / 100).to_string(),
                "expiresAtUnixMs":r.expires,
                "expectedWallet":r.intent.ref_wallet.as_ref().or(r.intent.sui_wallet.as_ref())}),
        )
        .await?;
        let (Some(prepare_id), true) = (
            prepared["prepareId"].as_str().map(str::to_owned),
            prepared["request"].is_object(),
        ) else {
            return Err(venue("Couldn't prepare the swap; nothing was spent"));
        };
        let expires = now() + 150_000;
        let plan = json!({"intentId":intent_id,"kind":"buy",
            "transactions":[{"chain":"privy","request":prepared["request"]}],
            "summary":[{"label":"Already paid","value":markets::say_money(r.intent.amount,&r.currency,r.rate)},
                {"label":"New cash payment","value":markets::say_money(0,&r.currency,r.rate)},
                {"label":"You get about","value":format!("{} {}",markets::format_units(r.expected,swap.decimals),swap.symbol)}],
            "expiresAtUnixMs":expires});
        let r = SuiRecovery {
            expires,
            prepare_id: Some(prepare_id),
            ..r
        };
        // A newer confirm replaces an older one: only the latest prepared swap can be committed.
        let mut recoveries = state.near.recoveries.lock().map_err(internal)?;
        recoveries.remove(&quote_id);
        recoveries.insert(intent_id, r);
        return Ok(Json(plan));
    }
    let stored = state
        .near
        .quotes
        .lock()
        .map_err(internal)?
        .get(&quote_id)
        .cloned()
        .ok_or((StatusCode::NOT_FOUND, "quote not found".into()))?;
    if stored.owner != user.user_id {
        return Err((
            StatusCode::FORBIDDEN,
            "quote belongs to another user".into(),
        ));
    }
    if stored.expires < now() {
        return Err(conflict("quote expired; request a fresh quote"));
    }
    let destination = destination(&state, &headers, &stored.asset, &user).await?;
    if destination != stored.recipient {
        return Err(conflict("receiving wallet changed; request a fresh quote"));
    }
    let paying = if stored.from_solana {
        user.solana_wallet.as_deref()
    } else {
        user.evm_wallet.as_deref()
    };
    if paying != Some(&stored.wallet) {
        return Err(conflict("Privy wallet changed; request a fresh quote"));
    }
    // A quote can generate only one deposit plan, even if the client retries execute.
    if state
        .near
        .quotes
        .lock()
        .map_err(internal)?
        .remove(&quote_id)
        .is_none()
    {
        return Err(conflict("quote already used; request a fresh quote"));
    }
    if stored.sell_sui {
        return execute_sui_sell(&state, &headers, &user, stored).await;
    }
    // A sale the phone sends from its own EVM wallet: on Robinhood Chain, or on Monad.
    if stored.monad_sale && stored.asset.blockchain == "hood" {
        return execute_hood_sale(&state, &user, stored).await;
    }
    if stored.monad_sale {
        return execute_monad_sale(&state, &user, stored).await;
    }
    if stored.asset.blockchain == "hood" {
        return execute_hood_buy(&state, &user, stored).await;
    }
    if stored.asset.blockchain == "monad" {
        return execute_mon_buy(&state, &user, stored).await;
    }
    let gas_topup = deposit_ready(
        &state,
        &stored.wallet,
        stored.from_solana,
        stored.amount,
        &stored.currency,
    )
    .await?;
    let deadline = deadline_utc(if gas_topup { 20 * 60 } else { 240 });
    let amount = stored.amount.to_string();
    let origin = if stored.from_solana && !stored.relayed {
        SOLANA_USDC_1CLICK
    } else {
        BASE_USDC_1CLICK
    };
    let req = QuoteRequest::exact_input(
        origin,
        &stored.asset.asset_id,
        &amount,
        &destination,
        refund_to(&user, &stored.wallet, origin),
        &deadline,
        false,
    );
    let fresh = state.near.client.quote(&req).await.map_err(venue)?;
    if fresh.amount_in.parse::<u128>().ok() != Some(stored.amount)
        || fresh
            .min_amount_out
            .as_deref()
            .unwrap_or(&fresh.amount_out)
            .parse::<u128>()
            .unwrap_or_default()
            < stored.minimum_out.saturating_mul(99) / 100
    {
        return Err(conflict("route price changed; request a fresh quote"));
    }
    let deposit = fresh
        .deposit_address
        .ok_or_else(|| venue("1Click omitted deposit address"))?;
    let DepositSteps {
        expected_to,
        expected_data,
        transactions,
        gas_request_id,
        topup: prepared_topup,
        sol_topup,
        relay_fee,
    } = deposit_steps(
        &state,
        &stored.wallet,
        stored.from_solana,
        stored.relayed,
        gas_topup,
        &deposit,
        fresh.deposit_memo.as_deref(),
        stored.amount,
    )
    .await?;
    let network_fee = confirmed_relay_fee(stored.network_fee, relay_fee)?;
    let intent_id = id("intent");
    let status = markets::IntentStatus {
        intent_id: intent_id.clone(),
        stage: "validate".into(),
        state: "pending".into(),
        tx_ids: Vec::new(),
        error: None,
    };
    let expires = now() + 120_000;
    state
        .near
        .insert_intent(
            &intent_id,
            StoredIntent {
                owner: user.user_id,
                wallet: stored.wallet,
                expected_to,
                expected_data,
                deposit_address: deposit,
                deposit_memo: fresh.deposit_memo,
                asset: Some(stored.asset.clone()),
                expires,
                status,
                then_swap: stored.then_swap.clone(),
                sell_sui: false,
                sale: None,
                amount: stored.amount,
                minimum_out: stored.minimum_out,
                sui_wallet: None,
                from_solana: stored.from_solana,
                gas_request_id,
                gas_topup,
                gas_order: None,
                topup: prepared_topup,
                sale_permission_used: false,
                ref_wallet: Some(stored.recipient.clone()),
                asset_id: stored.asset_id.clone(),
                origin_chain: String::new(),
                expected_value: String::new(),
                handed_nonce: None,
                device: None,
                withdraw: None,
                relay: None,
                then_sell: None,
                gas_bought: 0,
                refund: None,
                everything: false,
                unsure_since: None,
            },
        )
        .await?;
    let rate = app_balance::fx_rate(&stored.currency).await?;
    let mut chain = stored.asset.blockchain.clone();
    if let Some(first) = chain.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    let get = match &stored.then_swap {
        Some(swap) => format!(
            "{} {}",
            markets::format_units(swap.expected_out, swap.decimals),
            swap.symbol
        ),
        None => format!(
            "{} {}",
            markets::format_units(
                fresh.amount_out.parse().map_err(internal)?,
                stored.asset.decimals
            ),
            stored.asset.symbol
        ),
    };
    // Gas bought on top of the coin: the coin chain's reserve inside the deposit, and Base's tank.
    let base_gas = if gas_topup {
        markets::BASE_GAS_REFILL_USDC
    } else {
        sol_topup
    };
    let gas = stored.then_swap.as_ref().map_or(0, |s| s.gas_usdc) + base_gas;
    let mut summary = vec![
        json!({"label":"You pay","value":markets::say_money(stored.amount + base_gas + network_fee,&stored.currency,rate)}),
        json!({"label":"You get (about)","value":get}),
        json!({"label":"Lands on","value":chain}),
    ];
    if gas > 0 {
        summary.push(json!({"label":"Gas top-up (one time)",
            "value":markets::say_money(gas,&stored.currency,rate)}));
    }
    if network_fee > 0 {
        summary.push(json!({"label":"Fee",
            "value":markets::say_money(network_fee,&stored.currency,rate)}));
    }
    Ok(Json(
        json!({"intentId":intent_id,"kind":"buy","summary":summary,
        "transactions":transactions,"expiresAtUnixMs":expires}),
    ))
}

fn confirmed_relay_fee(quoted: u128, actual: Option<u128>) -> Result<u128, ApiError> {
    let fee = actual.unwrap_or(quoted);
    if fee > quoted {
        return Err(conflict(
            "The network fee changed. Check a fresh quote; nothing was moved.",
        ));
    }
    Ok(fee)
}

fn prepared_step(body: &Value, commit_path: &str, kind: &str) -> Result<DeviceStep, ApiError> {
    let requests = body["requests"]
        .as_array()
        .cloned()
        .or_else(|| body.get("request").map(|r| vec![r.clone()]))
        .ok_or_else(|| venue("Approval request unavailable; nothing was sent"))?;
    let prepare_id = body["prepareId"]
        .as_str()
        .filter(|id| id.len() == 36)
        .ok_or_else(|| venue("Approval preparation unavailable"))?;
    Ok(DeviceStep {
        prepare_id: prepare_id.into(),
        commit_path: commit_path.into(),
        kind: kind.into(),
        expires: body["expiresAtUnixMs"]
            .as_u64()
            .unwrap_or_else(|| now() + 180_000),
        transactions: requests
            .into_iter()
            .map(|request| json!({"chain":"privy","request":request}))
            .collect(),
    })
}
async fn prepare_sell_step(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
    current: &mut StoredIntent,
) -> Result<(), ApiError> {
    current.expires = now() + 180_000;
    let sale_first = current
        .sale
        .as_ref()
        .is_some_and(|s| s.network != "nearintents")
        && current.status.tx_ids.is_empty();
    let direct = current
        .sale
        .as_ref()
        .is_some_and(|s| s.network == "nearintents");
    let near = current
        .sale
        .as_ref()
        .is_some_and(|s| matches!(s.network.as_str(), "near" | "nearintents"));
    // Save bounds before the bridge loads the one-use scope; no signature exists at this point.
    current.sale_permission_used = false;
    state.near.save_intent(id, current.clone()).await?;
    let path = if sale_first {
        if near {
            "/near/ref/prepare"
        } else {
            "/sui/sale/prepare"
        }
    } else if direct {
        "/near/sell/prepare"
    } else if near {
        "/near/cashout/prepare"
    } else {
        "/sui/cashout/prepare"
    };
    let args = if sale_first || direct {
        json!({"intentId":id})
    } else {
        json!({"amount":current.amount.to_string(),"minimumOut":current.minimum_out.to_string(),
            "all":current.everything})
    };
    let body = bridge(state, headers, path, args).await?;
    if body["userId"].as_str() != Some(&current.owner)
        || body["address"].as_str() != current.sui_wallet.as_deref()
    {
        return Err(venue("Approval wallet changed; nothing was sent"));
    }
    if !sale_first {
        let address = body["depositAddress"]
            .as_str()
            .ok_or_else(|| venue("Cashout destination unavailable"))?;
        current.deposit_address = address.into();
    }
    let commit_path = path.replace("/prepare", "/commit");
    current.device = Some(prepared_step(
        &body,
        &commit_path,
        if sale_first { "sale" } else { "cashout" },
    )?);
    current.sale_permission_used |= sale_first || direct;
    Ok(())
}
async fn prepare_buy_step(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
    current: &mut StoredIntent,
) -> Result<(), ApiError> {
    let swap = current
        .then_swap
        .clone()
        .ok_or_else(|| conflict("Nothing waiting to finish"))?;
    current.expires = now() + 180_000;
    current.sale_permission_used = false;
    state.near.save_intent(id, current.clone()).await?;
    let (path, args) = if swap.network == "near" {
        ("/near/ref/prepare", json!({"intentId":id}))
    } else {
        (
            "/sui/swap/prepare",
            json!({"coinType":swap.coin_type,"amount":swap.sui_in.to_string(),
        "reserve":SUI_GAS_RESERVE.to_string(),"minimumOut":(swap.expected_out*99/100).to_string(),
        "expiresAtUnixMs":current.expires,"expectedWallet":current.ref_wallet}),
        )
    };
    let body = bridge(state, headers, path, args).await?;
    if body["userId"].as_str() != Some(&current.owner)
        || body["address"].as_str() != current.ref_wallet.as_deref()
    {
        return Err(venue("Approval wallet changed; nothing was sent"));
    }
    current.device = Some(prepared_step(
        &body,
        &path.replace("/prepare", "/commit"),
        "buy",
    )?);
    current.sale_permission_used = swap.network == "near";
    Ok(())
}
async fn commit_device_step(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
    mut current: StoredIntent,
    body: markets::Submission,
) -> Result<markets::IntentStatus, ApiError> {
    let device = current
        .device
        .clone()
        .ok_or_else(|| conflict("Approval expired; request it again"))?;
    if device.expires <= now() {
        return Err(conflict("Approval expired; request it again"));
    }
    if !body.sent.is_empty()
        || body.signed.len() != device.transactions.len()
        || body
            .signed
            .iter()
            .enumerate()
            .any(|(index, s)| s.index != index)
    {
        return Err(bad("Approvals do not match this step"));
    }
    let previous_stage = current.status.stage.clone();
    current.device = None;
    current.status.stage = "execute".into();
    let claimed = if let Some(pg) = &state.near.postgres {
        let payload = serde_json::to_string(&current).map_err(internal)?;
        pg.execute("UPDATE atlas_near_intents SET payload=$4,stage='execute' WHERE intent_id=$1 AND owner=$2 AND stage=$3 AND payload::jsonb->'device'->>'prepare_id'=$5",
            &[&id,&current.owner,&previous_stage,&payload,&device.prepare_id]).await.map_err(internal)?==1
    } else {
        let mut intents = state.near.intents.lock().map_err(internal)?;
        if intents.get(id).is_some_and(|i| {
            i.device
                .as_ref()
                .is_some_and(|d| d.prepare_id == device.prepare_id)
        }) {
            intents.insert(id.into(), current.clone());
            true
        } else {
            false
        }
    };
    if !claimed {
        return Ok(state
            .near
            .get_intent(id)
            .await?
            .ok_or_else(|| conflict("Intent changed"))?
            .status);
    }
    let signatures: Vec<_> = body.signed.iter().map(|s| s.transaction.clone()).collect();
    let args = if device.commit_path == "/sui/swap/commit" {
        json!({"prepareId":device.prepare_id,"signature":signatures[0]})
    } else {
        json!({"prepareId":device.prepare_id,"signatures":signatures})
    };
    match bridge_step(state, headers, &device.commit_path, args).await {
        Ok(sent)
            if sent["ok"].as_bool() == Some(true)
                && (device.kind == "cashout"
                    || sent["amountOut"]
                        .as_str()
                        .and_then(|v| v.parse::<u128>().ok())
                        .is_some_and(|n| n > 0)) =>
        {
            if let Some(ids) = sent["txIds"].as_array() {
                current
                    .status
                    .tx_ids
                    .extend(ids.iter().filter_map(|v| v.as_str().map(str::to_owned)));
            } else if let Some(hash) = sent["digest"].as_str() {
                current.status.tx_ids.push(hash.into());
            }
            if device.kind == "sale" {
                current.amount = sent["amountOut"]
                    .as_str()
                    .and_then(|v| v.parse().ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(|| venue("Sale proceeds could not be read; check your wallet"))?;
                current.amount = cashout_after_gas(current.amount, current.sale.as_ref());
                if current.amount == 0 {
                    current.status.state = "failed".into();
                    current.status.error=Some("Your sale proceeds are in your wallet, but they do not cover the cash-out and network reserve.".into());
                }
                current.status.stage = "sign".into();
                current.deposit_address.clear();
                // Next prepares a fresh cash deposit using exactly the actual swap proceeds.
            } else if device.kind == "buy" {
                let got = sent["amountOut"]
                    .as_str()
                    .and_then(|v| v.parse::<u128>().ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(|| venue("Received coins could not be read; check your wallet"))?;
                current.status.stage = "settle".into();
                current.status.state = "filled".into();
                let tx = current.status.tx_ids.last().cloned();
                record_fill(state, id, &current, "buy", got, current.amount, tx).await;
            } else {
                // A Max SUI sale deposits everything its fee left, a little over the quoted amount.
                if current.everything {
                    if let Some(sent_in) = sent["amountIn"]
                        .as_str()
                        .and_then(|v| v.parse::<u128>().ok())
                        .filter(|n| *n >= current.amount)
                    {
                        current.amount = sent_in;
                    }
                }
                current.status.stage = "settle".into();
            }
        }
        // A deposit to 1Click that may have gone out: not failed. 1Click's status says whether it
        // landed (the sale completes) or never did (its quote expires and the sale fails then).
        // A deposit to 1Click that ran on chain but whose amount the bridge couldn't confirm (a log it
        // couldn't read): 1Click's status decides, as for one whose outcome is unknown. Live 2026-10-23,
        // a sale 1Click completed was shown as failed this way.
        Ok(sent)
            if device.kind == "cashout"
                && sent["ok"].as_bool() == Some(false)
                && (sent["digest"].as_str().is_some()
                    || sent["txIds"].as_array().is_some_and(|ids| !ids.is_empty())) =>
        {
            if let Some(ids) = sent["txIds"].as_array() {
                current
                    .status
                    .tx_ids
                    .extend(ids.iter().filter_map(|v| v.as_str().map(str::to_owned)));
            } else if let Some(hash) = sent["digest"].as_str() {
                current.status.tx_ids.push(hash.into());
            }
            current.status.stage = "settle".into();
            current.unsure_since = Some(now());
        }
        Err(failure) if failure.maybe_sent && device.kind == "cashout" => {
            current.status.tx_ids.extend(failure.tx_ids);
            current.status.stage = "settle".into();
            current.unsure_since = Some(now());
        }
        // Anything else that may have gone out stays on record with what was sent, and says so: a fresh
        // sale before checking could find the coins already gone.
        Err(failure) if failure.maybe_sent => {
            current.status.state = "failed".into();
            current.status.tx_ids.extend(failure.tx_ids);
            current.status.error = Some(format!(
                "This step may have gone through ({}). Check your balance in a minute before trying again.",
                failure.reason
            ));
        }
        result => {
            current.status.state = "failed".into();
            let reason = match result {
                Err(failure) => failure.reason,
                Ok(sent) => {
                    if let Some(ids) = sent["txIds"].as_array() {
                        current
                            .status
                            .tx_ids
                            .extend(ids.iter().filter_map(|v| v.as_str().map(str::to_owned)));
                    } else if let Some(hash) = sent["digest"].as_str() {
                        current.status.tx_ids.push(hash.into());
                    }
                    sent["error"]
                        .as_str()
                        .unwrap_or(
                            "Received amount could not be verified; check your asset balance",
                        )
                        .to_string()
                }
            };
            current.status.error=Some(format!("This step could not complete ({reason}). Check your asset balance; no new cash payment is needed."));
        }
    }
    state.near.save_intent(id, current.clone()).await?;
    Ok(current.status)
}
pub(super) async fn signed(
    state: AppState,
    headers: HeaderMap,
    id: String,
    body: markets::Submission,
) -> Result<Json<markets::IntentStatus>, ApiError> {
    let _step = step_guard(&id).await?;
    let user = app_balance::verified_wallets(&state, &headers).await?;
    let mut current = state
        .near
        .get_intent(&id)
        .await?
        .ok_or((StatusCode::NOT_FOUND, "intent not found".into()))?;
    if current.owner != user.user_id {
        return Err((
            StatusCode::FORBIDDEN,
            "intent belongs to another user".into(),
        ));
    }
    if current.device.is_some() && matches!(current.status.stage.as_str(), "validate" | "sign") {
        return commit_device_step(&state, &headers, &id, current, body)
            .await
            .map(Json);
    }
    let recovery = state
        .near
        .recoveries
        .lock()
        .map_err(internal)?
        .get(&id)
        .cloned();
    if let Some(recovery) = recovery {
        // No new payment: only the device's approval of the prepared swap comes back.
        let [approval] = body.signed.as_slice() else {
            return Err(bad(
                "finishing this buy needs one approval and no new payment",
            ));
        };
        if !body.sent.is_empty() || approval.index != 0 {
            return Err(bad(
                "finishing this buy needs one approval and no new payment",
            ));
        }
        let approval = approval.transaction.clone();
        return resume_sui_buy(&state, &headers, &id, current, recovery, approval)
            .await
            .map(Json);
    }
    // A refunded Robinhood trade's last step: the phone's approval of bringing it back.
    if current.refund.is_some()
        && current.status.stage == "sign"
        && current.status.state == "pending"
    {
        return refund_signed(&state, &headers, &id, current, body)
            .await
            .map(Json);
    }
    // After a gas top-up, the Base transfer is reported from the sign stage.
    let second_step = current.gas_topup && current.status.stage == "sign";
    if current.status.stage != "validate" && !second_step {
        return Ok(Json(current.status));
    }
    if current.sell_sui {
        return Err(conflict("Ask for a fresh sale quote before confirming"));
    }
    if current.from_solana {
        let main = usize::from(current.gas_request_id.is_some());
        if !body.sent.is_empty() || body.signed.len() != main + 1 || body.signed[main].index != main
        {
            return Err(bad("signed report does not match 1Click deposit plan"));
        }
        // Only the exact payment planned, signed by this wallet, before anything is landed. Plans
        // from before this was kept carry none and are sent as before.
        let bound = if current.expected_data.is_empty() {
            None
        } else {
            Some(
                engine_execution::solana::checked_signed_transfer(
                    &current.expected_data,
                    &body.signed[main].transaction,
                    &current.wallet,
                )
                .map_err(|_| bad("signed payment does not match your plan"))?,
            )
        };
        // The stage moves first, so a repeated report can't land it twice.
        current.status.stage = "execute".into();
        state.near.save_intent(&id, current.clone()).await?;
        if let (Some(gas_id), true) = (&current.gas_request_id, main == 1) {
            markets::land_gas_topup(&state, gas_id, &body.signed[0].transaction).await;
        }
        current.status.stage = "settle".into();
        // Its signature is known before it's sent and kept first: a lost answer from the network is
        // then followed (1Click or Relay sees the payment) instead of being called nothing sent.
        if let Some(signature) = &bound {
            current.status.tx_ids = vec![signature.clone()];
            state.near.save_intent(&id, current.clone()).await?;
        }
        match state
            .solana_mainnet
            .send_signed(&body.signed[main].transaction)
            .await
        {
            Ok(signature) => current.status.tx_ids = vec![signature],
            // The network refused it outright: it can't land.
            Err(engine_execution::solana::SolanaPreflightError::Rpc(reason))
                if !reason.contains("already been processed") =>
            {
                eprintln!("intent {id}: 1Click deposit from Solana refused: {reason}");
                current.status.state = "failed".into();
                current.status.error = Some(NOT_SENT.into());
            }
            Err(error) if bound.is_some() => {
                eprintln!("intent {id}: 1Click deposit from Solana unresolved: {error}");
            }
            Err(error) => {
                eprintln!("intent {id}: 1Click deposit from Solana not sent: {error}");
                current.status.state = "failed".into();
                current.status.error = Some(NOT_SENT.into());
            }
        }
        let result = current.status.clone();
        state.near.save_intent(&id, current).await?;
        return Ok(Json(result));
    }
    // A Robinhood Chain sale: the phone sent its approval (when it needed one) and Relay's deposit.
    // The deposit goes first among the ids: its landing is what's checked, then Relay is followed.
    if current.origin_chain == "robinhood" {
        if !body.signed.is_empty()
            || body.sent.is_empty()
            || body.sent.len() > 2
            || body
                .sent
                .iter()
                .any(|s| s.chain != "robinhood" || !valid_hash(&s.id))
        {
            return Err(bad("signed report does not match the sale plan"));
        }
        current.status.stage = "settle".into();
        current.status.tx_ids = body.sent.iter().rev().map(|s| s.id.clone()).collect();
        let result = current.status.clone();
        state.near.save_intent(&id, current).await?;
        return Ok(Json(result));
    }
    // A Monad sale: the phone sent the coin to 1Click; status follows it on Monad, then 1Click.
    if current.origin_chain == "monad" {
        if !body.signed.is_empty()
            || body.sent.len() != 1
            || body.sent[0].chain != "monad"
            || !valid_hash(&body.sent[0].id)
        {
            return Err(bad("signed report does not match the sale plan"));
        }
        current.status.stage = "settle".into();
        current.status.tx_ids = vec![body.sent[0].id.clone()];
        let result = current.status.clone();
        state.near.save_intent(&id, current).await?;
        return Ok(Json(result));
    }
    // MON paid from Base: the phone signed Relay's authorization; it's checked, then handed to Relay.
    if let Some(leg) = current.relay.clone().filter(|l| l.typed_data.is_some()) {
        let [approval] = body.signed.as_slice() else {
            return Err(bad("signed report does not match the purchase plan"));
        };
        if !body.sent.is_empty() || approval.index != 0 {
            return Err(bad("signed report does not match the purchase plan"));
        }
        // The stage moves first, so a repeated report can't hand it over twice.
        current.status.stage = "fund".into();
        state.near.save_intent(&id, current.clone()).await?;
        let typed = leg.typed_data.as_ref().expect("filtered");
        let moved = match gasless::verify(
            &state,
            &headers,
            &current.wallet,
            typed,
            &approval.transaction,
        )
        .await
        {
            Ok(signature) => state
                .relay_link
                .submit(&leg.request_id, &leg.api, &signature)
                .await
                .map_err(|e| e.to_string()),
            Err(reason) => Err(reason),
        };
        if let Err(reason) = moved {
            eprintln!("intent {id}: MON payment not started: {reason}");
            current.status.state = "failed".into();
            current.status.error = Some(gasless::NOT_MOVED.into());
        }
        let result = current.status.clone();
        state.near.save_intent(&id, current).await?;
        return Ok(Json(result));
    }
    if current.topup.as_ref().is_some_and(|t| t.uid.is_none()) {
        if !body.sent.is_empty() || body.signed.len() != 1 || body.signed[0].index != 0 {
            return Err(bad("Top-up approval does not match"));
        }
        let stage = current.status.stage.clone();
        current.status.stage = "execute".into();
        if let Some(pg) = &state.near.postgres {
            let payload = serde_json::to_string(&current).map_err(internal)?;
            if pg.execute("UPDATE atlas_near_intents SET payload=$3,stage='execute' WHERE intent_id=$1 AND stage=$2",
                &[&id,&stage,&payload]).await.map_err(internal)?!=1{
                return Ok(Json(state.near.get_intent(&id).await?.ok_or_else(||conflict("Intent changed"))?.status));
            }
        } else {
            state.near.save_intent(&id, current.clone()).await?;
        }
        match markets::advance_base_topup(
            &state,
            &headers,
            &current.wallet,
            current.topup.clone().expect("topup"),
            &body.signed[0].transaction,
        )
        .await
        {
            Ok(t) => {
                current.gas_order = t.uid.clone();
                current.status.stage = if t.uid.is_some() { "fund" } else { "sign" }.into();
                current.topup = Some(t);
            }
            Err(reason) => {
                current.status.state = "failed".into();
                current.status.error = Some(format!(
                    "Gas could not be prepared ({reason}); no purchase payment was sent."
                ));
            }
        }
        state.near.save_intent(&id, current.clone()).await?;
        return Ok(Json(current.status));
    }
    if !body.signed.is_empty()
        || body.sent.len() != 1
        || body.sent[0].chain != "base"
        || !valid_hash(&body.sent[0].id)
    {
        return Err(bad("signed report does not match 1Click deposit plan"));
    }
    // A sent transaction must still be tracked even if the reporting request arrives after expiry.
    current.status.stage = "settle".into();
    current.status.tx_ids = vec![body.sent[0].id.clone()];
    let result = current.status.clone();
    state.near.save_intent(&id, current).await?;
    Ok(Json(result))
}
pub(super) async fn status(
    state: AppState,
    headers: HeaderMap,
    id: String,
) -> Result<Json<markets::IntentStatus>, ApiError> {
    let _step = step_guard(&id).await?;
    let user = app_balance::verified_wallets(&state, &headers).await?;
    let mut current = state
        .near
        .get_intent(&id)
        .await?
        .ok_or((StatusCode::NOT_FOUND, "intent not found".into()))?;
    if current.owner != user.user_id {
        return Err((
            StatusCode::FORBIDDEN,
            "intent belongs to another user".into(),
        ));
    }
    if let Some(leg) = current.relay.clone() {
        return relay_status(&state, &user, &id, current, leg)
            .await
            .map(Json);
    }
    let mut result = current.status.clone();
    if current.sell_sui && result.state == "pending" {
        if matches!(result.stage.as_str(), "validate" | "sign" | "execute") {
            return Ok(Json(result));
        }
        if current.deposit_address.is_empty() {
            if now() > current.expires && result.stage == "validate" {
                result.state = "failed".into();
                result.error = Some("Cashout confirmation expired; nothing was sent".into());
                current.status = result.clone();
                state.near.save_intent(&id, current).await?;
            }
            return Ok(Json(result));
        }
        let venue_status = state
            .near
            .client
            .status(&current.deposit_address, None)
            .await
            .map_err(venue)?;
        match venue_status.status.as_str() {
            "SUCCESS" => {
                let cash = delivered(&venue_status).unwrap_or(current.minimum_out);
                let hashes = venue_status
                    .swap_details
                    .map(|details| {
                        details
                            .destination_chain_tx_hashes
                            .into_iter()
                            .map(|tx| tx.hash)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                if hashes.is_empty() {
                    return Ok(Json(result));
                }
                result.tx_ids.extend(hashes);
                result.stage = "settle".into();
                result.state = "filled".into();
                result.error = None;
                let sold = current.sale.as_ref().map_or(current.amount, |s| s.amount);
                let tx = result.tx_ids.first().cloned();
                record_fill(&state, &id, &current, "sell", sold, cash, tx).await;
            }
            "REFUNDED" | "FAILED" | "EXPIRED" => {
                result.stage = "settle".into();
                result.state = "failed".into();
                result.error = Some("Cashout did not settle; check Activity for the refund".into());
            }
            _ => return Ok(Json(result)),
        }
        current.status = result.clone();
        state.near.save_intent(&id, current).await?;
        return Ok(Json(result));
    }
    // A gas top-up filling: CoW says when; then the Base transfer is handed out (/next).
    if let (Some(uid), "fund", "pending") = (
        current.gas_order.clone(),
        result.stage.as_str(),
        result.state.as_str(),
    ) {
        match state.cow.order_state(&uid).await {
            Ok(engine_execution::layerswap::SwapState::Completed) => {
                result.stage = "sign".into();
                current.expires = now() + 120_000;
            }
            Ok(engine_execution::layerswap::SwapState::Failed(reason)) => {
                eprintln!("intent {id}: gas top-up {reason}");
                result.state = "failed".into();
                result.error = Some(markets::GAS_NOT_READY.into());
            }
            _ => return Ok(Json(result)),
        }
        current.status = result.clone();
        state.near.save_intent(&id, current).await?;
        return Ok(Json(result));
    }
    // A Monad sale nobody reported: past its window, and the wallet's nonce still where it was when
    // the plan was handed out, nothing went out. If the nonce moved, it may have: follow 1Click.
    if current.origin_chain == "monad"
        && result.stage == "validate"
        && result.state == "pending"
        && now() > current.expires
    {
        let moved = match current.handed_nonce {
            Some(handed) => state.near.monad_nonce(&current.wallet).await? > handed,
            None => true,
        };
        if !moved {
            result.state = "failed".into();
            result.error = Some(format!(
                "Nothing was sent, so your {} is still in your wallet.",
                current.asset.as_ref().map_or("coin", |a| a.symbol.as_str())
            ));
            current.status = result.clone();
            state.near.save_intent(&id, current).await?;
            return Ok(Json(result));
        }
        let venue_status = state
            .near
            .client
            .status(&current.deposit_address, None)
            .await
            .map_err(venue)?;
        match venue_status.status.as_str() {
            "SUCCESS" => {
                result.stage = "settle".into();
                result.state = "filled".into();
                let cash = delivered(&venue_status).unwrap_or(current.minimum_out);
                record_fill(&state, &id, &current, "sell", current.amount, cash, None).await;
            }
            "FAILED" | "REFUNDED" => {
                result.state = "failed".into();
                result.error = Some(format!("1Click {}", venue_status.status));
            }
            _ => {
                result.error = Some(
                    "It may have gone through. Checking with NEAR Intents before saying more."
                        .into(),
                );
                return Ok(Json(result));
            }
        }
        current.status = result.clone();
        state.near.save_intent(&id, current).await?;
        return Ok(Json(result));
    }
    if result.stage != "settle" || result.state != "pending" {
        return Ok(Json(result));
    }
    let Some(hash) = result.tx_ids.first().cloned() else {
        return Ok(Json(result));
    };
    match deposit_landed(&state, &current, &hash).await? {
        Ok(false) => return Ok(Json(result)),
        Err(message) => {
            result.state = "failed".into();
            result.error = Some(message);
        }
        Ok(true) => {
            let venue_status = state
                .near
                .client
                .status(&current.deposit_address, current.deposit_memo.as_deref())
                .await
                .map_err(venue)?;
            match venue_status.status.as_str() {
                "SUCCESS" => {
                    let got = delivered(&venue_status).unwrap_or(current.minimum_out);
                    if let Some(swap) = &mut current.then_swap {
                        let reserve = swap.keep.unwrap_or(if swap.network == "near" {
                            NEAR_GAS_RESERVE
                        } else {
                            SUI_GAS_RESERVE
                        });
                        swap.sui_in = swap.sui_in.min(got.saturating_sub(reserve));
                    }
                    let hashes = venue_status
                        .swap_details
                        .map(|s| {
                            s.destination_chain_tx_hashes
                                .into_iter()
                                .map(|tx| tx.hash)
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    if hashes.is_empty() {
                        return Ok(Json(result));
                    }
                    result.tx_ids.extend(hashes);
                    if current.then_swap.is_some() {
                        result.stage = "sign".into();
                        current.expires = now() + 180_000;
                        // The coins wait in the user's wallet until their phone approves /next.
                    } else if let Some(sale) = current.then_sell.clone() {
                        // The NEAR for the sale's fees is in (read from the chain, as the bridge
                        // will): the intent becomes the sale.
                        let room = if sale.sale.as_ref().is_some_and(|s| s.network == "near") {
                            near_ref_room(&state, &sale.near_wallet).await?
                        } else {
                            near_sale_room(&state, &sale.near_wallet).await?
                        };
                        if near_native(&state, &sale.near_wallet).await? < room {
                            return Ok(Json(current.status.clone()));
                        }
                        become_sale(&mut current, sale);
                        result = current.status.clone();
                    } else {
                        result.state = "filled".into();
                        let tx = result.tx_ids.first().cloned();
                        if current.withdraw.is_some() {
                            // It left Atlas: nothing bought, nothing for the trade book.
                        } else if current.origin_chain == "monad" {
                            record_fill(&state, &id, &current, "sell", current.amount, got, tx)
                                .await;
                        } else {
                            record_fill(&state, &id, &current, "buy", got, current.amount, tx)
                                .await;
                        }
                    }
                }
                "FAILED" | "REFUNDED" => {
                    result.state = "failed".into();
                    result.error = Some(if current.withdraw.is_some() {
                        "The withdrawal didn't go through, so the cash went back to your balance. No fee was taken.".into()
                    } else {
                        format!("1Click {}", venue_status.status)
                    });
                }
                // A deposit whose broadcast timed out and that 1Click still hasn't seen 15 minutes on never
                // went out: nothing left the wallet.
                "PENDING_DEPOSIT"
                    if current
                        .unsure_since
                        .is_some_and(|at| now() > at + UNSURE_DEPOSIT_MS) =>
                {
                    result.state = "failed".into();
                    result.error = Some(NOT_SENT.into());
                }
                "PENDING_DEPOSIT" | "KNOWN_DEPOSIT_TX" | "PROCESSING" | "INCOMPLETE_DEPOSIT" => {}
                _ => {
                    return Err(venue(format!(
                        "unknown 1Click status: {}",
                        venue_status.status
                    )));
                }
            }
        }
    }
    current.status = result.clone();
    state.near.save_intent(&id, current).await?;
    Ok(Json(result))
}

// A MON trade through Relay: the user's payment lands first (the engine's Solana deposit, or the
// phone's send on Monad; a Base payment was handed to Relay at /signed), then Relay says when it
// filled. A sale nobody reported is followed by its wallet nonce, as with 1Click.
async fn relay_status(
    state: &AppState,
    user: &app_balance::VerifiedWallets,
    id: &str,
    mut current: StoredIntent,
    leg: RelayLeg,
) -> Result<markets::IntentStatus, ApiError> {
    let mut result = current.status.clone();
    if result.state != "pending" {
        return Ok(result);
    }
    if current.refund.is_some() {
        return refund_status(state, id, current).await;
    }
    // A sale the phone sent from its own wallet on Monad or Robinhood Chain.
    let chain = match current.origin_chain.as_str() {
        "monad" => Some(EvmChain::Monad),
        "robinhood" => Some(EvmChain::Robinhood),
        _ => None,
    };
    let sale = chain.is_some();
    let symbol = current
        .asset
        .as_ref()
        .map_or("coin", |a| a.symbol.as_str())
        .to_owned();
    match result.stage.as_str() {
        "validate" => {
            if now() <= current.expires {
                return Ok(result);
            }
            let moved = match (chain, current.handed_nonce) {
                (Some(chain), Some(handed)) => {
                    state.near.evm_nonce(chain, &current.wallet).await? > handed
                }
                (Some(_), None) => true,
                // A buy's payment goes out only through /signed, which moves the stage first.
                (None, _) => false,
            };
            if !moved {
                result.state = "failed".into();
                result.error = Some(if sale {
                    format!("Nothing was sent, so your {symbol} is still in your wallet.")
                } else {
                    NOT_SENT.into()
                });
                current.status = result.clone();
                state.near.save_intent(id, current).await?;
                return Ok(result);
            }
        }
        "settle" => {
            let Some(hash) = result.tx_ids.first().cloned() else {
                return Ok(result);
            };
            match deposit_landed(state, &current, &hash).await? {
                Ok(false) => return Ok(result),
                Ok(true) => {}
                Err(message) => {
                    result.state = "failed".into();
                    result.error = Some(message);
                    current.status = result.clone();
                    state.near.save_intent(id, current).await?;
                    return Ok(result);
                }
            }
        }
        "fund" => {}
        _ => return Ok(result),
    }
    match state
        .relay_link
        .state(&leg.request_id)
        .await
        .map_err(venue)?
    {
        engine_execution::layerswap::SwapState::Waiting => {
            if result.stage == "validate" {
                result.error = Some(
                    "It may have gone through. Checking with Relay before saying more.".into(),
                );
            }
            return Ok(result);
        }
        engine_execution::layerswap::SwapState::Completed => {
            result.stage = "settle".into();
            result.state = "filled".into();
            result.error = None;
            let tx = result.tx_ids.first().cloned();
            let (side, coin, cash) = if sale {
                ("sell", current.amount, leg.expected_out)
            } else {
                ("buy", leg.expected_out, current.amount)
            };
            record_fill(state, id, &current, side, coin, cash, tx).await;
        }
        engine_execution::layerswap::SwapState::Failed(reason) => {
            eprintln!("intent {id}: Relay {reason}");
            let robinhood = chain == Some(EvmChain::Robinhood)
                || current
                    .asset
                    .as_ref()
                    .is_some_and(|a| a.blockchain == "hood");
            // Relay may refund a Robinhood trade as USDG in the wallet there: the trade then brings
            // it back to Trading as its last step.
            if robinhood && trading_wallet(user).is_some() {
                current.refund = Some(Refund {
                    since: now(),
                    moved: None,
                    handed: false,
                });
                result.stage = "refund".into();
                result.error = None;
                current.status = result;
                return refund_status(state, id, current).await;
            }
            result.state = "failed".into();
            result.error = Some(if sale {
                format!("The sale didn't go through. Relay returns your {symbol} to your wallet.")
            } else {
                "The purchase didn't go through. Relay returns your money to your wallet.".into()
            });
        }
    }
    current.status = result.clone();
    state.near.save_intent(id, current).await?;
    Ok(result)
}

// How long to look for a refund's USDG in the wallet once Relay says it refunded. Relay reports a
// refund once it's paid, so it's normally there at the first look; none by then means Relay refunded
// where the trade was paid from.
const REFUND_LOOK_MS: u64 = 30_000;
const REFUNDED: &str =
    "The price moved, so this buy was refunded. Your money is back in your trading balance.";

// The wallet a Robinhood trade's refund lands in: the buy's recipient there, or the selling wallet.
fn refund_wallet(current: &StoredIntent) -> &str {
    if current.origin_chain == "robinhood" {
        &current.wallet
    } else {
        current.ref_wallet.as_deref().unwrap_or_default()
    }
}
// Trading: the user's Solana wallet, where a refund comes back to.
fn trading_wallet(user: &app_balance::VerifiedWallets) -> Option<&str> {
    user.solana_wallet.as_deref().filter(|w| !w.is_empty())
}
// Seconds an EIP-3009 authorization still has before its deadline.
fn signable_for(typed_data: &Value) -> u64 {
    let deadline = &typed_data["message"]["validBefore"];
    deadline
        .as_str()
        .and_then(|s| s.parse::<u64>().ok())
        .or_else(|| deadline.as_u64())
        .unwrap_or(0)
        .saturating_sub(now() / 1000)
}

// A refunded Robinhood trade: look for its USDG (stage refund), wait for the phone's approval
// (stage sign, handed out by /next), then follow Relay until the USDC is in Trading. A try that
// doesn't move it (Relay gives up, or never used the approval before its deadline) looks again.
async fn refund_status(
    state: &AppState,
    id: &str,
    mut current: StoredIntent,
) -> Result<markets::IntentStatus, ApiError> {
    let mut result = current.status.clone();
    let Some(mut refund) = current.refund.clone() else {
        return Ok(result);
    };
    if result.state != "pending" || result.stage != "refund" {
        return Ok(result);
    }
    let sale = current.origin_chain == "robinhood";
    if let Some(moved) = refund.moved.clone().filter(|_| refund.handed) {
        match state
            .relay_link
            .state(&moved.request_id)
            .await
            .map_err(venue)?
        {
            engine_execution::layerswap::SwapState::Completed => {
                if sale {
                    // The coin was sold into those dollars: it's a sale, for what reached Trading.
                    result.state = "filled".into();
                    result.error = None;
                    let tx = result.tx_ids.first().cloned();
                    record_fill(state, id, &current, "sell", current.amount, moved.back, tx).await;
                } else {
                    result.state = "failed".into();
                    result.error = Some(refunded(&current, moved.back).await);
                }
                current.status = result.clone();
                state.near.save_intent(id, current).await?;
                return Ok(result);
            }
            engine_execution::layerswap::SwapState::Waiting
                if !markets::typed_authorization_dead(state, &moved.typed_data).await =>
            {
                return Ok(result);
            }
            _ => {
                eprintln!(
                    "intent {id}: refund {} didn't move; looking again",
                    moved.request_id
                );
                refund.handed = false;
                refund.moved = None;
                refund.since = now();
            }
        }
    }
    if state.near.hood_usdg(refund_wallet(&current)).await? > 0 {
        result.stage = "sign".into();
    } else if now() >= refund.since.saturating_add(REFUND_LOOK_MS) {
        let symbol = current.asset.as_ref().map_or("coin", |a| a.symbol.as_str());
        result.state = "failed".into();
        result.error = Some(if sale {
            format!("The sale didn't go through, so your {symbol} is back in your wallet.")
        } else {
            REFUNDED.into()
        });
    }
    current.refund = Some(refund);
    current.status = result.clone();
    state.near.save_intent(id, current).await?;
    Ok(result)
}
// What a refunded Robinhood buy says once its money is back in Trading.
async fn refunded(current: &StoredIntent, back: u128) -> String {
    let currency = current
        .relay
        .as_ref()
        .map(|l| l.currency.as_str())
        .filter(|c| !c.is_empty())
        .unwrap_or("USD");
    match app_balance::fx_rate(currency).await {
        Ok(rate) => format!(
            "The price moved, so this buy was refunded. {} is back in your trading balance.",
            markets::say_money(back, currency, rate)
        ),
        Err(_) => REFUNDED.into(),
    }
}
// Relay's quote for bringing back all the USDG the wallet holds, kept while it has two minutes or
// more to be signed in; asking after that makes a fresh one.
async fn refund_move(
    state: &AppState,
    user: &app_balance::VerifiedWallets,
    current: &mut StoredIntent,
) -> Result<RefundMove, ApiError> {
    let mut refund = current
        .refund
        .clone()
        .ok_or_else(|| conflict("nothing to sign for this intent"))?;
    if let Some(moved) = refund
        .moved
        .clone()
        .filter(|m| signable_for(&m.typed_data) >= 120)
    {
        return Ok(moved);
    }
    let solana = trading_wallet(user)
        .ok_or_else(|| conflict("Your wallet is still being set up. Try again in a moment."))?;
    let evm = refund_wallet(current).to_owned();
    let held = state.near.hood_usdg(&evm).await?;
    if held == 0 {
        // Already moved by another try: back to looking, which settles what happened.
        refund.moved = None;
        refund.since = now();
        current.refund = Some(refund);
        current.status.stage = "refund".into();
        return Err(conflict("Your refund is already on its way back."));
    }
    let quote = state
        .relay_link
        .hood_usdg_to_solana(&evm, solana, held)
        .await
        .map_err(|error| {
            eprintln!("refund: Relay didn't quote ({error})");
            venue("Couldn't bring your refund back right now. It's safe; try again shortly.")
        })?;
    let moved = RefundMove {
        request_id: quote.request_id,
        typed_data: quote.typed_data,
        api: quote.api,
        held,
        back: quote.amount_out_units,
    };
    refund.moved = Some(moved.clone());
    current.refund = Some(refund);
    Ok(moved)
}
// The phone's approval of bringing a refund back: checked against the quote it was given, then
// handed to Relay. Handed first, so a repeated report can't hand it over twice; an unanswered
// hand-off is followed through Relay and the approval's deadline.
async fn refund_signed(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
    mut current: StoredIntent,
    body: markets::Submission,
) -> Result<markets::IntentStatus, ApiError> {
    let mut refund = current
        .refund
        .clone()
        .ok_or_else(|| conflict("nothing to sign for this intent"))?;
    let moved = refund
        .moved
        .clone()
        .ok_or_else(|| conflict("nothing to sign for this intent"))?;
    let [approval] = body.signed.as_slice() else {
        return Err(bad("signed report does not match the refund plan"));
    };
    if !body.sent.is_empty() || approval.index != 0 {
        return Err(bad("signed report does not match the refund plan"));
    }
    let signature = gasless::verify(
        state,
        headers,
        refund_wallet(&current),
        &moved.typed_data,
        &approval.transaction,
    )
    .await
    .map_err(|reason| {
        eprintln!("intent {id}: refund approval refused: {reason}");
        bad("That approval doesn't match your refund. Try again.")
    })?;
    refund.handed = true;
    current.refund = Some(refund.clone());
    current.status.stage = "refund".into();
    state.near.save_intent(id, current.clone()).await?;
    match state
        .relay_link
        .submit(&moved.request_id, &moved.api, &signature)
        .await
    {
        Ok(()) => {}
        // Relay said no: it won't use this approval, so look again (a fresh quote to sign).
        Err(engine_execution::relay_link::RelayError::Rejected { status, reason })
            if status.is_client_error() =>
        {
            eprintln!("intent {id}: Relay refused the refund ({status}: {reason})");
            refund.handed = false;
            refund.moved = None;
            refund.since = now();
            current.refund = Some(refund);
            state.near.save_intent(id, current.clone()).await?;
        }
        Err(error) => eprintln!("intent {id}: refund hand-off unanswered: {error}"),
    }
    Ok(current.status)
}

// What 1Click says reached the recipient, once settled.
fn delivered(status: &engine_execution::near_intents::Status) -> Option<u128> {
    status
        .swap_details
        .as_ref()?
        .amount_out
        .as_deref()?
        .parse()
        .ok()
}
// Whether the user's deposit to 1Click has landed: Ok(true) once it has, as planned; Ok(false)
// until then; Err with what the user reads when it failed.
async fn deposit_landed(
    state: &AppState,
    current: &StoredIntent,
    hash: &str,
) -> Result<Result<bool, String>, ApiError> {
    if current.from_solana {
        return Ok(
            match state
                .solana_mainnet
                .signature_status(hash)
                .await
                .map_err(venue)?
            {
                // Not seen: it can still land, unless Solana has finalized past the last block
                // its blockhash allowed with no trace of it (known while this server holds that
                // block, from when the payment was planned). Any doubt keeps waiting.
                None => {
                    let gone = match state
                        .solana_mainnet
                        .last_valid_height(&current.expected_data)
                    {
                        Some(last) => state
                            .solana_mainnet
                            .never_landed(hash, last)
                            .await
                            .unwrap_or(false),
                        None => false,
                    };
                    if gone {
                        Err(NOT_SENT.into())
                    } else {
                        Ok(false)
                    }
                }
                Some(Ok(())) => Ok(true),
                Some(Err(_)) => Err(NOT_SENT.into()),
            },
        );
    }
    match current.origin_chain.as_str() {
        "monad" => return chain_deposit_landed(state, current, hash, EvmChain::Monad).await,
        "robinhood" => {
            return chain_deposit_landed(state, current, hash, EvmChain::Robinhood).await
        }
        _ => {}
    }
    let tx = markets::base_rpc(&state.markets, "eth_getTransactionByHash", json!([hash])).await?;
    if tx.is_null() {
        return Ok(Ok(false));
    }
    let field = |name: &str, want: &str| {
        tx[name]
            .as_str()
            .is_some_and(|v| v.eq_ignore_ascii_case(want))
    };
    if !field("from", &current.wallet)
        || !field("to", &current.expected_to)
        || !field("input", &current.expected_data)
    {
        return Ok(Err(
            "reported transaction does not match the deposit plan".into()
        ));
    }
    let receipt =
        markets::base_rpc(&state.markets, "eth_getTransactionReceipt", json!([hash])).await?;
    if receipt.is_null() {
        return Ok(Ok(false));
    }
    if receipt["status"].as_str() != Some("0x1") {
        return Ok(Err(NOT_SENT.into()));
    }
    Ok(Ok(true))
}

// A sale's transfer on Monad or Robinhood Chain: exactly the planned one (from the wallet, to, data
// and value, on that chain), and it succeeded. On Robinhood Chain that's Relay's deposit, which
// can't succeed without the approval before it.
async fn chain_deposit_landed(
    state: &AppState,
    current: &StoredIntent,
    hash: &str,
    chain: EvmChain,
) -> Result<Result<bool, String>, ApiError> {
    let tx = state
        .near
        .evm_call(chain, "eth_getTransactionByHash", json!([hash]))
        .await?;
    if tx.is_null() {
        return Ok(Ok(false));
    }
    if !chain_tx_matches(&tx, current, chain) {
        return Ok(Err(
            "reported transaction does not match the sale plan".into()
        ));
    }
    let receipt = state
        .near
        .evm_call(chain, "eth_getTransactionReceipt", json!([hash]))
        .await?;
    if receipt.is_null() {
        return Ok(Ok(false));
    }
    if receipt["status"].as_str() != Some("0x1") {
        return Ok(Err(format!(
            "The transfer didn't go through, so your {} is still in your wallet.",
            current.asset.as_ref().map_or("coin", |a| a.symbol.as_str())
        )));
    }
    Ok(Ok(true))
}
#[cfg(test)]
fn monad_tx_matches(tx: &Value, current: &StoredIntent) -> bool {
    chain_tx_matches(tx, current, EvmChain::Monad)
}
fn chain_tx_matches(tx: &Value, current: &StoredIntent, chain: EvmChain) -> bool {
    let field = |name: &str, want: &str| {
        tx[name]
            .as_str()
            .is_some_and(|v| v.eq_ignore_ascii_case(want))
    };
    let value = hex_units(&tx["value"]);
    field("from", &current.wallet)
        && field("to", &current.expected_to)
        && (field("input", &current.expected_data)
            || (current.expected_data == "0x" && tx["input"].as_str() == Some("0x")))
        && value.is_some()
        && value == hex_units(&json!(current.expected_value))
        && tx["chainId"].as_str() == Some(chain.id_hex())
}
// The Base transfer to 1Click once an empty gas tank has been topped up (GET /v1/intents/{id}/next).
pub(super) async fn next(
    state: AppState,
    headers: HeaderMap,
    id: String,
) -> Result<Json<Value>, ApiError> {
    let _step = step_guard(&id).await?;
    let user = app_balance::verified_wallets(&state, &headers).await?;
    let mut current = state
        .near
        .get_intent(&id)
        .await?
        .ok_or((StatusCode::NOT_FOUND, "intent not found".into()))?;
    if current.owner != user.user_id {
        return Err((
            StatusCode::FORBIDDEN,
            "intent belongs to another user".into(),
        ));
    }
    if current.status.stage == "sign" {
        if let Some(t) = current.topup.as_ref().filter(|t| t.uid.is_none()) {
            if markets::topup_expired(t) {
                current.topup = Some(markets::prepare_base_topup(&state, &current.wallet).await?);
                current.expires = now() + 180000;
                state.near.save_intent(&id, current.clone()).await?;
            }
            return Ok(Json(
                json!({"transactions":markets::topup_steps(current.topup.as_ref().expect("topup"))}),
            ));
        }
    }
    // A refunded Robinhood trade: the one USDG approval that brings it back to Trading, signed
    // under the trade's confirmation.
    if current.status.stage == "sign"
        && current.status.state == "pending"
        && current.refund.is_some()
    {
        let moved = refund_move(&state, &user, &mut current).await;
        state.near.save_intent(&id, current.clone()).await?;
        let moved = moved?;
        return Ok(Json(
            json!({"transactions":[gasless::step(&moved.typed_data, "robinhood")]}),
        ));
    }
    if current.status.stage == "sign"
        && current.status.state == "pending"
        && current.then_swap.is_some()
    {
        if current.device.as_ref().is_none_or(|d| d.expires <= now()) {
            prepare_buy_step(&state, &headers, &id, &mut current).await?;
            state.near.save_intent(&id, current.clone()).await?;
        }
        return Ok(Json(
            json!({"transactions":current.device.map(|d|d.transactions).unwrap_or_default()}),
        ));
    }
    if current.status.stage == "sign" && current.sell_sui {
        if current.device.as_ref().is_none_or(|d| d.expires <= now()) {
            prepare_sell_step(&state, &headers, &id, &mut current).await?;
            state.near.save_intent(&id, current.clone()).await?;
        }
        return Ok(Json(
            json!({"transactions":current.device.map(|d|d.transactions).unwrap_or_default()}),
        ));
    }
    if !current.gas_topup || current.status.stage != "sign" || current.status.state != "pending" {
        return Err(conflict("nothing to sign for this intent"));
    }
    Ok(Json(json!({"transactions":[{"chain":"base","chainId":8453,
        "to":current.expected_to,"data":current.expected_data,"value":"0"}]})))
}

async fn owned_intents(state: &AppState, owner: &str) -> Result<Vec<StoredIntent>, ApiError> {
    if let Some(pg) = &state.near.postgres {
        pg.query(
            "SELECT payload FROM atlas_near_intents WHERE owner=$1",
            &[&owner],
        )
        .await
        .map_err(internal)?
        .into_iter()
        .map(|row| serde_json::from_str(row.get::<_, &str>(0)).map_err(internal))
        .collect()
    } else {
        Ok(state
            .near
            .intents
            .lock()
            .map_err(internal)?
            .values()
            .filter(|i| i.owner == owner)
            .cloned()
            .collect())
    }
}
pub(super) async fn pending_rows(
    state: &AppState,
    headers: &HeaderMap,
    owner: &str,
) -> Result<Vec<Value>, ApiError> {
    // A closed app stopped polling. Observe deposits again so Home can offer their next phone step.
    let mut refresh = tokio::task::JoinSet::new();
    for intent in owned_intents(state, owner)
        .await?
        .into_iter()
        .filter(|i| {
            i.status.state == "pending"
                && matches!(i.status.stage.as_str(), "fund" | "settle" | "refund")
        })
        .take(16)
    {
        let state = state.clone();
        let headers = headers.clone();
        let id = intent.status.intent_id;
        refresh.spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(8), status(state, headers, id)).await;
        });
    }
    while refresh.join_next().await.is_some() {}
    let mut rows = Vec::new();
    for intent in owned_intents(state, owner).await? {
        let waiting = intent.status.state == "pending" && intent.status.stage == "sign";
        let safe_failure = intent.status.state == "failed"
            && intent.status.stage == "execute"
            && intent.then_swap.is_some()
            && intent.status.error.as_deref().is_some_and(nothing_sent);
        if !waiting && !safe_failure {
            continue;
        }
        if safe_failure
            && !received_funds_available(state, headers, &intent)
                .await
                .unwrap_or(false)
        {
            continue;
        }
        let symbol = intent
            .then_swap
            .as_ref()
            .map(|s| s.symbol.as_str())
            .or_else(|| intent.sale.as_ref().map(|s| s.symbol.as_str()))
            .or_else(|| intent.asset.as_ref().map(|a| a.symbol.as_str()))
            .unwrap_or("Coin");
        rows.push(json!({"intentId":intent.status.intent_id,"assetId":intent.asset_id,"symbol":symbol,
            "kind":if intent.refund.is_some(){"refund"}else if intent.sell_sui{"sell"}else if intent.withdraw.is_some(){"withdraw"}else{"buy"},"stage":intent.status.stage,"error":intent.status.error}));
    }
    Ok(rows)
}
async fn received_funds_available(
    state: &AppState,
    headers: &HeaderMap,
    intent: &StoredIntent,
) -> Result<bool, ApiError> {
    let swap = intent
        .then_swap
        .as_ref()
        .ok_or_else(|| conflict("Nothing received to finish"))?;
    let owner = intent
        .ref_wallet
        .as_deref()
        .or(intent.sui_wallet.as_deref())
        .ok_or_else(|| conflict("Receiving wallet unavailable"))?;
    if swap.network == "near" {
        let native = near_native(state, owner).await?;
        let wrapped = ft_balance(state, WRAP_NEAR, owner).await?;
        let room = near_ref_room(state, owner).await?;
        return Ok(wrapped + native.saturating_sub(room) >= swap.sui_in);
    }
    let balance = bridge(state, headers, "/sui/balance", json!({})).await?;
    Ok(balance["address"].as_str() == Some(owner)
        && balance["result"]["totalBalance"]
            .as_str()
            .and_then(|s| s.parse::<u128>().ok())
            .is_some_and(|held| held.saturating_sub(SUI_GAS_RESERVE) >= swap.sui_in))
}
pub(super) async fn resume(
    state: AppState,
    headers: HeaderMap,
    id: String,
) -> Result<Json<Value>, ApiError> {
    let _step = step_guard(&id).await?;
    let user = app_balance::verified_wallets(&state, &headers).await?;
    let mut intent = state
        .near
        .get_intent(&id)
        .await?
        .filter(|i| i.owner == user.user_id)
        .ok_or((StatusCode::NOT_FOUND, "Purchase not found".into()))?;
    let failed = intent.status.state == "failed"
        && intent.status.stage == "execute"
        && intent.status.error.as_deref().is_some_and(nothing_sent)
        && intent.then_swap.is_some();
    if failed {
        if !received_funds_available(&state, &headers, &intent).await? {
            return Err(conflict(
                "This purchase's received funds have already been used. Check your asset balance.",
            ));
        }
        intent.status.stage = "sign".into();
        intent.status.state = "pending".into();
        intent.status.error = None;
        intent.device = None;
    }
    if intent.status.stage != "sign" || intent.status.state != "pending" {
        return Err(conflict("This purchase is not waiting for approval"));
    }
    // Returning to Home is a fresh confirmation: show today's output and don't collect new cash.
    if let Some(mut swap) = intent.then_swap.clone() {
        let q = bridge(
            &state,
            &headers,
            if swap.network == "near" {
                "/near/ref/quote"
            } else {
                "/sui/quote"
            },
            if swap.network == "near" {
                json!({"token":swap.coin_type,"amount":swap.sui_in.to_string()})
            } else {
                json!({"coinType":swap.coin_type,"amount":swap.sui_in.to_string()})
            },
        )
        .await?;
        swap.expected_out = q["amountOut"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| venue("Fresh price unavailable"))?;
        intent.then_swap = Some(swap);
        intent.device = None;
        state.near.save_intent(&id, intent.clone()).await?;
        prepare_buy_step(&state, &headers, &id, &mut intent).await?;
    } else if intent.sell_sui {
        prepare_sell_step(&state, &headers, &id, &mut intent).await?;
    } else {
        drop(_step);
        let next = next(state.clone(), headers.clone(), id.clone()).await?.0;
        // A refund waiting on Robinhood Chain: what comes back to Trading, and Relay's few cents.
        let refund = state.near.get_intent(&id).await?.and_then(|i| {
            let currency = i.relay.map(|l| l.currency).filter(|c| !c.is_empty());
            i.refund.and_then(|r| r.moved).map(|m| (m, currency))
        });
        if let Some((moved, currency)) = refund {
            let currency = currency.unwrap_or_else(|| "USD".into());
            let rate = app_balance::fx_rate(&currency).await?;
            let say = |units| markets::say_money(units, &currency, rate);
            let expires = (now() + 120_000)
                .min((now() / 1000 + signable_for(&moved.typed_data)).saturating_sub(10) * 1000);
            return Ok(Json(
                json!({"intentId":id,"stage":"sign","kind":"move","summary":[
                    {"label":"You move","value":say(moved.held)},
                    {"label":"Arrives in Trading","value":say(moved.back)},
                    {"label":"Fee","value":say(moved.held.saturating_sub(moved.back))}],
                "transactions":next["transactions"],"expiresAtUnixMs":expires}),
            ));
        }
        let (kind, finish, value) = match &intent.withdraw {
            Some(w) => (
                "withdraw",
                "Finish withdrawal",
                format!("To {}", short_address(&w.address)),
            ),
            None => (
                "buy",
                "Finish purchase",
                "No new purchase payment".to_string(),
            ),
        };
        return Ok(Json(
            json!({"intentId":id,"stage":"sign","kind":kind,"summary":[{"label":finish,"value":value}],
            "transactions":next["transactions"],"expiresAtUnixMs":now()+120000}),
        ));
    }
    let steps = intent
        .device
        .as_ref()
        .ok_or_else(|| conflict("Preparation unavailable"))?;
    let output = intent.then_swap.as_ref().map(|s| {
        format!(
            "{} {}",
            markets::format_units(s.expected_out, s.decimals),
            s.symbol
        )
    });
    let plan = json!({"intentId":id,"stage":"sign","kind":if intent.sell_sui{"sell"}else{"buy"},
        "summary":[{"label":"New cash payment","value":"None — use the funds already received"},{"label":"You get about","value":output.unwrap_or("Cash from your sale".into())}],
        "transactions":steps.transactions,"expiresAtUnixMs":steps.expires});
    state.near.save_intent(&id, intent).await?;
    Ok(Json(plan))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_robinhood_coin_is_a_meme_never_its_cash_or_gas() {
        let at = |symbol: &str, decimals: u64, coingecko: Option<&str>| {
            serde_json::json!({"symbol":symbol,"name":"Commander Vrax","decimals":decimals,
                "image_url":"https://coin-images.coingecko.com/x.png","coingecko_coin_id":coingecko})
        };
        let vrax = "0x94641b97010608c3827fb058074889f19868ff33";
        let coin =
            super::hood_dex_coin_from(vrax, &at("VRAX", 18, Some("commander-vrax-2")), 0.0024)
                .unwrap();
        assert_eq!(coin.token.asset_id, format!("hood:{vrax}"));
        assert_eq!(
            (coin.token.blockchain.as_str(), coin.token.decimals),
            ("hood", 18)
        );
        assert!(coin.listed && super::supported(&coin.token));
        assert_eq!(super::token_usd(&coin.token), 0.0024);
        // Unlisted is fine (flagged), but cash, gas and unpriced coins aren't coins here.
        assert!(
            !super::hood_dex_coin_from(vrax, &at("VRAX", 18, None), 0.0024)
                .unwrap()
                .listed
        );
        for symbol in ["USDG", "USDe", "xUSD", "WETH", "ETH"] {
            assert!(super::hood_dex_coin_from(vrax, &at(symbol, 18, None), 1.0).is_none());
        }
        assert!(super::hood_dex_coin_from(vrax, &at("VRAX", 18, None), 0.0).is_none());
        assert!(super::hood_dex_coin_from(
            engine_execution::relay_link::ROBINHOOD_USDG,
            &at("GDOLLAR", 6, None),
            1.0
        )
        .is_none());
    }

    #[tokio::test]
    #[ignore = "reads live GeckoTerminal, DexScreener and Robinhood Chain; no signing"]
    async fn a_pasted_robinhood_contract_or_its_name_finds_the_coin() {
        let near = super::NearState::new().await.unwrap();
        let vrax = "0x94641b97010608C3827fB058074889f19868FF33";
        let coin = near
            .hood_dex_coin(vrax)
            .await
            .expect("VRAX by its contract");
        assert_eq!(
            (coin.token.symbol.as_str(), coin.token.decimals),
            ("VRAX", 18)
        );
        assert_eq!(
            coin.token.asset_id,
            format!("hood:{}", vrax.to_ascii_lowercase())
        );
        assert!(coin.listed && super::token_usd(&coin.token) > 0.0);
        // When GeckoTerminal is busy, DexScreener and the chain say the same.
        let backup = near
            .hood_dexscreener_coin(&vrax.to_ascii_lowercase())
            .await
            .expect("VRAX from DexScreener");
        assert_eq!(
            (backup.token.symbol.as_str(), backup.token.decimals),
            ("VRAX", 18)
        );
        assert!(!backup.listed);
        // Cash isn't a coin here.
        assert!(near
            .hood_dex_coin(engine_execution::relay_link::ROBINHOOD_USDG)
            .await
            .is_none());
        // By name: the real one, not the look-alikes.
        let found = super::hood_search_coins(&near, "vrax").await;
        assert_eq!(
            found.first().and_then(|c| c.token.contract_address.clone()),
            Some(vrax.to_ascii_lowercase())
        );
        assert!(found.iter().all(|c| c.listed));
    }

    #[test]
    fn a_refund_comes_from_the_robinhood_wallet_that_holds_it() {
        // Intents saved before refunds existed read back with none.
        let buy: super::StoredIntent = serde_json::from_value(serde_json::json!({
            "owner":"u","wallet":"SolanaWallet","expected_to":"","expected_data":"",
            "deposit_address":"","deposit_memo":null,"expires":0,"ref_wallet":"0xbuyer",
            "status":{"intentId":"i","stage":"settle","state":"pending","txIds":[],"error":null},
            "relay":{"request_id":"0x1","expected_out":1}}))
        .unwrap();
        assert!(buy.refund.is_none());
        assert_eq!(buy.relay.as_ref().unwrap().currency, "");
        // A buy's refund is in the wallet it bought into; a sale's in the wallet it sold from.
        assert_eq!(super::refund_wallet(&buy), "0xbuyer");
        let mut sale = buy.clone();
        sale.origin_chain = "robinhood".into();
        sale.wallet = "0xseller".into();
        assert_eq!(super::refund_wallet(&sale), "0xseller");
    }

    #[test]
    fn a_refund_approval_is_signable_only_before_its_deadline() {
        let now = super::now() / 1000;
        let at = |deadline: serde_json::Value| {
            super::signable_for(&serde_json::json!({"message":{"validBefore":deadline}}))
        };
        assert!(at(serde_json::json!((now + 300).to_string())) >= 299);
        assert!(at(serde_json::json!(now + 300)) >= 299);
        assert_eq!(at(serde_json::json!(now - 1)), 0);
        assert_eq!(super::signable_for(&serde_json::json!({})), 0);
    }

    #[test]
    fn a_relay_deposit_cannot_exceed_the_reviewed_fee() {
        assert!(super::confirmed_relay_fee(20_000, Some(80_000)).is_err());
        assert!(super::confirmed_relay_fee(0, Some(1)).is_err());
        assert_eq!(
            super::confirmed_relay_fee(20_000, Some(20_000)).unwrap(),
            20_000
        );
        assert_eq!(
            super::confirmed_relay_fee(20_000, Some(15_000)).unwrap(),
            15_000
        );
        assert_eq!(super::confirmed_relay_fee(20_000, None).unwrap(), 20_000);
    }

    #[test]
    fn wallet_withdrawal_fees_go_on_top_of_the_requested_payout() {
        // At 1,000 naira per dollar: 5,000 for them, 350 in fees, 5,350 from cash.
        let payout = 5_000_000;
        let input = 5_350_000;
        let fee = super::withdraw_cost(input, payout).unwrap();
        assert_eq!(super::money(payout, "NGN", 1_000_000_000)["amount"], "5000");
        assert_eq!(super::money(fee, "NGN", 1_000_000_000)["amount"], "350");
        assert_eq!(super::money(input, "NGN", 1_000_000_000)["amount"], "5350");
        assert!(super::withdraw_cost(payout - 1, payout).is_err());
    }

    #[test]
    fn withdrawal_payout_rounds_up_to_a_whole_coin_unit() {
        let mut token: engine_execution::near_intents::Token = serde_json::from_value(
            serde_json::json!({"assetId":"cash","blockchain":"base","symbol":"USDC",
                "decimals":6,"contractAddress":null,"price":0.999993,"coingeckoId":null}),
        )
        .unwrap();
        assert_eq!(
            super::withdraw_units(3_333_334, &token, true).unwrap(),
            3_333_334
        );
        token.decimals = 2;
        assert_eq!(super::withdraw_units(3_333_334, &token, true).unwrap(), 334);
        token.decimals = 9;
        token.price = Some(serde_json::json!("1.18"));
        assert_eq!(
            super::withdraw_units(3_333_334, &token, false).unwrap(),
            2_824_859_323
        );
        token.price = Some(serde_json::json!(0));
        assert!(super::withdraw_units(1_000_000, &token, false).is_err());
        token.decimals = 255;
        assert!(super::withdraw_units(1_000_000, &token, true).is_err());
    }

    #[test]
    fn exact_payout_quotes_include_fees_without_reducing_the_recipient_amount() {
        // Captured from 1Click EXACT_OUTPUT Base USDC -> Solana USDC, 2026-10-04 (dry).
        let mut q: engine_execution::near_intents::Quote = serde_json::from_value(
            serde_json::json!({"amountIn":"3411397","minAmountIn":"3377283",
                "amountOut":"3333334","minAmountOut":"3333334","amountOutUsd":"3.333334000000",
                "timeEstimate":32}),
        )
        .unwrap();
        assert_eq!(
            super::withdraw_input(&q, 3_333_334, None).unwrap(),
            3_411_397
        );
        assert_eq!(super::withdraw_cost(3_411_397, 3_333_334).unwrap(), 78_063);
        assert!(super::withdraw_input(&q, 3_333_334, Some(3_411_396)).is_err());
        assert!(super::withdraw_input(&q, 3_333_334, Some(3_411_397)).is_ok());
        assert!(super::withdraw_input(&q, 3_333_334, Some(3_500_000)).is_ok());
        q.min_amount_out = Some("3300000".into());
        assert!(super::withdraw_input(&q, 3_333_334, None).is_err());
        q.min_amount_out = Some("3333334".into());
        q.amount_out = "3300000".into();
        assert!(super::withdraw_input(&q, 3_333_334, None).is_err());
        q.amount_out = "3333334".into();
        q.amount_in = "0".into();
        assert!(super::withdraw_input(&q, 3_333_334, None).is_err());
    }

    #[tokio::test]
    #[ignore = "live mainnet 1Click dry quotes; no transaction is signed or sent"]
    async fn wallet_withdrawal_dry_quotes_keep_exact_payout() {
        let client = engine_execution::near_intents::Client::new(None).unwrap();
        let deadline = super::deadline_utc(180);
        let solana = "9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM";
        let base = "0xEe8646AF9e1DDA672716389aB64a7bD0Fd202ba7";
        for (origin, network, recipient, refund) in [
            (super::BASE_USDC_1CLICK, "solana-usdc", solana, base),
            (super::SOLANA_USDC_1CLICK, "base-usdc", base, solana),
        ] {
            let option = super::withdraw_options().find(|o| o.id == network).unwrap();
            let request = super::withdraw_request(
                origin,
                option,
                "3333334",
                recipient,
                refund,
                &deadline,
                "atlasfees.near".into(),
                true,
            );
            let q = client
                .quote(&request)
                .await
                .expect("live exact-output quote");
            let input = super::withdraw_input(&q, 3_333_334, None).unwrap();
            let fee = super::withdraw_cost(input, 3_333_334).unwrap();
            println!("dry {network}: recipient=3333334, cash_debit={input}, fee_and_buffer={fee}; no funds moved");
        }
    }

    #[test]
    fn withdrawals_take_one_percent_and_check_the_address_first() {
        // ₦1,000 at ₦1,500 a dollar is about $0.67: Atlas keeps 1% of it.
        assert_eq!(super::withdraw_fee(666_666), 6_666);
        assert_eq!(super::withdraw_fee(10_000_000), 100_000);
        let fits = super::address_fits;
        assert!(fits(
            "Solana",
            "9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM"
        ));
        assert!(!fits(
            "Solana",
            "0x4838b106fce9647bdf1e7877bf73ce8b0bad5f97"
        ));
        assert!(fits(
            "BNB Chain",
            "0x4838b106fce9647bdf1e7877bf73ce8b0bad5f97"
        ));
        assert!(!fits(
            "Base",
            "9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM"
        ));
        assert!(fits("Tron", "TN3W4H6rK2ce4vX9YnFQHwKENnHjoxb3m9"));
        assert!(!fits("Tron", "0x4838b106fce9647bdf1e7877bf73ce8b0bad5f97"));
        assert!(fits("NEAR", "bob.near"));
        assert!(fits(
            "Bitcoin",
            "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        ));
        assert!(!fits("Bitcoin", "bc1 q"));
        assert!(!fits("Solana", ""));
        assert_eq!(
            super::least_units("Amount is too low for bridge, try at least 7421581"),
            Some(7_421_581)
        );
        assert_eq!(super::least_units("recipient is not valid"), None);
        // Where Atlas's share of the fee may go.
        assert_eq!(
            super::fee_recipient(" AtlasFees.near "),
            Some("atlasfees.near".into())
        );
        assert_eq!(
            super::fee_recipient("0x4838B106FCe9647Bdf1E7877BF73cE8B0BAD5f97").as_deref(),
            Some("0x4838b106fce9647bdf1e7877bf73ce8b0bad5f97")
        );
        assert!(super::fee_recipient(&"ab".repeat(32)).is_some());
        assert!(super::fee_recipient("atlas.tg").is_none());
        assert!(super::fee_recipient("").is_none());
    }

    #[test]
    fn every_withdrawal_coin_is_listed_once_and_carries_atlas_fee() {
        let ids: Vec<_> = super::withdraw_options().map(|o| o.id).collect();
        let unique: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(ids.len(), unique.len());
        assert_eq!(&ids[..2], ["solana-usdc", "base-usdc"]);
        let option = super::withdraw_options()
            .find(|o| o.id == "tron-usdt")
            .unwrap();
        let request = super::withdraw_request(
            super::SOLANA_USDC_1CLICK,
            option,
            "10000000",
            "TN3W4H6rK2ce4vX9YnFQHwKENnHjoxb3m9",
            "9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM",
            "2026-10-03T12:00:00Z",
            "atlasfees.near".into(),
            true,
        );
        let body = serde_json::to_value(&request).unwrap();
        assert_eq!(
            body["appFees"],
            serde_json::json!([{"recipient":"atlasfees.near","fee":100}])
        );
        assert_eq!(body["swapType"], "EXACT_OUTPUT");
        assert_eq!(body["amount"], "10000000");
        assert_eq!(body["slippageTolerance"], 100);
        assert_eq!(body["recipient"], "TN3W4H6rK2ce4vX9YnFQHwKENnHjoxb3m9");
        assert_eq!(body["destinationAsset"], option.asset_id);
        assert_eq!(body["refundType"], "ORIGIN_CHAIN");
        // A buy carries no app fee at all.
        let buy = engine_execution::near_intents::QuoteRequest::exact_input(
            "a", "b", "1", "r", "f", "d", true,
        );
        assert!(serde_json::to_value(&buy).unwrap().get("appFees").is_none());
    }

    #[test]
    fn a_deposit_sends_enough_for_what_was_typed_to_land() {
        // 32 USDT that brought $31.80 (fees and route cost) for $32 typed: send a little more.
        let units = super::units_for(32_000_000, 31_800_000, 32_000_000);
        assert!(units * 31_800_000 / 32_000_000 >= 32_000_000);
        assert!(units < 32_400_000);
        // Already enough, or no answer to go by: unchanged.
        assert_eq!(
            super::units_for(32_000_000, 32_100_000, 32_000_000),
            32_000_000
        );
        assert_eq!(super::units_for(32_000_000, 0, 32_000_000), 32_000_000);
    }

    #[test]
    fn a_summary_shows_the_start_and_end_of_an_address() {
        assert_eq!(
            super::short_address("9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM"),
            "9WzDXw…AWWM"
        );
        assert_eq!(super::short_address("bob.near"), "bob.near");
        assert_eq!(super::short_units("0.062153587"), "0.062153");
        assert_eq!(super::short_units("6.500000"), "6.5");
        assert_eq!(super::short_units("12"), "12");
    }

    #[tokio::test]
    async fn a_slow_provider_keeps_the_deep_result_from_another_provider() {
        let found = super::collect_search_sources(
            std::time::Duration::from_millis(20),
            async { Ok(super::SearchAssets::empty()) },
            async {
                Ok(super::SearchAssets {
                    assets: vec![serde_json::json!({"symbol":"DEEP"})],
                    complete: true,
                })
            },
            std::future::pending(),
        )
        .await;
        assert_eq!(found.assets[0]["symbol"], "DEEP");
        assert!(!found.complete);
    }

    #[tokio::test]
    async fn failed_sources_are_distinct_from_a_real_empty_search() {
        let failed = super::collect_search_sources(
            std::time::Duration::from_millis(20),
            async { Err(super::venue("provider unavailable")) },
            async { Ok(super::SearchAssets::empty()) },
            async { Ok(super::SearchAssets::empty()) },
        )
        .await;
        assert!(failed.assets.is_empty());
        assert!(!failed.complete);
        let empty = super::collect_search_sources(
            std::time::Duration::from_millis(20),
            async { Ok(super::SearchAssets::empty()) },
            async { Ok(super::SearchAssets::empty()) },
            async { Ok(super::SearchAssets::empty()) },
        )
        .await;
        assert!(empty.assets.is_empty());
        assert!(empty.complete);
    }

    #[tokio::test]
    #[ignore = "reads live DexScreener and Sui metadata; no signatures or transactions"]
    async fn live_deep_search() {
        let state = super::NearState::new().await.unwrap();
        for query in ["deep", "DEEP", "DeepBook"] {
            let at = std::time::Instant::now();
            let found = super::search_sui_unlisted(&state, query, "USD", 1_000_000)
                .await
                .unwrap();
            assert!(
                found.assets.iter().any(|row| row["symbol"] == "DEEP"),
                "{query}: no DEEP result"
            );
            println!(
                "{query}: DEEP found in {}ms, complete={}",
                at.elapsed().as_millis(),
                found.complete
            );
        }
    }

    #[tokio::test]
    async fn preparing_and_reporting_the_same_intent_are_serialised() {
        let first = super::step_guard("shared-test").await.unwrap();
        let waiting = tokio::spawn(async { super::step_guard("shared-test").await.unwrap() });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        drop(first);
        let guard = waiting.await.unwrap();
        drop(guard);
    }
    #[test]
    fn a_prepared_batch_becomes_one_phone_approval_for_each_exact_request() {
        let body = serde_json::json!({"prepareId":"00000000-0000-0000-0000-000000000000","expiresAtUnixMs":123,
            "requests":[{"body":{"params":{"bytes":"0x01"}}},{"body":{"params":{"bytes":"0x02"}}}]});
        let step = super::prepared_step(&body, "/near/ref/commit", "buy").unwrap();
        assert_eq!(step.transactions.len(), 2);
        assert_eq!(step.transactions[1]["request"], body["requests"][1]);
        assert_eq!(step.commit_path, "/near/ref/commit");
    }

    #[test]
    fn only_a_failed_sui_buy_can_resume_whatever_its_error() {
        let mut intent: StoredIntent = serde_json::from_value(json!({
            "owner":"o","wallet":"w","expected_to":"t","expected_data":"0x",
            "deposit_address":"d","deposit_memo":null,"expires":1,
            "then_swap":{"network":"sui","coin_type":"0x2::coin::COIN","symbol":"COIN","name":"Coin",
                "decimals":9,"icon_url":null,"sui_in":100,"expected_out":200},
            "status":{"intentId":"near-intent-test","stage":"execute","state":"failed","txIds":["deposit"],
                "error":"Sui RPC suix_getBalance: Method not found"}
        })).unwrap();
        assert!(recoverable_sui(&intent));
        assert_eq!(
            short_reason("Sui swap unavailable: 400 Invalid JWT token provided; nothing was sent"),
            "400 Invalid JWT token provided; nothing was sent"
        );
        intent.status.state = "pending".into();
        assert!(!recoverable_sui(&intent));
        intent.status.state = "filled".into();
        assert!(!recoverable_sui(&intent));
        // The wording no longer decides: the wallet's SUI is read on-chain before any resume.
        intent.status.state = "failed".into();
        intent.status.error = Some("submit timed out".into());
        assert!(recoverable_sui(&intent));
        intent.then_swap.as_mut().unwrap().network = "near".into();
        assert!(!recoverable_sui(&intent));
        intent.then_swap.as_mut().unwrap().network = "sui".into();
        intent.sell_sui = true;
        assert!(!recoverable_sui(&intent));
    }
    #[test]
    fn grpc_coin_addresses_match_short_catalog_addresses() {
        assert_eq!(
            super::sui_coin_key("0x2::sui::SUI"),
            super::sui_coin_key(&format!("0x{:0>64}::sui::SUI", "2"))
        );
        assert_ne!(
            super::sui_coin_key("0x2::sui::SUI"),
            super::sui_coin_key("0x3::sui::SUI")
        );
    }

    use super::*;

    #[test]
    fn a_near_sale_room_covers_what_near_checks_before_running_it() {
        // NEAR's rule (nearcore calculate_tx_cost): send fees at the gas price, prepaid gas and execution
        // fees at max(gas price, min_gas_purchase_price), plus deposits, must fit the balance, and the
        // account's storage must remain.
        let p = NearPrices {
            gas: 100_000_000,
            per_byte: 10_000_000_000_000_000_000,
            purchase: 1_000_000_000,
        };
        let t = 1_000_000_000_000u128;
        let storage = 182 * p.per_byte;
        let registrations = 250 * p.per_byte;
        let cost = |prepaid: u128, amount: u128| {
            9 * t / 10 * p.gas + (prepaid + 33 * t / 10) * p.purchase + amount + registrations + 1
        };
        // Live failure, 2026-10-23: 0.452112466879… NEAR with the old room and 100 Tgas prepaid.
        let balance = 452_112_466_879_251_254_768_118u128;
        let old_room = 432 * p.per_byte + 110 * t * p.gas + 1;
        assert!(cost(100 * t, balance - old_room) > balance);
        // Now: 14 Tgas prepaid at most, and the room NEAR holds back.
        let room = sale_room(182, p);
        assert!(balance - cost(14 * t, balance - room) >= storage);
    }

    #[test]
    fn a_ref_swap_has_the_near_it_prepays_and_never_less_than_the_heaviest_swap_seen() {
        let t = 1_000_000_000_000u128;
        let p = NearPrices {
            gas: 100_000_000,
            per_byte: 10_000_000_000_000_000_000,
            purchase: 1_000_000_000,
        };
        // Mainnet 2026-12-03: the token's share (42, meta-pool.near) + Ref's burn (9.7) + its reserved
        // steps (50 with its oracle update), with room to spare.
        assert!(NEAR_REF_SWAP_GAS >= 102 * t + 40 * t);
        let room = ref_swap_room(182, p);
        assert_eq!(
            room,
            182 * p.per_byte + NEAR_REF_REGISTRATIONS + t * p.gas + 152 * t * p.purchase + 1
        );
        // What failed: 180 Tgas held back 0.18 NEAR against a 0.03 NEAR top-up.
        assert!(180 * t * p.purchase > 30_000_000_000_000_000_000_000);
        // The NEAR bought first now covers the swap, and the cash-out after it.
        assert!(room > NEAR_GAS_RESERVE && room > sale_room(182, p));
        assert_eq!(
            room.max(NEAR_GAS_RESERVE)
                .saturating_sub(20_000_000_000_000_000_000_000),
            room - 20_000_000_000_000_000_000_000
        );
    }

    #[test]
    fn a_swap_sale_keeps_only_the_quoted_gas_from_its_proceeds() {
        let sale = |network: &str, keep| SuiSale {
            network: network.into(),
            coin_type: "c".into(),
            symbol: "C".into(),
            name: "C".into(),
            decimals: 18,
            icon_url: None,
            amount: 1,
            minimum_sui: 1,
            keep,
        };
        // 0.2 NEAR of Ref proceeds. A full reserve: nothing kept (it used to keep 0.05 NEAR every time).
        let near = 200_000_000_000_000_000_000_000;
        assert_eq!(cashout_after_gas(near, Some(&sale("near", Some(0)))), near);
        // Missing 0.02 NEAR of it: only that.
        assert_eq!(
            cashout_after_gas(
                near,
                Some(&sale("near", Some(20_000_000_000_000_000_000_000)))
            ),
            180_000_000_000_000_000_000_000
        );
        // Sales quoted before `keep`: the whole reserve, as then.
        assert_eq!(
            cashout_after_gas(near, Some(&sale("near", None))),
            near - NEAR_GAS_RESERVE
        );
        assert_eq!(
            cashout_after_gas(100_000_000, Some(&sale("sui", None))),
            100_000_000 - SUI_GAS_RESERVE
        );
    }
    #[test]
    fn sui_prices_come_from_pairs_that_price_the_coin() {
        let deep = "0xdeeb7a4662eec9f2f3def03fb937a663dddaa2e215b8078a284d026b7946c270::deep::DEEP";
        let pairs = json!([
            {"baseToken":{"address":"0x2::sui::SUI"},"quoteToken":{"address":deep},"priceUsd":"3.10","liquidity":{"usd":9_000_000.0}},
            {"baseToken":{"address":deep},"priceUsd":"0.0236","liquidity":{"usd":800_000.0}},
            {"baseToken":{"address":deep},"priceUsd":"0.0240","liquidity":{"usd":20_000.0}},
        ]);
        assert_eq!(best_sui_price(&pairs, deep), Some(0.0236));
        assert_eq!(best_sui_price(&json!([]), deep), None);
        assert_eq!(best_sui_price(&json!({"error":"rate limited"}), deep), None);
    }
    #[test]
    #[ignore = "live dry Ref quotes; no signing"]
    fn live_ref_quotes() {
        let output = std::process::Command::new("node")
            .args(["privy-bridge/live-assets.mjs", "near"])
            .output()
            .expect("node must be available");
        println!("{}", String::from_utf8_lossy(&output.stdout));
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    fn token(
        chain: &str,
        symbol: &str,
        contract: Option<&str>,
        decimals: u32,
        price: f64,
    ) -> Token {
        Token {
            asset_id: format!("nep141:{symbol}"),
            blockchain: chain.into(),
            symbol: symbol.into(),
            decimals,
            contract_address: contract.map(str::to_owned),
            price: Some(json!(price)),
            coingecko_id: None,
        }
    }
    #[test]
    fn nothing_is_bought_on_a_chain_atlas_cant_sell_from() {
        for chain in ["near", "monad", "sui"] {
            assert!(supported(&token(chain, "COIN", None, 18, 1.0)), "{chain}");
            assert!(sell_route(chain).is_some());
        }
        for chain in ["eth", "base", "sol", "arb", "btc", "aptos"] {
            assert!(!supported(&token(chain, "COIN", None, 18, 1.0)), "{chain}");
        }
        // Cash itself isn't traded.
        assert!(!supported(&token(
            "monad",
            "USDC",
            Some("0x754704bc059f8c67012fed69bc8a327a5aafb603"),
            6,
            1.0
        )));
    }
    #[test]
    fn a_sale_short_of_near_buys_just_enough_first() {
        // 8 Oct, NEAR $5.13: an empty wallet gets 0.05 NEAR, with room for the swap's price.
        assert_eq!(gas_usdc(NEAR_GAS_RESERVE, 5.13), 294_975);
        // A buy's gas top-up is priced at the deposit's own rate, plus 5%: 0.02 SUI when ₦1,200
        // ($0.88) buys 0.25 SUI costs about 7.4 cents, on top of the 88.
        assert_eq!(gas_cost(20_000_000, 883_652, 250_000_000), 74_228);
        assert_eq!(gas_cost(0, 883_652, 250_000_000), 0);
        assert_eq!(gas_cost(20_000_000, 883_652, 0), 0);
        // Nearly there: still 1Click's smallest swap, $0.15.
        assert_eq!(gas_usdc(NEAR_GAS_RESERVE / 50, 5.13), NEAR_GAS_MIN_USDC);
    }
    #[test]
    fn once_its_near_lands_the_intent_becomes_the_sale() {
        let token = |symbol: &str| Token {
            asset_id: format!("nep141:{symbol}.near"),
            blockchain: "near".into(),
            symbol: symbol.into(),
            decimals: 18,
            contract_address: Some(format!("{symbol}.near")),
            price: None,
            coingecko_id: None,
        };
        let mut intent: StoredIntent = serde_json::from_value(json!({
            "owner":"alice","wallet":"SolanaPayer","expected_to":"0xdeposit","expected_data":"",
            "deposit_address":"0xdeposit","deposit_memo":null,"expires":0,
            "status":{"intentId":"intent-1","stage":"settle","state":"pending","txIds":["gas-tx","1click-tx"],"error":null},
            "from_solana":true,"gas_request_id":"jup","amount":295000,"minimum_out":50
        }))
        .unwrap();
        intent.asset = Some(token("wrap"));
        become_sale(
            &mut intent,
            PendingSale {
                wallet: "0xcash".into(),
                near_wallet: "aa".repeat(32),
                asset: token("blackdragon"),
                asset_id: "near:ref:blackdragon.near".into(),
                amount: 10,
                minimum_out: 9,
                sale: None,
            },
        );
        assert!(intent.sell_sui && intent.then_sell.is_none());
        assert_eq!(
            (intent.status.stage.as_str(), intent.status.state.as_str()),
            ("sign", "pending")
        );
        // A Ref sale's swap comes first exactly when it has no transaction yet.
        assert!(intent.status.tx_ids.is_empty());
        assert_eq!(intent.wallet, "0xcash");
        assert!(
            intent.deposit_address.is_empty()
                && !intent.from_solana
                && intent.gas_request_id.is_none()
        );
        assert!(!intent.sale_permission_used && intent.expires > now());
        assert_eq!(intent.gas_bought, 295_000);
    }
    #[test]
    fn a_near_coin_is_offered_only_with_a_way_in_and_a_way_out() {
        let r = |direct_buy, direct_sell, on_ref| NearRoute {
            direct_buy,
            direct_sell,
            on_ref,
        };
        // 8 Oct: AURORA through 1Click only, BLACKDRAGON on Ref only, RHEA sells but won't buy
        // through 1Click (Ref buys it), QTC nowhere.
        assert!(r(true, true, false).tradeable());
        assert!(r(false, false, true).tradeable());
        assert!(r(false, true, true).tradeable());
        assert!(!r(false, false, false).tradeable());
        assert!(!r(true, false, false).tradeable());
        assert_eq!(PROBE_NEAR.len(), 64);
        assert!(PROBE_NEAR.bytes().all(|b| b.is_ascii_hexdigit()));
    }
    #[test]
    fn memecoins_far_below_a_microdollar_still_price() {
        // BLACKDRAGON: about $0.00000002 a coin, 24 decimals.
        let price = 2.0065261919009766e-8;
        let units = units_worth(1_500_000, price, 24);
        assert!((units as f64 / 1e24 - 74_756_000.0).abs() < 100_000.0);
        let back = worth_of(units, price, 24);
        assert!((back as i128 - 1_500_000).abs() < 10);
        assert_eq!(
            sale_units(units, 1_500_000, price, 24, false).unwrap(),
            units
        );
        assert!(sale_units(units / 2, 1_500_000, price, 24, false).is_err());
        assert_eq!(sale_units(123, 0, 0.0, 24, true).unwrap(), 123);
        assert!(sale_units(0, 0, price, 24, true).is_err());
        assert_eq!(token_usd(&token("near", "X", None, 24, price)), price);
        let mut quoted = token("near", "X", None, 24, 0.0);
        quoted.price = Some(json!("0.25"));
        assert_eq!(token_usd(&quoted), 0.25);
    }
    #[test]
    fn a_reported_monad_transfer_must_be_exactly_the_plan() {
        let mut intent: StoredIntent = serde_json::from_value(json!({
            "owner":"o","wallet":"0x4838b106fce9647bdf1e7877bf73ce8b0bad5f97","expected_to":"0x1111111111111111111111111111111111111111",
            "expected_data":"0x","deposit_address":"0x1111111111111111111111111111111111111111","deposit_memo":null,
            "expires":0,"status":{"intentId":"i","stage":"settle","state":"pending","txIds":[],"error":null},
            "origin_chain":"monad","expected_value":"0x2386f26fc10000"}))
        .unwrap();
        let tx = json!({"from":"0x4838B106FCe9647Bdf1E7877BF73cE8B0BAD5f97","to":"0x1111111111111111111111111111111111111111",
            "input":"0x","value":"0x2386f26fc10000","chainId":"0x8f"});
        assert!(monad_tx_matches(&tx, &intent));
        for (field, value) in [
            ("to", "0x2222222222222222222222222222222222222222"),
            ("value", "0x2386f26fc10001"),
            ("chainId", "0x2105"),
            ("from", "0x0000000000000000000000000000000000000001"),
            ("input", "0xa9059cbb"),
        ] {
            let mut changed = tx.clone();
            changed[field] = json!(value);
            assert!(!monad_tx_matches(&changed, &intent), "{field}");
        }
        intent.expected_value = "0x0".into();
        assert!(!monad_tx_matches(&tx, &intent));
    }
    #[test]
    fn a_reported_robinhood_deposit_must_be_exactly_the_plan_on_its_chain() {
        let intent: StoredIntent = serde_json::from_value(json!({
            "owner":"o","wallet":"0xd8da6bf26964af9d7eed9e03e53415d37aa96045",
            "expected_to":"0xccc88a9d1b4ed6b0eaba998850414b24f1c315be",
            "expected_data":"0xf9e4bab4aa","deposit_address":"0xccc88a9d1b4ed6b0eaba998850414b24f1c315be",
            "deposit_memo":null,"expires":0,
            "status":{"intentId":"i","stage":"settle","state":"pending","txIds":[],"error":null},
            "origin_chain":"robinhood","expected_value":"0x0"}))
        .unwrap();
        let tx = json!({"from":"0xD8dA6BF26964aF9D7eEd9e03E53415D37aA96045",
            "to":"0xccc88a9d1b4ed6b0eaba998850414b24f1c315be","input":"0xf9e4bab4aa",
            "value":"0x0","chainId":"0x1237"});
        assert!(chain_tx_matches(&tx, &intent, EvmChain::Robinhood));
        // The same transaction on Monad's chain id is not this plan.
        assert!(!chain_tx_matches(&tx, &intent, EvmChain::Monad));
        for (field, value) in [
            ("to", "0x2222222222222222222222222222222222222222"),
            ("value", "0x1"),
            ("chainId", "0x2105"),
            ("from", "0x0000000000000000000000000000000000000001"),
            ("input", "0xf9e4bab4bb"),
        ] {
            let mut changed = tx.clone();
            changed[field] = json!(value);
            assert!(
                !chain_tx_matches(&changed, &intent, EvmChain::Robinhood),
                "{field}"
            );
        }
    }
    #[test]
    fn robinhood_chain_trades_its_memecoins_not_its_gas_or_dollars() {
        let pons = token(
            "hood",
            "PONS",
            Some("0x39dbed3a2bd333467115de45665cc57f813c4571"),
            18,
            0.36,
        );
        let cashcat = token(
            "hood",
            "CASHCAT",
            Some("0x020bfc650a365f8bb26819deaabf3e21291018b4"),
            18,
            0.11,
        );
        assert!(supported(&pons) && supported(&cashcat));
        assert_eq!(
            sell_route("hood"),
            Some("Relay from the Robinhood Chain wallet, sent by the phone")
        );
        for refused in [
            token("hood", "ETH", None, 18, 2500.0),
            token(
                "hood",
                "WETH",
                Some("0x0bd7d308f8e1639fab988df18a8011f41eacad73"),
                18,
                2500.0,
            ),
            token(
                "hood",
                "USDG",
                Some("0x5fc5360d0400a0fd4f2af552add042d716f1d168"),
                6,
                1.0,
            ),
            token(
                "hood",
                "USDe",
                Some("0x5d3a1ff2b6bab83b63cd9ad0787074081a52ef34"),
                18,
                1.0,
            ),
        ] {
            assert!(!supported(&refused), "{}", refused.symbol);
        }
    }
    #[test]
    fn a_captured_near_coin_sale_quote_reads_its_minimum_and_deposit() {
        // From 1Click on 2026-10-01: 2,000 SHITZU to Solana USDC (ORIGIN_CHAIN, not funded).
        let body = json!({"quote":{"amountIn":"2000000000000000000000","amountOut":"7792945",
            "amountOutUsd":"7.79","minAmountOut":"7715015",
            "depositAddress":"7478b3f96ffcaffb848a85a269195600a6201f30658fbf671029a5480da89c7d",
            "depositMemo":null,"timeEstimate":20,"deadline":"2026-10-04T17:06:27.000Z"}});
        let quote: engine_execution::near_intents::QuoteResponse =
            serde_json::from_value(body).unwrap();
        assert_eq!(min_out(&quote.quote).unwrap(), 7_715_015);
        assert_eq!(
            quote.quote.deposit_address.as_deref().map(str::len),
            Some(64)
        );
        // What settled: 1Click's own amount, for the trade book.
        let status: engine_execution::near_intents::Status = serde_json::from_value(json!({
            "status":"SUCCESS","swapDetails":{"amountOut":"7790001","destinationChainTxHashes":[]}}))
        .unwrap();
        assert_eq!(delivered(&status), Some(7_790_001));
    }
    // Network: dry quotes only, nothing is sent.
    // cargo test -p engine-service live_near_and_monad_sales -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn live_near_and_monad_sales() {
        let client = Client::new(std::env::var("NEAR_INTENTS_API_KEY").ok()).unwrap();
        let deadline = deadline_utc(180);
        let solana = "9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM";
        for (origin, amount, refund, label) in [
            (
                "nep141:token.0xshitzu.near",
                "2000000000000000000000",
                "atlas.near",
                "2,000 SHITZU",
            ),
            (
                "nep141:blackdragon.tkn.near",
                "100000000000000000000000000000000",
                "atlas.near",
                "100M BLACKDRAGON",
            ),
            (
                "nep141:wrap.near",
                "1000000000000000000000000",
                "atlas.near",
                "1 NEAR",
            ),
            (
                "nep245:v2_1.omni.hot.tg:143_11111111111111111111",
                "100000000000000000000",
                "0x4838B106FCe9647Bdf1E7877BF73cE8B0BAD5f97",
                "100 MON",
            ),
        ] {
            let request = QuoteRequest::exact_input(
                origin,
                SOLANA_USDC_1CLICK,
                amount,
                solana,
                refund,
                &deadline,
                true,
            );
            match client.quote(&request).await {
                Ok(q) => println!(
                    "LIVE DRY: {label} -> {} USDC units on Solana (at least {})",
                    q.amount_out,
                    q.min_amount_out.unwrap_or_default()
                ),
                Err(error) => println!("LIVE DRY: {label} -> not quoted ({error})"),
            }
        }
    }
    #[test]
    fn max_sale_uses_the_exact_onchain_holding() {
        assert_eq!(sell_units(123456789, 1, 0, 9, true).unwrap(), 123456789);
        assert_eq!(sell_units(1000, 50, 100, 2, false).unwrap(), 50);
        assert!(sell_units(10, 500, 100, 2, false).is_err());
    }
    #[test]
    #[ignore = "live dry Cetus and 1Click quotes; no signing"]
    fn live_sui_sale_quotes() {
        let result = std::process::Command::new("node")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/privy-bridge/live-assets.mjs"
            ))
            .arg("sui")
            .output()
            .expect("node runtime");
        println!("{}", String::from_utf8_lossy(&result.stdout));
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    #[test]
    fn reads_the_venues_minimum() {
        assert_eq!(
            venue_minimum_usd(
                r#"{"message":"Temporary swap limits: minimum swap amount is $100"}"#
            ),
            Some(100)
        );
        assert_eq!(
            venue_minimum_usd("minimum swap amount is $1,000"),
            Some(1000)
        );
        assert_eq!(
            venue_minimum_usd("Quoting for this pair is not available"),
            None
        );
    }
    #[test]
    fn listed_tokens_are_matched_by_exact_address_per_chain() {
        let listed = Listed::from_coins(&[
            json!({"id":"deep","platforms":{"sui":"0xdeeb7a4662eec9f2f3def03fb937a663dddaa2e215b8078a284d026b7946c270::deep::DEEP"}}),
            json!({"id":"usd-coin","platforms":{"base":"0x833589fcd6edb6e08f4c7c32d4f71b54bda02913",
                "near-protocol":"17208628f84f5d6ad33f0da3bbbeb27ffcb398eac501a31bd6ad2011e36133a1"}}),
        ]);
        assert!(listed.has(
            "sui",
            "0xDEEB7a4662eec9f2f3def03fb937a663dddaa2e215b8078a284d026b7946c270::deep::DEEP"
        ));
        assert!(listed.has("base", "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"));
        assert!(listed.has(
            "near",
            "17208628f84f5d6ad33f0da3bbbeb27ffcb398eac501a31bd6ad2011e36133a1"
        ));
        // A look-alike with the same name but another address isn't listed.
        assert!(!listed.has("sui", "0x1234::deep::DEEP"));
        assert!(!listed.has("monad", "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913"));
    }
    #[test]
    fn deposit_addresses_are_checked_per_chain() {
        // A 1Click Solana deposit address captured on 2026-09-30.
        assert!(is_solana("9r5gSYHALmVWGnhGtR5VTibkN9Yn94TX1uLqX3n7APHK"));
        assert!(!is_solana("0x845c22a46398E0a702733e556bEB6aFcB2E92132"));
        assert!(!is_solana("9r5gSYHALmVWGnhGtR5VTibkN9Yn94TX1uLqX3n7AP0K"));
        assert!(!is_solana("short"));
    }
    #[test]
    fn intents_saved_before_solana_payments_still_load() {
        let old: StoredIntent = serde_json::from_value(json!({"owner":"o","wallet":"0xw",
            "expected_to":"0xt","expected_data":"0x","deposit_address":"0xd","deposit_memo":null,
            "expires":1,"status":{"intentId":"i","stage":"settle","state":"pending","txIds":["0xh"],
            "error":null}}))
        .unwrap();
        assert!(!old.from_solana && !old.gas_topup);
        assert!(old.gas_order.is_none() && old.gas_request_id.is_none());
    }
    #[test]
    fn deposit_options_are_distinct_with_the_featured_first() {
        let ids: std::collections::HashSet<_> = DEPOSIT_NETWORKS.iter().map(|o| o.id).collect();
        assert_eq!(ids.len(), DEPOSIT_NETWORKS.len());
        let first_more = DEPOSIT_NETWORKS.iter().position(|o| !o.featured).unwrap();
        assert!(DEPOSIT_NETWORKS[first_more..].iter().all(|o| !o.featured));
        assert!(DEPOSIT_NETWORKS
            .iter()
            .filter(|o| o.dollar)
            .all(|o| ["USDC", "USDT"].contains(&o.asset)));
        assert!(ids.contains("sui-usdc"));
    }
    #[test]
    fn utc_deadline_is_iso8601() {
        let d = deadline_utc(180);
        assert!(d.ends_with('Z') && d.len() == 20);
    }
    #[test]
    fn quoted_unit_price_uses_usdc_and_display_currency_scales() {
        let p = unit_price(1_000_000, 35_000_000_000_000_000_000, 18, "USD", 1_000_000);
        assert_eq!(p["amount"], "0.028571428571");
    }
    #[test]
    fn venue_usd_value_preserves_six_decimal_places() {
        assert_eq!(usd_micros("0.987654321").unwrap(), 987_654);
        assert_eq!(usd_micros("12").unwrap(), 12_000_000);
        assert!(usd_micros("NaN").is_err());
    }
    #[test]
    fn sui_discovery_accepts_coin_types_but_not_wallet_addresses() {
        assert!(sui_coin_type(
            "0xdeeb7a4662eec9f2f3def03fb937a663dddaa2e215b8078a284d026b7946c270::deep::DEEP"
        ));
        assert!(!sui_coin_type(
            "0xdeeb7a4662eec9f2f3def03fb937a663dddaa2e215b8078a284d026b7946c270"
        ));
        assert!(!sui_coin_type("javascript:evil::deep::DEEP"));
    }
    #[test]
    fn destination_requires_verified_wallet() {
        let sui = Token {
            asset_id: "sui".into(),
            blockchain: "sui".into(),
            symbol: "SUI".into(),
            decimals: 9,
            contract_address: None,
            price: None,
            coingecko_id: None,
        };
        let user = app_balance::VerifiedWallets {
            user_id: "u".into(),
            evm_wallet: Some("0x845c22a46398E0a702733e556bEB6aFcB2E92132".into()),
            solana_wallet: None,
            email: None,
            name: None,
        };
        assert!(recipient(&sui, &user).is_err());
    }
}

pub(super) async fn history_rows(state: &AppState, owner: &str) -> Result<Vec<Value>, ApiError> {
    owned_intents(state, owner)
        .await?
        .iter()
        .map(|i| {
            let mut value: Value = serde_json::to_string(i)
                .map_err(internal)
                .and_then(|s| serde_json::from_str(&s).map_err(internal))?;
            if let Some(asset) = &i.asset {
                value["historyIcon"] = json!(state.near.icon_for(asset));
            }
            Ok(value)
        })
        .collect()
}

impl NearState {
    pub(super) async fn history_deposit_status(
        &self,
        address: &str,
        memo: Option<&str>,
    ) -> Result<engine_execution::near_intents::Status, ApiError> {
        self.client.status(address, memo).await.map_err(venue)
    }
}

pub(super) async fn asset_detail(
    state: &AppState,
    asset_id: &str,
    currency: &str,
    rate: u128,
) -> Result<Value, ApiError> {
    if let Some(coin) = asset_id
        .strip_prefix("near:sui:")
        .filter(|c| sui_coin_type(c))
    {
        let price = sui_coin_price(state.near.icon_http.clone(), coin.to_owned())
            .await
            .filter(|p| p.is_finite() && *p > 0.0)
            .ok_or_else(|| venue("Price unavailable"))?;
        let listed = state.near.listed_for_search();
        return sui_search_row(
            &state.near,
            coin,
            price,
            currency,
            rate,
            listed.has("sui", coin),
        )
        .await;
    }
    if let Some(token) = asset_id.strip_prefix("near:ref:").filter(|t| {
        (2..=64).contains(&t.len())
            && t.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    }) {
        return search_ref_unlisted(state, token, currency, rate)
            .await?
            .assets
            .into_iter()
            .find(|a| a["assetId"].as_str() == Some(asset_id))
            .ok_or_else(|| (StatusCode::NOT_FOUND, "Asset unavailable".into()));
    }
    let id = asset_id
        .strip_prefix("near:")
        .ok_or_else(|| bad("invalid asset"))?;
    // A Robinhood coin reads as it does in the list: a meme, by its own name when it has one.
    if let Some(address) = id.strip_prefix("hood:") {
        let coin = state
            .near
            .hood_dex_coin(address)
            .await
            .ok_or_else(|| (StatusCode::NOT_FOUND, "Asset unavailable".into()))?;
        return hood_row(state, &coin, currency, rate).ok_or_else(|| venue("Price unavailable"));
    }
    let token = token_by_id(state, id)
        .await?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Asset unavailable".into()))?;
    if token.blockchain == "hood" {
        return listed_row(state, &token, &token.symbol, currency, rate)
            .ok_or_else(|| venue("Price unavailable"));
    }
    let usd = token_usd(&token);
    if !usd.is_finite() || usd <= 0.0 {
        return Err(venue("Price unavailable"));
    }
    let symbol = display_symbol(&token);
    let name = if symbol == "NEAR" {
        "NEAR".to_owned()
    } else {
        format!("{} on {}", token.symbol, token.blockchain)
    };
    Ok(
        json!({"assetId":asset_id,"symbol":symbol,"name":name,"kind":"crypto","chain":token.blockchain,
        "price":markets::money_from_usd(usd,currency,rate)?,"change24hPct":null,
        "iconUrl":state.near.icon_for(&token),"verified":true,
        "tradeable":token.blockchain != "near" || near_routes(state).get(&token.asset_id).is_none_or(|r| r.tradeable())}),
    )
}
