use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::Mutex;

use crate::cache::{CacheStore, StoredReply, StoredRequest};
use crate::communication::{
    ParsedDirectMessage, parse_incoming_direct_message, send_direct_msg, validate_request_pow,
};
use crate::recovery::RecoveryService;
use crate::wallet::WalletService;
use crate::{AppResult, ResponseJitter};

#[derive(Clone)]
pub struct Responder {
    cache: Arc<Mutex<CacheStore>>,
    response_client: nostr_sdk::Client,
    nostr_keys: nostr_sdk::Keys,
    recovery_service: Arc<Mutex<RecoveryService>>,
    wallet_service: Arc<Mutex<WalletService>>,
    min_request_pow: u8,
    req_pass: String,
    response_jitter: ResponseJitter,
    retry_cursor: Arc<AtomicUsize>,
    inbox_cursor: Arc<AtomicUsize>,
}

pub struct ResponderConfig {
    pub cache: Arc<Mutex<CacheStore>>,
    pub response_client: nostr_sdk::Client,
    pub nostr_keys: nostr_sdk::Keys,
    pub recovery_service: Arc<Mutex<RecoveryService>>,
    pub wallet_service: Arc<Mutex<WalletService>>,
    pub min_request_pow: u8,
    pub req_pass: String,
    pub response_jitter: ResponseJitter,
}

#[derive(Debug)]
pub(crate) struct InvalidInboxRequest;

impl std::fmt::Display for InvalidInboxRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("saved inbox envelope cannot be authenticated against its logical identity")
    }
}

impl std::error::Error for InvalidInboxRequest {}

