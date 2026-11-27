use std::net::SocketAddr;

pub mod args;
pub mod cache;
pub mod communication;
pub mod indexer;
pub mod privacy;
pub mod recovery;
pub mod responder;
pub mod wallet;

pub use communication::{
    CommunicationProtocol, ParsedDirectMessage, RequestPowError, SentDirectMessage,
    compose_nip04_direct_msg_event, compose_nip04_direct_msg_event_with_pow,
    compose_nip17_private_msg_event, compose_nip17_private_msg_event_with_pow,
    parse_incoming_direct_message, send_direct_msg, validate_request_pow,
};
pub use indexer::{AddressIndexerConfig, AddressIndexerKind};
pub use privacy::{DEFAULT_RESPONSE_DELAY_MAX_MS, DEFAULT_RESPONSE_DELAY_MIN_MS, ResponseJitter};
pub use responder::{AsunRequest, Responder, ResponderConfig, classify_request};

pub type AppResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub fn build_nostr_client(keys: nostr_sdk::Keys, proxy: Option<SocketAddr>) -> nostr_sdk::Client {
    let mut builder = nostr_sdk::Client::builder().signer(keys);

    if let Some(proxy) = proxy {
        let opts = nostr_sdk::ClientOptions::new()
            .connection(nostr_sdk::client::Connection::new().proxy(proxy));
        builder = builder.opts(opts);
    }

    builder.build()
}
