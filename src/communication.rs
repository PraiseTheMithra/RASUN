//! Shared communication helpers for RASUN.
//!
//! The service now speaks NIP-17 by default, which means private messages
//! are represented as `PrivateDirectMessage` rumors wrapped in NIP-59
//! gift wraps. For compatibility and demos we still support legacy NIP-04
//! encrypted direct messages. This module centralizes both protocols so
//! the application can parse, compose, and send them consistently.

use clap::ValueEnum;

use crate::AppResult;

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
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
    match event.kind {
        nostr_sdk::Kind::GiftWrap => {
            let unwrapped = nostr_sdk::nips::nip59::extract_rumor(receiver_keys, event).await?;
            if unwrapped.rumor.kind != nostr_sdk::Kind::PrivateDirectMessage {
                return Ok(None);
            }

            Ok(Some(ParsedDirectMessage {
                protocol: CommunicationProtocol::Nip17,
                sender: unwrapped.sender,
                content: unwrapped.rumor.content,
                envelope_id: event.id,
                reply_to: first_reply_tag(&unwrapped.rumor.tags),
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

    if preferred_protocol == CommunicationProtocol::Nip17 {
        match client
            .send_private_msg(receiver, message.clone(), reply_tags(reply_to))
            .await
        {
            Ok(output) => {
                return Ok(SentDirectMessage {
                    protocol: CommunicationProtocol::Nip17,
                    event_id: output.val,
                });
            }
            Err(error) => {
                tracing::warn!(
                    ?error,
                    "failed to send NIP-17 private message; falling back to NIP-04"
                );
            }
        }
    }

    let event = compose_nip04_direct_msg_event(sender_keys, receiver, message, reply_to)?;
    let output = client.send_event(&event).await?;
    Ok(SentDirectMessage {
        protocol: CommunicationProtocol::Nip04,
        event_id: output.val,
    })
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
}
