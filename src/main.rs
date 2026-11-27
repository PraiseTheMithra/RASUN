use clap::Parser;
use nostr_sdk::prelude::ToBech32;
use rasun::args::Args;
use rasun::cache::{CacheSettings, CacheStore};
use rasun::recovery::RecoveryService;
use rasun::wallet::WalletService;
use rasun::{
    AddressIndexerConfig, AppResult, Responder, ResponderConfig, ResponseJitter, build_nostr_client,
};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing_subscriber::EnvFilter;

const TEST_NOSTR_SECRET_KEY: &str =
    "ce7a8c7348a127b1e31493d0ea54e981c0a130cff5772ed2f54cf3c59a35a3a9";
const RECOVERY_KEY_DERIVATION_PATH: &str = "m/695h";
const WALLET_OUTSIDE_WARNING: &str = "WARNING, THE WALLET IS USED OUTSIDE OF THIS NOSTR'S ASUN, USING THIS MAY RESULT IN LOSS OF PRIVACY";

#[tokio::main]
async fn main() -> AppResult<()> {
    init_tracing();

    let args = Args::parse();
    let generated_nostr_key = args.nostr_key.is_none();
    let network = args.network;
    let min_request_pow = args.min_request_pow;
    let req_pass = args.req_pass.clone();
    let response_jitter =
        ResponseJitter::new(args.response_delay_min_ms, args.response_delay_max_ms);
    let nostr_keys = parse_nostr_keys(args.nostr_key.as_deref())?;
    let recov_key = derive_recov_key(&nostr_keys)?;
    let address_indexer = AddressIndexerConfig::new(
        network,
        args.address_indexer_kind,
        args.address_indexer_base_url.as_deref(),
    );
    let cache = Arc::new(Mutex::new(CacheStore::load(CacheSettings::new(
        args.cache_dir,
        args.address_cache_ttl_secs,
        args.processed_event_cache_ttl_secs,
        args.processed_event_cache_limit,
    ))));

    println!("nostr pubkey: {}", nostr_keys.public_key().to_bech32()?);
    println!(
        "nostr recov pubkey: {}",
        recov_key.public_key().to_bech32()?
    );
    if generated_nostr_key {
        println!(
            "generated nostr prvkey: {}",
            nostr_keys.secret_key().to_secret_hex()
        );
    } else {
        println!("nostr prvkey: hidden (provided externally)");
    }

    let inputted_proxy = proxy_addr(args.proxy_port);
    log_runtime_privacy_posture(
        network,
        &address_indexer,
        inputted_proxy,
        response_jitter,
        min_request_pow,
    );
    let recovery_service = Arc::new(Mutex::new(
        RecoveryService::new(
            nostr_keys.clone(),
            recov_key.clone(),
            args.nostr_recovery_relays.clone(),
            inputted_proxy,
            Arc::clone(&cache),
            args.outbound_protocol,
        )
        .await?,
    ));
    let last_index = recovery_service
        .lock()
        .await
        .get_last_shared_address_index();
    let wallet_service = Arc::new(Mutex::new(
        WalletService::new(
            args.xpub,
            args.derivation_path,
            last_index,
            network,
            inputted_proxy,
            address_indexer.clone(),
            Arc::clone(&cache),
        )
        .await?,
    ));
    if let Some(message) = wallet_usage_warning(
        wallet_service
            .lock()
            .await
            .is_wallet_used_outside(last_index)
            .await,
    ) {
        println!("{message}");
    }

    let nostr_client = build_nostr_client(nostr_keys.clone(), inputted_proxy);
    for relay in args.nostr_response_relays {
        println!("response relay: {}", &relay);
        nostr_client.add_relay(relay).await?;
    }
    nostr_client.connect().await;
    subscribe_response_filters(&nostr_client, nostr_keys.public_key()).await?;

    let responder = Responder::new(ResponderConfig {
        cache: Arc::clone(&cache),
        response_client: nostr_client.clone(),
        nostr_keys: nostr_keys.clone(),
        recovery_service: Arc::clone(&recovery_service),
        wallet_service: Arc::clone(&wallet_service),
        min_request_pow,
        req_pass,
        response_jitter,
    });
    nostr_client
        .handle_notifications(move |notification| {
            let responder = responder.clone();

            async move { responder.handle_notification(notification).await }
        })
        .await?;

    Ok(())
}

