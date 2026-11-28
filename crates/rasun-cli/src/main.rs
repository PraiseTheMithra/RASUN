mod args;
mod state_dir;

use crate::args::Args;
use clap::Parser;
use nostr_sdk::prelude::ToBech32;
use rasun_core::cache::CacheSettings;
use rasun_core::config::DEMO_NOSTR_SECRET as TEST_NOSTR_SECRET_KEY;
use rasun_core::{
    AddressIndexerConfig, AppResult, ResponseJitter, RunMode, ServiceConfig, ServiceEngine,
};
use state_dir::resolve_state_dir;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    rasun_core::init_crypto_provider();
    init_tracing();

    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run() -> AppResult<()> {
    let args = Args::parse();
    let response_jitter =
        ResponseJitter::try_new(args.response_delay_min_ms, args.response_delay_max_ms)?;
    let network = args.network;
    let min_request_pow = args.min_request_pow;
    let req_pass = args.req_pass.clone();
    let nostr_keys = parse_nostr_keys(args.nostr_key.as_deref())?;
    let address_indexer = AddressIndexerConfig::new(
        network,
        args.address_indexer_kind.into(),
        args.address_indexer_base_url.as_deref(),
    );
    let state_dir = resolve_state_dir(args.cache_dir.as_deref())?;
    tracing::info!(directory = %state_dir.display(), "using persistent state directory");
    let inputted_proxy = proxy_addr(args.proxy_port);
    let (engine, handle) = ServiceEngine::create(ServiceConfig {
        mode: if args.demo {
            RunMode::SignetDemo
        } else {
            RunMode::Production
        },
        keys: nostr_keys.clone(),
        xpub: args.xpub,
        derivation_path: args.derivation_path,
        network,
        response_relays: args.nostr_response_relays,
        recovery_relays: args.nostr_recovery_relays,
        proxy: inputted_proxy,
        indexer: address_indexer.clone(),
        cache: CacheSettings::new(
            state_dir,
            args.address_cache_ttl_secs,
            args.processed_event_cache_ttl_secs,
            args.processed_event_cache_limit,
        ),
        initialize: args.initialize,
        migrate_state: args.migrate_state,
        outbound_protocol: args.outbound_protocol.into(),
        min_request_pow,
        request_password: req_pass,
        response_jitter,
    })?;
    println!("nostr pubkey: {}", nostr_keys.public_key().to_bech32()?);
    println!(
        "nostr recov pubkey: {}",
        derive_recov_key(&nostr_keys)?.public_key().to_bech32()?
    );
    log_runtime_privacy_posture(
        network,
        &address_indexer,
        inputted_proxy,
        response_jitter,
        min_request_pow,
    );
    let running = engine.run();
    tokio::pin!(running);
    tokio::select! {
        result = &mut running => result,
        signal = shutdown_signal() => {
            handle.request_stop();
            let result = running.await;
            signal?;
            result
        }
    }
}

async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            received = terminate.recv() => received.ok_or_else(|| std::io::Error::other("termination signal stream closed")),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

fn parse_nostr_keys(nostr_key: Option<&str>) -> AppResult<nostr_sdk::Keys> {
    match nostr_key {
        None => Err(std::io::Error::other(
            "provide a stable NOSTR_KEY or --nostr-key; for a Signet demo use --demo --nostr-key 0",
        )
        .into()),
        Some("0") => Ok(nostr_sdk::Keys::parse(TEST_NOSTR_SECRET_KEY)?),
        Some(value) => Ok(nostr_sdk::Keys::parse(value)?),
    }
}

fn proxy_addr(proxy_port: Option<u16>) -> Option<SocketAddr> {
    proxy_port.map(|port| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
}

fn log_runtime_privacy_posture(
    network: rasun_core::AddressNetwork,
    address_indexer: &AddressIndexerConfig,
    proxy: Option<SocketAddr>,
    response_jitter: ResponseJitter,
    min_request_pow: u8,
) {
    tracing::info!(
        network = %network,
        address_indexer_kind = %address_indexer.kind(),
        address_indexer_endpoint = if address_indexer.base_url()
            == AddressIndexerConfig::default_base_url(network)
        {
            "public default"
        } else {
            "custom"
        },
        indexer_proxy = proxy
            .map(|value| format!("socks5h://{value}"))
            .unwrap_or_else(|| "disabled".to_string()),
        response_delay_min_ms = response_jitter.min_delay_ms(),
        response_delay_max_ms = response_jitter.max_delay_ms(),
        min_request_pow,
        "configured privacy and anti-abuse posture"
    );
}

fn init_tracing() {
    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("rasun_core=info,rasun=info"));
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .init();
}

