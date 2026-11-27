//! Address-usage indexer support.
//!
//! RASUN only needs one blockchain-side question answered: "has this
//! address been used yet?" Instead of hardcoding one public explorer, this
//! module lets operators choose an indexer API shape and API root. That
//! makes privacy-preserving deployments with self-hosted infrastructure
//! possible while still keeping sensible public defaults for Bitcoin and
//! Signet.

use clap::ValueEnum;
use serde_json::Value;

use crate::AppResult;
use crate::args::AddressNetwork;

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum AddressIndexerKind {
    EsploraAddress,
    EsploraAddressTxs,
}

impl AddressIndexerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EsploraAddress => "esplora-address",
            Self::EsploraAddressTxs => "esplora-address-txs",
        }
    }
}

impl std::fmt::Display for AddressIndexerKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AddressIndexerConfig {
    kind: AddressIndexerKind,
    base_url: String,
}

impl AddressIndexerConfig {
    pub fn new(network: AddressNetwork, kind: AddressIndexerKind, base_url: Option<&str>) -> Self {
        let base_url = base_url
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(normalize_base_url)
            .unwrap_or_else(|| Self::default_base_url(network).to_string());

        Self { kind, base_url }
    }

    pub fn kind(&self) -> AddressIndexerKind {
        self.kind
    }

    pub fn base_url(&self) -> &str {
        self.base_url.as_str()
    }

    pub fn default_base_url(network: AddressNetwork) -> &'static str {
        match network {
            AddressNetwork::Bitcoin => "https://mempool.space/api",
            AddressNetwork::Signet => "https://mempool.space/signet/api",
        }
    }

    pub fn address_usage_url(&self, address: &str) -> String {
        match self.kind {
            AddressIndexerKind::EsploraAddress => {
                format!("{}/address/{address}", self.base_url)
            }
            AddressIndexerKind::EsploraAddressTxs => {
                format!("{}/address/{address}/txs", self.base_url)
            }
        }
    }

    pub async fn is_address_unused(
        &self,
        client: &reqwest::Client,
        address: &str,
    ) -> AppResult<bool> {
        let response = client
            .get(self.address_usage_url(address))
            .send()
            .await?
            .error_for_status()?;
        let json = response.json().await?;
        self.parse_address_usage_response(json)
    }

    pub fn parse_address_usage_response(&self, response: Value) -> AppResult<bool> {
        match self.kind {
            AddressIndexerKind::EsploraAddress => parse_esplora_address_response(response),
            AddressIndexerKind::EsploraAddressTxs => parse_esplora_txs_response(response),
        }
    }
}

fn normalize_base_url(value: &str) -> String {
    value.trim_end_matches('/').to_string()
}

fn parse_esplora_address_response(response: Value) -> AppResult<bool> {
    let Some(chain_stats) = response.get("chain_stats") else {
        return Err(std::io::Error::other("indexer response is missing chain_stats").into());
    };
    let Some(mempool_stats) = response.get("mempool_stats") else {
        return Err(std::io::Error::other("indexer response is missing mempool_stats").into());
    };

    let chain_count = tx_count_from_stats(chain_stats)?;
    let mempool_count = tx_count_from_stats(mempool_stats)?;
    Ok(chain_count + mempool_count == 0)
}

fn parse_esplora_txs_response(response: Value) -> AppResult<bool> {
    let Some(txs) = response.as_array() else {
        return Err(std::io::Error::other("indexer tx response is not a JSON array").into());
    };

    Ok(txs.is_empty())
}

fn tx_count_from_stats(stats: &Value) -> AppResult<u64> {
    stats
        .get("tx_count")
        .and_then(Value::as_u64)
        .ok_or_else(|| std::io::Error::other("indexer stats are missing tx_count").into())
}

#[cfg(test)]
mod tests {
    use super::{AddressIndexerConfig, AddressIndexerKind};
    use crate::args::AddressNetwork;
    use serde_json::json;

    #[test]
    fn defaults_match_network() {
        assert_eq!(
            AddressIndexerConfig::default_base_url(AddressNetwork::Bitcoin),
            "https://mempool.space/api"
        );
        assert_eq!(
            AddressIndexerConfig::default_base_url(AddressNetwork::Signet),
            "https://mempool.space/signet/api"
        );
    }

    #[test]
    fn trims_trailing_slash_from_custom_base_url() {
        let config = AddressIndexerConfig::new(
            AddressNetwork::Signet,
            AddressIndexerKind::EsploraAddress,
            Some("https://indexer.example/api/"),
        );

        assert_eq!(config.base_url(), "https://indexer.example/api");
        assert_eq!(
            config.address_usage_url("tb1qexample"),
            "https://indexer.example/api/address/tb1qexample"
        );
    }

    #[test]
    fn esplora_address_response_marks_unused_address() {
        let config = AddressIndexerConfig::new(
            AddressNetwork::Bitcoin,
            AddressIndexerKind::EsploraAddress,
            None,
        );

        let unused = config
            .parse_address_usage_response(json!({
                "chain_stats": { "tx_count": 0 },
                "mempool_stats": { "tx_count": 0 }
            }))
            .unwrap();

        assert!(unused);
    }

    #[test]
    fn esplora_address_response_marks_seen_address_used() {
        let config = AddressIndexerConfig::new(
            AddressNetwork::Bitcoin,
            AddressIndexerKind::EsploraAddress,
            None,
        );

        let unused = config
            .parse_address_usage_response(json!({
                "chain_stats": { "tx_count": 1 },
                "mempool_stats": { "tx_count": 0 }
            }))
            .unwrap();

        assert!(!unused);
    }

    #[test]
    fn esplora_txs_response_treats_non_empty_list_as_used() {
        let config = AddressIndexerConfig::new(
            AddressNetwork::Bitcoin,
            AddressIndexerKind::EsploraAddressTxs,
            None,
        );

        let unused = config
            .parse_address_usage_response(json!([{ "txid": "abc" }]))
            .unwrap();

        assert!(!unused);
    }
}
