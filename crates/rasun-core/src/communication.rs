//! Shared communication helpers for RASUN.
//!
//! The service now speaks NIP-17 by default, which means private messages
//! are represented as `PrivateDirectMessage` rumors wrapped in NIP-59
//! gift wraps. For compatibility and demos we still support legacy NIP-04
//! encrypted direct messages. This module centralizes both protocols so
//! the application can parse, compose, and send them consistently.

use crate::AppResult;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum CommunicationProtocol {
    Nip17,
    Nip04,
}

impl CommunicationProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nip17 => "nip17",
            Self::Nip04 => "nip04",
        }
    }
}

impl std::fmt::Display for CommunicationProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedDirectMessage {
    pub protocol: CommunicationProtocol,
    pub sender: nostr_sdk::PublicKey,
    pub content: String,
    pub envelope_id: nostr_sdk::EventId,
    pub message_id: nostr_sdk::EventId,
    pub reply_to: Option<nostr_sdk::EventId>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SentDirectMessage {
    pub protocol: CommunicationProtocol,
    pub event_id: nostr_sdk::EventId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestPowError {
    MissingNonceTag,
    AdvertisedDifficultyTooLow { advertised: u8, required: u8 },
    HashTooWeak { advertised: u8 },
}

impl std::fmt::Display for RequestPowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingNonceTag => f.write_str("request is missing the NIP-13 nonce tag"),
            Self::AdvertisedDifficultyTooLow {
                advertised,
                required,
            } => write!(
                f,
                "request advertises NIP-13 difficulty {advertised}, below required difficulty {required}"
            ),
            Self::HashTooWeak { advertised } => write!(
                f,
                "request nonce tag advertises difficulty {advertised}, but the event id does not satisfy it"
            ),
        }
    }
}

impl std::error::Error for RequestPowError {}

pub async fn compose_nip17_private_msg_event<S>(
    sender_keys: &nostr_sdk::Keys,
    receiver: nostr_sdk::PublicKey,
    message: S,
    reply_to: Option<nostr_sdk::EventId>,
) -> AppResult<nostr_sdk::Event>
where
    S: Into<String>,
{
    compose_nip17_private_msg_event_with_pow(sender_keys, receiver, message, reply_to, 0).await
}

pub async fn compose_nip17_private_msg_event_with_pow<S>(
    sender_keys: &nostr_sdk::Keys,
    receiver: nostr_sdk::PublicKey,
    message: S,
    reply_to: Option<nostr_sdk::EventId>,
    pow_difficulty: u8,
) -> AppResult<nostr_sdk::Event>
where
    S: Into<String>,
{
    let rumor = nostr_sdk::EventBuilder::private_msg_rumor(receiver, message)
        .tags(reply_tags(reply_to))
        .build(sender_keys.public_key());
    let seal = nostr_sdk::EventBuilder::seal(sender_keys, &receiver, rumor)
        .await?
        .sign(sender_keys)
        .await?;

    let gift_wrap_keys = nostr_sdk::Keys::generate();
    let content = nostr_sdk::nips::nip44::encrypt(
        gift_wrap_keys.secret_key(),
        &receiver,
        serde_json::to_string(&seal)?,
        nostr_sdk::nips::nip44::Version::default(),
    )?;

    let mut builder = nostr_sdk::EventBuilder::new(nostr_sdk::Kind::GiftWrap, content)
        .tag(nostr_sdk::Tag::public_key(receiver))
        .custom_created_at(nostr_sdk::Timestamp::tweaked(
            nostr_sdk::nips::nip59::RANGE_RANDOM_TIMESTAMP_TWEAK,
        ));
    if pow_difficulty > 0 {
        builder = builder.pow(pow_difficulty);
    }

    Ok(builder.sign_with_keys(&gift_wrap_keys)?)
}

pub fn compose_nip04_direct_msg_event<S>(
    sender_keys: &nostr_sdk::Keys,
    receiver: nostr_sdk::PublicKey,
    message: S,
    reply_to: Option<nostr_sdk::EventId>,
) -> AppResult<nostr_sdk::Event>
where
    S: Into<String>,
{
    compose_nip04_direct_msg_event_with_pow(sender_keys, receiver, message, reply_to, 0)
}

