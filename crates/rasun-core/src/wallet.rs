use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;

use bdk::database::MemoryDatabase;
use bdk::keys::IntoDescriptorKey;
use bdk::miniscript;
use bdk::{Wallet, wallet::AddressInfo};
use bdk::{
    bitcoin::bip32::{self, ExtendedPubKey},
    descriptor,
    keys::DescriptorKey,
};
use tokio::sync::Mutex;
use tracing::debug;

use crate::cache::CacheStore;
use crate::indexer::AddressIndexerConfig;
use crate::{AddressNetwork, AppResult};

const MAX_CHILD_INDEX: u32 = (1 << 31) - 1;
const MAX_ADDRESS_SCAN: usize = 1_000;

#[derive(Clone)]
pub struct WalletIdentity {
    id: String,
    xpub: ExtendedPubKey,
    path: bip32::DerivationPath,
    network: AddressNetwork,
}

impl WalletIdentity {
    pub fn new(
        xpub: &str,
        path: &str,
        network: AddressNetwork,
        service_key: nostr_sdk::PublicKey,
    ) -> AppResult<Self> {
        use bdk::bitcoin::hashes::{Hash, sha256};
        let xpub = ExtendedPubKey::from_str(xpub)?;
        let path = bip32::DerivationPath::from_str(path)?;
        let expected = if network == AddressNetwork::Bitcoin {
            bdk::bitcoin::Network::Bitcoin
        } else {
            bdk::bitcoin::Network::Testnet
        };
        if xpub.network != expected {
            return Err(std::io::Error::other(
                "extended public key does not match the selected network",
            )
            .into());
        }
        let id = sha256::Hash::hash(
            format!("rasun:wpkh:v1:{network}:{xpub}:{path}:{service_key}").as_bytes(),
        )
        .to_string();
        let identity = Self {
            id,
            xpub,
            path,
            network,
        };
        identity.address(0)?;
        Ok(identity)
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn address(&self, index: u32) -> AppResult<bdk::bitcoin::Address> {
        if index > MAX_CHILD_INDEX {
            return Err(std::io::Error::other("wallet child index exhausted").into());
        }
        let path = self
            .path
            .extend([bip32::ChildNumber::from_normal_idx(index)?]);
        let child = self
            .xpub
            .derive_pub(&bdk::bitcoin::secp256k1::Secp256k1::new(), &path)?;
        Ok(bdk::bitcoin::Address::p2wpkh(
            &bdk::bitcoin::PublicKey::new(child.public_key),
            bitcoin_network(self.network),
        )?)
    }

    pub fn validate_record(
        &self,
        record: &crate::recovery::RecoveryMessage,
        allow_legacy: bool,
    ) -> AppResult<()> {
        if record.msg_type != "AddrRes"
            || record.wallet_id.as_deref().is_some_and(|id| id != self.id)
            || (record.wallet_id.is_none() && !allow_legacy)
        {
            return Err(std::io::Error::other(
                "recovery record has an unsupported type or wallet identity",
            )
            .into());
        }
        nostr_sdk::PublicKey::parse(&record.receiver_pubkey)?;
        if self.address(record.index)?.to_string() != record.content_given {
            return Err(std::io::Error::other(
                "recovery address does not match the configured wallet and index",
            )
            .into());
        }
        Ok(())
    }

    pub fn normalize_record(
        &self,
        record: &mut crate::recovery::RecoveryMessage,
        allow_legacy: bool,
    ) -> AppResult<()> {
        self.validate_record(record, allow_legacy)?;
        record.receiver_pubkey = nostr_sdk::PublicKey::parse(&record.receiver_pubkey)?.to_hex();
        record.wallet_id = Some(self.id().to_owned());
        Ok(())
    }
}

pub struct WalletService {
    wallet: Wallet<MemoryDatabase>,
    http_client: reqwest::Client,
    cache: Arc<Mutex<CacheStore>>,
    indexer: AddressIndexerConfig,
    next_index: u32,
}

impl WalletService {
    pub async fn new(
        xpub_string: String,
        derivation_path_string: String,
        last_shared_address_index: Option<u32>,
        network: AddressNetwork,
        proxy: Option<SocketAddr>,
        indexer: AddressIndexerConfig,
        cache: Arc<Mutex<CacheStore>>,
    ) -> AppResult<Self> {
        let xpub = ExtendedPubKey::from_str(xpub_string.as_str())?;
        let derivation_path = bip32::DerivationPath::from_str(derivation_path_string.as_str())?;
        let descriptor_key: DescriptorKey<bdk::descriptor::Segwitv0> =
            (xpub, derivation_path).into_descriptor_key()?;
        let descriptor = descriptor!(wpkh(descriptor_key))?;
        let db = MemoryDatabase::new();
        let wallet = Wallet::new(descriptor, None, bitcoin_network(network), db)?;
        let next_index = last_shared_address_index.map_or(Ok(0), |index| {
            index
                .checked_add(1)
                .ok_or_else(|| std::io::Error::other("wallet child index exhausted"))
        })?;
        // MAX_CHILD_INDEX + 1 is a valid exhausted cursor: existing reservations
        // and pending replies must remain usable after the final child is issued.
        if next_index > MAX_CHILD_INDEX + 1 {
            return Err(std::io::Error::other("wallet child index exhausted").into());
        }

        Ok(Self {
            wallet,
            http_client: build_indexer_http_client(proxy)?,
            cache,
            indexer,
            next_index,
        })
    }

