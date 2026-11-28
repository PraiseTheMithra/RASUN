//! Reusable lifecycle, durable ingress and relay replay orchestration.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use nostr_sdk::{Client, Kind, RelayUrl, SubscriptionId, Timestamp};
use tokio::sync::{Mutex, watch};
use tokio::time::Instant;

use crate::cache::{CacheSettings, CacheStore};
use crate::recovery::{RecoveryConfig, RecoveryService};
use crate::wallet::{WalletIdentity, WalletService};
use crate::{
    AddressIndexerConfig, AppResult, CommunicationProtocol, Responder, ResponderConfig,
    ResponseJitter, build_nostr_client,
};

// Gift-wrap timestamps may be backdated two days. Add a clock-skew margin.
pub const REPLAY_OVERLAP_SECS: u64 = 2 * 24 * 60 * 60 + 10 * 60;
const REPLAY_REFRESH: Duration = Duration::from_secs(300);
const REPLAY_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
type Worker = Pin<Box<dyn Future<Output = AppResult<bool>>>>;

/// Explicit configuration: no environment reads, CLI parsing or secret generation.
pub struct ServiceConfig {
    pub mode: crate::RunMode,
    pub keys: nostr_sdk::Keys,
    pub xpub: String,
    pub derivation_path: String,
    pub network: crate::AddressNetwork,
    pub response_relays: Vec<String>,
    pub recovery_relays: Vec<String>,
    pub proxy: Option<SocketAddr>,
    pub indexer: AddressIndexerConfig,
    pub cache: CacheSettings,
    pub initialize: bool,
    pub migrate_state: bool,
    pub outbound_protocol: CommunicationProtocol,
    pub min_request_pow: u8,
    pub request_password: String,
    pub response_jitter: ResponseJitter,
}

impl ServiceConfig {
    pub fn validate(&self) -> Result<(), crate::ConfigurationError> {
        use crate::ConfigurationError;

        if self.initialize && self.migrate_state {
            return Err(ConfigurationError::InitializationConflict);
        }
        if self.response_jitter.max_delay_ms() > 60_000 {
            return Err(ConfigurationError::ResponseDelays);
        }
        if self.response_relays.is_empty() || self.recovery_relays.is_empty() {
            return Err(ConfigurationError::MissingRelays);
        }
        for relay in self.response_relays.iter().chain(&self.recovery_relays) {
            RelayUrl::parse(relay).map_err(|_| ConfigurationError::InvalidRelay)?;
        }
        if self.cache.dir.as_os_str().is_empty() {
            return Err(ConfigurationError::EmptyStateDirectory);
        }
        self.mode
            .validate_identity(self.network, &self.xpub, &self.keys)?;
        self.indexer
            .validate()
            .map_err(|_| ConfigurationError::InvalidIndexer)?;
        self.identity()
            .map_err(|_| ConfigurationError::InvalidWallet)?;
        Ok(())
    }

