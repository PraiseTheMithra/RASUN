use std::net::SocketAddr;

pub mod cache;
pub mod communication;
pub mod config;
pub mod indexer;
pub mod privacy;
pub mod recovery;
pub mod responder;
pub mod service;
pub mod wallet;

#[cfg(test)]
mod test_support;

pub use communication::{
    CommunicationProtocol, ParsedDirectMessage, RequestPowError, SentDirectMessage,
    compose_nip04_direct_msg_event, compose_nip04_direct_msg_event_with_pow,
    compose_nip17_private_msg_event, compose_nip17_private_msg_event_with_pow,
    parse_incoming_direct_message, send_direct_msg, validate_request_pow,
};
pub use config::{AddressNetwork, ConfigurationError, RunMode};
pub use indexer::{AddressIndexerConfig, AddressIndexerKind};
pub use privacy::{DEFAULT_RESPONSE_DELAY_MAX_MS, DEFAULT_RESPONSE_DELAY_MIN_MS, ResponseJitter};
pub use responder::{AsunRequest, Responder, ResponderConfig, classify_request};
pub use service::{ServiceConfig, ServiceEngine, ServiceHandle, ServicePhase, ServiceStatus};

pub type AppResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Select a process-wide TLS provider before any networking clients are created.
/// Reqwest enables AWS-LC while the Nostr transport also enables ring, so rustls
/// cannot infer a provider from features. Respect a provider installed by a host.
pub fn init_crypto_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        // An error only means another caller already installed the process provider.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

pub fn build_nostr_client(keys: nostr_sdk::Keys, proxy: Option<SocketAddr>) -> nostr_sdk::Client {
    init_crypto_provider();
    let mut builder = nostr_sdk::Client::builder().signer(keys);

    if let Some(proxy) = proxy {
        let opts = nostr_sdk::ClientOptions::new()
            .connection(nostr_sdk::client::Connection::new().proxy(proxy));
        builder = builder.opts(opts);
    }

    builder.build()
}
