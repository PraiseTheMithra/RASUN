use clap::{Parser, ValueEnum};
use std::path::PathBuf;

use rasun_core::cache::{
    DEFAULT_ADDRESS_CACHE_TTL_SECS, DEFAULT_PROCESSED_EVENT_CACHE_LIMIT,
    DEFAULT_PROCESSED_EVENT_CACHE_TTL_SECS,
};
use rasun_core::privacy::{DEFAULT_RESPONSE_DELAY_MAX_MS, DEFAULT_RESPONSE_DELAY_MIN_MS};
use rasun_core::{AddressIndexerKind, AddressNetwork, CommunicationProtocol};

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum ProtocolArg {
    Nip17,
    Nip04,
}

impl From<ProtocolArg> for CommunicationProtocol {
    fn from(value: ProtocolArg) -> Self {
        match value {
            ProtocolArg::Nip17 => Self::Nip17,
            ProtocolArg::Nip04 => Self::Nip04,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum IndexerKindArg {
    EsploraAddress,
    EsploraAddressTxs,
}

impl From<IndexerKindArg> for AddressIndexerKind {
    fn from(value: IndexerKindArg) -> Self {
        match value {
            IndexerKindArg::EsploraAddress => Self::EsploraAddress,
            IndexerKindArg::EsploraAddressTxs => Self::EsploraAddressTxs,
        }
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
    name = "rasun",
    author,
    version,
    about = "RASUN",
    long_about = "Address Sharing Using Nostr"
)]
pub struct Args {
    /// Initialize state only for a new, dedicated wallet branch. Omit on restart.
    #[arg(long, conflicts_with = "migrate_state")]
    pub initialize: bool,
    /// Confirm ownership/completeness of legacy state with no reservations to verify.
    /// Compatible nonempty legacy state is backed up and migrated automatically.
    #[arg(long)]
    pub migrate_state: bool,
    /// Allow the built-in Signet wallet and test Nostr identity. Never use for real funds.
    #[arg(long)]
    pub demo: bool,
    /// BIP-32 public key for a dedicated native SegWit branch.
    /// The built-in test key requires --demo and cannot receive funds for you.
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
    /// Stable Nostr secret in hex or bech32; required on every run.
    /// Keep the same identity and only one active allocator per wallet branch.
    #[arg(
        short = 'k',
        long = "nostr-key",
        env = "NOSTR_KEY",
        hide_env_values = true
    )]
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
    #[arg(
        long = "reqpass",
        default_value = "",
        env = "REQ_PASS",
        hide_env_values = true
    )]
    pub req_pass: String,
    /// protocol used for internally-generated direct messages such as the recovery log.
    /// request/response traffic still mirrors the requester protocol for compatibility.
    #[arg(
        long = "outbound-protocol",
        default_value = "nip17",
        env = "OUTBOUND_PROTOCOL",
        value_enum
    )]
    pub outbound_protocol: ProtocolArg,
    /// Local persistent cache; missing allocation history is rebuilt from recovery relays.
    /// If omitted, reuse existing current/legacy default state in place.
    /// New installations use XDG_STATE_HOME/rasun or ~/.local/state/rasun.
    #[arg(long = "cache-dir", env = "RASUN_CACHE_DIR")]
    pub cache_dir: Option<PathBuf>,
    /// address indexer API shape used to decide whether an address has already been seen.
    #[arg(
        long = "address-indexer-kind",
        visible_alias = "block-explorer-kind",
        default_value = "esplora-address",
        env = "ADDRESS_INDEXER_KIND",
        value_enum
    )]
    pub address_indexer_kind: IndexerKindArg,
    /// base URL for the address indexer API root.
    /// for Esplora-compatible servers this should usually end in `/api`.
    /// if unset, RASUN uses the public mempool.space endpoint for the selected network.
    #[arg(
        long = "address-indexer-base-url",
        visible_alias = "block-explorer-base-url",
        env = "ADDRESS_INDEXER_BASE_URL"
    )]
    pub address_indexer_base_url: Option<String>,
    /// retention of unused lookup observations; unused addresses are always rechecked.
    /// used observations are retained regardless of this value.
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
