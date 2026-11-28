use std::sync::Arc;
use std::time::Duration;
use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use nostr_sdk::{PublicKey, Timestamp};

use crate::cache::{CacheStore, StoredReply};
use crate::communication::{CommunicationProtocol, parse_incoming_direct_message, send_direct_msg};
use crate::wallet::WalletIdentity;
use crate::{AppResult, build_nostr_client};

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct RecoveryMessage {
    #[serde(default)]
    pub wallet_id: Option<String>,
    pub msg_type: String,
    pub receiver_pubkey: String,
    pub content_given: String,
    pub index: u32,
    pub timestamp: u64,
}

impl fmt::Display for RecoveryMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match serde_json::to_string(self) {
            Ok(message) => write!(f, "{message}"),
            Err(_) => Err(fmt::Error),
        }
    }
}

impl FromStr for RecoveryMessage {
    type Err = Box<dyn std::error::Error + Send + Sync>;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(serde_json::from_str(s)?)
    }
}

pub struct RecoveryService {
    sender_keys: nostr_sdk::Keys,
    recov_keys: nostr_sdk::Keys,
    client: nostr_sdk::Client,
    cache: Arc<Mutex<CacheStore>>,
    preferred_protocol: CommunicationProtocol,
    recov_vec: Vec<RecoveryMessage>,
    identity: WalletIdentity,
}

pub struct RecoveryConfig {
    pub nostr_keys: nostr_sdk::Keys,
    pub recov_keys: nostr_sdk::Keys,
    pub nostr_recovery_relays: Vec<String>,
    pub inputted_proxy: Option<std::net::SocketAddr>,
    pub cache: Arc<Mutex<CacheStore>>,
    pub preferred_protocol: CommunicationProtocol,
    pub identity: WalletIdentity,
    pub migrate_legacy: bool,
}

/// Validated observations remain useful even if the relay never sends EOSE.
struct FetchedRecoveryHistory {
    records: Vec<RecoveryMessage>,
    completed: bool,
}

struct RecoveryHistory {
    records: Vec<RecoveryMessage>,
    completed: usize,
    failed: usize,
}

#[derive(Debug)]
struct InvalidRecoveryHistory;

impl fmt::Display for InvalidRecoveryHistory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("authenticated recovery history is invalid; preserve and inspect it before issuing addresses")
    }
}

impl std::error::Error for InvalidRecoveryHistory {}

impl RecoveryService {
    pub async fn new(config: RecoveryConfig) -> AppResult<Self> {
        let client = build_nostr_client(config.nostr_keys.clone(), config.inputted_proxy);
        Self::with_client(config, client).await
    }

    pub(crate) async fn with_client(
        config: RecoveryConfig,
        publication_client: nostr_sdk::Client,
    ) -> AppResult<Self> {
        let RecoveryConfig {
            nostr_keys,
            recov_keys,
            nostr_recovery_relays,
            inputted_proxy,
            cache,
            preferred_protocol,
            identity,
            migrate_legacy,
        } = config;
        // Gift-wrap history is recipient-protected on NIP-42 relays. Keep its
        // authentication identity separate from the main-key publication client.
        let history_client = build_nostr_client(recov_keys.clone(), inputted_proxy);
        for relay in nostr_recovery_relays {
            history_client.add_relay(&relay).await?;
            publication_client.add_relay(relay).await?;
        }
        let restore_from_relays = cache.lock().await.needs_relay_recovery();
        let history = fetch_recovery_history(
            &history_client,
            &recov_keys,
            nostr_keys.public_key(),
            &identity,
            migrate_legacy || restore_from_relays,
        )
        .await;
        // Close the reader even when authenticated history is invalid. The
        // engine owns the publication client and its longer-lived connections.
        history_client.shutdown().await;
        let RecoveryHistory {
            records: fetched,
            completed,
            failed,
        } = history?;
        if failed > 0 {
            tracing::warn!(
                completed,
                failed,
                "some recovery relay queries did not complete; their history may be unavailable"
            );
        }
        let recov_vec = {
            let mut cache = cache.lock().await;
            if restore_from_relays {
                if completed == 0 || failed > 0 {
                    return Err(std::io::Error::other("recovery history is incomplete; every configured recovery relay must finish replay before rebuilding missing local history; check the original relays and connectivity, then retry; local state was not initialized").into());
                }
                let records = cache.restore_from_relays(&identity, fetched)?;
                tracing::info!(
                    records = records.len(),
                    "restored allocation history from relays; local cache rebuilt"
                );
                records
            } else if fetched.is_empty() {
                cache.recovery_messages()
            } else {
                // Preserve usage observations, processed requests and pending replies.
                cache.merge_recovery_messages(fetched)?
            }
        };

        publication_client.connect().await;

        if let Some(last_message) = recov_vec.last() {
            tracing::info!("loaded recovery state up to index {}", last_message.index);
        } else {
            tracing::info!("no recovery state found on configured relays or in local cache");
        }

        Ok(Self {
            sender_keys: nostr_keys,
            recov_keys,
            client: publication_client,
            cache,
            preferred_protocol,
            recov_vec,
            identity,
        })
    }

