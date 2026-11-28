//! Native adapters. The engine is constructed and driven on its own Rust thread;
//! foreign executors only await channels, never poll the engine's non-Send future.

#[cfg(target_os = "android")]
mod android;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use nostr_sdk::prelude::ToBech32;
use rasun_core::cache::{
    CacheSettings, DEFAULT_ADDRESS_CACHE_TTL_SECS, DEFAULT_PROCESSED_EVENT_CACHE_LIMIT,
    DEFAULT_PROCESSED_EVENT_CACHE_TTL_SECS,
};
use rasun_core::{ServiceConfig, ServiceEngine, ServiceHandle};
use tokio::sync::{oneshot, watch};

uniffi::setup_scaffolding!();

#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct IdentityInfo {
    pub public_key: String,
    pub npub: String,
}

/// Generate only on explicit user action; hosts must protect and back up this key.
#[uniffi::export]
pub fn generate_nostr_secret() -> String {
    nostr_sdk::Keys::generate().secret_key().to_secret_hex()
}

/// Return public sharing details without exposing the imported secret in errors.
#[uniffi::export]
pub fn inspect_identity(secret: String) -> Result<IdentityInfo, BindingError> {
    let keys = nostr_sdk::Keys::parse(&secret).map_err(|_| BindingError::InvalidIdentity)?;
    let public = keys.public_key();
    Ok(IdentityInfo {
        public_key: public.to_hex(),
        npub: public
            .to_bech32()
            .map_err(|_| BindingError::InvalidIdentity)?,
    })
}

#[derive(Clone, Copy, Debug, uniffi::Enum)]
pub enum Network {
    Bitcoin,
    Signet,
}

#[derive(Clone, Copy, Debug, uniffi::Enum)]
pub enum ServiceMode {
    Production,
    SignetDemo,
}

#[derive(Clone, Copy, Debug, uniffi::Enum)]
pub enum Protocol {
    Nip17,
    Nip04,
}

#[derive(Clone, Copy, Debug, uniffi::Enum)]
pub enum IndexerKind {
    EsploraAddress,
    EsploraAddressTxs,
}

/// Secrets are accepted in memory. Hosts own their protected storage and must
/// supply a permanent, private directory. No environment variables are consulted.
#[derive(Clone, uniffi::Record)]
pub struct ServiceOptions {
    pub mode: ServiceMode,
    pub nostr_secret: String,
    pub xpub: String,
    pub derivation_path: String,
    pub network: Network,
    pub state_directory: String,
    pub response_relays: Vec<String>,
    pub recovery_relays: Vec<String>,
    pub proxy_address: Option<String>,
    pub indexer_kind: IndexerKind,
    pub indexer_base_url: Option<String>,
    pub initialize: bool,
    pub migrate_state: bool,
    pub outbound_protocol: Protocol,
    pub min_request_pow: u8,
    pub request_password: String,
    pub response_delay_min_ms: u64,
    pub response_delay_max_ms: u64,
    pub address_cache_ttl_secs: u64,
    pub processed_event_cache_ttl_secs: u64,
    pub processed_event_cache_limit: u32,
    pub network_available: bool,
}