pub fn compose_nip04_direct_msg_event_with_pow<S>(
    sender_keys: &nostr_sdk::Keys,
    receiver: nostr_sdk::PublicKey,
    message: S,
    reply_to: Option<nostr_sdk::EventId>,
    pow_difficulty: u8,
) -> AppResult<nostr_sdk::Event>
where
    S: Into<String>,
{
    let message = message.into();
    let content = nostr_sdk::nips::nip04::encrypt(sender_keys.secret_key(), &receiver, &message)?;

    let mut builder =
        nostr_sdk::EventBuilder::new(nostr_sdk::Kind::EncryptedDirectMessage, content)
            .tag(nostr_sdk::Tag::public_key(receiver));
    if let Some(id) = reply_to {
        builder = builder.tag(nostr_sdk::Tag::event(id));
    }
    if pow_difficulty > 0 {
        builder = builder.pow(pow_difficulty);
    }

    Ok(builder.sign_with_keys(sender_keys)?)
}

pub async fn parse_incoming_direct_message(
    receiver_keys: &nostr_sdk::Keys,
    event: &nostr_sdk::Event,
) -> AppResult<Option<ParsedDirectMessage>> {
    if !matches!(
        event.kind,
        nostr_sdk::Kind::GiftWrap | nostr_sdk::Kind::EncryptedDirectMessage
    ) {
        return Ok(None);
    }
    event.verify()?;
    if !event
        .tags
        .public_keys()
        .any(|key| *key == receiver_keys.public_key())
    {
        return Ok(None);
    }
    match event.kind {
        nostr_sdk::Kind::GiftWrap => {
            // The SDK's extraction helper verifies the signature but does not
            // enforce the seal kind/tags. Enforce the full envelope here.
            let seal: nostr_sdk::Event = serde_json::from_str(&nostr_sdk::nips::nip44::decrypt(
                receiver_keys.secret_key(),
                &event.pubkey,
                &event.content,
            )?)?;
            seal.verify()?;
            if seal.kind != nostr_sdk::Kind::Seal || !seal.tags.is_empty() {
                return Err(std::io::Error::other("invalid private message seal").into());
            }
            let rumor: nostr_sdk::UnsignedEvent =
                serde_json::from_str(&nostr_sdk::nips::nip44::decrypt(
                    receiver_keys.secret_key(),
                    &seal.pubkey,
                    &seal.content,
                )?)?;
            if rumor.pubkey != seal.pubkey {
                return Err(std::io::Error::other("private message sender mismatch").into());
            }
            if rumor.kind != nostr_sdk::Kind::PrivateDirectMessage {
                return Ok(None);
            }
            rumor.verify_id()?;
            if !rumor
                .tags
                .public_keys()
                .any(|key| *key == receiver_keys.public_key())
            {
                return Ok(None);
            }
            let message_id = rumor
                .id
                .ok_or_else(|| std::io::Error::other("private message is missing its ID"))?;

            Ok(Some(ParsedDirectMessage {
                protocol: CommunicationProtocol::Nip17,
                sender: seal.pubkey,
                content: rumor.content,
                envelope_id: event.id,
                message_id,
                reply_to: first_reply_tag(&rumor.tags),
            }))
        }
        nostr_sdk::Kind::EncryptedDirectMessage => {
            let content = nostr_sdk::nips::nip04::decrypt(
                receiver_keys.secret_key(),
                &event.pubkey,
                &event.content,
            )?;
            Ok(Some(ParsedDirectMessage {
                protocol: CommunicationProtocol::Nip04,
                sender: event.pubkey,
                content,
                envelope_id: event.id,
                message_id: event.id,
                reply_to: first_reply_tag(&event.tags),
            }))
        }
        _ => Ok(None),
    }
}

pub async fn send_direct_msg<S>(
    client: &nostr_sdk::Client,
    sender_keys: &nostr_sdk::Keys,
    receiver: nostr_sdk::PublicKey,
    message: S,
    reply_to: Option<nostr_sdk::EventId>,
    preferred_protocol: CommunicationProtocol,
) -> AppResult<SentDirectMessage>
where
    S: Into<String>,
{
    let message = message.into();

    let publish = async {
        let event = if preferred_protocol == CommunicationProtocol::Nip17 {
            compose_nip17_private_msg_event(sender_keys, receiver, message, reply_to)
                .await
                .map_err(|_| std::io::Error::other("unable to compose private message"))?
        } else {
            compose_nip04_direct_msg_event(sender_keys, receiver, message, reply_to)
                .map_err(|_| std::io::Error::other("unable to compose private message"))?
        };
        let output = client
            .send_event(&event)
            .await
            .map_err(|_| std::io::Error::other("private message publication failed"))?;
        Ok::<_, std::io::Error>(output)
    };
    let output = tokio::time::timeout(std::time::Duration::from_secs(20), publish)
        .await
        .map_err(|_| std::io::Error::other("private message publication timed out"))??;
    require_relay_acceptance(output.success.len())?;
    Ok(SentDirectMessage {
        protocol: preferred_protocol,
        event_id: output.val,
    })
}