    #[cfg(test)]
    pub(crate) async fn offline(
        cache: Arc<Mutex<CacheStore>>,
        identity: WalletIdentity,
        sender_keys: nostr_sdk::Keys,
    ) -> Self {
        let recov_vec = cache.lock().await.recovery_messages();
        Self {
            sender_keys,
            recov_keys: nostr_sdk::Keys::generate(),
            client: nostr_sdk::Client::default(),
            cache,
            preferred_protocol: CommunicationProtocol::Nip17,
            recov_vec,
            identity,
        }
    }

    pub async fn stored_reply(&self, id: nostr_sdk::EventId) -> AppResult<Option<StoredReply>> {
        let cache = self.cache.lock().await;
        cache.ensure_healthy()?;
        Ok(cache.reply(id))
    }

    pub fn get_last_shared_address_index(&self) -> Option<u32> {
        self.recov_vec.iter().map(|message| message.index).max()
    }

    pub async fn reserve_reply(&mut self, reply: StoredReply, new_address: bool) -> AppResult<()> {
        let reservation = if new_address {
            let index = reply
                .address_index
                .ok_or_else(|| std::io::Error::other("address reservation requires an index"))?;
            Some(RecoveryMessage {
                wallet_id: Some(self.identity.id().to_owned()),
                msg_type: String::from("AddrRes"),
                receiver_pubkey: reply.requester.to_string(),
                index,
                content_given: self.identity.address(index)?.to_string(),
                timestamp: Timestamp::now().as_secs(),
            })
        } else {
            None
        };
        let mut cache = self.cache.lock().await;
        cache.store_reply(reply, reservation)?;
        self.recov_vec = cache.recovery_messages();
        Ok(())
    }

    pub fn get_last_shared_record(&self, pubkey: &PublicKey) -> Option<RecoveryMessage> {
        self.recov_vec
            .iter()
            .filter(|record| record.receiver_pubkey == pubkey.to_string())
            .max_by_key(|record| record.index)
            .cloned()
    }

    pub async fn backup_reply(&self, reply: &StoredReply) -> AppResult<()> {
        self.cache.lock().await.ensure_healthy()?;
        let Some(index) = reply.address_index else {
            return Ok(());
        };
        let recov_message = self
            .recov_vec
            .iter()
            .find(|record| {
                record.index == index && record.receiver_pubkey == reply.requester.to_string()
            })
            .ok_or_else(|| std::io::Error::other("reply is missing its durable reservation"))?;

        let recov_message_json = serde_json::to_string(&recov_message)?;
        let sent = send_direct_msg(
            &self.client,
            &self.sender_keys,
            self.recov_keys.public_key(),
            recov_message_json,
            None,
            self.preferred_protocol,
        )
        .await?;

        tracing::info!(
            protocol = sent.protocol.as_str(),
            "relay accepted the address recovery record"
        );
        Ok(())
    }
}

async fn fetch_recovery_history(
    client: &nostr_sdk::Client,
    receiver: &nostr_sdk::Keys,
    sender: PublicKey,
    identity: &WalletIdentity,
    allow_legacy: bool,
) -> AppResult<RecoveryHistory> {
    let mut tasks = tokio::task::JoinSet::new();
    for relay in client.relays().await.into_values() {
        let receiver = receiver.clone();
        let identity = identity.clone();
        tasks.spawn(async move {
            fetch_recovery_messages(
                &relay,
                &receiver,
                &sender,
                &identity,
                allow_legacy,
                Duration::from_secs(10),
            )
            .await
        });
    }
    let mut history = RecoveryHistory {
        records: Vec::new(),
        completed: 0,
        failed: 0,
    };
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok(Ok(fetched)) => {
                if fetched.completed {
                    history.completed += 1;
                } else {
                    history.failed += 1;
                }
                // An incomplete query cannot erase an allocation we have seen.
                history.records.extend(fetched.records);
            }
            Ok(Err(error)) => return Err(error),
            Err(_) => {
                return Err(std::io::Error::other(
                    "recovery history task failed; issuance stopped",
                )
                .into());
            }
        }
    }
    Ok(history)
}

