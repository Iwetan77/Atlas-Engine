//! Money held at a user's own address on Celo (USDC, USDT, a country's coin) moved into Spendable.
//!
//! Celo lets a transaction pay its gas in the coin it moves (CIP-64 fee currencies), so nothing else
//! is ever needed there. Each coin other than USDC is swapped to USDC through Mento, paid straight
//! to a Relay deposit address that lands it on Base; USDC is sent there as it is. The gas comes out
//! of the coin itself. Atlas pays nothing. Checked on Celo on 2026-12-06.
use crate::mento::{
    encoded_hops, word, word_address, Hop, MentoClient, MentoError, CELO_USDC, COINS, POOL_FACTORY,
    ROUTER, USDM,
};
use serde_json::{json, Value};

pub const CHAIN_ID: u64 = 42220;
pub const USDT: &str = "0x48065fbbe25f71c9282ddf5e1cd6d6a887483d5e";
// Fee-currency adapters for the 6-decimal dollars (Celo's FeeCurrencyDirectory). Mento's coins are
// fee currencies themselves.
const USDC_ADAPTER: &str = "0x2f25deb3848c207fc8e0c34035b3ba7fc157602b";
const USDT_ADAPTER: &str = "0x0e2a3e05bc9a16f5292a6170456a710cb89c6f72";
// Gas limits with room, including what paying in a fee currency adds (about 50k).
pub const TRANSFER_GAS: u128 = 150_000;
pub const APPROVE_GAS: u128 = 150_000;
pub const SWAP_GAS: u128 = 600_000;
// The swap may give this much less than quoted (0.5%) before it refuses.
pub const SLIPPAGE_BPS: u128 = 50;

/// A coin a Celo wallet can hold here.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Asset {
    pub symbol: &'static str,
    /// ISO currency it tracks ("USD" for the dollars).
    pub currency: &'static str,
    pub token: &'static str,
    pub decimals: u32,
    /// What a transaction names to pay its gas in this coin.
    pub fee_currency: &'static str,
    /// The Mento factory of its USDm pool (unused for USDC and USDT).
    pub factory: &'static str,
}

impl Asset {
    pub fn is_usdc(&self) -> bool {
        self.token == CELO_USDC
    }

    /// The Mento route from this coin to USDC (empty for USDC).
    pub fn hops(&self) -> Vec<Hop> {
        if self.is_usdc() {
            Vec::new()
        } else if self.token == USDT {
            vec![(USDT, USDM, POOL_FACTORY), (USDM, CELO_USDC, POOL_FACTORY)]
        } else {
            vec![
                (self.token, USDM, self.factory),
                (USDM, CELO_USDC, POOL_FACTORY),
            ]
        }
    }

    /// The gas these transactions can cost at most, in this coin's units: fee-currency prices are
    /// per gas in 18 decimals.
    pub fn gas_cost(&self, gas: u128, max_fee: u128) -> u128 {
        gas.saturating_mul(max_fee)
            .div_ceil(10u128.pow(18 - self.decimals))
    }

    /// Gas for moving it: a transfer for USDC, an approval and a swap for the rest.
    pub fn move_gas(&self) -> u128 {
        if self.is_usdc() {
            TRANSFER_GAS
        } else {
            APPROVE_GAS + SWAP_GAS
        }
    }
}

/// Everything a Celo wallet is read for: the dollars, then each country's coin.
pub fn assets() -> Vec<Asset> {
    let mut all = vec![
        Asset {
            symbol: "USDC",
            currency: "USD",
            token: CELO_USDC,
            decimals: 6,
            fee_currency: USDC_ADAPTER,
            factory: POOL_FACTORY,
        },
        Asset {
            symbol: "USDT",
            currency: "USD",
            token: USDT,
            decimals: 6,
            fee_currency: USDT_ADAPTER,
            factory: POOL_FACTORY,
        },
    ];
    all.extend(COINS.iter().map(|c| Asset {
        symbol: c.symbol,
        currency: c.currency,
        token: c.token,
        decimals: c.decimals,
        fee_currency: c.token,
        factory: c.factory,
    }));
    all
}