impl Responder {
    pub fn new(config: ResponderConfig) -> Self {
        Self {
            cache: config.cache,
            response_client: config.response_client,
            nostr_keys: config.nostr_keys,
            recovery_service: config.recovery_service,
            wallet_service: config.wallet_service,
            min_request_pow: config.min_request_pow,
            req_pass: config.req_pass,
            response_jitter: config.response_jitter,
            retry_cursor: Arc::new(AtomicUsize::new(0)),
            inbox_cursor: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Authenticate and durably enqueue without waiting for an indexer or relay.
    /// The engine calls this separately from its request worker.
    pub async fn ingest_event(
        &self,
        event: nostr_sdk::Event,
    ) -> AppResult<Option<nostr_sdk::EventId>> {
        if !is_supported_direct_message_kind(event.kind) || event.verify().is_err() {
            return Ok(None);
        }
        {
            let mut cache = self.cache.lock().await;
            cache.ensure_healthy()?;
            if cache.has_processed_event(event.id) {
                return Ok(None);
            }
        }
        if validate_request_pow(&event, self.min_request_pow).is_err() {
            self.cache.lock().await.mark_processed_event(event.id)?;
            return Ok(None);
        }
        let message = match parse_incoming_direct_message(&self.nostr_keys, &event).await {
            Ok(Some(message)) => message,
            _ => {
                self.cache.lock().await.mark_processed_event(event.id)?;
                return Ok(None);
            }
        };
        if classify_request(&message.content, &self.req_pass) == AsunRequest::Invalid {
            self.cache.lock().await.mark_processed_event(event.id)?;
            return Ok(None);
        }
        let id = message.message_id;
        self.cache.lock().await.enqueue_request(StoredRequest {
            request_id: id,
            event,
            received_at: nostr_sdk::Timestamp::now().as_secs(),
        })?;
        Ok(Some(id))
    }

    /// Attempt one request, rotating so a failed lookup cannot starve other senders.
    pub async fn process_next_request(&self) -> AppResult<bool> {
        let requests = self.cache.lock().await.pending_requests();
        if requests.is_empty() {
            return Ok(false);
        }
        let index = self.inbox_cursor.fetch_add(1, Ordering::Relaxed) % requests.len();
        self.process_request(requests[index].request_id).await?;
        Ok(true)
    }

    async fn process_request(&self, id: nostr_sdk::EventId) -> AppResult<()> {
        let (saved, reply) = {
            let cache = self.cache.lock().await;
            cache.ensure_healthy()?;
            (
                cache
                    .pending_requests()
                    .into_iter()
                    .find(|request| request.request_id == id),
                cache.reply(id),
            )
        };
        if let Some(reply) = reply {
            if !reply.delivered {
                self.deliver_reply(&reply).await?;
            }
            return Ok(());
        }
        let Some(saved) = saved else {
            return Ok(());
        };
        let message = parse_incoming_direct_message(&self.nostr_keys, &saved.event)
            .await
            .map_err(|_| InvalidInboxRequest)?
            .filter(|message| message.message_id == id)
            .ok_or(InvalidInboxRequest)?;
        let request = classify_request(&message.content, &self.req_pass);
        if request == AsunRequest::Invalid
            || validate_request_pow(&saved.event, self.min_request_pow).is_err()
        {
            // Configuration changes may revoke previously accepted access.
            return self.cache.lock().await.retire_request(id);
        }
        self.response_jitter.sleep_for_event(&saved.event.id).await;
        if let Some(reply) = build_response_reply(
            &message,
            request,
            &self.wallet_service,
            &self.recovery_service,
        )
        .await?
        {
            // store_reply atomically moved this request from inbox to outbox.
            self.deliver_reply(&reply).await?;
            self.cache
                .lock()
                .await
                .mark_processed_event(saved.event.id)?;
        }
        Ok(())
    }

    async fn deliver_reply(&self, reply: &StoredReply) -> AppResult<()> {
        self.recovery_service
            .lock()
            .await
            .backup_reply(reply)
            .await?;
        let sent = send_direct_msg(
            &self.response_client,
            &self.nostr_keys,
            reply.requester,
            reply.content.clone(),
            Some(reply.request_id),
            reply.protocol,
        )
        .await?;
        self.cache.lock().await.complete_reply(reply.request_id)?;
        tracing::info!(protocol = sent.protocol.as_str(), "relay accepted response");
        Ok(())
    }

    pub async fn retry_pending(&self) -> AppResult<()> {
        let pending = {
            let cache = self.cache.lock().await;
            cache.ensure_healthy()?;
            cache.pending_replies()
        };
        if !pending.is_empty() {
            let index = self.retry_cursor.fetch_add(1, Ordering::Relaxed) % pending.len();
            let reply = &pending[index];
            if let Err(error) = self.deliver_reply(reply).await {
                tracing::warn!(%error, "delivery retry remains pending");
            }
        }
        self.cache.lock().await.ensure_healthy()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AsunRequest {
    AddrReq,
    DescReq,
    XpubReq,
    Invalid,
}

pub fn classify_request(message: &str, pass: &str) -> AsunRequest {
    if message == format!("AddrReq{pass}") {
        AsunRequest::AddrReq
    } else if message == format!("XpubReq{pass}") {
        AsunRequest::XpubReq
    } else if message == format!("DescReq{pass}") {
        AsunRequest::DescReq
    } else {
        AsunRequest::Invalid
    }
}

pub async fn build_response_reply(
    message: &ParsedDirectMessage,
    request: AsunRequest,
    wallet_service: &Arc<Mutex<WalletService>>,
    recovery_service: &Arc<Mutex<RecoveryService>>,
) -> AppResult<Option<StoredReply>> {
    if request == AsunRequest::Invalid {
        return Ok(None);
    }
    // One lock order serializes allocation decisions, including requests from one sender.
    let mut wallet = wallet_service.lock().await;
    let mut recovery = recovery_service.lock().await;
    // A caller may have waited behind another copy of the same request.
    if let Some(reply) = recovery.stored_reply(message.message_id).await? {
        if reply.requester != message.sender {
            return Err(std::io::Error::other("saved request belongs to another sender").into());
        }
        return Ok(Some(reply));
    }
    let mut reply = StoredReply {
        requester: message.sender,
        request_id: message.message_id,
        protocol: message.protocol,
        content: "is not supported".to_owned(),
        address_index: None,
        delivered: false,
    };
    let mut new_address = false;
    match request {
        AsunRequest::AddrReq => {
            if let Some(record) = recovery.get_last_shared_record(&message.sender) {
                if wallet.is_address_unused(&record.content_given).await? {
                    reply.content = format!("AddrRes:\n{}", record.content_given);
                    reply.address_index = Some(record.index);
                }
            }
            if reply.address_index.is_none() {
                let address = wallet.get_new_unused_address().await?;
                reply.content = format!("AddrRes:\n{address}");
                reply.address_index = Some(address.index);
                new_address = true;
            }
        }
        AsunRequest::XpubReq | AsunRequest::DescReq => (),
        AsunRequest::Invalid => unreachable!(),
    }
    recovery.reserve_reply(reply.clone(), new_address).await?;
    Ok(Some(reply))
}

fn is_supported_direct_message_kind(kind: nostr_sdk::Kind) -> bool {
    matches!(
        kind,
        nostr_sdk::Kind::GiftWrap | nostr_sdk::Kind::EncryptedDirectMessage
    )
}

#[cfg(test)]
mod tests {
    use super::{AsunRequest, classify_request};

    #[test]
    fn detects_expected_request_types() {
        assert!(matches!(
            classify_request("AddrReqsecret", "secret"),
            AsunRequest::AddrReq
        ));
        assert!(matches!(
            classify_request("DescReq", ""),
            AsunRequest::DescReq
        ));
        assert!(matches!(
            classify_request("XpubReqx", "x"),
            AsunRequest::XpubReq
        ));
        assert!(matches!(
            classify_request("hello", ""),
            AsunRequest::Invalid
        ));
    }

    async fn fixture(
        dir: &crate::test_support::TestStateDir,
        server: &crate::test_support::IndexerServer,
        keys: &nostr_sdk::Keys,
        initialize: bool,
    ) -> super::Responder {
        use crate::{AddressNetwork, cache::CacheSettings, wallet::WalletIdentity};
        let identity = WalletIdentity::new(
            crate::test_support::TEST_XPUB,
            "m/0",
            AddressNetwork::Signet,
            keys.public_key(),
        )
        .unwrap();
        let mut cache =
            crate::cache::CacheStore::load(CacheSettings::new(dir.0.clone(), 300, 3600, 100))
                .unwrap();
        cache.bind_wallet(&identity, initialize, false).unwrap();
        let cache = std::sync::Arc::new(tokio::sync::Mutex::new(cache));
        let recovery =
            crate::recovery::RecoveryService::offline(cache.clone(), identity, keys.clone()).await;
        let wallet = crate::wallet::WalletService::new(
            crate::test_support::TEST_XPUB.to_owned(),
            "m/0".to_owned(),
            recovery.get_last_shared_address_index(),
            AddressNetwork::Signet,
            None,
            crate::AddressIndexerConfig::new(
                AddressNetwork::Signet,
                crate::AddressIndexerKind::EsploraAddress,
                Some(&server.base_url),
            ),
            cache.clone(),
        )
        .await
        .unwrap();
        super::Responder::new(super::ResponderConfig {
            cache,
            response_client: nostr_sdk::Client::default(),
            nostr_keys: keys.clone(),
            recovery_service: std::sync::Arc::new(tokio::sync::Mutex::new(recovery)),
            wallet_service: std::sync::Arc::new(tokio::sync::Mutex::new(wallet)),
            min_request_pow: 0,
            req_pass: String::new(),
            response_jitter: crate::ResponseJitter::new(0, 0),
        })
    }

    #[tokio::test]
    async fn failed_publication_retries_same_reservation_after_restart() {
        let dir = crate::test_support::TestStateDir::new();
        let server = crate::test_support::IndexerServer::usage(&[false, false]);
        let keys = nostr_sdk::Keys::generate();
        let requester = nostr_sdk::Keys::generate();
        let event =
            crate::compose_nip17_private_msg_event(&requester, keys.public_key(), "AddrReq", None)
                .await
                .unwrap();
        let message = crate::parse_incoming_direct_message(&keys, &event)
            .await
            .unwrap()
            .unwrap();
        let responder = fixture(&dir, &server, &keys, true).await;
        responder.ingest_event(event.clone()).await.unwrap();
        assert!(responder.process_next_request().await.is_err());
        let saved = responder
            .cache
            .lock()
            .await
            .reply(message.message_id)
            .unwrap();
        assert_eq!(saved.address_index, Some(0));
        assert!(!saved.delivered);
        assert!(!responder.cache.lock().await.has_processed_event(event.id));
        responder.ingest_event(event.clone()).await.unwrap();
        assert!(!responder.process_next_request().await.unwrap());
        responder.retry_pending().await.unwrap();
        assert_eq!(server.requests().len(), 1);
        drop(responder);

        let responder = fixture(&dir, &server, &keys, false).await;
        responder.retry_pending().await.unwrap();
        responder.ingest_event(event).await.unwrap();
        assert!(!responder.process_next_request().await.unwrap());
        assert_eq!(
            responder.cache.lock().await.reply(message.message_id),
            Some(saved.clone())
        );
        assert_eq!(server.requests().len(), 1);
        let other = nostr_sdk::Keys::generate();
        let event =
            crate::compose_nip17_private_msg_event(&other, keys.public_key(), "AddrReq", None)
                .await
                .unwrap();
        let message = crate::parse_incoming_direct_message(&keys, &event)
            .await
            .unwrap()
            .unwrap();
        responder.ingest_event(event).await.unwrap();
        assert!(responder.process_next_request().await.is_err());
        let second = responder
            .cache
            .lock()
            .await
            .reply(message.message_id)
            .unwrap();
        assert_eq!(second.address_index, Some(1));
        assert_ne!(saved.content, second.content);
        assert_eq!(responder.cache.lock().await.recovery_messages().len(), 2);
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn failed_indexer_does_not_reserve_or_complete_request() {
        let dir = crate::test_support::TestStateDir::new();
        let server = crate::test_support::IndexerServer::new(vec![(503, "unavailable".into())]);
        let keys = nostr_sdk::Keys::generate();
        let responder = fixture(&dir, &server, &keys, true).await;
        let event = crate::compose_nip17_private_msg_event(
            &nostr_sdk::Keys::generate(),
            keys.public_key(),
            "AddrReq",
            None,
        )
        .await
        .unwrap();
        responder.ingest_event(event.clone()).await.unwrap();
        assert!(responder.process_next_request().await.is_err());
        let mut cache = responder.cache.lock().await;
        assert!(cache.recovery_messages().is_empty());
        assert!(cache.pending_replies().is_empty());
        assert!(!cache.has_processed_event(event.id));
        assert_eq!(cache.pending_requests().len(), 1);
    }

    #[tokio::test]
    async fn received_request_survives_restart_before_any_lookup() {
        let dir = crate::test_support::TestStateDir::new();
        let server = crate::test_support::IndexerServer::usage(&[false]);
        let keys = nostr_sdk::Keys::generate();
        let event = crate::compose_nip17_private_msg_event(
            &nostr_sdk::Keys::generate(),
            keys.public_key(),
            "AddrReq",
            None,
        )
        .await
        .unwrap();
        let responder = fixture(&dir, &server, &keys, true).await;
        responder.ingest_event(event).await.unwrap();
        assert!(server.requests().is_empty());
        assert_eq!(responder.cache.lock().await.pending_counts(), (1, 0));
        drop(responder);
        let responder = fixture(&dir, &server, &keys, false).await;
        // Disconnected recovery publication fails, but the exact reply is reserved.
        assert!(responder.process_next_request().await.is_err());
        assert_eq!(responder.cache.lock().await.pending_counts(), (0, 1));
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn cancelling_work_during_jitter_keeps_the_encrypted_inbox_request() {
        let dir = crate::test_support::TestStateDir::new();
        let server = crate::test_support::IndexerServer::usage(&[]);
        let keys = nostr_sdk::Keys::generate();
        let event = crate::compose_nip04_direct_msg_event(
            &nostr_sdk::Keys::generate(),
            keys.public_key(),
            "AddrReq",
            None,
        )
        .unwrap();
        let mut responder = fixture(&dir, &server, &keys, true).await;
        responder.response_jitter = crate::ResponseJitter::new(2_000, 2_000);
        responder.ingest_event(event.clone()).await.unwrap();
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(1),
                responder.process_next_request()
            )
            .await
            .is_err()
        );
        assert!(server.requests().is_empty());
        drop(responder);
        let responder = fixture(&dir, &server, &keys, false).await;
        let pending = responder.cache.lock().await.pending_requests();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].event, event);
    }

    #[tokio::test]
    async fn altered_saved_rumor_identity_blocks_work_before_an_indexer_lookup() {
        let dir = crate::test_support::TestStateDir::new();
        let server = crate::test_support::IndexerServer::usage(&[]);
        let keys = nostr_sdk::Keys::generate();
        let event = crate::compose_nip17_private_msg_event(
            &nostr_sdk::Keys::generate(),
            keys.public_key(),
            "AddrReq",
            None,
        )
        .await
        .unwrap();
        let responder = fixture(&dir, &server, &keys, true).await;
        responder.ingest_event(event).await.unwrap();
        drop(responder);
        let state_file = dir.0.join("state.json");
        let mut state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        let inbox = state["inbox"].as_object_mut().unwrap();
        let original = inbox.keys().next().unwrap().clone();
        let mut request = inbox.remove(&original).unwrap();
        let altered = nostr_sdk::EventId::from_byte_array([91; 32]).to_hex();
        request["request_id"] = altered.clone().into();
        inbox.insert(altered, request);
        std::fs::write(&state_file, serde_json::to_vec(&state).unwrap()).unwrap();
        let responder = fixture(&dir, &server, &keys, false).await;
        let error = responder.process_next_request().await.unwrap_err();
        assert!(error.is::<super::InvalidInboxRequest>());
        assert!(server.requests().is_empty());
        assert_eq!(responder.cache.lock().await.pending_counts(), (1, 0));
    }

    #[tokio::test]
    async fn replayed_event_retries_a_request_that_failed_before_reservation() {
        let dir = crate::test_support::TestStateDir::new();
        let server = crate::test_support::IndexerServer::new(vec![
            (503, String::new()),
            (
                200,
                r#"{"chain_stats":{"tx_count":0},"mempool_stats":{"tx_count":0}}"#.into(),
            ),
        ]);
        let keys = nostr_sdk::Keys::generate();
        let responder = fixture(&dir, &server, &keys, true).await;
        let event = crate::compose_nip04_direct_msg_event(
            &nostr_sdk::Keys::generate(),
            keys.public_key(),
            "AddrReq",
            None,
        )
        .unwrap();
        responder.ingest_event(event.clone()).await.unwrap();
        assert!(responder.process_next_request().await.is_err());
        assert!(responder.cache.lock().await.reply(event.id).is_none());
        responder.ingest_event(event.clone()).await.unwrap();
        assert!(responder.process_next_request().await.is_err());
        assert!(responder.cache.lock().await.reply(event.id).is_some());
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn forged_envelope_cannot_poison_a_real_requests_processed_id() {
        let dir = crate::test_support::TestStateDir::new();
        let server = crate::test_support::IndexerServer::usage(&[false]);
        let keys = nostr_sdk::Keys::generate();
        let sender = nostr_sdk::Keys::generate();
        let mut responder = fixture(&dir, &server, &keys, true).await;
        responder.min_request_pow = 8;
        let valid = crate::compose_nip04_direct_msg_event_with_pow(
            &sender,
            keys.public_key(),
            "AddrReq",
            None,
            8,
        )
        .unwrap();
        let mut forged =
            crate::compose_nip04_direct_msg_event(&sender, keys.public_key(), "untrusted", None)
                .unwrap();
        forged.id = valid.id;
        assert!(responder.ingest_event(forged).await.unwrap().is_none());
        assert!(!responder.cache.lock().await.has_processed_event(valid.id));
        responder.ingest_event(valid.clone()).await.unwrap();
        assert!(responder.process_next_request().await.is_err());
        assert!(responder.cache.lock().await.reply(valid.id).is_some());
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn concurrent_duplicates_reserve_once_and_do_not_recheck_indexer() {
        let dir = crate::test_support::TestStateDir::new();
        let server = crate::test_support::IndexerServer::usage(&[false]);
        let keys = nostr_sdk::Keys::generate();
        let responder = fixture(&dir, &server, &keys, true).await;
        let event = crate::compose_nip17_private_msg_event(
            &nostr_sdk::Keys::generate(),
            keys.public_key(),
            "AddrReq",
            None,
        )
        .await
        .unwrap();
        let message = crate::parse_incoming_direct_message(&keys, &event)
            .await
            .unwrap()
            .unwrap();
        let make = || {
            super::build_response_reply(
                &message,
                AsunRequest::AddrReq,
                &responder.wallet_service,
                &responder.recovery_service,
            )
        };
        let (a, b) = tokio::join!(make(), make());
        assert_eq!(a.unwrap(), b.unwrap());
        assert_eq!(responder.cache.lock().await.recovery_messages().len(), 1);
        assert_eq!(server.requests().len(), 1);
    }
}