impl ServiceOptions {
    fn into_core(self) -> Result<(ServiceConfig, bool), BindingError> {
        let keys = nostr_sdk::Keys::parse(&self.nostr_secret)
            .map_err(|_| BindingError::InvalidIdentity)?;
        let proxy = self
            .proxy_address
            .map(|address| {
                address
                    .parse::<SocketAddr>()
                    .map_err(|_| BindingError::InvalidProxy)
            })
            .transpose()?;
        let network = match self.network {
            Network::Bitcoin => rasun_core::AddressNetwork::Bitcoin,
            Network::Signet => rasun_core::AddressNetwork::Signet,
        };
        let config = ServiceConfig {
            mode: match self.mode {
                ServiceMode::Production => rasun_core::RunMode::Production,
                ServiceMode::SignetDemo => rasun_core::RunMode::SignetDemo,
            },
            keys,
            xpub: self.xpub,
            derivation_path: self.derivation_path,
            network,
            response_relays: self.response_relays,
            recovery_relays: self.recovery_relays,
            proxy,
            indexer: rasun_core::AddressIndexerConfig::new(
                network,
                match self.indexer_kind {
                    IndexerKind::EsploraAddress => rasun_core::AddressIndexerKind::EsploraAddress,
                    IndexerKind::EsploraAddressTxs => {
                        rasun_core::AddressIndexerKind::EsploraAddressTxs
                    }
                },
                self.indexer_base_url.as_deref(),
            ),
            cache: CacheSettings::new(
                PathBuf::from(self.state_directory),
                self.address_cache_ttl_secs,
                self.processed_event_cache_ttl_secs,
                self.processed_event_cache_limit as usize,
            ),
            initialize: self.initialize,
            migrate_state: self.migrate_state,
            outbound_protocol: match self.outbound_protocol {
                Protocol::Nip17 => rasun_core::CommunicationProtocol::Nip17,
                Protocol::Nip04 => rasun_core::CommunicationProtocol::Nip04,
            },
            min_request_pow: self.min_request_pow,
            request_password: self.request_password,
            response_jitter: rasun_core::ResponseJitter::try_new(
                self.response_delay_min_ms,
                self.response_delay_max_ms,
            )
            .map_err(BindingError::configuration)?,
        };
        config.validate().map_err(BindingError::configuration)?;
        Ok((config, self.network_available))
    }
}

/// Explicit public Signet fixtures for integration demos, never production.
/// Initialization is false: hosts must explicitly opt in for a new branch.
#[uniffi::export]
pub fn signet_demo_options(state_directory: String) -> ServiceOptions {
    ServiceOptions {
        mode: ServiceMode::SignetDemo,
        nostr_secret: rasun_core::config::DEMO_NOSTR_SECRET.into(),
        xpub: rasun_core::config::DEMO_XPUB.into(),
        derivation_path: "m/0".into(),
        network: Network::Signet,
        state_directory,
        response_relays: vec![
            "wss://relay.damus.io".into(),
            "wss://relay.snort.social".into(),
        ],
        recovery_relays: vec![
            "wss://relay.damus.io".into(),
            "wss://relay.snort.social".into(),
        ],
        proxy_address: None,
        indexer_kind: IndexerKind::EsploraAddress,
        indexer_base_url: None,
        initialize: false,
        migrate_state: false,
        outbound_protocol: Protocol::Nip17,
        min_request_pow: 0,
        request_password: String::new(),
        response_delay_min_ms: rasun_core::DEFAULT_RESPONSE_DELAY_MIN_MS,
        response_delay_max_ms: rasun_core::DEFAULT_RESPONSE_DELAY_MAX_MS,
        address_cache_ttl_secs: DEFAULT_ADDRESS_CACHE_TTL_SECS,
        processed_event_cache_ttl_secs: DEFAULT_PROCESSED_EVENT_CACHE_TTL_SECS,
        processed_event_cache_limit: DEFAULT_PROCESSED_EVENT_CACHE_LIMIT as u32,
        network_available: true,
    }
}

#[uniffi::export]
pub fn validate_options(options: ServiceOptions) -> Result<(), BindingError> {
    options.into_core().map(|_| ())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, uniffi::Enum)]
pub enum Phase {
    Starting,
    Recovering,
    Ready,
    Offline,
    Blocked,
    Stopping,
    Stopped,
}

#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct ServiceSnapshot {
    pub phase: Phase,
    pub pending_requests: u64,
    pub pending_replies: u64,
    pub connected_response_relays: u64,
}

/// Public failures deliberately exclude underlying SDK/HTTP errors and secrets.
#[derive(Clone, Debug, Eq, PartialEq, uniffi::Error)]
pub enum BindingError {
    InvalidConfiguration { reason: String },
    InvalidIdentity,
    InvalidProxy,
    RuntimeUnavailable,
    WorkerUnavailable,
    ServiceFailed,
}

impl BindingError {
    fn configuration(error: rasun_core::ConfigurationError) -> Self {
        Self::InvalidConfiguration {
            reason: error.to_string(),
        }
    }
}