/// One Celo transaction for the user's wallet, its gas paid in `fee_currency`.
#[derive(Clone, Debug, PartialEq)]
pub struct Tx {
    pub to: String,
    pub data: String,
    pub gas: u128,
    pub fee_currency: String,
}

fn transfer(token: &str, to: &str, amount: u128) -> Tx {
    Tx {
        to: token.into(),
        data: format!("0xa9059cbb{}{}", word_address(to), word(amount)),
        gas: TRANSFER_GAS,
        fee_currency: String::new(),
    }
}

/// The transactions that turn `amount` of `asset` into USDC paid to `to` (a deposit address):
/// USDC is sent as it is; anything else is approved for exactly `amount` and swapped through
/// Mento for at least `min_out`, paid to `to` in the same call.
pub fn move_txs(asset: &Asset, amount: u128, min_out: u128, to: &str, deadline: u64) -> Vec<Tx> {
    let mut txs = if asset.is_usdc() {
        vec![transfer(CELO_USDC, to, amount)]
    } else {
        let approve = Tx {
            to: asset.token.into(),
            data: format!("0x095ea7b3{}{}", word_address(ROUTER), word(amount)),
            gas: APPROVE_GAS,
            fee_currency: String::new(),
        };
        // swapExactTokensForTokens(amountIn, amountOutMin, (from,to,factory)[], to, deadline)
        let swap = Tx {
            to: ROUTER.into(),
            data: format!(
                "0x3375aa2a{}{}{}{}{}{}",
                word(amount),
                word(min_out),
                word(5 * 32),
                word_address(to),
                word(deadline.into()),
                encoded_hops(&asset.hops()),
            ),
            gas: SWAP_GAS,
            fee_currency: String::new(),
        };
        vec![approve, swap]
    };
    for tx in &mut txs {
        tx.fee_currency = asset.fee_currency.into();
    }
    txs
}

/// `quoted` less the swap's room.
pub fn min_out(quoted: u128) -> u128 {
    quoted - (quoted * SLIPPAGE_BPS).div_ceil(10_000)
}

fn hex_units(value: &Value) -> Option<u128> {
    let hex = value.as_str()?.strip_prefix("0x")?;
    if hex.is_empty() {
        return Some(0);
    }
    let trimmed = hex.trim_start_matches('0');
    if trimmed.len() > 32 {
        return None;
    }
    u128::from_str_radix(if trimmed.is_empty() { "0" } else { trimmed }, 16).ok()
}

impl MentoClient {
    /// What `wallet` holds of each of `assets`, in the same order.
    pub async fn balances(&self, wallet: &str, assets: &[Asset]) -> Result<Vec<u128>, MentoError> {
        let data = format!("0x70a08231{}", word_address(wallet));
        let calls: Vec<(&str, Value)> = assets
            .iter()
            .map(|a| ("eth_call", json!([{"to":a.token,"data":data},"latest"])))
            .collect();
        self.rpc_batch(&calls)
            .await?
            .iter()
            .map(|body| hex_units(&body["result"]).ok_or(MentoError::Invalid))
            .collect()
    }

    /// Celo's gas price now, per gas, in `fee_currency` (18 decimals).
    pub async fn gas_price(&self, fee_currency: &str) -> Result<u128, MentoError> {
        let body = self.rpc("eth_gasPrice", json!([fee_currency])).await?;
        if let Some(error) = body.get("error") {
            return Err(MentoError::Refused(
                error["message"].as_str().unwrap_or_default().into(),
            ));
        }
        hex_units(&body["result"])
            .filter(|p| *p > 0)
            .ok_or(MentoError::Invalid)
    }