fn derive_recov_key(parent: &nostr_sdk::Keys) -> AppResult<nostr_sdk::Keys> {
    rasun_core::service::derive_recovery_keys(parent)
}

#[cfg(test)]
mod tests {
    use super::{
        TEST_NOSTR_SECRET_KEY, derive_recov_key, log_runtime_privacy_posture, parse_nostr_keys,
        proxy_addr,
    };

    use rasun_core::{
        AddressIndexerConfig, AddressIndexerKind, AsunRequest, ResponseJitter, classify_request,
        compose_nip04_direct_msg_event, compose_nip17_private_msg_event,
        parse_incoming_direct_message,
    };
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    #[test]
    fn recovery_key_matches_compatibility_vector() {
        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test-vectors/compatibility-vectors.json"
        ))
        .unwrap();
        let parent =
            nostr_sdk::Keys::parse(vectors["demo_service_secret"].as_str().unwrap()).unwrap();
        assert_eq!(
            derive_recov_key(&parent).unwrap().public_key().to_hex(),
            vectors["recovery_pubkey"].as_str().unwrap()
        );
    }

    #[test]
    fn parse_nostr_keys_supports_test_fixture_alias() {
        let keys = parse_nostr_keys(Some("0")).unwrap();
        let expected = nostr_sdk::Keys::parse(TEST_NOSTR_SECRET_KEY).unwrap();

        assert_eq!(keys.public_key(), expected.public_key());
    }

    #[test]
    fn proxy_addr_uses_localhost() {
        assert_eq!(
            proxy_addr(Some(9050)),
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9050))
        );
        assert_eq!(proxy_addr(None), None);
    }

    #[test]
    fn logging_privacy_posture_does_not_panic() {
        let indexer = AddressIndexerConfig::new(
            rasun_core::AddressNetwork::Signet,
            AddressIndexerKind::EsploraAddress,
            Some("https://indexer.example/api"),
        );

        log_runtime_privacy_posture(
            rasun_core::AddressNetwork::Signet,
            &indexer,
            proxy_addr(Some(9050)),
            ResponseJitter::new(1_000, 2_000),
            16,
        );
    }

    #[test]
    fn derive_recov_key_is_deterministic() {
        let parent = nostr_sdk::Keys::parse(TEST_NOSTR_SECRET_KEY).unwrap();

        let first = derive_recov_key(&parent).unwrap();
        let second = derive_recov_key(&parent).unwrap();

        assert_eq!(first.public_key(), second.public_key());
        assert_ne!(first.public_key(), parent.public_key());
    }

    #[tokio::test]
    async fn nip17_addr_request_and_response_round_trip() {
        let requester = nostr_sdk::Keys::generate();
        let service = nostr_sdk::Keys::generate();

        let request = compose_nip17_private_msg_event(
            &requester,
            service.public_key(),
            "AddrReqsecret",
            None,
        )
        .await
        .unwrap();
        let parsed_request = parse_incoming_direct_message(&service, &request)
            .await
            .unwrap()
            .unwrap();

        assert!(matches!(
            classify_request(&parsed_request.content, "secret"),
            AsunRequest::AddrReq
        ));
        assert_eq!(parsed_request.sender, requester.public_key());

        let response = compose_nip17_private_msg_event(
            &service,
            requester.public_key(),
            "AddrRes:\nbc1qexamplecommunicationtest",
            Some(parsed_request.envelope_id),
        )
        .await
        .unwrap();
        let parsed_response = parse_incoming_direct_message(&requester, &response)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            parsed_response.content,
            "AddrRes:\nbc1qexamplecommunicationtest"
        );
        assert_eq!(parsed_response.sender, service.public_key());
        assert_eq!(parsed_response.reply_to, Some(parsed_request.envelope_id));
    }

    #[tokio::test]
    async fn legacy_nip04_addr_request_still_round_trips() {
        let requester = nostr_sdk::Keys::generate();
        let service = nostr_sdk::Keys::generate();

        let request =
            compose_nip04_direct_msg_event(&requester, service.public_key(), "AddrReqsecret", None)
                .unwrap();
        let parsed_request = parse_incoming_direct_message(&service, &request)
            .await
            .unwrap()
            .unwrap();

        assert!(matches!(
            classify_request(&parsed_request.content, "secret"),
            AsunRequest::AddrReq
        ));
        assert_eq!(parsed_request.sender, requester.public_key());
    }
}