impl std::fmt::Display for BindingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidConfiguration { reason } => reason,
            Self::InvalidIdentity => "invalid Nostr secret; provide a stable service identity",
            Self::InvalidProxy => "invalid proxy address; provide an IP address and port",
            Self::RuntimeUnavailable => "the Rust runtime could not start",
            Self::WorkerUnavailable => "the Rust worker could not start or terminated unexpectedly",
            Self::ServiceFailed => "RASUN stopped with an error; preserve its state and inspect configuration, storage and recovery connectivity",
        })
    }
}

impl std::error::Error for BindingError {}

type Completion = Option<Result<(), BindingError>>;

#[derive(uniffi::Object)]
pub struct RasunService {
    handle: ServiceHandle,
    finished: watch::Receiver<Completion>,
}

#[uniffi::export]
pub async fn start_service(options: ServiceOptions) -> Result<Arc<RasunService>, BindingError> {
    #[cfg(target_os = "android")]
    android::ensure_initialized()?;
    let (config, online) = options.into_core()?;
    let (started, receiver) = oneshot::channel();
    let (finished, completion) = watch::channel(None);
    let _worker = std::thread::Builder::new()
        .name("rasun-engine".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_worker(config, online, started)
            }))
            .unwrap_or(Err(BindingError::WorkerUnavailable));
            let _ = finished.send_replace(Some(result));
        })
        .map_err(|_| BindingError::WorkerUnavailable)?;
    let handle = receiver
        .await
        .map_err(|_| BindingError::WorkerUnavailable)??;
    Ok(Arc::new(RasunService {
        handle,
        finished: completion,
    }))
}

fn run_worker(
    config: ServiceConfig,
    online: bool,
    started: oneshot::Sender<Result<ServiceHandle, BindingError>>,
) -> Result<(), BindingError> {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => {
            let _ = started.send(Err(BindingError::RuntimeUnavailable));
            return Err(BindingError::RuntimeUnavailable);
        }
    };
    let (engine, handle) = {
        let _entered = runtime.enter();
        match ServiceEngine::create(config) {
            Ok(pair) => pair,
            Err(_) => {
                let _ = started.send(Err(BindingError::ServiceFailed));
                return Err(BindingError::ServiceFailed);
            }
        }
    };
    handle.set_network_available(online);
    if started.send(Ok(handle)).is_err() {
        // A cancelled foreign start drops the only control handle. No work starts.
        return Ok(());
    }
    runtime
        .block_on(engine.run())
        .map_err(|_| BindingError::ServiceFailed)
}

#[uniffi::export]
impl RasunService {
    pub fn request_stop(&self) {
        self.handle.request_stop();
    }

    pub fn set_network_available(&self, available: bool) {
        self.handle.set_network_available(available);
    }

    pub fn status(&self) -> ServiceSnapshot {
        snapshot(self.handle.status(), self.finished.borrow().as_ref())
    }

    /// Coalesced latest-state updates, suitable for a Kotlin Flow. None means
    /// execution has ended and there is no newer snapshot. No callbacks into Java.
    pub async fn next_status(&self, previous: ServiceSnapshot) -> Option<ServiceSnapshot> {
        let mut statuses = self.handle.subscribe_status();
        let mut finished = self.finished.clone();
        let mut status_closed = false;
        loop {
            let result = finished.borrow_and_update().clone();
            let current = snapshot(*statuses.borrow_and_update(), result.as_ref());
            if current != previous {
                return Some(current);
            }
            if result.is_some() {
                return None;
            }
            tokio::select! {
                changed = statuses.changed(), if !status_closed => {
                    status_closed = changed.is_err();
                }
                changed = finished.changed() => {
                    if changed.is_err() { return None; }
                }
            }
        }
    }

    /// Await this after request_stop, then dispose of the generated Kotlin wrapper.
    /// Completion is sent after the engine and runtime have released their state.
    pub async fn wait_stopped(&self) -> Result<(), BindingError> {
        let mut finished = self.finished.clone();
        loop {
            if let Some(result) = finished.borrow_and_update().clone() {
                return result;
            }
            finished
                .changed()
                .await
                .map_err(|_| BindingError::WorkerUnavailable)?;
        }
    }

    pub fn failure_message(&self) -> Option<String> {
        self.finished
            .borrow()
            .as_ref()
            .and_then(|result| result.as_ref().err())
            .map(ToString::to_string)
    }
}