    fn identity(&self) -> AppResult<WalletIdentity> {
        WalletIdentity::new(
            &self.xpub,
            &self.derivation_path,
            self.network,
            self.keys.public_key(),
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServicePhase {
    Starting,
    Recovering,
    Ready,
    Offline,
    Blocked,
    Stopping,
    Stopped,
}

/// Contains no keys, addresses, requester identities or endpoint URLs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ServiceStatus {
    pub phase: ServicePhase,
    pub pending_requests: usize,
    pub pending_replies: usize,
    pub connected_response_relays: usize,
}

#[derive(Clone, Copy)]
struct Control {
    stop: bool,
    network_available: bool,
}

#[derive(Clone)]
pub struct ServiceHandle {
    control: watch::Sender<Control>,
    status: watch::Receiver<ServiceStatus>,
}

impl ServiceHandle {
    pub fn request_stop(&self) {
        self.control.send_modify(|control| control.stop = true);
    }

    /// A host hint, not a network-reachability assertion. False suspends clients
    /// and cancels work; true reconnects and replays from durable checkpoints.
    pub fn set_network_available(&self, available: bool) {
        self.control
            .send_modify(|control| control.network_available = available);
    }

    pub fn status(&self) -> ServiceStatus {
        *self.status.borrow()
    }

    pub fn subscribe_status(&self) -> watch::Receiver<ServiceStatus> {
        self.status.clone()
    }
}

pub struct ServiceEngine {
    config: ServiceConfig,
    response_client: Client,
    recovery_client: Client,
    control: watch::Receiver<Control>,
    status: watch::Sender<ServiceStatus>,
    cache: Option<Arc<Mutex<CacheStore>>>,
}

impl ServiceEngine {
    /// Construction performs validation only. Run on the host's Tokio runtime.
    /// Dropping all handles requests shutdown; run consumes the engine once.
    pub fn create(config: ServiceConfig) -> AppResult<(Self, ServiceHandle)> {
        config.validate()?;
        let response_client = build_nostr_client(config.keys.clone(), config.proxy);
        let recovery_client = build_nostr_client(config.keys.clone(), config.proxy);
        let (sender, control) = watch::channel(Control {
            stop: false,
            network_available: true,
        });
        let (status, receiver) = watch::channel(ServiceStatus {
            phase: ServicePhase::Starting,
            pending_requests: 0,
            pending_replies: 0,
            connected_response_relays: 0,
        });
        Ok((
            Self {
                config,
                response_client,
                recovery_client,
                control,
                status,
                cache: None,
            },
            ServiceHandle {
                control: sender,
                status: receiver,
            },
        ))
    }

    /// Always closes clients and releases the state lock before returning.
    /// Stop allows the active worker up to ten seconds to finish, then cancels it.
    /// Every request/reply transition is already durable before network work.
    pub async fn run(mut self) -> AppResult<()> {
        let result = self.run_inner().await;
        self.publish(ServicePhase::Stopping, 0).await;
        self.disconnect_clients().await;
        self.publish(
            if result.is_ok() {
                ServicePhase::Stopped
            } else {
                ServicePhase::Blocked
            },
            0,
        )
        .await;
        drop(self.cache.take());
        result
    }

    async fn run_inner(&mut self) -> AppResult<()> {
        if self.control.borrow().stop || self.control.has_changed().is_err() {
            return Ok(());
        }
        let identity = self.config.identity()?;
        let mut cache = CacheStore::load(self.config.cache.clone())?;
        let restore = cache.needs_relay_recovery()
            && !(self.config.initialize || (self.config.migrate_state && cache.has_local_state()));
        if !restore {
            cache.bind_wallet(&identity, self.config.initialize, self.config.migrate_state)?;
        }
        let cache = Arc::new(Mutex::new(cache));
        self.cache = Some(cache.clone());
        for relay in &self.config.response_relays {
            self.response_client.add_relay(relay).await?;
        }

        // Pause/cancel startup without recreating initialized local state.
        let recovery = loop {
            if self.control.borrow().stop {
                return Ok(());
            }
            if !self.control.borrow().network_available {
                self.publish(ServicePhase::Offline, 0).await;
                if self.control.changed().await.is_err() {
                    return Ok(());
                }
                continue;
            }
            self.publish(ServicePhase::Recovering, 0).await;
            let config = RecoveryConfig {
                nostr_keys: self.config.keys.clone(),
                recov_keys: derive_recovery_keys(&self.config.keys)?,
                nostr_recovery_relays: self.config.recovery_relays.clone(),
                inputted_proxy: self.config.proxy,
                cache: cache.clone(),
                preferred_protocol: self.config.outbound_protocol,
                identity: identity.clone(),
                migrate_legacy: cache.lock().await.allows_legacy_recovery(),
            };
            tokio::select! {
                biased;
                changed = self.control.changed() => {
                    if changed.is_err() || self.control.borrow().stop { return Ok(()); }
                    self.disconnect_clients().await;
                }
                result = RecoveryService::with_client(config, self.recovery_client.clone()) => break result?,
            }
        };
        let wallet = WalletService::new(
            self.config.xpub.clone(),
            self.config.derivation_path.clone(),
            recovery.get_last_shared_address_index(),
            self.config.network,
            self.config.proxy,
            self.config.indexer.clone(),
            cache.clone(),
        )
        .await?;
        let responder = Responder::new(ResponderConfig {
            cache: cache.clone(),
            response_client: self.response_client.clone(),
            nostr_keys: self.config.keys.clone(),
            recovery_service: Arc::new(Mutex::new(recovery)),
            wallet_service: Arc::new(Mutex::new(wallet)),
            min_request_pow: self.config.min_request_pow,
            req_pass: self.config.request_password.clone(),
            response_jitter: self.config.response_jitter,
        });
        self.serve(cache, responder).await
    }

    async fn serve(
        &mut self,
        cache: Arc<Mutex<CacheStore>>,
        responder: Responder,
    ) -> AppResult<()> {
        let mut notifications = self.response_client.notifications();
        let mut heartbeat = tokio::time::interval(Duration::from_secs(1));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut replay = ReplayTracker::default();
        let mut online = false;
        let mut ingress_paused = false;
        let mut worker: Option<Worker> = None;
        let mut working_inbox = true;
        let mut prefer_inbox = true;
        let mut next_inbox = Instant::now();
        let mut next_reply = Instant::now();
        let mut inbox_backoff = 1u64;
        let mut reply_backoff = 1u64;
        loop {
            if self.control.borrow().stop {
                break;
            }
            let available = self.control.borrow().network_available;
            if available != online {
                online = available;
                if online {
                    self.response_client.connect().await;
                    self.recovery_client.connect().await;
                    self.publish(ServicePhase::Recovering, 0).await;
                } else {
                    drop(worker.take());
                    let _ = tokio::time::timeout(
                        Duration::from_secs(1),
                        self.response_client.unsubscribe_all(),
                    )
                    .await;
                    self.disconnect_clients().await;
                    replay = ReplayTracker::default();
                    ingress_paused = false;
                    self.publish(ServicePhase::Offline, 0).await;
                }
            }
            let connected = self
                .response_client
                .relays()
                .await
                .values()
                .filter(|relay| relay.is_connected())
                .count();
            let (requests, replies) = cache.lock().await.pending_counts();
            if ingress_paused && requests == 0 {
                ingress_paused = false;
            }
            if worker.is_none() && online && connected > 0 {
                let inbox_due = requests > 0 && Instant::now() >= next_inbox;
                let reply_due = replies > 0 && Instant::now() >= next_reply;
                if inbox_due || reply_due {
                    working_inbox = inbox_due && (prefer_inbox || !reply_due);
                    prefer_inbox = !working_inbox;
                    let responder = responder.clone();
                    let inbox = working_inbox;
                    worker = Some(Box::pin(async move {
                        if inbox {
                            responder.process_next_request().await
                        } else {
                            responder.retry_pending().await?;
                            Ok(true)
                        }
                    }));
                }
            }
            tokio::select! {
                changed = self.control.changed() => {
                    if changed.is_err() { break; }
                }
                notification = notifications.recv(), if online => {
                    match notification {
                        Ok(notification) => {
                            if let Err(error) = replay.receive(notification, &cache, &responder).await {
                                if !error.is::<crate::cache::InboxFull>() { return Err(error); }
                                // Keep publication connections alive while draining accepted
                                // work. Do not checkpoint rejected ingress.
                                let _ = tokio::time::timeout(Duration::from_secs(1), self.response_client.unsubscribe_all()).await;
                                replay = ReplayTracker::default();
                                ingress_paused = true;
                                self.publish(ServicePhase::Recovering, connected).await;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            // Unknown skipped events require replay, not cursor advancement.
                            let _ = tokio::time::timeout(Duration::from_secs(1), self.response_client.unsubscribe_all()).await;
                            replay = ReplayTracker::default();
                            self.publish(ServicePhase::Recovering, connected).await;
                        }
                        Err(_) => return Err(std::io::Error::other("response notification stream closed").into()),
                    }
                }
                result = async { worker.as_mut().expect("guarded worker").await }, if worker.is_some() => {
                    drop(worker.take());
                    cache.lock().await.ensure_healthy()?;
                    let (next, backoff) = if working_inbox { (&mut next_inbox, &mut inbox_backoff) }
                        else { (&mut next_reply, &mut reply_backoff) };
                    if let Err(error) = result {
                        if error.is::<crate::responder::InvalidInboxRequest>() { return Err(error); }
                        tracing::warn!(%error, "service work remains pending");
                        *next = Instant::now() + Duration::from_secs(*backoff);
                        *backoff = (*backoff * 2).min(60);
                    } else {
                        *backoff = 1;
                        *next = Instant::now() + if working_inbox { Duration::from_millis(50) } else { Duration::from_secs(30) };
                    }
                }
                _ = heartbeat.tick() => {
                    if online {
                        self.response_client.connect().await;
                        self.recovery_client.connect().await;
                        if !ingress_paused {
                            replay.refresh_one(&self.response_client, self.config.keys.public_key(), &cache).await?;
                        }
                        let phase = if connected == 0 { ServicePhase::Offline }
                            else if replay.is_ready(&self.response_client).await { ServicePhase::Ready }
                            else { ServicePhase::Recovering };
                        self.publish(phase, connected).await;
                    } else { self.publish(ServicePhase::Offline, 0).await; }
                }
            }
        }
        self.publish(
            ServicePhase::Stopping,
            connected_count(&self.response_client).await,
        )
        .await;
        if let Some(work) = worker {
            let _ = tokio::time::timeout(SHUTDOWN_GRACE, work).await;
        }
        cache.lock().await.ensure_healthy()
    }

    async fn disconnect_clients(&self) {
        // One stalled cleanup must not prevent attempting the other disconnect.
        let _ = tokio::join!(
            tokio::time::timeout(Duration::from_secs(1), self.response_client.disconnect()),
            tokio::time::timeout(Duration::from_secs(1), self.recovery_client.disconnect()),
        );
        let _ = tokio::join!(
            tokio::time::timeout(
                Duration::from_secs(1),
                self.response_client.unsubscribe_all()
            ),
            tokio::time::timeout(
                Duration::from_secs(1),
                self.recovery_client.unsubscribe_all()
            ),
        );
    }

    async fn publish(&self, phase: ServicePhase, connected_response_relays: usize) {
        let (pending_requests, pending_replies) = match &self.cache {
            Some(cache) => cache.lock().await.pending_counts(),
            None => (0, 0),
        };
        if self.status.borrow().phase != phase {
            tracing::info!(?phase, "service state changed");
            if phase == ServicePhase::Ready {
                tracing::info!("ready to accept address requests");
            }
        }
        self.status.send_replace(ServiceStatus {
            phase,
            pending_requests,
            pending_replies,
            connected_response_relays,
        });
    }
}

async fn connected_count(client: &Client) -> usize {
    client
        .relays()
        .await
        .values()
        .filter(|relay| relay.is_connected())
        .count()
}

struct ReplayQuery {
    relay: RelayUrl,
    kind: Kind,
    started_at: u64,
    issued: Instant,
    completed: bool,
}

#[derive(Default)]
struct ReplayTracker {
    queries: HashMap<SubscriptionId, ReplayQuery>,
    attempts: HashMap<(RelayUrl, Kind), (Instant, u64)>,
}

impl ReplayTracker {
    async fn refresh_one(
        &mut self,
        client: &Client,
        receiver: nostr_sdk::PublicKey,
        cache: &Arc<Mutex<CacheStore>>,
    ) -> AppResult<()> {
        for relay in client.relays().await.into_values() {
            for kind in [Kind::GiftWrap, Kind::EncryptedDirectMessage] {
                let old = self
                    .queries
                    .iter()
                    .find(|(_, query)| query.relay == *relay.url() && query.kind == kind)
                    .map(|(id, query)| (id.clone(), query.completed, query.issued));
                if !relay.is_connected() {
                    if let Some((id, _, _)) = old {
                        self.queries.get_mut(&id).unwrap().completed = false;
                    }
                    continue;
                }
                if let Some((_, completed, issued)) = &old {
                    if issued.elapsed()
                        < if *completed {
                            REPLAY_REFRESH
                        } else {
                            REPLAY_TIMEOUT
                        }
                    {
                        continue;
                    }
                }
                let key = (relay.url().clone(), kind);
                if self
                    .attempts
                    .get(&key)
                    .is_some_and(|(next, _)| Instant::now() < *next)
                {
                    continue;
                }
                let delay = self.attempts.get(&key).map_or(1, |(_, delay)| *delay);
                self.attempts.insert(
                    key,
                    (
                        Instant::now() + Duration::from_secs(delay),
                        (delay * 2).min(60),
                    ),
                );
                let now = Timestamp::now().as_secs();
                let checkpoint = cache.lock().await.replay_checkpoint(relay.url(), kind);
                let id = SubscriptionId::generate();
                let filter = nostr_sdk::Filter::new()
                    .pubkey(receiver)
                    .kind(kind)
                    .since(Timestamp::from(replay_since(checkpoint, now)));
                let sent = tokio::time::timeout(
                    Duration::from_secs(1),
                    relay.subscribe_with_id(
                        id.clone(),
                        filter,
                        nostr_sdk::SubscribeOptions::default(),
                    ),
                )
                .await;
                if matches!(sent, Ok(Ok(()))) {
                    self.queries.insert(
                        id.clone(),
                        ReplayQuery {
                            relay: relay.url().clone(),
                            kind,
                            started_at: now,
                            issued: Instant::now(),
                            completed: false,
                        },
                    );
                    if let Some((old, _, _)) = old {
                        self.queries.remove(&old);
                        let _ =
                            tokio::time::timeout(Duration::from_secs(1), relay.unsubscribe(&old))
                                .await;
                    }
                } else {
                    let _ =
                        tokio::time::timeout(Duration::from_secs(1), relay.unsubscribe(&id)).await;
                }
                return Ok(()); // Bound subscription work per heartbeat.
            }
        }
        Ok(())
    }

    async fn receive(
        &mut self,
        notification: nostr_sdk::RelayPoolNotification,
        cache: &Arc<Mutex<CacheStore>>,
        responder: &Responder,
    ) -> AppResult<()> {
        use nostr_sdk::{RelayMessage, RelayPoolNotification};
        if notification == RelayPoolNotification::Shutdown {
            return Err(std::io::Error::other("response relay pool shut down").into());
        }
        if let RelayPoolNotification::Message { relay_url, message } = notification {
            match message {
                RelayMessage::Event {
                    subscription_id,
                    event,
                } => {
                    if self
                        .queries
                        .get(subscription_id.as_ref())
                        .is_some_and(|query| query.relay == relay_url && query.kind == event.kind)
                    {
                        responder.ingest_event(event.into_owned()).await?;
                    }
                }
                RelayMessage::EndOfStoredEvents(id) => {
                    if let Some(query) = self
                        .queries
                        .get_mut(id.as_ref())
                        .filter(|query| query.relay == relay_url)
                    {
                        cache.lock().await.complete_replay(
                            &query.relay,
                            query.kind,
                            query.started_at,
                        )?;
                        query.completed = true;
                        self.attempts
                            .insert((query.relay.clone(), query.kind), (Instant::now(), 1));
                    }
                }
                RelayMessage::Closed {
                    subscription_id, ..
                } if self
                    .queries
                    .get(subscription_id.as_ref())
                    .is_some_and(|query| query.relay == relay_url) =>
                {
                    self.queries.remove(subscription_id.as_ref());
                }
                _ => (),
            }
        }
        Ok(())
    }

    async fn is_ready(&self, client: &Client) -> bool {
        client.relays().await.values().any(|relay| {
            relay.is_connected()
                && [Kind::GiftWrap, Kind::EncryptedDirectMessage]
                    .iter()
                    .all(|kind| {
                        self.queries.values().any(|query| {
                            query.relay == *relay.url() && query.kind == *kind && query.completed
                        })
                    })
        })
    }
}

fn replay_since(checkpoint: u64, now: u64) -> u64 {
    checkpoint.min(now).saturating_sub(REPLAY_OVERLAP_SECS)
}

/// Historical derivation is intentionally preserved for existing recovery logs.
pub fn derive_recovery_keys(parent: &nostr_sdk::Keys) -> AppResult<nostr_sdk::Keys> {
    let secret_bytes = parent.secret_key().secret_bytes();
    let mut root = bdk::bitcoin::bip32::ExtendedPrivKey::new_master(
        bdk::bitcoin::Network::Bitcoin,
        &secret_bytes,
    )?;
    root.private_key = bdk::bitcoin::secp256k1::SecretKey::from_slice(&secret_bytes)?;
    let path: bdk::bitcoin::bip32::DerivationPath = "m/695h".parse()?;
    let child = root.derive_priv(&bdk::bitcoin::secp256k1::Secp256k1::new(), &path)?;
    Ok(nostr_sdk::Keys::parse(
        &child.private_key.display_secret().to_string(),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AddressNetwork;
    use crate::test_support::{
        IndexerServer, RecoveryRelay, RelayHistoryMode, TEST_XPUB, TestStateDir,
    };

    fn config(
        dir: &TestStateDir,
        keys: nostr_sdk::Keys,
        response: &str,
        recovery: &str,
        indexer: &str,
        initialize: bool,
    ) -> ServiceConfig {
        ServiceConfig {
            mode: crate::RunMode::SignetDemo,
            keys,
            xpub: TEST_XPUB.into(),
            derivation_path: "m/0".into(),
            network: AddressNetwork::Signet,
            response_relays: vec![response.into()],
            recovery_relays: vec![recovery.into()],
            proxy: None,
            indexer: AddressIndexerConfig::new(
                AddressNetwork::Signet,
                crate::AddressIndexerKind::EsploraAddress,
                Some(indexer),
            ),
            cache: CacheSettings::new(dir.0.clone(), 300, 3600, 100),
            initialize,
            migrate_state: false,
            outbound_protocol: CommunicationProtocol::Nip17,
            min_request_pow: 0,
            request_password: String::new(),
            response_jitter: ResponseJitter::new(0, 0),
        }
    }

    async fn wait_for_phase(handle: &ServiceHandle, phase: ServicePhase) {
        let mut statuses = handle.subscribe_status();
        loop {
            if statuses.borrow().phase == phase {
                return;
            }
            statuses.changed().await.unwrap();
        }
    }

    #[test]
    fn replay_lower_bound_covers_backdating_and_clock_rollback() {
        assert_eq!(replay_since(0, 1_000_000), 0);
        assert_eq!(
            replay_since(1_000_000, 1_000_100),
            1_000_000 - REPLAY_OVERLAP_SECS
        );
        assert_eq!(
            replay_since(2_000_000, 1_000_000),
            1_000_000 - REPLAY_OVERLAP_SECS
        );
        assert_eq!(replay_since(1, 1), 0);
    }

    #[tokio::test]
    async fn stop_before_run_creates_no_state() {
        let dir = TestStateDir::new();
        let (engine, handle) = ServiceEngine::create(config(
            &dir,
            nostr_sdk::Keys::generate(),
            "ws://127.0.0.1:1",
            "ws://127.0.0.1:1",
            "http://127.0.0.1:1",
            true,
        ))
        .unwrap();
        handle.request_stop();
        handle.set_network_available(true); // A hint cannot revoke shutdown.
        engine.run().await.unwrap();
        assert_eq!(handle.status().phase, ServicePhase::Stopped);
        assert!(!dir.0.join("state.json").exists());
    }

    #[tokio::test]
    async fn offline_start_is_stoppable_and_releases_the_directory_lock() {
        let dir = TestStateDir::new();
        let settings = CacheSettings::new(dir.0.clone(), 300, 3600, 100);
        let (engine, handle) = ServiceEngine::create(config(
            &dir,
            nostr_sdk::Keys::generate(),
            "ws://127.0.0.1:1",
            "ws://127.0.0.1:1",
            "http://127.0.0.1:1",
            true,
        ))
        .unwrap();
        handle.set_network_available(false);
        let stop = async {
            wait_for_phase(&handle, ServicePhase::Offline).await;
            assert!(CacheStore::load(settings.clone()).is_err());
            handle.request_stop();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(engine.run(), stop)
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(handle.status().phase, ServicePhase::Stopped);
        CacheStore::load(settings).unwrap();
    }

    #[tokio::test]
    async fn replay_recovers_old_requests_and_resume_does_not_allocate_again() {
        let dir = TestStateDir::new();
        let server = IndexerServer::usage(&[false]);
        let keys = nostr_sdk::Keys::generate();
        let requester = nostr_sdk::Keys::generate();
        let original =
            crate::compose_nip04_direct_msg_event(&requester, keys.public_key(), "AddrReq", None)
                .unwrap();
        let event = nostr_sdk::EventBuilder::new(Kind::EncryptedDirectMessage, original.content)
            .tags(original.tags)
            .custom_created_at(Timestamp::from(
                Timestamp::now().as_secs().saturating_sub(3600),
            ))
            .sign_with_keys(&requester)
            .unwrap();
        let recovery = RecoveryRelay::new(vec![], RelayHistoryMode::Complete);
        let response = RecoveryRelay::new(vec![event.clone()], RelayHistoryMode::Complete);
        let (engine, handle) = ServiceEngine::create(config(
            &dir,
            keys.clone(),
            &response.url,
            &recovery.url,
            &server.base_url,
            true,
        ))
        .unwrap();
        let driver = async {
            wait_for_phase(&handle, ServicePhase::Ready).await;
            let mut statuses = handle.subscribe_status();
            while response.published_events().is_empty() {
                statuses.changed().await.unwrap();
            }
            handle.set_network_available(false);
            wait_for_phase(&handle, ServicePhase::Offline).await;
            handle.set_network_available(true);
            wait_for_phase(&handle, ServicePhase::Ready).await;
            handle.request_stop();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(engine.run(), driver)
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(server.requests().len(), 1);
        let published = response.published_events();
        assert_eq!(published.len(), 1);
        let message = crate::parse_incoming_direct_message(&requester, &published[0])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(message.reply_to, Some(event.id));
        let filters = response.requested_filters();
        assert!(
            filters
                .iter()
                .any(|filter| filter["since"].as_u64() == Some(0))
        );
        assert!(
            filters
                .iter()
                .any(|filter| filter["since"].as_u64().is_some_and(|since| since > 0))
        );
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.0.join("state.json")).unwrap()).unwrap();
        assert_eq!(saved["format_version"], 3);
        assert_eq!(saved["inbox"], serde_json::json!({}));
        assert_eq!(saved["replies"][event.id.to_hex()]["delivered"], true);

        let (engine, handle) = ServiceEngine::create(config(
            &dir,
            keys,
            &response.url,
            &recovery.url,
            &server.base_url,
            false,
        ))
        .unwrap();
        let stop = async {
            wait_for_phase(&handle, ServicePhase::Ready).await;
            handle.request_stop();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(engine.run(), stop)
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(server.requests().len(), 1);
        assert_eq!(response.published_events().len(), 1);
    }

    #[tokio::test]
    async fn only_matching_eose_can_checkpoint_durably_received_work() {
        let dir = TestStateDir::new();
        let keys = nostr_sdk::Keys::generate();
        let identity =
            WalletIdentity::new(TEST_XPUB, "m/0", AddressNetwork::Signet, keys.public_key())
                .unwrap();
        let mut store =
            CacheStore::load(CacheSettings::new(dir.0.clone(), 300, 3600, 100)).unwrap();
        store.bind_wallet(&identity, true, false).unwrap();
        let cache = Arc::new(Mutex::new(store));
        let recovery = RecoveryService::offline(cache.clone(), identity, keys.clone()).await;
        let wallet = WalletService::new(
            TEST_XPUB.into(),
            "m/0".into(),
            None,
            AddressNetwork::Signet,
            None,
            AddressIndexerConfig::new(
                AddressNetwork::Signet,
                crate::AddressIndexerKind::EsploraAddress,
                Some("http://127.0.0.1:1"),
            ),
            cache.clone(),
        )
        .await
        .unwrap();
        let responder = Responder::new(ResponderConfig {
            cache: cache.clone(),
            response_client: Client::default(),
            nostr_keys: keys.clone(),
            recovery_service: Arc::new(Mutex::new(recovery)),
            wallet_service: Arc::new(Mutex::new(wallet)),
            min_request_pow: 0,
            req_pass: String::new(),
            response_jitter: ResponseJitter::new(0, 0),
        });
        let relay = RelayUrl::parse("wss://relay.example.test").unwrap();
        let id = SubscriptionId::generate();
        let mut replay = ReplayTracker::default();
        replay.queries.insert(
            id.clone(),
            ReplayQuery {
                relay: relay.clone(),
                kind: Kind::EncryptedDirectMessage,
                started_at: 123,
                issued: Instant::now(),
                completed: false,
            },
        );
        let wrong = nostr_sdk::RelayPoolNotification::Message {
            relay_url: RelayUrl::parse("wss://wrong.example.test").unwrap(),
            message: nostr_sdk::RelayMessage::EndOfStoredEvents(std::borrow::Cow::Owned(
                id.clone(),
            )),
        };
        replay.receive(wrong, &cache, &responder).await.unwrap();
        assert_eq!(
            cache
                .lock()
                .await
                .replay_checkpoint(&relay, Kind::EncryptedDirectMessage),
            0
        );
        let event = crate::compose_nip04_direct_msg_event(
            &nostr_sdk::Keys::generate(),
            keys.public_key(),
            "AddrReq",
            None,
        )
        .unwrap();
        replay
            .receive(
                nostr_sdk::RelayPoolNotification::Message {
                    relay_url: relay.clone(),
                    message: nostr_sdk::RelayMessage::Event {
                        subscription_id: std::borrow::Cow::Owned(id.clone()),
                        event: std::borrow::Cow::Owned(event),
                    },
                },
                &cache,
                &responder,
            )
            .await
            .unwrap();
        assert_eq!(cache.lock().await.pending_counts(), (1, 0));
        replay
            .receive(
                nostr_sdk::RelayPoolNotification::Message {
                    relay_url: relay.clone(),
                    message: nostr_sdk::RelayMessage::EndOfStoredEvents(std::borrow::Cow::Owned(
                        id,
                    )),
                },
                &cache,
                &responder,
            )
            .await
            .unwrap();
        assert_eq!(
            cache
                .lock()
                .await
                .replay_checkpoint(&relay, Kind::EncryptedDirectMessage),
            123
        );
        assert_eq!(cache.lock().await.pending_counts(), (1, 0));
    }
}