    pub async fn is_address_unused(&self, address: &str) -> AppResult<bool> {
        self.cache.lock().await.ensure_healthy()?;
        if self.cache.lock().await.cached_address_usage(address) == Some(false) {
            debug!("address was previously observed as used");
            return Ok(false);
        }

        let unused = self
            .indexer
            .is_address_unused(&self.http_client, address)
            .await?;
        let mut cache = self.cache.lock().await;
        cache.cache_address_usage(address.to_owned(), unused)?;
        // A parallel observation of use takes precedence over this response.
        Ok(unused && cache.cached_address_usage(address) != Some(false))
    }

    pub fn get_new_address(&mut self) -> AppResult<AddressInfo> {
        if self.next_index > MAX_CHILD_INDEX {
            return Err(std::io::Error::other("wallet child index exhausted").into());
        }
        let address = self
            .wallet
            .get_address(bdk::wallet::AddressIndex::Peek(self.next_index))?;
        self.next_index += 1;
        Ok(address)
    }

    pub async fn get_new_unused_address(&mut self) -> AppResult<AddressInfo> {
        for _ in 0..MAX_ADDRESS_SCAN {
            let address = self.get_new_address()?;
            match self.is_address_unused(&address.to_string()).await {
                Ok(true) => return Ok(address),
                Ok(false) => (),
                Err(error) => {
                    // A failed observation did not reserve or disqualify this candidate.
                    self.next_index = address.index;
                    return Err(error);
                }
            }
        }
        Err(
            std::io::Error::other("address scan limit reached; check the dedicated wallet branch")
                .into(),
        )
    }
}

pub(crate) fn build_indexer_http_client(proxy: Option<SocketAddr>) -> AppResult<reqwest::Client> {
    crate::init_crypto_provider();
    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5))
        .read_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none());

    if let Some(proxy) = proxy {
        builder = builder.proxy(reqwest::Proxy::all(format!("socks5h://{proxy}"))?);
    }

    Ok(builder.build()?)
}

fn bitcoin_network(network: AddressNetwork) -> bdk::bitcoin::Network {
    match network {
        AddressNetwork::Bitcoin => bdk::bitcoin::Network::Bitcoin,
        AddressNetwork::Signet => bdk::bitcoin::Network::Signet,
    }
}

#[cfg(test)]
mod tests {
    use super::{WalletService, build_indexer_http_client};
    use crate::AddressNetwork;
    use crate::cache::{CacheSettings, CacheStore};
    use crate::indexer::{AddressIndexerConfig, AddressIndexerKind};
    use std::fs;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::path::{Path, PathBuf};
    use std::process;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tokio::sync::Mutex;

    const TEST_XPUB: &str = "tpubDC6zXTLA5Y96rECsqNbU3JPYVCbn8kSUoh3vqHX1sKRfKP5SgMHN6Cy5txJhDEFsuKUnTQ745sye3PTdSWrSMhoJFwzfq5zGWwSZK5912aK";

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

    async fn test_wallet(
        last_shared_address_index: Option<u32>,
        prefix: &str,
    ) -> (TestCacheDir, Arc<Mutex<CacheStore>>, WalletService) {
        let dir = TestCacheDir::new(prefix);
        let cache = Arc::new(Mutex::new(
            CacheStore::load(CacheSettings {
                dir: dir.path().to_path_buf(),
                address_cache_ttl: Duration::from_secs(60),
                processed_event_cache_ttl: Duration::from_secs(60),
                processed_event_cache_limit: 16,
            })
            .unwrap(),
        ));
        let indexer = AddressIndexerConfig::new(
            AddressNetwork::Signet,
            AddressIndexerKind::EsploraAddress,
            None,
        );
        let wallet = WalletService::new(
            TEST_XPUB.to_string(),
            "m/0".to_string(),
            last_shared_address_index,
            AddressNetwork::Signet,
            None,
            indexer,
            Arc::clone(&cache),
        )
        .await
        .unwrap();

        (dir, cache, wallet)
    }