async fn fetch_recovery_messages(
    relay: &nostr_sdk::Relay,
    receiver_keys: &nostr_sdk::Keys,
    expected_sender: &nostr_sdk::PublicKey,
    identity: &WalletIdentity,
    allow_legacy: bool,
    timeout: Duration,
) -> AppResult<FetchedRecoveryHistory> {
    // Pool fetches can return partial collections on timeout. Observe this specific
    // subscription's EOSE directly so timeout/closure/lag cannot imply completion.
    let subscription = nostr_sdk::SubscriptionId::generate();
    let mut notifications = relay.notifications();
    let mut records = Vec::new();
    let fetch = async {
        relay.try_connect(timeout).await?;
        let filter = nostr_sdk::Filter::new()
            .pubkey(receiver_keys.public_key())
            .kinds([
                nostr_sdk::Kind::GiftWrap,
                nostr_sdk::Kind::EncryptedDirectMessage,
            ]);
        relay
            .subscribe_with_id(
                subscription.clone(),
                filter.clone(),
                nostr_sdk::SubscribeOptions::default(),
            )
            .await?;
        let mut authentication_pending = false;
        loop {
            match notifications.recv().await? {
                nostr_sdk::prelude::RelayNotification::Message { message } => match message {
                    nostr_sdk::RelayMessage::Event {
                        subscription_id,
                        event,
                    } if subscription_id.as_ref() == &subscription => {
                        if let Some(record) = decode_recovery_record(
                            receiver_keys,
                            expected_sender,
                            identity,
                            allow_legacy,
                            &event,
                        )
                        .await?
                        {
                            records.push(record);
                        }
                    }
                    nostr_sdk::RelayMessage::EndOfStoredEvents(id)
                        if id.as_ref() == &subscription =>
                    {
                        return Ok(());
                    }
                    nostr_sdk::RelayMessage::Closed {
                        subscription_id,
                        message,
                    } if subscription_id.as_ref() == &subscription => {
                        if message.starts_with("auth-required:") {
                            authentication_pending = true;
                            continue;
                        }
                        return Err(std::io::Error::other(
                            "recovery subscription was rejected before completion",
                        )
                        .into());
                    }
                    _ => (),
                },
                nostr_sdk::prelude::RelayNotification::Authenticated if authentication_pending => {
                    relay
                        .subscribe_with_id(
                            subscription.clone(),
                            filter.clone(),
                            nostr_sdk::SubscribeOptions::default(),
                        )
                        .await?;
                    authentication_pending = false;
                }
                nostr_sdk::prelude::RelayNotification::AuthenticationFailed
                | nostr_sdk::prelude::RelayNotification::Shutdown => {
                    return Err(std::io::Error::other(
                        "recovery relay disconnected or authentication failed",
                    )
                    .into());
                }
                _ => (),
            }
        }
    };
    let result: Result<AppResult<()>, _> = tokio::time::timeout(timeout, fetch).await;
    let completed = match result {
        Ok(Ok(())) => Ok(true),
        Ok(Err(error)) if error.is::<InvalidRecoveryHistory>() => Err(error),
        _ => Ok(false),
    };
    // Always remove the subscription, including failures, so reconnect cannot
    // continue a stale recovery query in the background.
    let _ = tokio::time::timeout(Duration::from_secs(1), relay.unsubscribe(&subscription)).await;
    Ok(FetchedRecoveryHistory {
        records,
        completed: completed?,
    })
}

async fn decode_recovery_record(
    receiver_keys: &nostr_sdk::Keys,
    expected_sender: &nostr_sdk::PublicKey,
    identity: &WalletIdentity,
    allow_legacy: bool,
    event: &nostr_sdk::Event,
) -> AppResult<Option<RecoveryMessage>> {
    let message = match parse_incoming_direct_message(receiver_keys, event).await {
        Ok(Some(message)) if message.sender == *expected_sender => message,
        _ => return Ok(None),
    };
    let mut record: RecoveryMessage = message
        .content
        .parse()
        .map_err(|_| InvalidRecoveryHistory)?;
    if record
        .wallet_id
        .as_deref()
        .is_some_and(|id| id != identity.id())
        || (record.wallet_id.is_none() && !allow_legacy)
    {
        return Ok(None);
    }
    identity
        .normalize_record(&mut record, allow_legacy)
        .map_err(|_| InvalidRecoveryHistory)?;
    Ok(Some(record))
}

#[cfg(test)]
mod tests {
    use super::{RecoveryMessage, RecoveryService};
    use crate::cache::{CacheSettings, CacheStore};
    use crate::communication::{
        CommunicationProtocol, compose_nip04_direct_msg_event, compose_nip17_private_msg_event,
        parse_incoming_direct_message,
    };
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tokio::sync::Mutex;

    struct TestCacheDir {
        path: PathBuf,
    }

    impl TestCacheDir {
        fn new(prefix: &str) -> Self {
            let suffix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!("{prefix}-{}-{suffix}", process::id()));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestCacheDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn test_identity() -> crate::wallet::WalletIdentity {
        crate::wallet::WalletIdentity::new(
            "tpubDC6zXTLA5Y96rECsqNbU3JPYVCbn8kSUoh3vqHX1sKRfKP5SgMHN6Cy5txJhDEFsuKUnTQ745sye3PTdSWrSMhoJFwzfq5zGWwSZK5912aK",
            "m/0", crate::AddressNetwork::Signet, nostr_sdk::Keys::generate().public_key()
        ).unwrap()
    }

    #[test]
    fn recovery_message_round_trip() {
        let original = RecoveryMessage {
            wallet_id: None,
            msg_type: "AddrRes".to_string(),
            receiver_pubkey: "receiver".to_string(),
            content_given: "bc1qexample".to_string(),
            index: 7,
            timestamp: 123,
        };

        let encoded = original.to_string();
        let decoded: RecoveryMessage = encoded.parse().unwrap();

        assert_eq!(decoded, original);
    }

