use serde::{Deserialize, Serialize};
use std::time::Duration;
use thiserror::Error;
const API: &str = "https://1click.chaindefuser.com/v0";
#[derive(Debug, Error)]
pub enum Error {
    #[error("1Click request: {0}")]
    Http(#[from] reqwest::Error),
    #[error("1Click HTTP {0}: {1}")]
    Venue(reqwest::StatusCode, String),
    #[error("1Click quote lacks a safe deposit route")]
    InvalidQuote,
}
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    key: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Token {
    pub asset_id: String,
    pub blockchain: String,
    pub symbol: String,
    pub decimals: u32,
    pub contract_address: Option<String>,
    pub price: Option<serde_json::Value>,
    pub coingecko_id: Option<String>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuoteRequest<'a> {
    pub dry: bool,
    pub swap_type: &'static str,
    pub slippage_tolerance: u32,
    pub origin_asset: &'a str,
    pub deposit_type: &'static str,
    pub destination_asset: &'a str,
    pub amount: &'a str,
    pub recipient: &'a str,
    pub recipient_type: &'static str,
    pub refund_to: &'a str,
    pub refund_type: &'static str,
    pub deadline: &'a str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub app_fees: Vec<AppFee>,
    /// "MEMO" where deposits share one address and a memo tells them apart (Stellar).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deposit_mode: Option<&'static str>,
}
/// A fee 1Click takes for the app out of what it swaps, in basis points, paid to a NEAR account when
/// the swap settles (a refunded swap pays none).
#[derive(Clone, Debug, Serialize)]
pub struct AppFee {
    pub recipient: String,
    pub fee: u32,
}
impl<'a> QuoteRequest<'a> {
    /// A deposit from another chain: the user sends about `amount` (at least 99% of it) to the deposit
    /// address; it becomes `destination_asset` for `recipient`. Refunds go to their NEAR Intents
    /// account, since they may have no wallet on the origin chain.
    pub fn flex_deposit(
        origin_asset: &'a str,
        destination_asset: &'a str,
        amount: &'a str,
        recipient: &'a str,
        refund_to_near: &'a str,
        deadline: &'a str,
    ) -> Self {
        Self {
            dry: false,
            swap_type: "FLEX_INPUT",
            slippage_tolerance: 100,
            origin_asset,
            deposit_type: "ORIGIN_CHAIN",
            destination_asset,
            amount,
            recipient,
            recipient_type: "DESTINATION_CHAIN",
            refund_to: refund_to_near,
            refund_type: "INTENTS",
            deadline,
            app_fees: Vec::new(),
            deposit_mode: None,
        }
    }
    pub fn exact_input(
        origin_asset: &'a str,
        destination_asset: &'a str,
        amount: &'a str,
        recipient: &'a str,
        refund_to: &'a str,
        deadline: &'a str,
        dry: bool,
    ) -> Self {
        Self {
            dry,
            swap_type: "EXACT_INPUT",
            slippage_tolerance: 100,
            origin_asset,
            deposit_type: "ORIGIN_CHAIN",
            destination_asset,
            amount,
            recipient,
            recipient_type: "DESTINATION_CHAIN",
            refund_to,
            refund_type: "ORIGIN_CHAIN",
            deadline,
            app_fees: Vec::new(),
            deposit_mode: None,
        }
    }
    /// Fix what the recipient gets; 1Click adds fees and the input-side price buffer to amount_in.
    pub fn exact_output(
        origin_asset: &'a str,
        destination_asset: &'a str,
        amount: &'a str,
        recipient: &'a str,
        refund_to: &'a str,
        deadline: &'a str,
        dry: bool,
    ) -> Self {
        Self {
            swap_type: "EXACT_OUTPUT",
            ..Self::exact_input(
                origin_asset,
                destination_asset,
                amount,
                recipient,
                refund_to,
                deadline,
                dry,
            )
        }
    }
}
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Quote {
    pub amount_in: String,
    pub amount_out: String,
    pub amount_out_usd: String,
    pub min_amount_out: Option<String>,
    #[serde(default)]
    pub min_amount_in: Option<String>,
    pub deposit_address: Option<String>,
    pub deposit_memo: Option<String>,
    pub time_estimate: Option<u64>,
    pub deadline: Option<String>,
}
#[derive(Deserialize)]
pub struct QuoteResponse {
    pub quote: Quote,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub status: String,
    pub swap_details: Option<SwapDetails>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwapDetails {
    #[serde(default)]
    pub origin_chain_tx_hashes: Vec<ChainTx>,
    #[serde(default)]
    pub near_tx_hashes: Vec<String>,
    #[serde(default)]
    pub destination_chain_tx_hashes: Vec<ChainTx>,
    // What actually reached the recipient (base units), once settled.
    #[serde(default)]
    pub amount_out: Option<String>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChainTx {
    pub hash: String,
    pub explorer_url: Option<String>,
}
impl Client {
    pub fn new(key: Option<String>) -> Result<Self, reqwest::Error> {
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .user_agent("atlas-engine")
                .build()?,
            key,
        })
    }
    pub async fn tokens(&self) -> Result<Vec<Token>, Error> {
        self.decode(
            self.auth(self.http.get(format!("{API}/tokens")))
                .send()
                .await?,
        )
        .await
    }
    pub async fn quote(&self, req: &QuoteRequest<'_>) -> Result<Quote, Error> {
        let response: QuoteResponse = self
            .decode(
                self.auth(self.http.post(format!("{API}/quote")))
                    .json(req)
                    .send()
                    .await?,
            )
            .await?;
        let q = response.quote;
        if q.amount_in
            .parse::<u128>()
            .ok()
            .filter(|n| *n > 0)
            .is_none()
            || q.amount_out
                .parse::<u128>()
                .ok()
                .filter(|n| *n > 0)
                .is_none()
            || (!req.dry && q.deposit_address.as_deref().unwrap_or("").is_empty())
        {
            return Err(Error::InvalidQuote);
        }
        Ok(q)
    }
    pub async fn status(
        &self,
        deposit_address: &str,
        deposit_memo: Option<&str>,
    ) -> Result<Status, Error> {
        let mut params = vec![("depositAddress", deposit_address)];
        if let Some(memo) = deposit_memo {
            params.push(("depositMemo", memo));
        }
        self.decode(
            self.auth(self.http.get(format!("{API}/status")))
                .query(&params)
                .send()
                .await?,
        )
        .await
    }
    fn auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(key) = &self.key {
            req.header("X-API-Key", key)
        } else {
            req
        }
    }
    async fn decode<T: serde::de::DeserializeOwned>(
        &self,
        response: reqwest::Response,
    ) -> Result<T, Error> {
        if !response.status().is_success() {
            let code = response.status();
            return Err(Error::Venue(
                code,
                response.text().await?.chars().take(500).collect(),
            ));
        }
        Ok(response.json().await?)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn successful_status_has_destination_hash_objects() {
        let result: Status = serde_json::from_value(serde_json::json!({
            "status":"SUCCESS","swapDetails":{"destinationChainTxHashes":[
                {"hash":"0xabc","explorerUrl":"https://example.com/tx/0xabc"}]}}))
        .unwrap();
        assert_eq!(
            result.swap_details.unwrap().destination_chain_tx_hashes[0].hash,
            "0xabc"
        );
    }
    #[test]
    fn status_carries_every_hop() {
        // Shape from 1Click's OpenAPI (GET /v0/status swapDetails).
        let result: Status = serde_json::from_value(serde_json::json!({
            "status":"SUCCESS","swapDetails":{
                "originChainTxHashes":[{"hash":"0xsui","explorerUrl":"https://suiscan.xyz/mainnet/tx/0xsui"}],
                "nearTxHashes":["Near1"],
                "destinationChainTxHashes":[{"hash":"5sol","explorerUrl":"https://solscan.io/tx/5sol"}]}}))
        .unwrap();
        let details = result.swap_details.unwrap();
        assert_eq!(details.origin_chain_tx_hashes[0].hash, "0xsui");
        assert_eq!(details.near_tx_hashes, vec!["Near1"]);
    }
    #[test]
    fn quote_request_is_exact_input_and_origin_chain() {
        let r = QuoteRequest::exact_input(
            "usdc",
            "mon",
            "1000000",
            "recipient",
            "refund",
            "2026-10-01T00:00:00Z",
            false,
        );
        let v = serde_json::to_value(r).unwrap();
        assert_eq!(v["swapType"], "EXACT_INPUT");
        assert_eq!(v["depositType"], "ORIGIN_CHAIN");
        assert_eq!(v["slippageTolerance"], 100);
    }
}