pub fn require_relay_acceptance(accepted: usize) -> AppResult<()> {
    if accepted == 0 {
        return Err(
            std::io::Error::other("no relay accepted the operation; it remains pending").into(),
        );
    }
    Ok(())
}

pub fn validate_request_pow(
    event: &nostr_sdk::Event,
    min_difficulty: u8,
) -> Result<(), RequestPowError> {
    if min_difficulty == 0 {
        return Ok(());
    }

    let advertised = advertised_pow_difficulty(event).ok_or(RequestPowError::MissingNonceTag)?;
    if advertised < min_difficulty {
        return Err(RequestPowError::AdvertisedDifficultyTooLow {
            advertised,
            required: min_difficulty,
        });
    }
    if !event.check_pow(advertised) {
        return Err(RequestPowError::HashTooWeak { advertised });
    }

    Ok(())
}

fn first_reply_tag(tags: &nostr_sdk::Tags) -> Option<nostr_sdk::EventId> {
    tags.event_ids().copied().next()
}

fn advertised_pow_difficulty(event: &nostr_sdk::Event) -> Option<u8> {
    event
        .tags
        .filter_standardized(nostr_sdk::TagKind::Nonce)
        .filter_map(|tag| match tag {
            nostr_sdk::TagStandard::POW { difficulty, .. } => Some(*difficulty),
            _ => None,
        })
        .max()
}

fn reply_tags(reply_to: Option<nostr_sdk::EventId>) -> Vec<nostr_sdk::Tag> {
    reply_to.into_iter().map(nostr_sdk::Tag::event).collect()
}

#[cfg(test)]
mod tests {
    use super::{
        CommunicationProtocol, RequestPowError, compose_nip04_direct_msg_event,
        compose_nip04_direct_msg_event_with_pow, compose_nip17_private_msg_event,
        compose_nip17_private_msg_event_with_pow, parse_incoming_direct_message,
        validate_request_pow,
    };

    #[tokio::test]
    async fn nip17_private_message_round_trips() {
        let sender = nostr_sdk::Keys::generate();
        let receiver = nostr_sdk::Keys::generate();

        let event =
            compose_nip17_private_msg_event(&sender, receiver.public_key(), "AddrReqsecret", None)
                .await
                .unwrap();
        let parsed = parse_incoming_direct_message(&receiver, &event)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(parsed.protocol, CommunicationProtocol::Nip17);
        assert_eq!(parsed.sender, sender.public_key());
        assert_eq!(parsed.content, "AddrReqsecret");
        assert_eq!(parsed.envelope_id, event.id);
    }

    #[tokio::test]
    async fn nip17_private_message_preserves_reply_tag() {
        let sender = nostr_sdk::Keys::generate();
        let receiver = nostr_sdk::Keys::generate();
        let reply_to = nostr_sdk::EventId::from_byte_array([9; 32]);

        let event = compose_nip17_private_msg_event(
            &sender,
            receiver.public_key(),
            "AddrRes:\nbc1qexample",
            Some(reply_to),
        )
        .await
        .unwrap();
        let parsed = parse_incoming_direct_message(&receiver, &event)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(parsed.reply_to, Some(reply_to));
    }

    #[tokio::test]
    async fn parser_still_supports_legacy_nip04_messages() {
        let sender = nostr_sdk::Keys::generate();
        let receiver = nostr_sdk::Keys::generate();

        let event =
            compose_nip04_direct_msg_event(&sender, receiver.public_key(), "legacy", None).unwrap();
        let parsed = parse_incoming_direct_message(&receiver, &event)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(parsed.protocol, CommunicationProtocol::Nip04);
        assert_eq!(parsed.sender, sender.public_key());
        assert_eq!(parsed.content, "legacy");
    }

    #[test]
    fn request_pow_is_optional_when_requirement_is_zero() {
        let sender = nostr_sdk::Keys::generate();
        let receiver = nostr_sdk::Keys::generate();
        let event =
            compose_nip04_direct_msg_event(&sender, receiver.public_key(), "hello", None).unwrap();

        assert_eq!(validate_request_pow(&event, 0), Ok(()));
    }