    #[test]
    fn last_shared_address_index_is_absent_without_recovery_state() {
        let dir = TestCacheDir::new("rasun-recovery-empty");
        let cache = Arc::new(Mutex::new(
            CacheStore::load(CacheSettings {
                dir: dir.path().to_path_buf(),
                address_cache_ttl: Duration::from_secs(60),
                processed_event_cache_ttl: Duration::from_secs(60),
                processed_event_cache_limit: 16,
            })
            .unwrap(),
        ));
        let service = RecoveryService {
            sender_keys: nostr_sdk::Keys::generate(),
            recov_keys: nostr_sdk::Keys::generate(),
            client: nostr_sdk::Client::default(),
            cache,
            preferred_protocol: CommunicationProtocol::Nip17,
            identity: test_identity(),
            recov_vec: Vec::new(),
        };

        assert_eq!(service.get_last_shared_address_index(), None);
    }

    #[test]
    fn last_shared_record_prefers_highest_index_for_requester() {
        let dir = TestCacheDir::new("rasun-recovery-latest");
        let cache = Arc::new(Mutex::new(
            CacheStore::load(CacheSettings {
                dir: dir.path().to_path_buf(),
                address_cache_ttl: Duration::from_secs(60),
                processed_event_cache_ttl: Duration::from_secs(60),
                processed_event_cache_limit: 16,
            })
            .unwrap(),
        ));
        let requester = nostr_sdk::Keys::generate().public_key();
        let service = RecoveryService {
            sender_keys: nostr_sdk::Keys::generate(),
            recov_keys: nostr_sdk::Keys::generate(),
            client: nostr_sdk::Client::default(),
            cache,
            preferred_protocol: CommunicationProtocol::Nip17,
            identity: test_identity(),
            recov_vec: vec![
                RecoveryMessage {
                    wallet_id: None,
                    msg_type: "AddrRes".to_string(),
                    receiver_pubkey: requester.to_string(),
                    content_given: "first".to_string(),
                    index: 1,
                    timestamp: 100,
                },
                RecoveryMessage {
                    wallet_id: None,
                    msg_type: "AddrRes".to_string(),
                    receiver_pubkey: nostr_sdk::Keys::generate().public_key().to_string(),
                    content_given: "other".to_string(),
                    index: 2,
                    timestamp: 110,
                },
                RecoveryMessage {
                    wallet_id: None,
                    msg_type: "AddrRes".to_string(),
                    receiver_pubkey: requester.to_string(),
                    content_given: "latest".to_string(),
                    index: 3,
                    timestamp: 120,
                },
            ],
        };

        assert_eq!(
            service
                .get_last_shared_record(&requester)
                .map(|record| record.content_given),
            Some("latest".to_string())
        );
        assert_eq!(service.get_last_shared_address_index(), Some(3));
    }

    #[tokio::test]
    async fn recovery_message_round_trips_inside_nip17_message() {
        let sender = nostr_sdk::Keys::generate();
        let recovery = nostr_sdk::Keys::generate();
        let original = RecoveryMessage {
            wallet_id: None,
            msg_type: "AddrRes".to_string(),
            receiver_pubkey: nostr_sdk::Keys::generate().public_key().to_string(),
            content_given: "bc1qrecoveryexample".to_string(),
            index: 9,
            timestamp: 456,
        };

        let event = compose_nip17_private_msg_event(
            &sender,
            recovery.public_key(),
            original.to_string(),
            None,
        )
        .await
        .unwrap();
        let parsed = parse_incoming_direct_message(&recovery, &event)
            .await
            .unwrap()
            .unwrap();
        let decoded: RecoveryMessage = parsed.content.parse().unwrap();

        assert_eq!(parsed.protocol, CommunicationProtocol::Nip17);
        assert_eq!(decoded, original);
    }

    #[tokio::test]
    async fn recovery_message_round_trips_inside_legacy_nip04_message() {
        let sender = nostr_sdk::Keys::generate();
        let recovery = nostr_sdk::Keys::generate();
        let original = RecoveryMessage {
            wallet_id: None,
            msg_type: "AddrRes".to_string(),
            receiver_pubkey: nostr_sdk::Keys::generate().public_key().to_string(),
            content_given: "bc1qlegacyrecovery".to_string(),
            index: 4,
            timestamp: 789,
        };

        let event = compose_nip04_direct_msg_event(
            &sender,
            recovery.public_key(),
            original.to_string(),
            None,
        )
        .unwrap();
        let parsed = parse_incoming_direct_message(&recovery, &event)
            .await
            .unwrap()
            .unwrap();
        let decoded: RecoveryMessage = parsed.content.parse().unwrap();

        assert_eq!(parsed.protocol, CommunicationProtocol::Nip04);
        assert_eq!(decoded, original);
    }

