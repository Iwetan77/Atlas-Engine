//! Mento on Celo: USDC into a country's own stablecoin (KESm, GHSm, …), paid straight to a wallet.
//!
//! The route is Celo USDC → USDm in Mento's USDC pool, then USDm → the local coin at Mento's oracle
//! rate. Its router pays the output to any address, so the recipient gets it in the same call and
//! nothing is left behind. FX oracles stop on weekends; quotes then fail with [`MentoError::Closed`].
//! Checked on Celo on 2026-12-05.
use reqwest::Client;
use serde_json::{json, Value};
use std::time::Duration;

pub const ROUTER: &str = "0x4861840c2efb2b98312b0ae34d86fd73e8f9b6f6";
pub const CELO_USDC: &str = "0xceba9300f2b948710d2653dd7b07f33a8b32118c";
pub const USDM: &str = "0x765de816845861e75a25fca122bb6898b8b1282a";
// USDC/USDm pools, and the pools over Mento's oracle exchanges (USDm ↔ local coins).
pub(crate) const POOL_FACTORY: &str = "0xa849b475fe5a4b5c9c3280152c7a1945b907613b";
pub(crate) const ORACLE_FACTORY: &str = "0x22abd4adf6aab38ac1022352d496a07acee5acb3";
const FORNO: &str = "https://forno.celo.org";
// What's sent on top of the exact price, for the rate moving before it lands. It goes to the
// recipient, never to anyone else: the swap pays out everything it makes.
pub const ROOM_BPS: u128 = 20;

/// A local coin: its ISO currency, its token on Celo (18 decimals), and the Mento factory whose
/// USDm pool it trades in (the euro, franc and yen are in the newer pools, the rest by oracle).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Coin {
    pub currency: &'static str,
    pub symbol: &'static str,
    pub token: &'static str,
    pub factory: &'static str,
    pub decimals: u32,
}

impl Coin {
    /// Swapped on Uniswap (USDC → USDT → coin) instead of through Mento.
    pub fn on_uniswap(&self) -> bool {
        self.factory == UNI_ROUTER
    }
}

pub const COINS: &[Coin] = &[
    Coin {
        currency: "KES",
        symbol: "KESm",
        token: "0x456a3d042c0dbd3db53d5489e98dfb038553b0d0",
        factory: ORACLE_FACTORY,
        decimals: 18,
    },
    Coin {
        currency: "GHS",
        symbol: "GHSm",
        token: "0xfaea5f3404bba20d3cc2f8c4b0a888f55a3c7313",
        factory: ORACLE_FACTORY,
        decimals: 18,
    },
    Coin {
        currency: "ZAR",
        symbol: "ZARm",
        token: "0x4c35853a3b4e647fd266f4de678dcc8fec410bf6",
        factory: ORACLE_FACTORY,
        decimals: 18,
    },
    Coin {
        currency: "XOF",
        symbol: "XOFm",
        token: "0x73f93dcc49cb8a239e2032663e9475dd5ef29a08",
        factory: ORACLE_FACTORY,
        decimals: 18,
    },
    Coin {
        currency: "NGN",
        symbol: "NGNm",
        token: "0xe2702bd97ee33c88c8f6f92da3b733608aa76f71",
        factory: ORACLE_FACTORY,
        decimals: 18,
    },
    Coin {
        currency: "PHP",
        symbol: "PHPm",
        token: "0x105d4a9306d2e55a71d2eb95b81553ae1dc20d7b",
        factory: ORACLE_FACTORY,
        decimals: 18,
    },
    Coin {
        currency: "BRL",
        symbol: "BRLm",
        token: "0xe8537a3d056da446677b9e9d6c5db704eaab4787",
        factory: ORACLE_FACTORY,
        decimals: 18,
    },
    Coin {
        currency: "COP",
        symbol: "COPm",
        token: "0x8a567e2ae79ca692bd748ab832081c45de4041ea",
        factory: ORACLE_FACTORY,
        decimals: 18,
    },
    Coin {
        currency: "AUD",
        symbol: "AUDm",
        token: "0x7175504c455076f15c04a2f90a8e352281f492f9",
        factory: ORACLE_FACTORY,
        decimals: 18,
    },
    Coin {
        currency: "CAD",
        symbol: "CADm",
        token: "0xff4ab19391af240c311c54200a492233052b6325",
        factory: ORACLE_FACTORY,
        decimals: 18,
    },
    // Pools checked on Celo 2026-12-12: about 43k EURm, 24k CHFm and 4.2M JPYm against USDm. GBPm's
    // pool held no GBPm, so pounds aren't offered.
    Coin {
        currency: "EUR",
        symbol: "EURm",
        token: "0xd8763cba276a3738e6de85b4b3bf5fded6d6ca73",
        factory: POOL_FACTORY,
        decimals: 18,
    },
    Coin {
        currency: "CHF",
        symbol: "CHFm",
        token: "0xb55a79f398e759e43c95b979163f30ec87ee131d",
        factory: POOL_FACTORY,
        decimals: 18,
    },
    Coin {
        currency: "JPY",
        symbol: "JPYm",
        token: "0xc45ecf20f3cd864b32d9794d6f76814ae8892e20",
        factory: POOL_FACTORY,
        decimals: 18,
    },
];

