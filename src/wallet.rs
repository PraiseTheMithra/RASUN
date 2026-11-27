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
use tracing::{debug, info, warn};

use crate::cache::CacheStore;
use crate::indexer::AddressIndexerConfig;
use crate::{AppResult, args::AddressNetwork};

pub struct WalletService {
    wallet: Wallet<MemoryDatabase>,
    http_client: reqwest::Client,
    cache: Arc<Mutex<CacheStore>>,
    indexer: AddressIndexerConfig,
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
        if let Some(index) = last_shared_address_index {
            wallet.get_address(bdk::wallet::AddressIndex::Reset(index))?;
        }

        Ok(Self {
            wallet,
            http_client: build_indexer_http_client(proxy)?,
            cache,
            indexer,
        })
    }

    pub async fn is_address_unused(&self, address: &str) -> AppResult<bool> {
        if let Some(unused) = self.cache.lock().await.cached_address_usage(address) {
            debug!(address, unused, "using cached address usage status");
            return Ok(unused);
        }

        let unused = self
            .indexer
            .is_address_unused(&self.http_client, address)
            .await?;
        self.cache
            .lock()
            .await
            .cache_address_usage(address.to_owned(), unused);
        Ok(unused)
    }

    pub fn get_new_address(&mut self) -> AppResult<AddressInfo> {
        Ok(self.wallet.get_address(bdk::wallet::AddressIndex::New)?)
    }

    pub async fn is_wallet_used_outside(
        &mut self,
        last_shared_address_index: Option<u32>,
    ) -> AppResult<bool> {
        let mut peek_index = match last_shared_address_index {
            Some(index) => index
                .checked_add(1)
                .ok_or_else(|| std::io::Error::other("last shared address index overflow"))?,
            None => 0,
        };
        let mut wallet_used_outside = false;

        loop {
            let next_address = self
                .wallet
                .get_address(bdk::wallet::AddressIndex::Peek(peek_index))?;
            let next_address_string = next_address.to_string();

            if self.is_address_unused(&next_address_string).await? {
                info!("next shareable address: {}", next_address_string);
                if let Some(last_used_index) = peek_index.checked_sub(1) {
                    self.wallet
                        .get_address(bdk::wallet::AddressIndex::Reset(last_used_index))?;
                }
                return Ok(wallet_used_outside);
            }

            warn!(
                "address already used outside RASUN: {}",
                next_address_string
            );
            wallet_used_outside = true;
            peek_index = peek_index
                .checked_add(1)
                .ok_or_else(|| std::io::Error::other("address index overflow"))?;
        }
    }
}

fn build_indexer_http_client(proxy: Option<SocketAddr>) -> AppResult<reqwest::Client> {
    let mut builder = reqwest::Client::builder();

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
    use crate::args::AddressNetwork;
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
        let cache = Arc::new(Mutex::new(CacheStore::load(CacheSettings {
            dir: dir.path().to_path_buf(),
            address_cache_ttl: Duration::from_secs(60),
            processed_event_cache_ttl: Duration::from_secs(60),
            processed_event_cache_limit: 16,
        })));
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
    async fn outside_usage_scan_preserves_fresh_index_zero_when_unused() {
        let (_dir, cache, mut wallet) = test_wallet(None, "rasun-wallet-scan-unused").await;
        let first_address = wallet
            .wallet
            .get_address(bdk::wallet::AddressIndex::Peek(0))
            .unwrap()
            .to_string();
        cache.lock().await.cache_address_usage(first_address, true);

        assert!(!wallet.is_wallet_used_outside(None).await.unwrap());
        assert_eq!(wallet.get_new_address().unwrap().index, 0);
    }

    #[tokio::test]
    async fn outside_usage_scan_advances_fresh_wallet_past_used_index_zero() {
        let (_dir, cache, mut wallet) = test_wallet(None, "rasun-wallet-scan-used").await;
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
        cache.cache_address_usage(first_address, false);
        cache.cache_address_usage(second_address, true);
        drop(cache);

        assert!(wallet.is_wallet_used_outside(None).await.unwrap());
        assert_eq!(wallet.get_new_address().unwrap().index, 1);
    }
}