    fn relay_fixture_identity(sender: &nostr_sdk::Keys) -> crate::wallet::WalletIdentity {
        crate::wallet::WalletIdentity::new(
            crate::test_support::TEST_XPUB,
            "m/0",
            crate::AddressNetwork::Signet,
            sender.public_key(),
        )
        .unwrap()
    }

    fn relay_record(
        identity: &crate::wallet::WalletIdentity,
        requester: nostr_sdk::PublicKey,
        index: u32,
    ) -> RecoveryMessage {
        RecoveryMessage {
            wallet_id: Some(identity.id().into()),
            msg_type: "AddrRes".into(),
            receiver_pubkey: requester.to_string(),
            content_given: identity.address(index).unwrap().to_string(),
            index,
            timestamp: 1000 - u64::from(index),
        }
    }

    async fn recover_fixture(
        cache: Arc<Mutex<CacheStore>>,
        sender: &nostr_sdk::Keys,
        receiver: &nostr_sdk::Keys,
        relays: Vec<String>,
    ) -> crate::AppResult<RecoveryService> {
        RecoveryService::new(super::RecoveryConfig {
            nostr_keys: sender.clone(),
            recov_keys: receiver.clone(),
            nostr_recovery_relays: relays,
            inputted_proxy: None,
            cache,
            preferred_protocol: CommunicationProtocol::Nip17,
            identity: relay_fixture_identity(sender),
            migrate_legacy: false,
        })
        .await
    }

    #[tokio::test]
    async fn missing_cache_is_rebuilt_from_mixed_relay_history_without_initialization() {
        use crate::test_support::{RecoveryRelay, RelayHistoryMode, TestStateDir};
        let dir = TestStateDir::new();
        let sender = nostr_sdk::Keys::generate();
        let receiver = nostr_sdk::Keys::generate();
        let requester = nostr_sdk::Keys::generate().public_key();
        let identity = relay_fixture_identity(&sender);
        let mut legacy = relay_record(&identity, requester, 7);
        legacy.wallet_id = None;
        let modern = relay_record(&identity, requester, 9);
        let event_legacy = compose_nip04_direct_msg_event(
            &sender,
            receiver.public_key(),
            legacy.to_string(),
            None,
        )
        .unwrap();
        let event_modern = compose_nip17_private_msg_event(
            &sender,
            receiver.public_key(),
            modern.to_string(),
            None,
        )
        .await
        .unwrap();
        let forgery = compose_nip17_private_msg_event(
            &nostr_sdk::Keys::generate(),
            receiver.public_key(),
            relay_record(&identity, requester, 99).to_string(),
            None,
        )
        .await
        .unwrap();
        let relay = RecoveryRelay::new(
            vec![event_modern.clone(), event_legacy, event_modern, forgery],
            RelayHistoryMode::Complete,
        );
        let settings = CacheSettings::new(dir.0.clone(), 300, 3600, 100);
        let cache = Arc::new(Mutex::new(CacheStore::load(settings.clone()).unwrap()));
        assert!(!cache.lock().await.has_local_state());
        let service = recover_fixture(cache.clone(), &sender, &receiver, vec![relay.url.clone()])
            .await
            .unwrap();
        assert_eq!(service.get_last_shared_address_index(), Some(9));
        assert_eq!(
            service
                .get_last_shared_record(&requester)
                .map(|record| record.content_given),
            Some(modern.content_given)
        );
        assert!(cache.lock().await.has_local_state());
        assert_eq!(cache.lock().await.recovery_messages().len(), 2);
        assert!(cache.lock().await.allows_legacy_recovery());
        let mut wallet = crate::wallet::WalletService::new(
            crate::test_support::TEST_XPUB.into(),
            "m/0".into(),
            service.get_last_shared_address_index(),
            crate::AddressNetwork::Signet,
            None,
            crate::AddressIndexerConfig::new(
                crate::AddressNetwork::Signet,
                crate::AddressIndexerKind::EsploraAddress,
                None,
            ),
            cache.clone(),
        )
        .await
        .unwrap();
        assert_eq!(wallet.get_new_address().unwrap().index, 10);
        drop(wallet);
        service.client.disconnect().await;
        drop(service);
        drop(cache);
        let mut reloaded = CacheStore::load(settings).unwrap();
        reloaded.bind_wallet(&identity, false, false).unwrap();
        assert_eq!(reloaded.recovery_messages().last().unwrap().index, 9);
    }

