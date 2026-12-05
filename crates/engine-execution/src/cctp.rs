//! Circle's CCTP v2: USDC burned on one chain and minted on another, nothing wrapped.
//!
//! Arc cash moves to Base this way before a bank payout. The user's Arc wallet signs two calls (an
//! exact approval, then the burn) and pays their gas in its own USDC, Arc's gas coin. The burn asks
//! Circle's Forwarding Service to mint on Base, so nobody needs ETH; its fee comes out of the cash
//! that moves. Atlas pays nothing.
use reqwest::Client;
use serde_json::Value;
use std::time::Duration;

pub const ARC_DOMAIN: u32 = 26;
pub const BASE_DOMAIN: u32 = 6;
pub const STELLAR_DOMAIN: u32 = 27;
pub const ARC_USDC: &str = "0x3600000000000000000000000000000000000000";
// Same address on Arc and Base (checked on Arc's chain on 2026-12-05).
pub const TOKEN_MESSENGER: &str = "0x28b5a0e9c621a5badaa536219b3a228c8168cf5d";
// Fast: minted once Circle sees the burn, not after hard finality.
const FAST: u32 = 1000;
// "cctp-forward", version 0, no extra data: Circle mints on the destination for its fee.
const FORWARD_HOOK: &str = "636374702d666f72776172640000000000000000000000000000000000000000";
const IRIS: &str = "https://iris-api.circle.com";

#[derive(Debug, thiserror::Error)]
pub enum CctpError {
    #[error("Circle didn't answer: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Circle's answer changed shape: {0}")]
    Invalid(&'static str),
}

/// One call for the user's wallet to send, in order.
#[derive(Clone, Debug, PartialEq)]
pub struct Call {
    pub to: String,
    pub data: String,
}

/// Moving `land` USDC: what leaves (`land + fee`), the fee, and the two calls.
#[derive(Clone, Debug, PartialEq)]
pub struct Burn {
    pub land: u128,
    pub fee: u128,
    pub calls: [Call; 2],
}

/// Where a transfer stands, read from Circle by its burn hash.
#[derive(Clone, Debug, PartialEq)]
pub enum Transfer {
    /// Circle hasn't seen the burn yet, or hasn't minted.
    Moving,
    /// Minted on the destination.
    Landed { mint_tx: String },
    /// Held up: Circle's reason (too low a fee, over a limit…).
    Held(String),
}

#[derive(Clone)]
pub struct CctpClient {
    http: Client,
}

impl CctpClient {
    pub fn new() -> Result<Self, CctpError> {
        Ok(Self {
            http: Client::builder().timeout(Duration::from_secs(10)).build()?,
        })
    }

    /// What Circle charges right now to burn on `from` and mint on `to` for `land` USDC: the
    /// protocol fee (basis points) plus the forwarding fee at its middle estimate.
    pub async fn fee(&self, from: u32, to: u32, land: u128) -> Result<u128, CctpError> {
        let body: Value = self
            .http
            .get(format!("{IRIS}/v2/burn/USDC/fees/{from}/{to}?forward=true"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        fast_fee(&body, land)
    }

    /// The burn's progress, from the hash of the transaction on `from`.
    pub async fn status(&self, from: u32, burn_tx: &str) -> Result<Transfer, CctpError> {
        if !is_hash(burn_tx) {
            return Err(CctpError::Invalid("burn hash"));
        }
        let response = self
            .http
            .get(format!("{IRIS}/v2/messages/{from}"))
            .query(&[("transactionHash", burn_tx)])
            .send()
            .await?;
        // Circle answers 404 until it has seen the burn.
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(Transfer::Moving);
        }
        transfer(&response.error_for_status()?.json().await?)
    }
}

// The fast row's fee for `land`: protocol basis points (rounded up) plus the forwarding fee.
fn fast_fee(body: &Value, land: u128) -> Result<u128, CctpError> {
    let row = body
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|r| r["finalityThreshold"].as_u64() == Some(FAST.into()))
        })
        .ok_or(CctpError::Invalid("fast fee"))?;
    let bps = row["minimumFee"]
        .as_f64()
        .filter(|b| (0.0..=100.0).contains(b))
        .ok_or(CctpError::Invalid("protocol fee"))?;
    let forward = row["forwardFee"]["med"]
        .as_u64()
        .filter(|f| *f <= 1_000_000)
        .ok_or(CctpError::Invalid("forward fee"))?;
    // Hundredths of a basis point, so a fee like 1.3 bps stays exact.
    let protocol = (land * (bps * 100.0).round() as u128).div_ceil(1_000_000);
    Ok(protocol + u128::from(forward))
}

fn transfer(body: &Value) -> Result<Transfer, CctpError> {
    let Some(message) = body["messages"].as_array().and_then(|m| m.first()) else {
        return Ok(Transfer::Moving);
    };
    if message["forwardState"].as_str() == Some("COMPLETE") {
        let mint_tx = message["destinationMintTxHash"]
            .as_str()
            .or(message["forwardTxHash"].as_str())
            .filter(|h| is_hash(h))
            .ok_or(CctpError::Invalid("mint hash"))?;
        return Ok(Transfer::Landed {
            mint_tx: mint_tx.to_string(),
        });
    }
    if matches!(message["forwardState"].as_str(), Some("FAILED")) {
        return Ok(Transfer::Held("forwarding failed".into()));
    }
    Ok(match message["delayReason"].as_str() {
        Some(reason) if !reason.is_empty() => Transfer::Held(reason.into()),
        _ => Transfer::Moving,
    })
}

