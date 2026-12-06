//! What a user holds at their own address on Celo: USDC or USDT someone sent there, or a country's
//! coin. It counts in the balance, and one move turns all of it into Spendable: each coin pays its
//! own Celo gas, is swapped to USDC through Mento when it isn't USDC, and lands on Base through a
//! Relay deposit address. Atlas pays nothing.
use super::*;
use engine_execution::celo::{self, Asset};
use engine_execution::mento::MentoError;
use serde_json::{json, Value};

// Holdings worth less than a cent are left out: gas change from a move stays behind as dust.
const DUST_UNITS: u128 = 10_000;
// A swap must land within this long after it's planned.
const DEADLINE_SECS: u64 = 15 * 60;

fn mento() -> Result<&'static engine_execution::mento::MentoClient, ApiError> {
    payouts::MENTO
        .as_ref()
        .ok_or_else(|| markets::unavailable("Celo unavailable"))
}

/// Each coin held on Celo with what it's worth in USDC (6 decimals), dust left out.
pub(super) async fn holdings(evm: &str) -> Result<Vec<(Asset, u128, u128)>, ApiError> {
    let assets = celo::assets();
    let units = mento()?
        .balances(evm, &assets)
        .await
        .map_err(markets::unavailable)?;
    let mut held = Vec::new();
    for (asset, units) in assets.into_iter().zip(units) {
        if units == 0 {
            continue;
        }
        let value = worth(&asset, units).await?;
        if value >= DUST_UNITS {
            held.push((asset, units, value));
        }
    }
    Ok(held)
}

// Dollars count one for one; a country's coin at today's rate.
async fn worth(asset: &Asset, units: u128) -> Result<u128, ApiError> {
    if asset.currency == "USD" {
        return Ok(units);
    }
    let rate = app_balance::fx_rate(asset.currency).await?;
    // 18 decimals to micros of the currency, then to USDC units.
    Ok((units / 1_000_000_000_000).saturating_mul(1_000_000) / rate.max(1))
}

/// One coin's part of a move: what's sent or swapped, what must come out of the swap, and the
/// gas price it pays.
#[derive(Clone, Debug)]
pub(super) struct Leg {
    pub(super) asset: Asset,
    pub(super) amount: u128,
    pub(super) min_out: u128,
    pub(super) max_fee: u128,
    pub(super) priority_fee: u128,
}

/// The move of everything held: its legs, the USDC they deliver to the deposit, what's held in
/// all, and the coins that can't move now (Mento's rates for them pause on weekends).
pub(super) async fn plan(evm: &str) -> Result<(Vec<Leg>, u128, u128, Vec<&'static str>), ApiError> {
    let mento = mento()?;
    let held = holdings(evm).await?;
    if held.is_empty() {
        return Err((
            StatusCode::CONFLICT,
            "There's nothing on Celo to move.".into(),
        ));
    }
    let (mut legs, mut usdc, mut total, mut paused) = (Vec::new(), 0, 0, Vec::new());
    for (asset, units, value) in held {
        total += value;
        let price = mento
            .gas_price(asset.fee_currency)
            .await
            .map_err(markets::unavailable)?;
        let (max_fee, priority_fee) = (price + price / 2, (price / 10).max(1));
        let amount = units.saturating_sub(asset.gas_cost(asset.move_gas(), max_fee));
        if amount == 0 {
            continue;
        }
        let out = match mento.usdc_value(&asset, amount).await {
            Ok(out) => out,
            Err(MentoError::Closed) => {
                paused.push(asset.currency);
                continue;
            }
            Err(error) => return Err(markets::unavailable(error)),
        };
        let min_out = if asset.is_usdc() {
            out
        } else {
            celo::min_out(out)
        };
        if min_out < DUST_UNITS {
            continue;
        }
        usdc += min_out;
        legs.push(Leg {
            asset,
            amount,
            min_out,
            max_fee,
            priority_fee,
        });
    }
    if legs.is_empty() {
        return Err((
            StatusCode::CONFLICT,
            match paused.first() {
                Some(currency) => format!("Moving your {currency} opens again Monday."),
                None => "That's too small to move.".into(),
            },
        ));
    }
    Ok((legs, usdc, total, paused))
}

/// The Celo transactions for `legs`, all paid to `deposit`, as the app signs them.
pub(super) fn steps(legs: &[Leg], deposit: &str, now_secs: u64) -> Vec<(celo::Tx, Value)> {
    legs.iter()
        .flat_map(|leg| {
            celo::move_txs(
                &leg.asset,
                leg.amount,
                leg.min_out,
                deposit,
                now_secs + DEADLINE_SECS,
            )
            .into_iter()
            .map(|tx| {
                let step = json!({"chain":"celo","chainId":celo::CHAIN_ID,"to":tx.to,
                    "data":tx.data,"value":"0","gas":tx.gas.to_string(),
                    "maxFeePerGas":leg.max_fee.to_string(),
                    "maxPriorityFeePerGas":leg.priority_fee.to_string(),
                    "feeCurrency":tx.fee_currency});
                (tx, step)
            })
            .collect::<Vec<_>>()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_countrys_coin_is_worth_its_amount_at_todays_rate() {
        // Dollars count one for one.
        let usdt = celo::assets()[1];
        assert_eq!(worth(&usdt, 5_000_000).await.unwrap(), 5_000_000);
    }

    #[test]
    fn every_leg_pays_the_deposit_and_its_own_gas() {
        let assets = celo::assets();
        let legs = vec![
            Leg {
                asset: assets[0],
                amount: 4_000_000,
                min_out: 4_000_000,
                max_fee: 9,
                priority_fee: 1,
            },
            Leg {
                asset: assets[1],
                amount: 3_000_000,
                min_out: 2_980_000,
                max_fee: 9,
                priority_fee: 1,
            },
        ];
        let deposit = "0x2222222222222222222222222222222222222222";
        let steps = steps(&legs, deposit, 1_000);
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0].1["feeCurrency"], assets[0].fee_currency);
        assert_eq!(steps[1].1["feeCurrency"], assets[1].fee_currency);
        assert_eq!(steps[2].1["gas"], celo::SWAP_GAS.to_string());
        assert!(steps
            .iter()
            .all(|(_, s)| s["chain"] == "celo" && s["chainId"] == 42220));
        assert!(steps[0].0.data.contains(&deposit[2..]));
        assert!(steps[2].0.data.contains(&deposit[2..]));
    }
}