async fn subscribe_response_filters(
    client: &nostr_sdk::Client,
    receiver: nostr_sdk::PublicKey,
) -> AppResult<()> {
    let gift_wrap_subscription = nostr_sdk::Filter::new()
        .pubkey(receiver)
        .kind(nostr_sdk::Kind::GiftWrap)
        .limit(0);
    client.subscribe(gift_wrap_subscription, None).await?;

    let legacy_subscription = nostr_sdk::Filter::new()
        .pubkey(receiver)
        .kind(nostr_sdk::Kind::EncryptedDirectMessage)
        .since(nostr_sdk::Timestamp::now());
    client.subscribe(legacy_subscription, None).await?;

    Ok(())
}

fn parse_nostr_keys(nostr_key: Option<&str>) -> AppResult<nostr_sdk::Keys> {
    match nostr_key {
        None => Ok(nostr_sdk::Keys::generate()),
        Some("0") => Ok(nostr_sdk::Keys::parse(TEST_NOSTR_SECRET_KEY)?),
        Some(value) => Ok(nostr_sdk::Keys::parse(value)?),
    }
}

fn proxy_addr(proxy_port: Option<u16>) -> Option<SocketAddr> {
    proxy_port.map(|port| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
}

fn log_runtime_privacy_posture(
    network: rasun::args::AddressNetwork,
    address_indexer: &AddressIndexerConfig,
    proxy: Option<SocketAddr>,
    response_jitter: ResponseJitter,
    min_request_pow: u8,
) {
    tracing::info!(
        network = %network,
        address_indexer_kind = %address_indexer.kind(),
        address_indexer_base_url = address_indexer.base_url(),
        indexer_proxy = proxy
            .map(|value| format!("socks5h://{value}"))
            .unwrap_or_else(|| "disabled".to_string()),
        response_delay_min_ms = response_jitter.min_delay_ms(),
        response_delay_max_ms = response_jitter.max_delay_ms(),
        min_request_pow,
        "configured privacy and anti-abuse posture"
    );
}

fn wallet_usage_warning(result: AppResult<bool>) -> Option<&'static str> {
    match result {
        Ok(true) => Some(WALLET_OUTSIDE_WARNING),
        Ok(false) => None,
        Err(error) => {
            tracing::warn!(
                ?error,
                "unable to verify whether wallet addresses were used outside RASUN; continuing startup"
            );
            None
        }
    }
}

fn init_tracing() {
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("rasun=info"));
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .init();
}

fn derive_recov_key(parent: &nostr_sdk::Keys) -> AppResult<nostr_sdk::Keys> {
    let secret_bytes = parent.secret_key().secret_bytes();
    let secretkey = bdk::bitcoin::secp256k1::SecretKey::from_slice(&secret_bytes)?;
    let mut xpriv = bdk::bitcoin::bip32::ExtendedPrivKey::new_master(
        bdk::bitcoin::Network::Bitcoin,
        &secret_bytes,
    )?;

    xpriv.private_key = secretkey;

    let path: bdk::bitcoin::bip32::DerivationPath = RECOVERY_KEY_DERIVATION_PATH.parse()?;
    let child_key = xpriv.derive_priv(&bdk::bitcoin::secp256k1::Secp256k1::new(), &path)?;
    let child_secret = child_key.private_key.display_secret().to_string();

    Ok(nostr_sdk::Keys::parse(child_secret.as_str())?)
}

#[cfg(test)]
mod tests {
    use super::{
        TEST_NOSTR_SECRET_KEY, derive_recov_key, log_runtime_privacy_posture, parse_nostr_keys,
        proxy_addr, wallet_usage_warning,
    };
    use rasun::{
        AddressIndexerConfig, AddressIndexerKind, AsunRequest, ResponseJitter, classify_request,
        compose_nip04_direct_msg_event, compose_nip17_private_msg_event,
        parse_incoming_direct_message,
    };
    use std::io;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    #[test]
    fn wallet_usage_warning_returns_warning_for_used_wallet() {
        assert!(wallet_usage_warning(Ok(true)).is_some());
        assert!(wallet_usage_warning(Ok(false)).is_none());
    }

    #[test]
    fn wallet_usage_warning_ignores_errors() {
        let error = io::Error::other("dns failed");
        assert!(wallet_usage_warning(Err(Box::new(error))).is_none());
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
            rasun::args::AddressNetwork::Signet,
            AddressIndexerKind::EsploraAddress,
            Some("https://indexer.example/api"),
        );

        log_runtime_privacy_posture(
            rasun::args::AddressNetwork::Signet,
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
