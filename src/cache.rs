//! Lightweight runtime and persistent cache support for RASUN.
//!
//! The service only has a few pieces of data that benefit from caching:
//! address-usage lookups, processed inbound event IDs, and recovery
//! messages already observed from relays. This module keeps those values
//! in memory for fast access and mirrors them to a small JSON file so the
//! process can restart without losing all context.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::recovery::RecoveryMessage;

const CACHE_FILE_NAME: &str = "state.json";
const CACHE_FORMAT_VERSION: u32 = 1;

pub const DEFAULT_ADDRESS_CACHE_TTL_SECS: u64 = 300;
pub const DEFAULT_PROCESSED_EVENT_CACHE_TTL_SECS: u64 = 60 * 60 * 24 * 7;
pub const DEFAULT_PROCESSED_EVENT_CACHE_LIMIT: usize = 2_048;

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct CacheSettings {
    pub dir: PathBuf,
    pub address_cache_ttl: Duration,
    pub processed_event_cache_ttl: Duration,
    pub processed_event_cache_limit: usize,
}

impl CacheSettings {
    pub fn new(
        dir: PathBuf,
        address_cache_ttl_secs: u64,
        processed_event_cache_ttl_secs: u64,
        processed_event_cache_limit: usize,
    ) -> Self {
        Self {
            dir,
            address_cache_ttl: Duration::from_secs(address_cache_ttl_secs),
            processed_event_cache_ttl: Duration::from_secs(processed_event_cache_ttl_secs),
            processed_event_cache_limit,
        }
    }
}