    #[tokio::test]
    async fn missing_history_requires_all_configured_relays_to_complete_before_commit() {
        use crate::test_support::{RecoveryRelay, RelayHistoryMode, TestStateDir};
        for legacy in [false, true] {
            let dir = TestStateDir::new();
            if legacy {
                std::fs::write(
                    dir.0.join("state.json"),
                    serde_json::json!({
                        "format_version": 1,
                        "address_usage": {},
                        "processed_event_ids": {},
                        "recovery_messages": []
                    })
                    .to_string(),
                )
                .unwrap();
            }
            let before = std::fs::read(dir.0.join("state.json")).ok();
            let sender = nostr_sdk::Keys::generate();
            let receiver = nostr_sdk::Keys::generate();
            let identity = relay_fixture_identity(&sender);
            let requester = nostr_sdk::Keys::generate().public_key();
            let mut events = Vec::new();
            for index in [7, 8] {
                events.push(
                    compose_nip17_private_msg_event(
                        &sender,
                        receiver.public_key(),
                        relay_record(&identity, requester, index).to_string(),
                        None,
                    )
                    .await
                    .unwrap(),
                );
            }
            let unavailable =
                RecoveryRelay::new(vec![events.pop().unwrap()], RelayHistoryMode::Rejected);
            let available = RecoveryRelay::new(events, RelayHistoryMode::Complete);
            let cache = Arc::new(Mutex::new(
                CacheStore::load(CacheSettings::new(dir.0.clone(), 300, 3600, 100)).unwrap(),
            ));
            assert!(cache.lock().await.needs_relay_recovery());
            let error = recover_fixture(
                cache.clone(),
                &sender,
                &receiver,
                vec![available.url.clone(), unavailable.url.clone()],
            )
            .await
            .err()
            .expect("an unseen higher reservation must not be reallocated");
            assert!(
                error
                    .to_string()
                    .contains("every configured recovery relay")
            );
            assert!(cache.lock().await.needs_relay_recovery());
            assert!(cache.lock().await.recovery_messages().is_empty());
            assert_eq!(std::fs::read(dir.0.join("state.json")).ok(), before);
            assert!(!dir.0.join("state.v1.backup.json").exists());
        }
    }

