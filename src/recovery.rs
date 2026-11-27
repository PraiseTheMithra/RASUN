use std::sync::Arc;
use std::time::Duration;
use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use nostr_sdk::{PublicKey, Timestamp};

use crate::cache::CacheStore;
use crate::communication::{CommunicationProtocol, parse_incoming_direct_message, send_direct_msg};
use crate::{AppResult, build_nostr_client};

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct RecoveryMessage {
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
}

impl RecoveryService {
    pub async fn new(
        nostr_keys: nostr_sdk::Keys,
        recov_keys: nostr_sdk::Keys,
        nostr_recovery_relays: Vec<String>,
        inputted_proxy: Option<std::net::SocketAddr>,
        cache: Arc<Mutex<CacheStore>>,
        preferred_protocol: CommunicationProtocol,
    ) -> AppResult<Self> {
        let nostr_recovery_client = build_nostr_client(nostr_keys.clone(), inputted_proxy);
        for relay in nostr_recovery_relays {
            nostr_recovery_client.add_relay(relay).await?;
        }
        nostr_recovery_client.connect().await;

        let mut recov_vec = cache.lock().await.recovery_messages();

        match fetch_recovery_messages(
            &nostr_recovery_client,
            &recov_keys,
            &nostr_keys.public_key(),
            nostr_sdk::Filter::new()
                .pubkey(recov_keys.public_key())
                .kind(nostr_sdk::Kind::GiftWrap),
        )
        .await
        {
            Ok(messages) => {
                if !messages.is_empty() {
                    recov_vec = cache.lock().await.merge_recovery_messages(messages);
                }
            }
            Err(error) => {
                tracing::warn!(
                    ?error,
                    "unable to fetch NIP-17 recovery messages; continuing with cached state"
                );
            }
        }

        match fetch_recovery_messages(
            &nostr_recovery_client,
            &recov_keys,
            &nostr_keys.public_key(),
            nostr_sdk::Filter::new()
                .pubkey(recov_keys.public_key())
                .author(nostr_keys.public_key())
                .kind(nostr_sdk::Kind::EncryptedDirectMessage),
        )
        .await
        {
            Ok(messages) => {
                if !messages.is_empty() {
                    recov_vec = cache.lock().await.merge_recovery_messages(messages);
                }
            }
            Err(error) => {
                tracing::warn!(
                    ?error,
                    "unable to fetch NIP-04 recovery messages; continuing with cached state"
                );
            }
        }

        if let Some(last_message) = recov_vec.last() {
            tracing::info!("loaded recovery state up to index {}", last_message.index);
        } else {
            tracing::info!("no recovery state found on configured relays or in local cache");
        }

        Ok(Self {
            sender_keys: nostr_keys,
            recov_keys,
            client: nostr_recovery_client,
            cache,
            preferred_protocol,
            recov_vec,
        })
    }

    pub fn get_last_shared_address_index(&self) -> Option<u32> {
        self.recov_vec.last().map(|message| message.index)
    }

    pub fn get_last_shared_address(&self, pubkey: &PublicKey) -> Option<String> {
        self.recov_vec
            .iter()
            .rev()
            .find(|message| message.receiver_pubkey == pubkey.to_string())
            .map(|message| message.content_given.clone())
    }

    pub async fn backup_shared_address(
        &mut self,
        pubkey: &PublicKey,
        address: String,
        address_index: u32,
    ) -> AppResult<()> {
        let recov_message = RecoveryMessage {
            msg_type: String::from("AddrRes"),
            receiver_pubkey: pubkey.to_string(),
            index: address_index,
            content_given: address,
            timestamp: Timestamp::now().as_secs(),
        };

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
            "backed up address {} for {} at index {} ({})",
            recov_message.content_given,
            recov_message.receiver_pubkey,
            recov_message.index,
            sent.event_id
        );

