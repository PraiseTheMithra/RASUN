//! Platform-independent configuration types and production/demo policy.

pub const DEMO_NOSTR_SECRET: &str =
    "ce7a8c7348a127b1e31493d0ea54e981c0a130cff5772ed2f54cf3c59a35a3a9";
pub const DEMO_XPUB: &str = "tpubDC6zXTLA5Y96rECsqNbU3JPYVCbn8kSUoh3vqHX1sKRfKP5SgMHN6Cy5txJhDEFsuKUnTQ745sye3PTdSWrSMhoJFwzfq5zGWwSZK5912aK";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AddressNetwork {
    Bitcoin,
    Signet,
}

impl AddressNetwork {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bitcoin => "bitcoin",
            Self::Signet => "signet",
        }
    }
}

impl std::fmt::Display for AddressNetwork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RunMode {
    #[default]
    Production,
    SignetDemo,
}

impl RunMode {
    pub fn validate_identity(
        self,
        network: AddressNetwork,
        xpub: &str,
        keys: &nostr_sdk::Keys,
    ) -> Result<(), ConfigurationError> {
        if self == Self::SignetDemo {
            if network != AddressNetwork::Signet {
                return Err(ConfigurationError::DemoNetwork);
            }
        } else {
            let demo = nostr_sdk::Keys::parse(DEMO_NOSTR_SECRET)
                .expect("the public Signet fixture is a valid secret");
            if xpub == DEMO_XPUB || keys.public_key() == demo.public_key() {
                return Err(ConfigurationError::DemoCredentials);
            }
        }
        Ok(())
    }
}

/// These messages are safe to show across language boundaries: they contain no
/// configuration values, credentials, requester identities or endpoint URLs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigurationError {
    InitializationConflict,
    ResponseDelays,
    MissingRelays,
    InvalidRelay,
    InvalidIndexer,
    InvalidWallet,
    DemoNetwork,
    DemoCredentials,
    EmptyStateDirectory,
}

impl std::fmt::Display for ConfigurationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InitializationConflict => "initialization and migration are mutually exclusive",
            Self::ResponseDelays => "response delays must satisfy 0 <= min <= max <= 60000 milliseconds",
            Self::MissingRelays => "at least one response and one recovery relay is required",
            Self::InvalidRelay => "invalid relay URL; check relay configuration",
            Self::InvalidIndexer => "invalid indexer base URL; use HTTP(S) without a query or fragment",
            Self::InvalidWallet => "invalid wallet configuration; check the xpub, relative derivation path and network",
            Self::DemoNetwork => "demo mode is restricted to Signet",
            Self::DemoCredentials => "test wallet and identity require --demo or explicit embedded demo mode; provide your own wallet and stable Nostr key for production",
            Self::EmptyStateDirectory => "provide a permanent state directory",
        })
    }
}

impl std::error::Error for ConfigurationError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_rejects_each_public_demo_credential() {
        let demo = nostr_sdk::Keys::parse(DEMO_NOSTR_SECRET).unwrap();
        assert_eq!(
            RunMode::Production.validate_identity(AddressNetwork::Signet, "another xpub", &demo),
            Err(ConfigurationError::DemoCredentials)
        );
        assert_eq!(
            RunMode::Production.validate_identity(
                AddressNetwork::Signet,
                DEMO_XPUB,
                &nostr_sdk::Keys::generate()
            ),
            Err(ConfigurationError::DemoCredentials)
        );
    }

    #[test]
    fn demo_requires_signet_in_every_host() {
        let keys = nostr_sdk::Keys::parse(DEMO_NOSTR_SECRET).unwrap();
        assert!(
            RunMode::SignetDemo
                .validate_identity(AddressNetwork::Signet, DEMO_XPUB, &keys)
                .is_ok()
        );
        assert_eq!(
            RunMode::SignetDemo.validate_identity(AddressNetwork::Bitcoin, DEMO_XPUB, &keys),
            Err(ConfigurationError::DemoNetwork)
        );
    }
}