    #[tokio::test]
    async fn authenticated_recovery_reads_as_recipient_and_publishes_as_main_identity() {
        use crate::cache::StoredReply;
        use crate::test_support::{RecoveryRelay, TestStateDir};
        for protocol in [CommunicationProtocol::Nip17, CommunicationProtocol::Nip04] {
            let dir = TestStateDir::new();
            let sender = nostr_sdk::Keys::generate();
            let receiver = nostr_sdk::Keys::generate();
            let identity = relay_fixture_identity(&sender);
            let requester = nostr_sdk::Keys::generate().public_key();
            let record = relay_record(&identity, requester, 7);
            let event = compose_nip17_private_msg_event(
                &sender,
                receiver.public_key(),
                record.to_string(),
                None,
            )
            .await
            .unwrap();
            let relay = RecoveryRelay::with_authentication(
                vec![event],
                receiver.public_key(),
                sender.public_key(),
            );
            let cache = Arc::new(Mutex::new(
                CacheStore::load(CacheSettings::new(dir.0.clone(), 300, 3600, 100)).unwrap(),
            ));
            let mut service = RecoveryService::new(super::RecoveryConfig {
                nostr_keys: sender.clone(),
                recov_keys: receiver.clone(),
                nostr_recovery_relays: vec![relay.url.clone()],
                inputted_proxy: None,
                cache: cache.clone(),
                preferred_protocol: protocol,
                identity,
                migrate_legacy: false,
            })
            .await
            .unwrap();
            assert_eq!(service.get_last_shared_address_index(), Some(7));
            assert_eq!(relay.authenticated_keys(), vec![receiver.public_key()]);
            // The fixture sent CLOSED auth-required before issuing its challenge.
            assert!(relay.requested_filters().len() >= 2);

            let reply = StoredReply {
                requester,
                request_id: nostr_sdk::EventId::from_byte_array([83; 32]),
                protocol,
                content: format!("AddrRes:\n{}", record.content_given),
                address_index: Some(record.index),
                delivered: false,
            };
            service.reserve_reply(reply.clone(), false).await.unwrap();
            // A publisher can initially race AUTH too. Its durable reservation
            // must survive that failed attempt and permit an identical retry.
            if service.backup_reply(&reply).await.is_err() {
                tokio::time::timeout(Duration::from_secs(2), async {
                    while !relay.authenticated_keys().contains(&sender.public_key()) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                service.backup_reply(&reply).await.unwrap();
            }
            assert!(relay.authenticated_keys().contains(&sender.public_key()));
            let published = relay.published_events();
            assert_eq!(published.len(), 1);
            let message = parse_incoming_direct_message(&receiver, &published[0])
                .await
                .unwrap()
                .unwrap();
            assert_eq!(message.protocol, protocol);
            assert_eq!(message.sender, sender.public_key());
            assert_eq!(message.content.parse::<RecoveryMessage>().unwrap(), record);
            assert_eq!(cache.lock().await.pending_replies(), vec![reply]);
            service.client.disconnect().await;
        }
    }

    #[tokio::test]
    async fn empty_rejected_wrong_wallet_and_conflicting_relay_history_do_not_create_state() {
        use crate::test_support::{RecoveryRelay, RelayHistoryMode, TestStateDir};
        for case in ["empty", "rejected", "wrong_wallet", "conflict"] {
            let dir = TestStateDir::new();
            let sender = nostr_sdk::Keys::generate();
            let receiver = nostr_sdk::Keys::generate();
            let identity = relay_fixture_identity(&sender);
            let mut record = relay_record(&identity, nostr_sdk::Keys::generate().public_key(), 7);
            let mut records = Vec::new();
            if case == "wrong_wallet" {
                record.content_given = identity.address(8).unwrap().to_string();
            }
            if case == "conflict" {
                records.push(record.clone());
                record.receiver_pubkey = nostr_sdk::Keys::generate().public_key().to_string();
            }
            if matches!(case, "wrong_wallet" | "conflict") {
                records.push(record);
            }
            let mut events = Vec::new();
            for record in records {
                events.push(
                    compose_nip17_private_msg_event(
                        &sender,
                        receiver.public_key(),
                        record.to_string(),
                        None,
                    )
                    .await
                    .unwrap(),
                );
            }
            let relay = RecoveryRelay::new(
                events,
                if case == "rejected" {
                    RelayHistoryMode::Rejected
                } else {
                    RelayHistoryMode::Complete
                },
            );
            let cache = Arc::new(Mutex::new(
                CacheStore::load(CacheSettings::new(dir.0.clone(), 300, 3600, 100)).unwrap(),
            ));
            assert!(
                recover_fixture(cache.clone(), &sender, &receiver, vec![relay.url.clone()])
                    .await
                    .is_err(),
                "{case}"
            );
            assert!(!dir.0.join("state.json").exists(), "{case}");
            assert!(!cache.lock().await.has_local_state());
        }
    }

    #[tokio::test]
    async fn partial_relay_history_retains_observations_without_claiming_completion() {
        use crate::test_support::{RecoveryRelay, RelayHistoryMode};
        let sender = nostr_sdk::Keys::generate();
        let receiver = nostr_sdk::Keys::generate();
        let identity = relay_fixture_identity(&sender);
        let record = relay_record(&identity, nostr_sdk::Keys::generate().public_key(), 7);
        let event = compose_nip17_private_msg_event(
            &sender,
            receiver.public_key(),
            record.to_string(),
            None,
        )
        .await
        .unwrap();
        let fixture = RecoveryRelay::new(vec![event], RelayHistoryMode::WithoutEose);
        let client = crate::build_nostr_client(sender.clone(), None);
        client.add_relay(fixture.url.clone()).await.unwrap();
        let relay = client.relay(fixture.url.clone()).await.unwrap();
        let result = super::fetch_recovery_messages(
            &relay,
            &receiver,
            &sender.public_key(),
            &identity,
            true,
            Duration::from_millis(300),
        )
        .await;
        let history = result.unwrap();
        assert!(!history.completed);
        assert_eq!(history.records.len(), 1);
        assert_eq!(history.records[0].index, 7);
        assert!(relay.subscriptions().await.is_empty());
        client.disconnect().await;
    }

    #[tokio::test]
    async fn invalid_authenticated_history_is_fatal_even_with_another_complete_relay() {
        use crate::test_support::{RecoveryRelay, RelayHistoryMode, TestStateDir};
        for local_state in [false, true] {
            let dir = TestStateDir::new();
            let sender = nostr_sdk::Keys::generate();
            let receiver = nostr_sdk::Keys::generate();
            let identity = relay_fixture_identity(&sender);
            let requester = nostr_sdk::Keys::generate().public_key();
            let mut store =
                CacheStore::load(CacheSettings::new(dir.0.clone(), 300, 3600, 100)).unwrap();
            if local_state {
                store.bind_wallet(&identity, true, false).unwrap();
            }
            let before = std::fs::read(dir.0.join("state.json")).ok();
            let valid = relay_record(&identity, requester, 7);
            let mut invalid = relay_record(&identity, requester, 8);
            invalid.content_given = identity.address(9).unwrap().to_string();
            let good_event = compose_nip17_private_msg_event(
                &sender,
                receiver.public_key(),
                valid.to_string(),
                None,
            )
            .await
            .unwrap();
            let bad_event = compose_nip17_private_msg_event(
                &sender,
                receiver.public_key(),
                invalid.to_string(),
                None,
            )
            .await
            .unwrap();
            let good = RecoveryRelay::new(vec![good_event], RelayHistoryMode::Complete);
            let bad = RecoveryRelay::new(vec![bad_event], RelayHistoryMode::Complete);
            let cache = Arc::new(Mutex::new(store));
            assert!(
                recover_fixture(
                    cache,
                    &sender,
                    &receiver,
                    vec![good.url.clone(), bad.url.clone()],
                )
                .await
                .is_err()
            );
            assert_eq!(std::fs::read(dir.0.join("state.json")).ok(), before);
        }
    }

    #[tokio::test]
    async fn relay_replay_and_outage_preserve_existing_cache_and_pending_status() {
        use crate::test_support::{RecoveryRelay, RelayHistoryMode, TestStateDir};
        let dir = TestStateDir::new();
        let sender = nostr_sdk::Keys::generate();
        let receiver = nostr_sdk::Keys::generate();
        let requester = nostr_sdk::Keys::generate().public_key();
        let identity = relay_fixture_identity(&sender);
        let local = relay_record(&identity, requester, 1);
        let remote = relay_record(&identity, requester, 4);
        let reply = crate::cache::StoredReply {
            requester,
            request_id: nostr_sdk::EventId::from_byte_array([33; 32]),
            protocol: CommunicationProtocol::Nip17,
            content: format!("AddrRes:\n{}", local.content_given),
            address_index: Some(1),
            delivered: false,
        };
        let processed = nostr_sdk::EventId::from_byte_array([34; 32]);
        let settings = CacheSettings::new(dir.0.clone(), 3600, 3600, 100);
        let mut store = CacheStore::load(settings.clone()).unwrap();
        store.bind_wallet(&identity, true, false).unwrap();
        store
            .store_reply(reply.clone(), Some(local.clone()))
            .unwrap();
        store
            .cache_address_usage(local.content_given.clone(), true)
            .unwrap();
        store
            .cache_address_usage("used-observation", false)
            .unwrap();
        store.mark_processed_event(processed).unwrap();
        drop(store);
        let mut store = CacheStore::load(settings).unwrap();
        store.bind_wallet(&identity, false, false).unwrap();
        assert_eq!(store.cached_address_usage(&local.content_given), Some(true));
        let before = std::fs::read(dir.0.join("state.json")).unwrap();
        assert!(
            store
                .restore_from_relays(&identity, vec![remote.clone()])
                .is_err()
        );
        assert_eq!(std::fs::read(dir.0.join("state.json")).unwrap(), before);
        let cache = Arc::new(Mutex::new(store));
        let event = compose_nip17_private_msg_event(
            &sender,
            receiver.public_key(),
            remote.to_string(),
            None,
        )
        .await
        .unwrap();
        let relay = RecoveryRelay::new(vec![event], RelayHistoryMode::Complete);
        let service = recover_fixture(cache.clone(), &sender, &receiver, vec![relay.url.clone()])
            .await
            .unwrap();
        assert_eq!(service.get_last_shared_address_index(), Some(4));
        service.client.disconnect().await;
        drop(service);
        let unavailable = RecoveryRelay::new(vec![], RelayHistoryMode::Rejected);
        let service = recover_fixture(
            cache.clone(),
            &sender,
            &receiver,
            vec![unavailable.url.clone()],
        )
        .await
        .unwrap();
        assert_eq!(service.get_last_shared_address_index(), Some(4));
        let mut saved = cache.lock().await;
        assert_eq!(saved.recovery_messages().len(), 2);
        assert_eq!(saved.pending_replies(), [reply]);
        assert!(saved.has_processed_event(processed));
        assert_eq!(saved.cached_address_usage(&local.content_given), Some(true));
        assert_eq!(saved.cached_address_usage("used-observation"), Some(false));
        drop(saved);
        service.client.disconnect().await;
    }

    #[tokio::test]
    async fn legacy_cache_without_allocations_recovers_relays_and_keeps_cache_entries() {
        use crate::test_support::{RecoveryRelay, RelayHistoryMode, TestStateDir};
        let dir = TestStateDir::new();
        let sender = nostr_sdk::Keys::generate();
        let receiver = nostr_sdk::Keys::generate();
        let identity = relay_fixture_identity(&sender);
        let processed = nostr_sdk::EventId::from_byte_array([35; 32]);
        let now = nostr_sdk::Timestamp::now().as_secs();
        let raw = serde_json::to_vec(&serde_json::json!({
            "format_version":1, "recovery_messages":[],
            "address_usage":{"cached-observation":{"unused":true,"checked_at":now}},
            "processed_event_ids":{processed.to_hex():now}
        }))
        .unwrap();
        std::fs::write(dir.0.join("state.json"), &raw).unwrap();
        let cache = Arc::new(Mutex::new(
            CacheStore::load(CacheSettings::new(dir.0.clone(), 3600, 3600, 100)).unwrap(),
        ));
        assert!(cache.lock().await.needs_relay_recovery());
        let record = relay_record(&identity, nostr_sdk::Keys::generate().public_key(), 5);
        let event = compose_nip17_private_msg_event(
            &sender,
            receiver.public_key(),
            record.to_string(),
            None,
        )
        .await
        .unwrap();
        let relay = RecoveryRelay::new(vec![event], RelayHistoryMode::Complete);
        let service = recover_fixture(cache.clone(), &sender, &receiver, vec![relay.url.clone()])
            .await
            .unwrap();
        assert_eq!(service.get_last_shared_address_index(), Some(5));
        assert_eq!(
            std::fs::read(dir.0.join("state.v1.backup.json")).unwrap(),
            raw
        );
        let mut cache = cache.lock().await;
        assert!(!cache.needs_relay_recovery());
        assert!(cache.has_processed_event(processed));
        assert_eq!(cache.cached_address_usage("cached-observation"), Some(true));
        drop(cache);
        service.client.disconnect().await;
    }
}
