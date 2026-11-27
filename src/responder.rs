use std::sync::Arc;

use tokio::sync::Mutex;

use crate::cache::CacheStore;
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
        }
    }

    pub async fn handle_notification(
        &self,
        notification: nostr_sdk::RelayPoolNotification,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        if let nostr_sdk::RelayPoolNotification::Event { event, .. } = notification {
            self.handle_event(event).await;
        }

        Ok(false)
    }

    async fn handle_event(&self, event: Box<nostr_sdk::Event>) {
        if !is_supported_direct_message_kind(event.kind) {
            return;
        }

        if self.cache.lock().await.has_processed_event(event.id) {
            tracing::debug!(event_id = %event.id, "skipping cached inbound event");
            return;
        }

        if let Err(error) = validate_request_pow(&event, self.min_request_pow) {
            tracing::debug!(
                ?error,
                event_id = %event.id,
                min_request_pow = self.min_request_pow,
                "rejecting request that does not satisfy configured NIP-13 proof of work"
            );
            self.mark_processed_event(event.id).await;
            return;
        }

        match parse_incoming_direct_message(&self.nostr_keys, &event).await {
            Ok(Some(message)) => self.handle_direct_message(&event, message).await,
            Ok(None) => self.mark_processed_event(event.id).await,
            Err(error) => {
                tracing::error!(?error, "impossible to decode direct message");
                self.mark_processed_event(event.id).await;
            }
        }
    }

    async fn handle_direct_message(&self, event: &nostr_sdk::Event, message: ParsedDirectMessage) {
        let request = classify_request(&message.content, &self.req_pass);
        if request != AsunRequest::Invalid {
            self.response_jitter.sleep_for_event(&event.id).await;
        }

        match build_response_content(
            &message.sender,
            request,
            &self.wallet_service,
            &self.recovery_service,
        )
        .await
        {
            Ok(Some(content)) => {
                match send_direct_msg(
                    &self.response_client,
                    &self.nostr_keys,
                    message.sender,
                    content,
                    Some(message.envelope_id),
                    message.protocol,
                )
                .await
                {
                    Ok(sent) => {
                        tracing::info!(protocol = sent.protocol.as_str(), "sent address response");
                        self.mark_processed_event(event.id).await;
                    }
                    Err(error) => tracing::error!(?error, "failed to send direct message"),
                }
            }
            Ok(None) => self.mark_processed_event(event.id).await,
            Err(error) => tracing::error!(?error, "failed to handle message"),
        }
    }

    async fn mark_processed_event(&self, event_id: nostr_sdk::EventId) {
        self.cache.lock().await.mark_processed_event(event_id);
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

pub async fn build_response_content(
    requester_pubkey: &nostr_sdk::PublicKey,
    request: AsunRequest,
    wallet_service: &Arc<Mutex<WalletService>>,
    recovery_service: &Arc<Mutex<RecoveryService>>,
) -> AppResult<Option<String>> {
    match request {
        AsunRequest::AddrReq => {
            let existing_address = {
                let recovery = recovery_service.lock().await;
                recovery.get_last_shared_address(requester_pubkey)
            };

            if let Some(address) = existing_address {
                let is_unused = wallet_service
                    .lock()
                    .await
                    .is_address_unused(&address)
                    .await?;
                if is_unused {
                    return Ok(Some(format!("AddrRes:\n{address}")));
                }
            }

            let new_address = {
                let mut wallet = wallet_service.lock().await;
                wallet.get_new_address()?
            };
            let address = new_address.to_string();

            recovery_service
                .lock()
                .await
                .backup_shared_address(requester_pubkey, address.clone(), new_address.index)
                .await?;

            Ok(Some(format!("AddrRes:\n{address}")))
        }
        AsunRequest::XpubReq | AsunRequest::DescReq => Ok(Some(String::from("is not supported"))),
        AsunRequest::Invalid => Ok(None),
    }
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
}