    /// What `amount` of `asset` is worth in Celo USDC right now.
    pub async fn usdc_value(&self, asset: &Asset, amount: u128) -> Result<u128, MentoError> {
        if asset.is_usdc() || amount == 0 {
            return Ok(amount);
        }
        self.amount_out_via(&asset.hops(), amount).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mento::ORACLE_FACTORY;

    const DEPOSIT: &str = "0x2222222222222222222222222222222222222222";

    #[test]
    fn usdc_is_sent_as_it_is_and_pays_its_gas_in_usdc() {
        let usdc = assets()[0];
        let txs = move_txs(&usdc, 10_000_000, 0, DEPOSIT, 0);
        assert_eq!(txs.len(), 1);
        assert_eq!(txs[0].to, CELO_USDC);
        assert_eq!(
            txs[0].data,
            "0xa9059cbb00000000000000000000000022222222222222222222222222222222222222220000000000000000000000000000000000000000000000000000000000989680"
        );
        assert_eq!(txs[0].fee_currency, USDC_ADAPTER);
    }

    #[test]
    fn usdt_is_approved_exactly_and_swapped_to_the_deposit() {
        let usdt = assets()[1];
        assert_eq!(usdt.symbol, "USDT");
        let txs = move_txs(&usdt, 10_000_000, 9_937_000, DEPOSIT, 1_800_000_000);
        assert_eq!(txs.len(), 2);
        assert_eq!(txs[0].to, USDT);
        assert_eq!(
            txs[0].data,
            "0x095ea7b30000000000000000000000004861840c2efb2b98312b0ae34d86fd73e8f9b6f60000000000000000000000000000000000000000000000000000000000989680"
        );
        assert_eq!(txs[1].to, ROUTER);
        // Checked against `cast calldata` for the same arguments.
        assert_eq!(
            txs[1].data,
            include_str!("fixtures/celo-usdt-swap.txt").trim()
        );
        assert!(txs.iter().all(|t| t.fee_currency == USDT_ADAPTER));
    }

    #[test]
    fn a_countrys_coin_pays_gas_in_itself_and_routes_through_usdm() {
        let kes = assets().into_iter().find(|a| a.currency == "KES").unwrap();
        assert_eq!(kes.fee_currency, kes.token);
        assert_eq!(
            kes.hops(),
            vec![
                (kes.token, USDM, ORACLE_FACTORY),
                (USDM, CELO_USDC, POOL_FACTORY)
            ]
        );
        // The euro sells back through its own pool.
        let eur = assets().into_iter().find(|a| a.currency == "EUR").unwrap();
        assert_eq!(
            eur.hops(),
            vec![
                (eur.token, USDM, POOL_FACTORY),
                (USDM, CELO_USDC, POOL_FACTORY)
            ]
        );
        assert!(move_txs(&kes, 1, 0, DEPOSIT, 0)
            .iter()
            .all(|t| t.fee_currency == kes.token));
    }

    #[tokio::test]
    #[ignore = "reads Celo mainnet"]
    async fn live_celo_reads_balances_gas_and_usdt_value() {
        let client = MentoClient::new(None).unwrap();
        let all = assets();
        let held = client
            .balances("0xbc7c8e7fc7a8ce54c50d17523fb031ffdc203fec", &all)
            .await
            .unwrap();
        assert_eq!(held.len(), all.len());
        assert!(held[0] > 0);
        for asset in &all[..3] {
            let price = client.gas_price(asset.fee_currency).await.unwrap();
            println!(
                "{} gas {} → move costs ≤ {}",
                asset.symbol,
                price,
                asset.gas_cost(asset.move_gas(), price * 3 / 2)
            );
        }
        let usdt = client.usdc_value(&all[1], 10_000_000).await.unwrap();
        println!("10 USDT → {usdt} USDC");
        assert!(usdt > 9_900_000 && usdt < 10_100_000);
    }

    #[test]
    fn gas_is_counted_in_the_coins_own_units() {
        let (usdc, kes) = (assets()[0], assets()[2]);
        // 150k gas at 9 gwei-equivalent: 0.135 cents of USDC, rounded up.
        assert_eq!(usdc.gas_cost(150_000, 9_000_000_000), 1_350);
        assert_eq!(kes.gas_cost(2, 3), 6);
        assert_eq!(min_out(10_000), 9_950);
        assert_eq!(hex_units(&json!("0x")), Some(0));
        assert_eq!(
            hex_units(&json!("0x00000000000000000000000000989680")),
            Some(10_000_000)
        );
    }
}