impl Default for CacheSettings {
    fn default() -> Self {
        Self::new(
            default_cache_dir(),
            DEFAULT_ADDRESS_CACHE_TTL_SECS,
            DEFAULT_PROCESSED_EVENT_CACHE_TTL_SECS,
            DEFAULT_PROCESSED_EVENT_CACHE_LIMIT,
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
struct CachedAddressUsage {
    unused: bool,
    checked_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
struct PersistentCacheState {
    format_version: u32,
    address_usage: BTreeMap<String, CachedAddressUsage>,
    processed_event_ids: BTreeMap<String, u64>,
    recovery_messages: Vec<RecoveryMessage>,
}

impl Default for PersistentCacheState {
    fn default() -> Self {
        Self {
            format_version: CACHE_FORMAT_VERSION,
            address_usage: BTreeMap::new(),
            processed_event_ids: BTreeMap::new(),
            recovery_messages: Vec::new(),
        }
    }
}

#[derive(Debug)]
pub struct CacheStore {
    settings: CacheSettings,
    state_file: Option<PathBuf>,
    state: PersistentCacheState,
}

impl CacheStore {
    pub fn load(settings: CacheSettings) -> Self {
        let state_file = ensure_cache_dir(&settings.dir).map(|dir| dir.join(CACHE_FILE_NAME));
        let mut state = state_file
            .as_deref()
            .and_then(load_state_file)
            .unwrap_or_default();
        state.format_version = CACHE_FORMAT_VERSION;

        let mut cache = Self {
            settings,
            state_file,
            state,
        };
        cache.prune_expired();
        cache.persist_best_effort();
        cache
    }

    pub fn cached_address_usage(&mut self, address: &str) -> Option<bool> {
        self.prune_address_usage();
        self.state
            .address_usage
            .get(address)
            .map(|entry| entry.unused)
    }

    pub fn cache_address_usage<S>(&mut self, address: S, unused: bool)
    where
        S: Into<String>,
    {
        if self.settings.address_cache_ttl.is_zero() {
            return;
        }

        self.state.address_usage.insert(
            address.into(),
            CachedAddressUsage {
                unused,
                checked_at: unix_now(),
            },
        );
        self.persist_best_effort();
    }

    pub fn has_processed_event(&mut self, event_id: nostr_sdk::EventId) -> bool {
        self.prune_processed_events();
        self.state
            .processed_event_ids
            .contains_key(event_id.to_hex().as_str())
    }

    pub fn mark_processed_event(&mut self, event_id: nostr_sdk::EventId) {
        if self.settings.processed_event_cache_limit == 0 {
            return;
        }

        self.state
            .processed_event_ids
            .insert(event_id.to_hex(), unix_now());
        self.prune_processed_events();
        self.persist_best_effort();
    }

    pub fn recovery_messages(&self) -> Vec<RecoveryMessage> {
        self.state.recovery_messages.clone()
    }

    pub fn merge_recovery_messages<I>(&mut self, messages: I) -> Vec<RecoveryMessage>
    where
        I: IntoIterator<Item = RecoveryMessage>,
    {
        self.state.recovery_messages.extend(messages);
        normalize_recovery_messages(&mut self.state.recovery_messages);
        self.persist_best_effort();
        self.state.recovery_messages.clone()
    }

    pub fn replace_recovery_messages<I>(&mut self, messages: I) -> Vec<RecoveryMessage>
    where
        I: IntoIterator<Item = RecoveryMessage>,
    {
        self.state.recovery_messages = messages.into_iter().collect();
        normalize_recovery_messages(&mut self.state.recovery_messages);
        self.persist_best_effort();
        self.state.recovery_messages.clone()
    }

    fn prune_expired(&mut self) {
        self.prune_address_usage();
        self.prune_processed_events();
        normalize_recovery_messages(&mut self.state.recovery_messages);
    }

    fn prune_address_usage(&mut self) {
        if self.settings.address_cache_ttl.is_zero() {
            self.state.address_usage.clear();
            return;
        }

        let cutoff = unix_now().saturating_sub(self.settings.address_cache_ttl.as_secs());
        self.state
            .address_usage
            .retain(|_, entry| entry.checked_at >= cutoff);
    }

    fn prune_processed_events(&mut self) {
        if self.settings.processed_event_cache_ttl.is_zero()
            || self.settings.processed_event_cache_limit == 0
        {
            self.state.processed_event_ids.clear();
            return;
        }

        let cutoff = unix_now().saturating_sub(self.settings.processed_event_cache_ttl.as_secs());
        self.state
            .processed_event_ids
            .retain(|_, seen_at| *seen_at >= cutoff);

        let excess = self
            .state
            .processed_event_ids
            .len()
            .saturating_sub(self.settings.processed_event_cache_limit);
        if excess == 0 {
            return;
        }

        let mut oldest: Vec<(String, u64)> = self
            .state
            .processed_event_ids
            .iter()
            .map(|(event_id, seen_at)| (event_id.clone(), *seen_at))
            .collect();
        oldest.sort_by_key(|(_, seen_at)| *seen_at);
        for (event_id, _) in oldest.into_iter().take(excess) {
            self.state.processed_event_ids.remove(event_id.as_str());
        }
    }

    fn persist_best_effort(&self) {
        let Some(state_file) = &self.state_file else {
            return;
        };

        let Some(parent) = state_file.parent() else {
            return;
        };

        if let Err(error) = fs::create_dir_all(parent) {
            tracing::warn!(?error, path = %parent.display(), "unable to create cache directory");
            return;
        }

        match serde_json::to_vec_pretty(&self.state) {
            Ok(encoded) => {
                if let Err(error) = write_state_file(state_file, &encoded) {
                    tracing::warn!(
                        ?error,
                        path = %state_file.display(),
                        "unable to persist cache state"
                    );
                }
            }
            Err(error) => tracing::warn!(?error, "unable to serialize cache state"),
        }
    }
}

pub fn default_cache_dir() -> PathBuf {
    if let Ok(path) = std::env::var("XDG_CACHE_HOME") {
        return PathBuf::from(path).join("rasun");
    }

    if let Ok(path) = std::env::var("HOME") {
        return PathBuf::from(path).join(".cache").join("rasun");
    }

    PathBuf::from(".rasun-cache")
}

fn ensure_cache_dir(path: &Path) -> Option<PathBuf> {
    match fs::create_dir_all(path) {
        Ok(()) => {
            set_cache_dir_permissions(path);
            Some(path.to_path_buf())
        }
        Err(error) => {
            tracing::warn!(
                ?error,
                path = %path.display(),
                "unable to initialize persistent cache directory; continuing with in-memory cache only"
            );
            None
        }
    }
}

fn load_state_file(path: &Path) -> Option<PersistentCacheState> {
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(
                ?error,
                path = %path.display(),
                "unable to read cache state; continuing with empty cache"
            );
            return None;
        }
    };

    match serde_json::from_slice(&raw) {
        Ok(state) => Some(state),
        Err(error) => {
            tracing::warn!(
                ?error,
                path = %path.display(),
                "unable to decode cache state; continuing with empty cache"
            );
            None
        }
    }
}

fn normalize_recovery_messages(messages: &mut Vec<RecoveryMessage>) {
    messages.sort_by(|left, right| {
        left.timestamp
            .cmp(&right.timestamp)
            .then_with(|| left.index.cmp(&right.index))
            .then_with(|| left.receiver_pubkey.cmp(&right.receiver_pubkey))
            .then_with(|| left.content_given.cmp(&right.content_given))
            .then_with(|| left.msg_type.cmp(&right.msg_type))
    });
    messages.dedup();
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(unix)]
fn write_state_file(path: &Path, encoded: &[u8]) -> std::io::Result<()> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(encoded)?;
    Ok(())
}

#[cfg(not(unix))]
fn write_state_file(path: &Path, encoded: &[u8]) -> std::io::Result<()> {
    fs::write(path, encoded)
}

#[cfg(unix)]
fn set_cache_dir_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    if let Err(error) = fs::set_permissions(path, fs::Permissions::from_mode(0o700)) {
        tracing::warn!(
            ?error,
            path = %path.display(),
            "unable to restrict cache directory permissions"
        );
    }
}