/// The two calls that move `land` USDC from `wallet` on Arc to the same wallet on Base, with `fee`
/// (from [`CctpClient::fee`]) burned on top for Circle to keep.
pub fn arc_to_base(wallet: &str, land: u128, fee: u128) -> Result<Burn, CctpError> {
    if !is_address(wallet) {
        return Err(CctpError::Invalid("wallet"));
    }
    if land == 0 {
        return Err(CctpError::Invalid("amount"));
    }
    let burned = land + fee;
    let approve = format!(
        "0x095ea7b3{}{}",
        word_address(TOKEN_MESSENGER),
        word(burned)
    );
    // depositForBurnWithHook(amount, destinationDomain, mintRecipient, burnToken,
    // destinationCaller, maxFee, minFinalityThreshold, hookData)
    let burn = format!(
        "0x779b432d{}{}{}{}{}{}{}{}{}{FORWARD_HOOK}",
        word(burned),
        word(BASE_DOMAIN.into()),
        word_address(wallet),
        word_address(ARC_USDC),
        word(0),
        word(fee),
        word(FAST.into()),
        word(8 * 32),
        word(32),
    );
    Ok(Burn {
        land,
        fee,
        calls: [
            Call {
                to: ARC_USDC.into(),
                data: approve,
            },
            Call {
                to: TOKEN_MESSENGER.into(),
                data: burn,
            },
        ],
    })
}

fn word(n: u128) -> String {
    format!("{n:064x}")
}

fn word_address(address: &str) -> String {
    format!("{:0>64}", address[2..].to_ascii_lowercase())
}

fn is_address(s: &str) -> bool {
    s.len() == 42 && s.starts_with("0x") && s[2..].bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_hash(s: &str) -> bool {
    s.len() == 66 && s.starts_with("0x") && s[2..].bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const WALLET: &str = "0x1111111111111111111111111111111111111111";

    #[test]
    fn the_fee_is_circles_forwarding_plus_its_protocol_share() {
        // Live on 2026-12-05 for Arc → Base.
        let arc = json!([{"finalityThreshold":1000,"minimumFee":0,"forwardFee":{"low":52298,"med":52473,"high":53383}},
            {"finalityThreshold":2000,"minimumFee":0,"forwardFee":{"low":52298,"med":52473,"high":53383}}]);
        assert_eq!(fast_fee(&arc, 10_000_000).unwrap(), 52_473);
        // Circle's own example: 1.3 bps on $10 is 1,300 units.
        let docs = json!([{"finalityThreshold":1000,"minimumFee":1.3,"forwardFee":{"low":56035,"med":57543,"high":59052}}]);
        assert_eq!(fast_fee(&docs, 10_000_000).unwrap(), 58_843);
        assert!(fast_fee(&json!([{"finalityThreshold":2000,"minimumFee":0}]), 1).is_err());
        assert!(fast_fee(&json!([{"finalityThreshold":1000,"minimumFee":0}]), 1).is_err());
    }

    #[test]
    fn the_burn_mints_to_the_same_wallet_on_base_with_forwarding() {
        let burn = arc_to_base(WALLET, 10_000_000, 52_473).unwrap();
        // Checked against `cast calldata` for the same arguments.
        assert_eq!(
            burn.calls[0].data,
            "0x095ea7b300000000000000000000000028b5a0e9c621a5badaa536219b3a228c8168cf5d0000000000000000000000000000000000000000000000000000000000996379"
        );
        assert_eq!(burn.calls[0].to, ARC_USDC);
        assert_eq!(burn.calls[1].to, TOKEN_MESSENGER);
        assert_eq!(
            burn.calls[1].data,
            include_str!("fixtures/cctp-arc-burn.txt").trim()
        );
        assert!(arc_to_base("0x12", 1, 0).is_err());
        assert!(arc_to_base(WALLET, 0, 0).is_err());
    }

    #[test]
    fn circles_status_reads_as_moving_landed_or_held() {
        let h = |c: char| format!("0x{}", c.to_string().repeat(64));
        assert_eq!(transfer(&json!({"messages":[]})).unwrap(), Transfer::Moving);
        assert_eq!(
            transfer(&json!({"messages":[{"status":"complete","forwardState":"PENDING","forwardTxHash":h('a')}]})).unwrap(),
            Transfer::Moving
        );
        assert_eq!(
            transfer(&json!({"messages":[{"status":"complete","forwardState":"COMPLETE","forwardTxHash":h('a'),"destinationMintTxHash":h('b')}]})).unwrap(),
            Transfer::Landed { mint_tx: h('b') }
        );
        assert_eq!(
            transfer(&json!({"messages":[{"status":"pending_confirmations","delayReason":"insufficient_fee"}]})).unwrap(),
            Transfer::Held("insufficient_fee".into())
        );
    }
}