    #[test]
    fn request_pow_rejects_missing_nonce_tag() {
        let sender = nostr_sdk::Keys::generate();
        let receiver = nostr_sdk::Keys::generate();
        let event =
            compose_nip04_direct_msg_event(&sender, receiver.public_key(), "hello", None).unwrap();

        assert_eq!(
            validate_request_pow(&event, 8),
            Err(RequestPowError::MissingNonceTag)
        );
    }

    #[test]
    fn request_pow_rejects_insufficient_advertised_difficulty() {
        let sender = nostr_sdk::Keys::generate();
        let receiver = nostr_sdk::Keys::generate();
        let event = compose_nip04_direct_msg_event_with_pow(
            &sender,
            receiver.public_key(),
            "hello",
            None,
            8,
        )
        .unwrap();

        assert_eq!(
            validate_request_pow(&event, 10),
            Err(RequestPowError::AdvertisedDifficultyTooLow {
                advertised: 8,
                required: 10
            })
        );
    }

    #[test]
    fn request_pow_accepts_standard_nip04_request() {
        let sender = nostr_sdk::Keys::generate();
        let receiver = nostr_sdk::Keys::generate();
        let event = compose_nip04_direct_msg_event_with_pow(
            &sender,
            receiver.public_key(),
            "hello",
            None,
            8,
        )
        .unwrap();

        assert_eq!(validate_request_pow(&event, 8), Ok(()));
    }

    #[tokio::test]
    async fn request_pow_accepts_standard_nip17_request() {
        let sender = nostr_sdk::Keys::generate();
        let receiver = nostr_sdk::Keys::generate();
        let event = compose_nip17_private_msg_event_with_pow(
            &sender,
            receiver.public_key(),
            "AddrReqsecret",
            None,
            8,
        )
        .await
        .unwrap();

        assert_eq!(validate_request_pow(&event, 8), Ok(()));

        let parsed = parse_incoming_direct_message(&receiver, &event)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(parsed.protocol, CommunicationProtocol::Nip17);
        assert_eq!(parsed.content, "AddrReqsecret");
    }