    #[test]
    fn can_build_indexer_client_without_proxy() {
        build_indexer_http_client(None).unwrap();
    }

    #[test]
    fn can_build_indexer_client_with_socks_proxy() {
        let proxy = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9050);
        build_indexer_http_client(Some(proxy)).unwrap();
    }

    #[tokio::test]
    async fn fresh_wallet_starts_at_child_index_zero() {
        let (_dir, _cache, mut wallet) = test_wallet(None, "rasun-wallet-fresh").await;

        let address = wallet.get_new_address().unwrap();

        assert_eq!(address.index, 0);
    }

    #[tokio::test]
    async fn recovered_wallet_resumes_after_last_shared_child_index() {
        let (_dir, _cache, mut wallet) = test_wallet(Some(7), "rasun-wallet-recovered").await;

        let address = wallet.get_new_address().unwrap();

        assert_eq!(address.index, 8);
    }

    #[tokio::test]
    async fn exhausted_wallet_can_restart_but_cannot_allocate_another_child() {
        let (_dir, _cache, mut wallet) =
            test_wallet(Some(super::MAX_CHILD_INDEX), "rasun-wallet-exhausted").await;
        assert!(wallet.get_new_unused_address().await.is_err());
        assert!(wallet.get_new_address().is_err());
    }

    #[tokio::test]
    async fn externally_used_final_child_exhausts_fresh_allocation() {
        let (_dir, cache, mut wallet) = test_wallet(
            Some(super::MAX_CHILD_INDEX - 1),
            "rasun-wallet-final-child-used",
        )
        .await;
        let final_address = wallet
            .wallet
            .get_address(bdk::wallet::AddressIndex::Peek(super::MAX_CHILD_INDEX))
            .unwrap()
            .to_string();
        cache
            .lock()
            .await
            .cache_address_usage(final_address, false)
            .unwrap();
        assert!(wallet.get_new_unused_address().await.is_err());
        assert!(wallet.get_new_address().is_err());
    }

    #[tokio::test]
    async fn fresh_allocation_returns_unused_index_zero() {
        let (_dir, cache, mut wallet) = test_wallet(None, "rasun-wallet-scan-unused").await;
        let server = crate::test_support::IndexerServer::usage(&[false]);
        wallet.indexer = AddressIndexerConfig::new(
            AddressNetwork::Signet,
            AddressIndexerKind::EsploraAddress,
            Some(&server.base_url),
        );
        let first_address = wallet
            .wallet
            .get_address(bdk::wallet::AddressIndex::Peek(0))
            .unwrap()
            .to_string();
        cache
            .lock()
            .await
            .cache_address_usage(first_address, true)
            .unwrap();

        assert_eq!(wallet.get_new_unused_address().await.unwrap().index, 0);
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn fresh_allocation_skips_known_used_index_zero() {
        let (_dir, cache, mut wallet) = test_wallet(None, "rasun-wallet-scan-used").await;
        let server = crate::test_support::IndexerServer::usage(&[false]);
        wallet.indexer = AddressIndexerConfig::new(
            AddressNetwork::Signet,
            AddressIndexerKind::EsploraAddress,
            Some(&server.base_url),
        );
        let first_address = wallet
            .wallet
            .get_address(bdk::wallet::AddressIndex::Peek(0))
            .unwrap()
            .to_string();
        let second_address = wallet
            .wallet
            .get_address(bdk::wallet::AddressIndex::Peek(1))
            .unwrap()
            .to_string();
        let mut cache = cache.lock().await;
        cache.cache_address_usage(first_address, false).unwrap();
        cache.cache_address_usage(second_address, true).unwrap();
        drop(cache);

        assert_eq!(wallet.get_new_unused_address().await.unwrap().index, 1);
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn every_new_candidate_is_checked_even_after_an_unused_gap() {
        let (_dir, _cache, mut wallet) = test_wallet(None, "rasun-wallet-gaps").await;
        let server = crate::test_support::IndexerServer::usage(&[false, true, false]);
        wallet.indexer = AddressIndexerConfig::new(
            AddressNetwork::Signet,
            AddressIndexerKind::EsploraAddress,
            Some(&server.base_url),
        );
        assert_eq!(wallet.get_new_unused_address().await.unwrap().index, 0);
        assert_eq!(wallet.get_new_unused_address().await.unwrap().index, 2);
        assert_eq!(server.requests().len(), 3);
    }

    #[tokio::test]
    async fn unused_cache_is_revalidated_and_used_observations_are_retained() {
        let (_dir, _cache, mut wallet) = test_wallet(None, "rasun-wallet-freshness").await;
        let server = crate::test_support::IndexerServer::usage(&[false, true]);
        wallet.indexer = AddressIndexerConfig::new(
            AddressNetwork::Signet,
            AddressIndexerKind::EsploraAddress,
            Some(&server.base_url),
        );
        let address = wallet.get_new_address().unwrap().to_string();
        assert!(wallet.is_address_unused(&address).await.unwrap());
        assert!(!wallet.is_address_unused(&address).await.unwrap());
        assert!(!wallet.is_address_unused(&address).await.unwrap());
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn indexer_failure_cannot_authorize_a_candidate() {
        let (_dir, _cache, mut wallet) = test_wallet(None, "rasun-wallet-failure").await;
        let server = crate::test_support::IndexerServer::new(vec![(503, "private error".into())]);
        wallet.indexer = AddressIndexerConfig::new(
            AddressNetwork::Signet,
            AddressIndexerKind::EsploraAddress,
            Some(&server.base_url),
        );
        assert!(wallet.get_new_unused_address().await.is_err());
    }

    #[tokio::test]
    async fn identity_derivation_matches_wallet_and_rejects_exhaustion() {
        let (_dir, _cache, mut wallet) = test_wallet(None, "rasun-wallet-identity").await;
        let identity = super::WalletIdentity::new(
            TEST_XPUB,
            "m/0",
            AddressNetwork::Signet,
            nostr_sdk::Keys::generate().public_key(),
        )
        .unwrap();
        for index in 0..3 {
            assert_eq!(
                identity.address(index).unwrap().to_string(),
                wallet.get_new_address().unwrap().to_string()
            );
        }
        assert!(identity.address(1 << 31).is_err());
        wallet.next_index = 1 << 31;
        assert!(wallet.get_new_address().is_err());
    }

    #[test]
    fn wallet_identity_and_addresses_match_independent_compatibility_vectors() {
        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test-vectors/compatibility-vectors.json"
        ))
        .unwrap();
        let keys =
            nostr_sdk::Keys::parse(vectors["demo_service_secret"].as_str().unwrap()).unwrap();
        assert_eq!(
            keys.public_key().to_hex(),
            vectors["service_pubkey"].as_str().unwrap()
        );
        let identity = super::WalletIdentity::new(
            vectors["xpub"].as_str().unwrap(),
            vectors["path"].as_str().unwrap(),
            AddressNetwork::Signet,
            keys.public_key(),
        )
        .unwrap();
        assert_eq!(identity.id(), vectors["wallet_id"].as_str().unwrap());
        for vector in vectors["addresses"].as_array().unwrap() {
            assert_eq!(
                identity
                    .address(vector["index"].as_u64().unwrap() as u32)
                    .unwrap()
                    .to_string(),
                vector["address"].as_str().unwrap()
            );
        }
    }

    #[tokio::test]
    async fn transient_lookup_failure_does_not_skip_an_unreserved_candidate() {
        let server = crate::test_support::IndexerServer::new(vec![
            (503, String::new()),
            (
                200,
                r#"{"chain_stats":{"tx_count":0},"mempool_stats":{"tx_count":0}}"#.into(),
            ),
        ]);
        let dir = crate::test_support::TestStateDir::new();
        let cache = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::cache::CacheStore::load(crate::cache::CacheSettings::new(
                dir.0.clone(),
                300,
                3600,
                100,
            ))
            .unwrap(),
        ));
        let mut wallet = super::WalletService::new(
            crate::test_support::TEST_XPUB.into(),
            "m/0".into(),
            None,
            crate::AddressNetwork::Signet,
            None,
            crate::AddressIndexerConfig::new(
                crate::AddressNetwork::Signet,
                crate::AddressIndexerKind::EsploraAddress,
                Some(&server.base_url),
            ),
            cache,
        )
        .await
        .unwrap();
        assert!(wallet.get_new_unused_address().await.is_err());
        assert_eq!(wallet.get_new_unused_address().await.unwrap().index, 0);
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].lines().next(), requests[1].lines().next());
    }
}