// Uniswap v3 on Celo (checked on chain 2026-12-12: the router's factory is 0xafe2…, and a USDC/USDT
// pool at 0.01% holds about 100k of each).
pub const UNI_ROUTER: &str = "0x5615cdab10dc425a742d643d949a7f474c01abc4";
const UNI_QUOTER: &str = "0x82825d0554fa07f7fc52ab63c961f330fdefa8e8";
const CELO_USDT: &str = "0x48065fbbe25f71c9282ddf5e1cd6d6a887483d5e";
const UNI_FEE: u32 = 100;

/// Coins other issuers make, paid out through Uniswap. Only to a wallet: Celo doesn't take them for
/// fees, so an Atlas wallet couldn't move them on (someone on Atlas is paid with Send).
pub const OTHER_COINS: &[Coin] = &[
    // VNX's pound. Its USDT pool held about 11k VGBP and 10k USDT on 2026-12-12.
    Coin {
        currency: "GBP",
        symbol: "VGBP",
        token: "0x7ae4265ecfc1f31bc0e112dfcfe3d78e01f4bb7f",
        factory: UNI_ROUTER,
        decimals: 18,
    },
    // Ripio's Argentine peso. Its USDT pool (0.01%) held about 85.5M wARS and 53k USDT on 2026-12-20.
    Coin {
        currency: "ARS",
        symbol: "wARS",
        token: "0x0dc4f92879b7670e5f4e4e6e3c801d229129d90d",
        factory: UNI_ROUTER,
        decimals: 18,
    },
];

/// Tether's dollar on Celo, for wallets that hold dollars (MiniPay and others). It comes from USDm
/// through Mento's stable pool, which stays open on weekends (100 USDC gave 100.04 USDT on a Sunday).
pub const USDT: Coin = Coin {
    currency: "USD",
    symbol: "USDT",
    token: CELO_USDT,
    factory: POOL_FACTORY,
    decimals: 6,
};

pub fn coin(currency: &str) -> Option<Coin> {
    COINS
        .iter()
        .chain(OTHER_COINS)
        .copied()
        .find(|c| c.currency == currency)
}

