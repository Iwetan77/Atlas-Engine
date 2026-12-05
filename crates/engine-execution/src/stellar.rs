//! Stellar, read-only for now: where USDC sits and what an account needs to hold it.
//!
//! Costs, checked on 2026-12-05: a payment's fee is 100 stroops (0.00001 XLM, about $0.000001). An
//! account keeps a refundable reserve of 0.5 XLM per base entry and per trustline, so one holding
//! USDC keeps 1.5 XLM (about $0.16). That's a deposit the user keeps, not a fee. CCTP links Stellar
//! (domain 27) to Base at no protocol fee on the standard path; Circle doesn't forward mints to
//! Stellar, so the receiving account submits its own mint.
use reqwest::Client;
use serde_json::Value;
use std::time::Duration;

pub const USDC_ISSUER: &str = "GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN";
pub const CCTP_DOMAIN: u32 = 27;
/// Stroops (1 XLM = 10,000,000): one operation's fee, and one reserve entry.
pub const BASE_FEE: u64 = 100;
pub const BASE_RESERVE: u64 = 5_000_000;
const HORIZON: &str = "https://horizon.stellar.org";

#[derive(Debug, thiserror::Error)]
pub enum StellarError {
    #[error("Stellar didn't answer: {0}")]
    Http(#[from] reqwest::Error),
    #[error("not a Stellar account address")]
    Address,
    #[error("Horizon's answer changed shape: {0}")]
    Invalid(&'static str),
}

/// An account as far as USDC is concerned.
#[derive(Clone, Debug, PartialEq)]
pub enum Account {
    /// Not on the network yet: it needs its reserve before it can hold anything.
    Missing,
    /// On the network, without a USDC trustline.
    NoUsdc { xlm: u64, reserve: u64 },
    /// Holds USDC: `usdc` in 6-decimal units like every other USDC Atlas counts.
    Usdc { usdc: u128, xlm: u64, reserve: u64 },
}

#[derive(Clone)]
pub struct StellarClient {
    http: Client,
    horizon: String,
}

impl StellarClient {
    pub fn new(horizon: Option<String>) -> Result<Self, StellarError> {
        Ok(Self {
            http: Client::builder().timeout(Duration::from_secs(8)).build()?,
            horizon: horizon
                .filter(|h| !h.is_empty())
                .unwrap_or_else(|| HORIZON.into()),
        })
    }

    pub async fn account(&self, address: &str) -> Result<Account, StellarError> {
        if !is_account(address) {
            return Err(StellarError::Address);
        }
        let response = self
            .http
            .get(format!("{}/accounts/{address}", self.horizon))
            .send()
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(Account::Missing);
        }
        read_account(&response.error_for_status()?.json().await?)
    }
}

/// The XLM an account must keep: two base entries, one per subentry (a trustline is one), less
/// what a sponsor holds for it, plus what it holds for others.
pub fn reserve(subentries: u64, sponsoring: u64, sponsored: u64) -> u64 {
    (2 + subentries + sponsoring).saturating_sub(sponsored) * BASE_RESERVE
}

fn read_account(body: &Value) -> Result<Account, StellarError> {
    let count = |k: &str| body[k].as_u64().unwrap_or(0);
    let keep = reserve(
        body["subentry_count"]
            .as_u64()
            .ok_or(StellarError::Invalid("subentries"))?,
        count("num_sponsoring"),
        count("num_sponsored"),
    );
    let balances = body["balances"]
        .as_array()
        .ok_or(StellarError::Invalid("balances"))?;
    let xlm = balances
        .iter()
        .find(|b| b["asset_type"] == "native")
        .and_then(|b| stroops(b["balance"].as_str()?))
        .ok_or(StellarError::Invalid("XLM balance"))?;
    let usdc = balances.iter().find(|b| {
        b["asset_type"] == "credit_alphanum4"
            && b["asset_code"] == "USDC"
            && b["asset_issuer"] == USDC_ISSUER
    });
    Ok(match usdc {
        None => Account::NoUsdc { xlm, reserve: keep },
        Some(b) => Account::Usdc {
            // Stellar counts 7 decimals; the 7th is dropped, never rounded up.
            usdc: u128::from(
                stroops(b["balance"].as_str().ok_or(StellarError::Invalid("USDC"))?)
                    .ok_or(StellarError::Invalid("USDC"))?
                    / 10,
            ),
            xlm,
            reserve: keep,
        },
    })
}

// "12.3456789" → 123456789: Horizon's amounts always carry 7 decimals.
fn stroops(amount: &str) -> Option<u64> {
    let (whole, frac) = amount.split_once('.')?;
    if frac.len() != 7 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    whole
        .parse::<u64>()
        .ok()?
        .checked_mul(10_000_000)?
        .checked_add(frac.parse().ok()?)
}

/// A public account address (G…): base32 of a version byte, a 32-byte key and a CRC16 checksum.
pub fn is_account(address: &str) -> bool {
    if address.len() != 56 || !address.starts_with('G') {
        return false;
    }
    let mut bytes = Vec::with_capacity(35);
    let (mut buffer, mut bits) = (0u32, 0);
    for c in address.bytes() {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'2'..=b'7' => c - b'2' + 26,
            _ => return false,
        };
        buffer = (buffer << 5) | u32::from(value);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push((buffer >> bits) as u8);
        }
    }
    if bytes.len() != 35 || bytes[0] != 6 << 3 {
        return false;
    }
    let crc = crc16(&bytes[..33]);
    bytes[33..] == crc.to_le_bytes()
}

// CRC16-XModem, as strkeys use.
fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for byte in data {
        crc ^= u16::from(*byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn account_addresses_are_checked_to_the_checksum() {
        assert!(is_account(USDC_ISSUER));
        assert!(is_account(
            "GAAZI4TCR3TY5OJHCTJC2A4QSY6CJWJH5IAJTGKIN2ER7LBNVKOCCWN7"
        ));
        // One letter off, a secret seed, a contract and junk all fail.
        assert!(!is_account(
            "GAAZI4TCR3TY5OJHCTJC2A4QSY6CJWJH5IAJTGKIN2ER7LBNVKOCCWN6"
        ));
        assert!(!is_account(
            "SAAZI4TCR3TY5OJHCTJC2A4QSY6CJWJH5IAJTGKIN2ER7LBNVKOCCWN7"
        ));
        assert!(!is_account("0x1111111111111111111111111111111111111111"));
    }

    #[test]
    fn an_account_with_usdc_keeps_one_and_a_half_xlm() {
        let body = json!({"subentry_count":1,"num_sponsoring":0,"num_sponsored":0,"balances":[
            {"balance":"12.3456789","asset_type":"credit_alphanum4","asset_code":"USDC","asset_issuer":USDC_ISSUER},
            {"balance":"1.5000000","asset_type":"native"}]});
        assert_eq!(
            read_account(&body).unwrap(),
            Account::Usdc {
                usdc: 12_345_678,
                xlm: 15_000_000,
                reserve: 15_000_000
            }
        );
        // A look-alike USDC from another issuer isn't USDC.
        let fake = json!({"subentry_count":1,"balances":[
            {"balance":"99.0000000","asset_type":"credit_alphanum4","asset_code":"USDC","asset_issuer":"GBAD"},
            {"balance":"2.0000000","asset_type":"native"}]});
        assert_eq!(
            read_account(&fake).unwrap(),
            Account::NoUsdc {
                xlm: 20_000_000,
                reserve: 15_000_000
            }
        );
        // A sponsored trustline costs its holder nothing.
        assert_eq!(reserve(1, 0, 1), 10_000_000);
        assert_eq!(stroops("1.5"), None);
    }
}
