use clap::Parser;
use std::path::PathBuf;

use crate::cache::{
    DEFAULT_ADDRESS_CACHE_TTL_SECS, DEFAULT_PROCESSED_EVENT_CACHE_LIMIT,
    DEFAULT_PROCESSED_EVENT_CACHE_TTL_SECS, default_cache_dir,
};
use crate::communication::CommunicationProtocol;
use crate::indexer::AddressIndexerKind;
use crate::privacy::{DEFAULT_RESPONSE_DELAY_MAX_MS, DEFAULT_RESPONSE_DELAY_MIN_MS};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AddressNetwork {
    Bitcoin,
    Signet,
}

impl AddressNetwork {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bitcoin => "bitcoin",
            Self::Signet => "signet",
        }
    }
}

impl std::fmt::Display for AddressNetwork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

fn parse_network(value: &str) -> Result<AddressNetwork, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "b" | "bitcoin" => Ok(AddressNetwork::Bitcoin),
        "s" | "signet" => Ok(AddressNetwork::Signet),
        _ => Err("expected one of: b, bitcoin, s, signet".to_string()),
    }
}

#[derive(Debug, Parser, Clone)]
#[command(
    author,
    version,
    about = "RASUN",
    long_about = "Address Sharing Using Nostr"
)]
pub struct Args {
    /// your bip-32 extended public key!
    /// default value is a predefined xpub for test purposes, you will not be able to recieve money by using this.
    #[arg(
        short = 'x',
        long = "extended-public-key",
        default_value = "tpubDC6zXTLA5Y96rECsqNbU3JPYVCbn8kSUoh3vqHX1sKRfKP5SgMHN6Cy5txJhDEFsuKUnTQ745sye3PTdSWrSMhoJFwzfq5zGWwSZK5912aK",
        env = "XPUB"
    )]
    pub xpub: String,
    /// derivation path of addresses from your provided xpub as root (default: m/0).
    #[arg(
        short = 'd',
        long = "derivation-path",
        default_value = "m/0",
        env = "DERIVATION_PATH"
    )]
    pub derivation_path: String,
    /// your nostr prvkey in hex or bech32. as a best practice, you should use your prvkey derived from m/696h.
    /// more importantly you should not use multiple nostr prvkeys, doing so results in collision between shared addresses.
    #[arg(short = 'k', long = "nostr-key", env = "NOSTR_KEY")]
    pub nostr_key: Option<String>,
    /// the list of your RASUN response relays, separated by space. less is better.
    #[arg(
        short = 'r',
        long = "nostr-response-relays",
        default_values = ["wss://relay.damus.io", "wss://relay.snort.social"],
        env = "NOSTR_RESPONSE_RELAYS",
        value_delimiter = ' '
    )]
    pub nostr_response_relays: Vec<String>,
    /// the list of your RASUN recovery relays, separated by space. more is better.
    #[arg(
        short = 'c',
        long = "nostr-recovery-relays",
        default_values = ["wss://relay.damus.io", "wss://relay.snort.social"],
        env = "NOSTR_RECOVERY_RELAYS",
        value_delimiter = ' '
    )]
    pub nostr_recovery_relays: Vec<String>,
    /// the local port your Tor (or other proxy) is listening to. if you're running Tor, try 9050.
    #[arg(short = 'p', long = "proxy-port", env = "PROXY_PORT")]
    pub proxy_port: Option<u16>,
    /// the network your using this with, type "b" for Bitcoin and "s" for Signet
    #[arg(
        short = 'n',
        long = "address-network",
        default_value = "signet",
        env = "ADDR_NETWORK",
        value_parser = parse_network
    )]
    pub network: AddressNetwork,

    /// your req_pass, this has to be concatenated to every request (default:"")
    #[arg(long = "reqpass", default_value = "", env = "REQ_PASS")]
    pub req_pass: String,
    /// protocol used for internally-generated direct messages such as the recovery log.
    /// request/response traffic still mirrors the requester protocol for compatibility.
    #[arg(
        long = "outbound-protocol",
        default_value_t = CommunicationProtocol::Nip17,
        env = "OUTBOUND_PROTOCOL",
        value_enum
    )]
    pub outbound_protocol: CommunicationProtocol,
    /// directory used for the persistent cache.
    #[arg(
        long = "cache-dir",
        default_value_os_t = default_cache_dir(),
        env = "RASUN_CACHE_DIR"
    )]
    pub cache_dir: PathBuf,
    /// address indexer API shape used to decide whether an address has already been seen.
    #[arg(
        long = "address-indexer-kind",
        visible_alias = "block-explorer-kind",
        default_value_t = AddressIndexerKind::EsploraAddress,
        env = "ADDRESS_INDEXER_KIND",
        value_enum
    )]
    pub address_indexer_kind: AddressIndexerKind,
    /// base URL for the address indexer API root.
    /// for Esplora-compatible servers this should usually end in `/api`.
    /// if unset, RASUN uses the public mempool.space endpoint for the selected network.
    #[arg(
        long = "address-indexer-base-url",
        visible_alias = "block-explorer-base-url",
        env = "ADDRESS_INDEXER_BASE_URL"
    )]
    pub address_indexer_base_url: Option<String>,
    /// seconds to keep cached address-usage lookups from the configured indexer. set to 0 to disable.
    #[arg(
        long = "address-cache-ttl-secs",
        default_value_t = DEFAULT_ADDRESS_CACHE_TTL_SECS,
        env = "ADDRESS_CACHE_TTL_SECS"
    )]
    pub address_cache_ttl_secs: u64,
    /// seconds to keep processed event ids in the persistent dedupe cache. set to 0 to disable.
    #[arg(
        long = "processed-event-cache-ttl-secs",
        default_value_t = DEFAULT_PROCESSED_EVENT_CACHE_TTL_SECS,
        env = "PROCESSED_EVENT_CACHE_TTL_SECS"
    )]
    pub processed_event_cache_ttl_secs: u64,
    /// maximum processed event ids to keep in memory and on disk. set to 0 to disable.
    #[arg(
        long = "processed-event-cache-limit",
        default_value_t = DEFAULT_PROCESSED_EVENT_CACHE_LIMIT,
        env = "PROCESSED_EVENT_CACHE_LIMIT"
    )]
    pub processed_event_cache_limit: usize,
    /// minimum NIP-13 proof-of-work difficulty required on inbound request events.
    /// set to 0 to disable the requirement.
    #[arg(long = "min-request-pow", default_value_t = 0, env = "MIN_REQUEST_POW")]
    pub min_request_pow: u8,
    /// lower bound of the randomized response delay window used to reduce timing correlation.
    /// set both min and max to 0 to disable reply jitter entirely.
    #[arg(
        long = "response-delay-min-ms",
        default_value_t = DEFAULT_RESPONSE_DELAY_MIN_MS,
        env = "RESPONSE_DELAY_MIN_MS"
    )]
    pub response_delay_min_ms: u64,
    /// upper bound of the randomized response delay window used to reduce timing correlation.
    #[arg(
        long = "response-delay-max-ms",
        default_value_t = DEFAULT_RESPONSE_DELAY_MAX_MS,
        env = "RESPONSE_DELAY_MAX_MS"
    )]
    pub response_delay_max_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::{AddressNetwork, parse_network};

    #[test]
    fn parses_short_and_long_network_names() {
        assert_eq!(parse_network("b").unwrap(), AddressNetwork::Bitcoin);
        assert_eq!(parse_network("bitcoin").unwrap(), AddressNetwork::Bitcoin);
        assert_eq!(parse_network("s").unwrap(), AddressNetwork::Signet);
        assert_eq!(parse_network("signet").unwrap(), AddressNetwork::Signet);
    }

    #[test]
    fn rejects_invalid_network_names() {
        assert!(parse_network("testnet").is_err());
    }

    #[test]
    fn network_display_matches_cli_names() {
        assert_eq!(AddressNetwork::Bitcoin.to_string(), "bitcoin");
        assert_eq!(AddressNetwork::Signet.to_string(), "signet");
    }
}