// USDC → USDT → coin, as Uniswap packs a path: token, fee, token, fee, token.
fn uniswap_path(coin: &Coin) -> String {
    let fee = format!("{UNI_FEE:06x}");
    [CELO_USDC, CELO_USDT, coin.token]
        .iter()
        .map(|t| t.trim_start_matches("0x").to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(&fee)
}

// A dynamic `bytes` value: its length, then the bytes padded to a whole word.
fn bytes_word(hex: &str) -> String {
    let padded = hex.len().div_ceil(64) * 64;
    format!("{}{hex:0<padded$}", word((hex.len() / 2) as u128))
}

#[derive(Debug, thiserror::Error)]
pub enum MentoError {
    #[error("Celo didn't answer: {0}")]
    Http(#[from] reqwest::Error),
    /// Mento's FX rates are off (weekends): nothing can be quoted until they're back.
    #[error("Mento's rates are paused")]
    Closed,
    #[error("Mento refused: {0}")]
    Refused(String),
    #[error("Mento's answer changed shape")]
    Invalid,
}

/// One hop of a Mento route: (from, to, factory).
pub type Hop = (&'static str, &'static str, &'static str);

// (from, to, factory) hops for USDC → `coin`.
fn route(coin: &Coin) -> [Hop; 2] {
    [
        (CELO_USDC, USDM, POOL_FACTORY),
        (USDM, coin.token, coin.factory),
    ]
}

pub(crate) fn word(n: u128) -> String {
    format!("{n:064x}")
}

pub(crate) fn word_address(address: &str) -> String {
    format!(
        "{:0>64}",
        address.trim_start_matches("0x").to_ascii_lowercase()
    )
}

fn encoded_route(coin: &Coin) -> String {
    encoded_hops(&route(coin))
}

pub(crate) fn encoded_hops(hops: &[Hop]) -> String {
    let mut out = word(hops.len() as u128);
    for (from, to, factory) in hops.iter().copied() {
        out += &word_address(from);
        out += &word_address(to);
        out += &word_address(factory);
    }
    out
}

/// The two calls that turn `usdc_in` Celo USDC into at least `min_out` of `coin` for `recipient`:
/// an exact approval of the router, then the swap paying the recipient directly.
pub fn swap_calls(
    coin: &Coin,
    usdc_in: u128,
    min_out: u128,
    recipient: &str,
    deadline: u64,
) -> [(String, String); 2] {
    if coin.on_uniswap() {
        let approve = format!("0x095ea7b3{}{}", word_address(UNI_ROUTER), word(usdc_in));
        // exactInput((path, recipient, amountIn, amountOutMinimum)): checked against viem's encoding
        // and simulated on Celo (10 USDC → 7.47 VGBP to the recipient).
        let swap = format!(
            "0xb858183f{}{}{}{}{}{}",
            word(32),
            word(4 * 32),
            word_address(recipient),
            word(usdc_in),
            word(min_out),
            bytes_word(&uniswap_path(coin)),
        );
        let _ = deadline;
        return [
            (CELO_USDC.to_string(), approve),
            (UNI_ROUTER.to_string(), swap),
        ];
    }
    let approve = format!("0x095ea7b3{}{}", word_address(ROUTER), word(usdc_in));
    // swapExactTokensForTokens(amountIn, amountOutMin, (from,to,factory)[], to, deadline)
    let swap = format!(
        "0x3375aa2a{}{}{}{}{}{}",
        word(usdc_in),
        word(min_out),
        word(5 * 32),
        word_address(recipient),
        word(deadline.into()),
        encoded_route(coin),
    );
    [(CELO_USDC.to_string(), approve), (ROUTER.to_string(), swap)]
}

#[derive(Clone)]
pub struct MentoClient {
    http: Client,
    rpc: String,
}

impl MentoClient {
    pub fn new(rpc: Option<String>) -> Result<Self, MentoError> {
        Ok(Self {
            http: Client::builder()
                .timeout(Duration::from_secs(8))
                // Forno refuses requests without one.
                .user_agent("atlas-engine")
                .build()?,
            rpc: rpc
                .filter(|r| !r.is_empty())
                .unwrap_or_else(|| FORNO.into()),
        })
    }

    /// How much of `coin` `usdc_in` Celo USDC buys right now (18 decimals).
    pub async fn amount_out(&self, coin: &Coin, usdc_in: u128) -> Result<u128, MentoError> {
        if coin.on_uniswap() {
            // QuoterV2.quoteExactInput(path, amountIn) → (amountOut, …): the first word.
            let data = format!(
                "0xcdca1753{}{}{}",
                word(64),
                word(usdc_in),
                bytes_word(&uniswap_path(coin))
            );
            return first_amount(&self.call(UNI_QUOTER, &data).await?);
        }
        self.amount_out_via(&route(coin), usdc_in).await
    }

    /// What `amount_in` of the first hop's token turns into along `hops`, right now.
    pub async fn amount_out_via(&self, hops: &[Hop], amount_in: u128) -> Result<u128, MentoError> {
        // getAmountsOut(amountIn, (from,to,factory)[])
        let data = format!(
            "0x66e56f6d{}{}{}",
            word(amount_in),
            word(64),
            encoded_hops(hops)
        );
        last_amount(&self.call(ROUTER, &data).await?)
    }

    // One eth_call's whole answer (result or error).
    async fn call(&self, to: &str, data: &str) -> Result<Value, MentoError> {
        self.rpc("eth_call", json!([{"to":to,"data":data},"latest"]))
            .await
    }

    /// Several calls in one request, answered in the order asked.
    pub(crate) async fn rpc_batch(
        &self,
        calls: &[(&str, Value)],
    ) -> Result<Vec<Value>, MentoError> {
        let body: Vec<Value> = calls
            .iter()
            .enumerate()
            .map(|(id, (method, params))| json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .collect();
        let answers: Vec<Value> = self
            .http
            .post(&self.rpc)
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let mut ordered = vec![Value::Null; calls.len()];
        for answer in answers {
            let slot = answer["id"]
                .as_u64()
                .and_then(|i| ordered.get_mut(i as usize))
                .ok_or(MentoError::Invalid)?;
            *slot = answer;
        }
        if ordered.iter().any(Value::is_null) {
            return Err(MentoError::Invalid);
        }
        Ok(ordered)
    }

    pub(crate) async fn rpc(&self, method: &str, params: Value) -> Result<Value, MentoError> {
        Ok(self
            .http
            .post(&self.rpc)
            .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    /// The Celo USDC to swap so that at least `want` of `coin` lands, with [`ROOM_BPS`] on top.
    /// Mento's rate is close to linear in the amount, so one look at a guess and one correction
    /// settle it.
    pub async fn usdc_for(&self, coin: &Coin, want: u128) -> Result<u128, MentoError> {
        const PROBE: u128 = 100_000_000; // $100
        let per_probe = self.amount_out(coin, PROBE).await?;
        let guess = scale(want, PROBE, per_probe)?;
        let got = self.amount_out(coin, guess).await?;
        let exact = scale(want, guess, got)?;
        Ok(exact + (exact * ROOM_BPS).div_ceil(10_000))
    }
}

// `want` scaled by in/out, rounded up.
fn scale(want: u128, input: u128, output: u128) -> Result<u128, MentoError> {
    if output == 0 {
        return Err(MentoError::Invalid);
    }
    want.checked_mul(input)
        .map(|n| n.div_ceil(output))
        .ok_or(MentoError::Invalid)
}

// The first uint256 of a return, or why the call reverted.
fn first_amount(body: &Value) -> Result<u128, MentoError> {
    if let Some(error) = body.get("error") {
        return Err(MentoError::Refused(
            error["message"].as_str().unwrap_or_default().to_string(),
        ));
    }
    let hex = body["result"]
        .as_str()
        .and_then(|r| r.strip_prefix("0x"))
        .filter(|h| h.len() >= 64)
        .ok_or(MentoError::Invalid)?;
    let first = &hex[..64];
    if !first[..32].bytes().all(|b| b == b'0') {
        return Err(MentoError::Invalid);
    }
    u128::from_str_radix(&first[32..], 16).map_err(|_| MentoError::Invalid)
}

// The last uint256 of a uint256[] return, or why the call reverted.
fn last_amount(body: &Value) -> Result<u128, MentoError> {
    if let Some(error) = body.get("error") {
        let text = error["message"].as_str().unwrap_or_default().to_string();
        // The oracle pools say "no valid median"; the newer pools revert FXMarketClosed() (0xa407143a).
        let data = error["data"].as_str().unwrap_or_default();
        if text.contains("no valid median")
            || text.contains("rate is expired")
            || data.starts_with("0xa407143a")
        {
            return Err(MentoError::Closed);
        }
        return Err(MentoError::Refused(text));
    }
    let hex = body["result"]
        .as_str()
        .and_then(|r| r.strip_prefix("0x"))
        .ok_or(MentoError::Invalid)?;
    if hex.len() < 128 + 64 || hex.len() % 64 != 0 {
        return Err(MentoError::Invalid);
    }
    let last = &hex[hex.len() - 64..];
    if !last[..32].bytes().all(|b| b == b'0') {
        return Err(MentoError::Invalid);
    }
    u128::from_str_radix(&last[32..], 16).map_err(|_| MentoError::Invalid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_swap_pays_the_recipient_through_usdm() {
        let kes = coin("KES").unwrap();
        let [approve, swap] = swap_calls(
            &kes,
            10_020_000,
            1_290_000_000_000_000_000_000,
            "0x2222222222222222222222222222222222222222",
            1_800_000_000,
        );
        assert_eq!(approve.0, CELO_USDC);
        assert_eq!(
            approve.1,
            "0x095ea7b30000000000000000000000004861840c2efb2b98312b0ae34d86fd73e8f9b6f6000000000000000000000000000000000000000000000000000000000098e4a0"
        );
        assert_eq!(swap.0, ROUTER);
        // Checked against `cast calldata` for the same arguments.
        assert_eq!(swap.1, include_str!("fixtures/mento-kes-swap.txt").trim());
    }

    #[test]
    fn quotes_read_the_last_hop_and_weekends_read_as_closed() {
        // Live USDC → USDm on 2026-12-05: [10 USDC, 9.996499 USDm].
        let body = serde_json::json!({"result":"0x0000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000009896800000000000000000000000000000000000000000000000008aba5920ba338000"});
        assert_eq!(last_amount(&body).unwrap(), 0x8aba5920ba338000);
        let weekend =
            serde_json::json!({"error":{"code":3,"message":"execution reverted: no valid median"}});
        assert!(matches!(last_amount(&weekend), Err(MentoError::Closed)));
        // The euro, franc and yen pools on Saturday 2026-12-12.
        let closed = serde_json::json!({"error":{"code":3,"message":"execution reverted","data":"0xa407143a"}});
        assert!(matches!(last_amount(&closed), Err(MentoError::Closed)));
        assert!(matches!(
            last_amount(&serde_json::json!({"error":{"message":"execution reverted"}})),
            Err(MentoError::Refused(_))
        ));
    }

    // Live: `cargo test -p engine-execution live_pound -- --ignored`. Reads Celo; sends nothing.
    #[tokio::test]
    #[ignore]
    async fn live_pound_quote() {
        let mento = MentoClient::new(None).unwrap();
        let gbp = coin("GBP").unwrap();
        let usdc = mento.usdc_for(&gbp, 100 * 10u128.pow(18)).await.unwrap();
        println!("£100 needs {} USDC", usdc as f64 / 1e6);
        assert!((120_000_000..150_000_000).contains(&usdc));
    }

    // Live: `cargo test -p engine-execution live_peso -- --ignored`. Reads Celo; sends nothing.
    #[tokio::test]
    #[ignore]
    async fn live_peso_quotes() {
        let mento = MentoClient::new(None).unwrap();
        for (currency, amount, range) in [
            ("ARS", 100_000u128, 40_000_000..90_000_000u128),
            ("COP", 200_000, 40_000_000..80_000_000),
        ] {
            let c = coin(currency).unwrap();
            match mento.usdc_for(&c, amount * 10u128.pow(18)).await {
                Ok(usdc) => {
                    println!("{amount} {currency} needs {} USDC", usdc as f64 / 1e6);
                    assert!(range.contains(&usdc), "{currency}");
                }
                // Mento's oracle rates (COPm's) pause on weekends; Uniswap's pool doesn't.
                Err(MentoError::Closed) if !c.on_uniswap() => {
                    println!("{currency}: closed for the weekend")
                }
                Err(error) => panic!("{currency}: {error}"),
            }
        }
    }

    #[test]
    fn argentina_pays_in_wars_on_uniswap_and_colombia_in_copm_on_mento() {
        let ars = coin("ARS").unwrap();
        assert!(ars.on_uniswap() && ars.symbol == "wARS");
        // USDC → USDT → wARS, both at 0.01%, as the pound goes.
        assert!(uniswap_path(&ars).starts_with(&CELO_USDC[2..]));
        assert!(uniswap_path(&ars).ends_with(&ars.token[2..]));
        let cop = coin("COP").unwrap();
        assert_eq!(cop.symbol, "COPm");
        assert_eq!(route(&cop)[1], (USDM, cop.token, ORACLE_FACTORY));
    }

    // Live: `cargo test -p engine-execution live_usdt -- --ignored`. Reads Celo; sends nothing.
    #[tokio::test]
    #[ignore]
    async fn live_usdt_quote() {
        let mento = MentoClient::new(None).unwrap();
        let usdc = mento.usdc_for(&USDT, 50_000_000).await.unwrap();
        println!("50 USDT needs {} USDC", usdc as f64 / 1e6);
        assert!((49_000_000..51_500_000).contains(&usdc));
    }

    #[test]
    fn usdt_comes_from_usdm_in_the_stable_pool() {
        assert_eq!(
            route(&USDT),
            [
                (CELO_USDC, USDM, POOL_FACTORY),
                (USDM, CELO_USDT, POOL_FACTORY)
            ]
        );
        assert!(!USDT.on_uniswap());
        // Never anyone's local coin.
        assert_eq!(coin("USD"), None);
    }

    #[test]
    fn the_pound_pays_out_through_uniswap() {
        let gbp = coin("GBP").unwrap();
        assert!(gbp.on_uniswap() && gbp.symbol == "VGBP");
        assert!(!COINS.iter().any(|c| c.on_uniswap()));
        let calls = swap_calls(
            &gbp,
            10_000_000,
            7_400_000_000_000_000_000,
            "0x2222222222222222222222222222222222222222",
            0,
        );
        assert_eq!(calls[0].0, CELO_USDC);
        assert_eq!(
            calls[0].1,
            format!("0x095ea7b3{}{}", word_address(UNI_ROUTER), word(10_000_000))
        );
        assert_eq!(calls[1].0, UNI_ROUTER);
        // viem's encoding of the same call, which ran on Celo in a simulation.
        assert_eq!(
            calls[1].1,
            include_str!("fixtures/uniswap-vgbp-swap.txt").trim()
        );
        let quoted = serde_json::json!({"result": format!("0x{}{}", word(7_473_088_320_621_906_000), "0".repeat(192))});
        assert_eq!(first_amount(&quoted).unwrap(), 7_473_088_320_621_906_000);
    }

    #[test]
    fn each_coin_trades_in_its_own_factory() {
        let kes = coin("KES").unwrap();
        assert_eq!(route(&kes)[1], (USDM, kes.token, ORACLE_FACTORY));
        for currency in ["EUR", "CHF", "JPY"] {
            let c = coin(currency).unwrap();
            assert_eq!(
                route(&c),
                [
                    (CELO_USDC, USDM, POOL_FACTORY),
                    (USDM, c.token, POOL_FACTORY)
                ]
            );
        }
        // Mento's pound pool was empty: the pound goes through Uniswap instead.
        assert!(coin("GBP").unwrap().on_uniswap());
    }

    #[test]
    fn usdc_needed_scales_up_and_never_down() {
        // 129 KES per USDC: 1,290 KES needs 10 USDC.
        assert_eq!(
            scale(1_290 * 10u128.pow(18), 1_000_000, 129 * 10u128.pow(18)).unwrap(),
            10_000_000
        );
        assert_eq!(scale(1, 3, 2).unwrap(), 2);
        assert!(scale(1, 1, 0).is_err());
        assert!(COINS
            .iter()
            .all(|c| c.token.len() == 42 && c.symbol.ends_with('m')));
    }
}