    #[tokio::test]
    async fn malformed_encrypted_messages_return_errors_without_panicking() {
        let sender = nostr_sdk::Keys::generate();
        let receiver = nostr_sdk::Keys::generate();
        let mut oversized = "A".repeat(100_000);
        oversized.replace_range(..4, "AgAA");
        for (kind, content) in [
            (
                nostr_sdk::Kind::EncryptedDirectMessage,
                "AAAAAAAAAAAAAAAAAAAAAA==?iv=AA==".to_owned(),
            ),
            (nostr_sdk::Kind::GiftWrap, oversized),
        ] {
            let event = nostr_sdk::EventBuilder::new(kind, content)
                .tag(nostr_sdk::Tag::public_key(receiver.public_key()))
                .sign_with_keys(&sender)
                .unwrap();
            assert!(
                parse_incoming_direct_message(&receiver, &event)
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn sends_fail_when_no_relay_accepts_in_both_protocols() {
        let keys = nostr_sdk::Keys::generate();
        let client = crate::build_nostr_client(keys.clone(), None);
        client.add_relay("ws://127.0.0.1:1").await.unwrap();
        // Deliberately leave this client disconnected; no network publication occurs.
        for protocol in [CommunicationProtocol::Nip17, CommunicationProtocol::Nip04] {
            assert!(
                super::send_direct_msg(
                    &client,
                    &keys,
                    keys.public_key(),
                    "AddrReq",
                    None,
                    protocol
                )
                .await
                .is_err()
            );
        }
        assert!(super::require_relay_acceptance(0).is_err());
        assert!(super::require_relay_acceptance(1).is_ok());
    }

    #[tokio::test]
    async fn both_protocols_publish_using_the_explicit_sender_despite_another_client_signer() {
        use crate::test_support::{RecoveryRelay, RelayHistoryMode};
        let relay = RecoveryRelay::new(vec![], RelayHistoryMode::Complete);
        let sender = nostr_sdk::Keys::generate();
        let recipient = nostr_sdk::Keys::generate();
        let client = crate::build_nostr_client(nostr_sdk::Keys::generate(), None);
        client.add_relay(relay.url.clone()).await.unwrap();
        client
            .relay(relay.url.clone())
            .await
            .unwrap()
            .try_connect(std::time::Duration::from_secs(2))
            .await
            .unwrap();
        let parent = nostr_sdk::EventId::from_byte_array([53; 32]);
        for protocol in [CommunicationProtocol::Nip17, CommunicationProtocol::Nip04] {
            let sent = super::send_direct_msg(
                &client,
                &sender,
                recipient.public_key(),
                "AddrRes:\nexample",
                Some(parent),
                protocol,
            )
            .await
            .unwrap();
            let events = relay.published_events();
            let event = events
                .iter()
                .find(|event| event.id == sent.event_id)
                .unwrap();
            let message = parse_incoming_direct_message(&recipient, event)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(message.sender, sender.public_key());
            assert_eq!(message.protocol, protocol);
            assert_eq!(message.reply_to, Some(parent));
            assert_eq!(message.content, "AddrRes:\nexample");
        }
        client.disconnect().await;
    }

    #[tokio::test]
    async fn forged_signature_is_rejected() {
        let sender = nostr_sdk::Keys::generate();
        let receiver = nostr_sdk::Keys::generate();
        let mut event =
            compose_nip04_direct_msg_event(&sender, receiver.public_key(), "AddrReq", None)
                .unwrap();
        event.content.push('x');
        assert!(
            parse_incoming_direct_message(&receiver, &event)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn nip17_rejects_signed_events_that_are_not_valid_seals() {
        let sender = nostr_sdk::Keys::generate();
        let receiver = nostr_sdk::Keys::generate();
        for (kind, tags) in [
            (nostr_sdk::Kind::TextNote, vec![]),
            (
                nostr_sdk::Kind::Seal,
                vec![nostr_sdk::Tag::public_key(receiver.public_key())],
            ),
        ] {
            let rumor =
                nostr_sdk::EventBuilder::private_msg_rumor(receiver.public_key(), "AddrReq")
                    .build(sender.public_key());
            let encrypted_rumor = nostr_sdk::nips::nip44::encrypt(
                sender.secret_key(),
                &receiver.public_key(),
                serde_json::to_string(&rumor).unwrap(),
                nostr_sdk::nips::nip44::Version::default(),
            )
            .unwrap();
            let seal = nostr_sdk::EventBuilder::new(kind, encrypted_rumor)
                .tags(tags)
                .sign_with_keys(&sender)
                .unwrap();
            let wrapper = nostr_sdk::Keys::generate();
            let encrypted_seal = nostr_sdk::nips::nip44::encrypt(
                wrapper.secret_key(),
                &receiver.public_key(),
                serde_json::to_string(&seal).unwrap(),
                nostr_sdk::nips::nip44::Version::default(),
            )
            .unwrap();
            let event = nostr_sdk::EventBuilder::new(nostr_sdk::Kind::GiftWrap, encrypted_seal)
                .tag(nostr_sdk::Tag::public_key(receiver.public_key()))
                .sign_with_keys(&wrapper)
                .unwrap();
            assert!(
                parse_incoming_direct_message(&receiver, &event)
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn rewrapped_nip17_request_keeps_logical_id_and_reply_parent() {
        let sender = nostr_sdk::Keys::generate();
        let receiver = nostr_sdk::Keys::generate();
        let original =
            compose_nip17_private_msg_event(&sender, receiver.public_key(), "AddrReq", None)
                .await
                .unwrap();
        let seal = nostr_sdk::nips::nip44::decrypt(
            receiver.secret_key(),
            &original.pubkey,
            &original.content,
        )
        .unwrap();
        let wrapper = nostr_sdk::Keys::generate();
        let encrypted = nostr_sdk::nips::nip44::encrypt(
            wrapper.secret_key(),
            &receiver.public_key(),
            seal,
            nostr_sdk::nips::nip44::Version::default(),
        )
        .unwrap();
        let rewrapped = nostr_sdk::EventBuilder::new(nostr_sdk::Kind::GiftWrap, encrypted)
            .tag(nostr_sdk::Tag::public_key(receiver.public_key()))
            .sign_with_keys(&wrapper)
            .unwrap();
        let a = parse_incoming_direct_message(&receiver, &original)
            .await
            .unwrap()
            .unwrap();
        let b = parse_incoming_direct_message(&receiver, &rewrapped)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(a.envelope_id, b.envelope_id);
        assert_eq!(a.message_id, b.message_id);
        let reply = compose_nip17_private_msg_event(
            &receiver,
            sender.public_key(),
            "AddrRes",
            Some(b.message_id),
        )
        .await
        .unwrap();
        let reply = parse_incoming_direct_message(&sender, &reply)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.reply_to, Some(a.message_id));
        assert_ne!(reply.reply_to, Some(a.envelope_id));
    }
}