#[cfg(not(unix))]
fn set_cache_dir_permissions(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::{CacheSettings, CacheStore};
    use crate::recovery::RecoveryMessage;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
    fn address_usage_cache_persists_between_reloads() {
        let dir = TestCacheDir::new("rasun-cache-address");
        let settings = CacheSettings {
            dir: dir.path().to_path_buf(),
            address_cache_ttl: Duration::from_secs(60),
            processed_event_cache_ttl: Duration::from_secs(60),
            processed_event_cache_limit: 16,
        };

        let mut cache = CacheStore::load(settings.clone());
        cache.cache_address_usage("bc1qcachetest", true);
        assert_eq!(cache.cached_address_usage("bc1qcachetest"), Some(true));

        let mut reloaded = CacheStore::load(settings);
        assert_eq!(reloaded.cached_address_usage("bc1qcachetest"), Some(true));
    }

    #[test]
    fn processed_event_cache_dedupes_and_persists() {
        let dir = TestCacheDir::new("rasun-cache-events");
        let settings = CacheSettings {
            dir: dir.path().to_path_buf(),
            address_cache_ttl: Duration::from_secs(60),
            processed_event_cache_ttl: Duration::from_secs(60),
            processed_event_cache_limit: 16,
        };

        let event_id = nostr_sdk::EventId::from_byte_array([7; 32]);
        let mut cache = CacheStore::load(settings.clone());
        assert!(!cache.has_processed_event(event_id));
        cache.mark_processed_event(event_id);
        assert!(cache.has_processed_event(event_id));

        let mut reloaded = CacheStore::load(settings);
        assert!(reloaded.has_processed_event(event_id));
    }

    #[test]
    fn recovery_messages_are_sorted_deduped_and_persisted() {
        let dir = TestCacheDir::new("rasun-cache-recovery");
        let settings = CacheSettings {
            dir: dir.path().to_path_buf(),
            address_cache_ttl: Duration::from_secs(60),
            processed_event_cache_ttl: Duration::from_secs(60),
            processed_event_cache_limit: 16,
        };
        let newer = RecoveryMessage {
            msg_type: "AddrRes".to_string(),
            receiver_pubkey: "receiver".to_string(),
            content_given: "newer".to_string(),
            index: 2,
            timestamp: 20,
        };
        let older = RecoveryMessage {
            msg_type: "AddrRes".to_string(),
            receiver_pubkey: "receiver".to_string(),
            content_given: "older".to_string(),
            index: 1,
            timestamp: 10,
        };

        let mut cache = CacheStore::load(settings.clone());
        let merged = cache.merge_recovery_messages([newer.clone(), older.clone(), older.clone()]);
        assert_eq!(merged, vec![older.clone(), newer.clone()]);

        let reloaded = CacheStore::load(settings);
        assert_eq!(reloaded.recovery_messages(), vec![older, newer]);
    }

    #[cfg(unix)]
    #[test]
    fn cache_state_is_persisted_with_private_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TestCacheDir::new("rasun-cache-perms");
        let settings = CacheSettings {
            dir: dir.path().to_path_buf(),
            address_cache_ttl: Duration::from_secs(60),
            processed_event_cache_ttl: Duration::from_secs(60),
            processed_event_cache_limit: 16,
        };

        let mut cache = CacheStore::load(settings);
        cache.cache_address_usage("bc1qpermstest", true);

        let dir_mode = fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(dir.path().join("state.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;

        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }
}