        self.recov_vec = self
            .cache
            .lock()
            .await
            .merge_recovery_messages([recov_message]);
        Ok(())
    }
}

async fn fetch_recovery_messages(
    client: &nostr_sdk::Client,
    receiver_keys: &nostr_sdk::Keys,
    expected_sender: &nostr_sdk::PublicKey,
    filter: nostr_sdk::Filter,
) -> AppResult<Vec<RecoveryMessage>> {
    let notes = client.fetch_events(filter, Duration::from_secs(10)).await?;
    let mut recov_vec = Vec::new();

    for note in notes {
        match parse_incoming_direct_message(receiver_keys, &note).await {
            Ok(Some(message)) if message.sender == *expected_sender => {
                match RecoveryMessage::from_str(&message.content) {
                    Ok(rec) => recov_vec.push(rec),
                    Err(error) => tracing::debug!(?error, "skipping malformed recovery message"),
                }
            }
            Ok(Some(message)) => tracing::debug!(
                sender = %message.sender,
                "skipping recovery message from unexpected sender"
            ),
            Ok(None) => {}
            Err(error) => tracing::warn!(?error, "unable to decode recovery message"),
        }
    }

    Ok(recov_vec)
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

    #[test]
    fn recovery_message_round_trip() {
        let original = RecoveryMessage {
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
        let cache = Arc::new(Mutex::new(CacheStore::load(CacheSettings {
            dir: dir.path().to_path_buf(),
            address_cache_ttl: Duration::from_secs(60),
            processed_event_cache_ttl: Duration::from_secs(60),
            processed_event_cache_limit: 16,
        })));
        let service = RecoveryService {
            sender_keys: nostr_sdk::Keys::generate(),
            recov_keys: nostr_sdk::Keys::generate(),
            client: nostr_sdk::Client::default(),
            cache,
            preferred_protocol: CommunicationProtocol::Nip17,
            recov_vec: Vec::new(),
        };

        assert_eq!(service.get_last_shared_address_index(), None);
    }

    #[test]
    fn last_shared_address_prefers_most_recent_match() {
        let dir = TestCacheDir::new("rasun-recovery-latest");
        let cache = Arc::new(Mutex::new(CacheStore::load(CacheSettings {
            dir: dir.path().to_path_buf(),
            address_cache_ttl: Duration::from_secs(60),
            processed_event_cache_ttl: Duration::from_secs(60),
            processed_event_cache_limit: 16,
        })));
        let requester = nostr_sdk::Keys::generate().public_key();
        let service = RecoveryService {
            sender_keys: nostr_sdk::Keys::generate(),
            recov_keys: nostr_sdk::Keys::generate(),
            client: nostr_sdk::Client::default(),
            cache,
            preferred_protocol: CommunicationProtocol::Nip17,
            recov_vec: vec![
                RecoveryMessage {
                    msg_type: "AddrRes".to_string(),
                    receiver_pubkey: requester.to_string(),
                    content_given: "first".to_string(),
                    index: 1,
                    timestamp: 100,
                },
                RecoveryMessage {
                    msg_type: "AddrRes".to_string(),
                    receiver_pubkey: nostr_sdk::Keys::generate().public_key().to_string(),
                    content_given: "other".to_string(),
                    index: 2,
                    timestamp: 110,
                },
                RecoveryMessage {
                    msg_type: "AddrRes".to_string(),
                    receiver_pubkey: requester.to_string(),
                    content_given: "latest".to_string(),
                    index: 3,
                    timestamp: 120,
                },
            ],
        };

        assert_eq!(
            service.get_last_shared_address(&requester),
            Some("latest".to_string())
        );
        assert_eq!(service.get_last_shared_address_index(), Some(3));
    }

    #[tokio::test]
    async fn recovery_message_round_trips_inside_nip17_message() {
        let sender = nostr_sdk::Keys::generate();
        let recovery = nostr_sdk::Keys::generate();
        let original = RecoveryMessage {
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
}