impl Drop for RasunService {
    fn drop(&mut self) {
        // Fallback only. Hosts should explicitly request_stop and wait_stopped.
        self.handle.request_stop();
    }
}

fn snapshot(
    status: rasun_core::ServiceStatus,
    result: Option<&Result<(), BindingError>>,
) -> ServiceSnapshot {
    let phase = if matches!(result, Some(Err(_))) {
        Phase::Blocked
    } else {
        match status.phase {
            rasun_core::ServicePhase::Starting => Phase::Starting,
            rasun_core::ServicePhase::Recovering => Phase::Recovering,
            rasun_core::ServicePhase::Ready => Phase::Ready,
            rasun_core::ServicePhase::Offline => Phase::Offline,
            rasun_core::ServicePhase::Blocked => Phase::Blocked,
            rasun_core::ServicePhase::Stopping => Phase::Stopping,
            rasun_core::ServicePhase::Stopped => Phase::Stopped,
        }
    };
    ServiceSnapshot {
        phase,
        pending_requests: status.pending_requests as u64,
        pending_replies: status.pending_replies as u64,
        connected_response_relays: status.connected_response_relays as u64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[test]
    fn generated_and_imported_identities_have_the_same_public_sharing_details() {
        let secret = generate_nostr_secret();
        assert_ne!(secret, generate_nostr_secret());
        let keys = nostr_sdk::Keys::parse(&secret).unwrap();
        let info = inspect_identity(secret).unwrap();
        assert_eq!(info.public_key, keys.public_key().to_hex());
        assert_eq!(info.npub, keys.public_key().to_bech32().unwrap());
        assert_eq!(
            inspect_identity(keys.secret_key().to_bech32().unwrap()).unwrap(),
            info
        );
        assert_eq!(
            inspect_identity("invalid private input".into()),
            Err(BindingError::InvalidIdentity)
        );
    }

    fn options() -> ServiceOptions {
        let directory = std::env::temp_dir().join(format!(
            "rasun-ffi-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut options = signet_demo_options(directory.to_str().unwrap().into());
        options.initialize = true;
        options.network_available = false;
        options.response_relays = vec!["ws://127.0.0.1:1".into()];
        options.recovery_relays = options.response_relays.clone();
        options.indexer_base_url = Some("http://127.0.0.1:1".into());
        options
    }

    async fn wait_offline(service: &RasunService) {
        let mut status = service.status();
        while status.phase != Phase::Offline {
            assert_ne!(status.phase, Phase::Blocked);
            status = service
                .next_status(status)
                .await
                .expect("worker ended before becoming offline");
        }
    }

    #[test]
    fn validation_rejects_unsafe_modes_and_reversed_delays_without_creating_state() {
        let mut options = options();
        let directory = PathBuf::from(&options.state_directory);
        options.mode = ServiceMode::Production;
        assert!(validate_options(options.clone()).is_err());
        options.mode = ServiceMode::SignetDemo;
        options.response_delay_min_ms = 10;
        options.response_delay_max_ms = 1;
        assert!(validate_options(options).is_err());
        assert!(!directory.exists());
    }

    #[tokio::test]
    async fn worker_stop_releases_lock_and_preserves_state_for_restart() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut options = options();
            let directory = PathBuf::from(&options.state_directory);
            let first = start_service(options.clone()).await.unwrap();
            wait_offline(&first).await;
            let competing = start_service(options.clone()).await.unwrap();
            assert_eq!(
                competing.wait_stopped().await,
                Err(BindingError::ServiceFailed)
            );
            assert_eq!(competing.status().phase, Phase::Blocked);
            first.request_stop();
            first.wait_stopped().await.unwrap();
            assert_eq!(first.status().phase, Phase::Stopped);
            assert!(directory.join("state.json").exists());
            options.initialize = false;
            let restarted = start_service(options).await.unwrap();
            wait_offline(&restarted).await;
            restarted.request_stop();
            restarted.wait_stopped().await.unwrap();
            std::fs::remove_dir_all(directory).unwrap();
        })
        .await
        .unwrap();
    }
}
