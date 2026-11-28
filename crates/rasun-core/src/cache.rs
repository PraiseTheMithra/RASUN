//! Durable allocation state and disposable lookup caches.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{AppResult, communication::CommunicationProtocol, wallet::WalletIdentity};
use fs2::FileExt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::recovery::RecoveryMessage;

const CACHE_FILE_NAME: &str = "state.json";
const CACHE_FORMAT_VERSION: u32 = 3;
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
pub const MAX_INBOX_REQUESTS: usize = 1_024;
pub const MAX_INBOX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug)]
pub struct InboxFull;

impl std::fmt::Display for InboxFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("durable inbox is full; suspend ingress until queued requests drain")
    }
}

impl std::error::Error for InboxFull {}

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

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
struct CachedAddressUsage {
    unused: bool,
    checked_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub struct StoredReply {
    pub requester: nostr_sdk::PublicKey,
    pub request_id: nostr_sdk::EventId,
    pub protocol: CommunicationProtocol,
    pub content: String,
    pub address_index: Option<u32>,
    pub delivered: bool,
}

/// Keep the authenticated envelope encrypted at rest; decode again on retry.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub struct StoredRequest {
    pub request_id: nostr_sdk::EventId,
    pub event: nostr_sdk::Event,
    pub received_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
struct PersistentCacheState {
    format_version: u32,
    #[serde(default)]
    wallet_id: Option<String>,
    address_usage: BTreeMap<String, CachedAddressUsage>,
    processed_event_ids: BTreeMap<String, u64>,
    recovery_messages: Vec<RecoveryMessage>,
    #[serde(default)]
    replies: BTreeMap<String, StoredReply>,
    #[serde(default)]
    legacy_recovery: bool,
    #[serde(default)]
    inbox: BTreeMap<String, StoredRequest>,
    #[serde(default)]
    replay_checkpoints: BTreeMap<String, u64>,
}

impl Default for PersistentCacheState {
    fn default() -> Self {
        Self {
            format_version: CACHE_FORMAT_VERSION,
            wallet_id: None,
            address_usage: BTreeMap::new(),
            processed_event_ids: BTreeMap::new(),
            recovery_messages: Vec::new(),
            replies: BTreeMap::new(),
            legacy_recovery: false,
            inbox: BTreeMap::new(),
            replay_checkpoints: BTreeMap::new(),
        }
    }
}

#[derive(Debug)]
pub struct CacheStore {
    settings: CacheSettings,
    state_file: PathBuf,
    state: PersistentCacheState,
    _lock: File,
    existed: bool,
    failed: bool,
}

impl CacheStore {
    /// Load without replacing missing/corrupt state. The process lock is held until drop.
    pub fn load(settings: CacheSettings) -> AppResult<Self> {
        ensure_cache_dir(&settings.dir)?;
        let lock_path = settings.dir.join("state.lock");
        reject_symlink(&lock_path)?;
        let lock = private_options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        lock.try_lock_exclusive().map_err(|_| {
            std::io::Error::other(
                "state directory is already in use; run only one allocator per wallet branch",
            )
        })?;
        let state_file = settings.dir.join(CACHE_FILE_NAME);
        reject_symlink(&state_file)?;
        let (state, existed) = match fs::read(&state_file) {
            Ok(raw) => {
                let state: PersistentCacheState = serde_json::from_slice(&raw).map_err(|_| {
                    std::io::Error::other(
                        "state.json is invalid; preserve it and restore a verified backup",
                    )
                })?;
                if !matches!(state.format_version, 1 | 2 | CACHE_FORMAT_VERSION) {
                    return Err(std::io::Error::other(
                        "unsupported state version; use a compatible binary or migrate a backup",
                    )
                    .into());
                }
                if state.format_version == CACHE_FORMAT_VERSION {
                    let object: serde_json::Value = serde_json::from_slice(&raw)?;
                    if object.get("inbox").is_none() || object.get("replay_checkpoints").is_none() {
                        return Err(std::io::Error::other(
                            "state is missing durable ingress fields; restore a verified backup",
                        )
                        .into());
                    }
                }
                restrict_file_permissions(&state_file)?;
                (state, true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                (PersistentCacheState::default(), false)
            }
            Err(error) => return Err(error.into()),
        };
        let mut cache = Self {
            settings,
            state_file,
            state,
            _lock: lock,
            existed,
            failed: false,
        };
        cache.prune_expired();
        Ok(cache)
    }

    pub fn bind_wallet(
        &mut self,
        identity: &WalletIdentity,
        initialize: bool,
        migrate: bool,
    ) -> AppResult<()> {
        self.ensure_healthy()?;
        let legacy = self.existed && self.state.format_version == 1;
        match self.state.wallet_id.as_deref() {
            Some(id) if id != identity.id() => return Err(std::io::Error::other("state belongs to a different wallet, network, or Nostr identity; restart with the original configuration and state directory").into()),
            _ if self.existed && initialize => return Err(std::io::Error::other("state already exists; omit --initialize to resume or automatically upgrade it").into()),
            None if !self.existed && !initialize => return Err(std::io::Error::other("state is missing; restore a complete backup, or use --initialize only for a new dedicated wallet branch").into()),
            None if self.existed && !legacy => return Err(std::io::Error::other("state is missing its wallet identity; preserve state.json and restore a verified backup").into()),
            _ if legacy && self.state.recovery_messages.is_empty() && !migrate => return Err(std::io::Error::other("legacy state contains no reservations to verify against this wallet; confirm the original wallet, Nostr key and complete history, then use --migrate-state; do not use --initialize to bypass missing history").into()),
            _ => (),
        }
        // Validate a copy so a rejected migration cannot partially bind in-memory state.
        let mut state = self.state.clone();
        for record in &mut state.recovery_messages {
            identity.normalize_record(record, legacy)?;
        }
        validate_assignments(&state.recovery_messages)?;
        normalize_recovery_messages(&mut state.recovery_messages);
        validate_saved_replies(&state, identity)?;
        validate_saved_ingress(&state)?;
        let previous_version = state.format_version;
        if self.existed && previous_version != CACHE_FORMAT_VERSION {
            preserve_version_backup(
                &self.settings.dir,
                previous_version,
                &fs::read(&self.state_file)?,
            )?;
        }
        if legacy {
            // Keep legacy relay compatibility across a crash or ordinary restart.
            state.legacy_recovery = true;
        }
        state.wallet_id = Some(identity.id().to_owned());
        state.format_version = CACHE_FORMAT_VERSION;
        self.state = state;
        self.persist()?;
        if legacy {
            tracing::info!(
                "existing state upgraded automatically; original saved as state.v1.backup.json; restart with the same configuration"
            );
        }
        self.existed = true;
        Ok(())
    }

    pub fn has_local_state(&self) -> bool {
        self.existed
    }

    pub fn needs_relay_recovery(&self) -> bool {
        !self.existed
            || (self.state.format_version == 1
                && self.state.wallet_id.is_none()
                && self.state.recovery_messages.is_empty())
    }

    /// Rebuild allocation history without discarding any existing cache entries.
    pub fn restore_from_relays(
        &mut self,
        identity: &WalletIdentity,
        records: Vec<RecoveryMessage>,
    ) -> AppResult<Vec<RecoveryMessage>> {
        self.ensure_healthy()?;
        if !self.needs_relay_recovery() {
            return Err(std::io::Error::other(
                "local state already exists; merge relay history instead of replacing the cache",
            )
            .into());
        }
        if records.is_empty() {
            return Err(std::io::Error::other("no matching allocation history found on recovery relays; check the original keys, wallet and relay list, or use --initialize only for a new branch").into());
        }
        let mut restored = self.state.clone();
        for mut record in records {
            identity.normalize_record(&mut record, true)?;
            restored.recovery_messages.push(record);
        }
        validate_assignments(&restored.recovery_messages)?;
        normalize_recovery_messages(&mut restored.recovery_messages);
        // Recovery preserves local replies, so it must validate them just as
        // ordinary binding does before a timer can publish any pending reply.
        validate_saved_replies(&restored, identity)?;
        validate_saved_ingress(&restored)?;
        restored.wallet_id = Some(identity.id().to_owned());
        restored.legacy_recovery = true;
        restored.format_version = CACHE_FORMAT_VERSION;
        if self.existed {
            preserve_legacy_backup(&self.settings.dir, &fs::read(&self.state_file)?)?;
        }
        self.state = restored;
        self.persist()?;
        self.existed = true;
        Ok(self.recovery_messages())
    }

    pub fn allows_legacy_recovery(&self) -> bool {
        self.state.legacy_recovery
    }

    pub fn ensure_healthy(&self) -> AppResult<()> {
        if self.failed {
            Err(std::io::Error::other("state persistence failed; issuance is stopped until storage is repaired and the service restarted").into())
        } else {
            Ok(())
        }
    }

    pub fn cached_address_usage(&mut self, address: &str) -> Option<bool> {
        self.prune_address_usage();
        self.state
            .address_usage
            .get(address)
            .map(|entry| entry.unused)
    }

    pub fn cache_address_usage<S: Into<String>>(
        &mut self,
        address: S,
        unused: bool,
    ) -> AppResult<()> {
        self.ensure_healthy()?;
        if self.settings.address_cache_ttl.is_zero() && unused {
            return Ok(());
        }
        let address = address.into();
        if unused
            && self
                .state
                .address_usage
                .get(&address)
                .is_some_and(|entry| !entry.unused)
        {
            return Ok(());
        }
        self.state.address_usage.insert(
            address,
            CachedAddressUsage {
                unused,
                checked_at: unix_now(),
            },
        );
        self.persist()
    }

    pub fn has_processed_event(&mut self, event_id: nostr_sdk::EventId) -> bool {
        self.prune_processed_events();
        self.state
            .processed_event_ids
            .contains_key(&event_id.to_hex())
    }

    pub fn mark_processed_event(&mut self, event_id: nostr_sdk::EventId) -> AppResult<()> {
        self.ensure_healthy()?;
        if self.settings.processed_event_cache_limit == 0 {
            return Ok(());
        }
        self.state
            .processed_event_ids
            .insert(event_id.to_hex(), unix_now());
        self.prune_processed_events();
        self.persist()
    }

    pub fn recovery_messages(&self) -> Vec<RecoveryMessage> {
        self.state.recovery_messages.clone()
    }

    /// Persist before any indexer lookup, jitter or publication. The caller must
    /// authenticate the intended recipient and logical rumor ID first; use the
    /// responder's ingress API for untrusted network events.
    pub fn enqueue_request(&mut self, request: StoredRequest) -> AppResult<bool> {
        self.ensure_healthy()?;
        if self.state.wallet_id.is_none() {
            return Err(std::io::Error::other("bind the wallet before accepting requests").into());
        }
        let id = request.request_id.to_hex();
        if self.state.replies.contains_key(&id) || self.state.inbox.contains_key(&id) {
            return Ok(false);
        }
        validate_stored_request(&id, &request)?;
        let bytes = serde_json::to_vec(&request)?.len();
        if bytes > MAX_INBOX_BYTES {
            return Err(
                std::io::Error::other("incoming request exceeds durable inbox capacity").into(),
            );
        }
        let existing_bytes = self.state.inbox.values().try_fold(0usize, |total, item| {
            serde_json::to_vec(item).map(|encoded| total.saturating_add(encoded.len()))
        })?;
        if self.state.inbox.len() >= MAX_INBOX_REQUESTS
            || bytes > MAX_INBOX_BYTES.saturating_sub(existing_bytes)
        {
            return Err(InboxFull.into());
        }
        self.state.inbox.insert(id, request);
        self.persist()?;
        Ok(true)
    }

    pub fn pending_requests(&self) -> Vec<StoredRequest> {
        self.state.inbox.values().cloned().collect()
    }

    pub fn pending_counts(&self) -> (usize, usize) {
        (
            self.state.inbox.len(),
            self.state
                .replies
                .values()
                .filter(|reply| !reply.delivered)
                .count(),
        )
    }

    pub fn retire_request(&mut self, id: nostr_sdk::EventId) -> AppResult<()> {
        self.ensure_healthy()?;
        if let Some(request) = self.state.inbox.remove(&id.to_hex()) {
            self.state
                .processed_event_ids
                .insert(request.event.id.to_hex(), unix_now());
            self.prune_processed_events();
            self.persist()?;
        }
        Ok(())
    }

    pub fn replay_checkpoint(&self, relay: &nostr_sdk::RelayUrl, kind: nostr_sdk::Kind) -> u64 {
        self.state
            .replay_checkpoints
            .get(&replay_key(relay, kind))
            .copied()
            .unwrap_or(0)
    }

    /// EOSE only advances to query start, never to an event's untrusted timestamp.
    pub fn complete_replay(
        &mut self,
        relay: &nostr_sdk::RelayUrl,
        kind: nostr_sdk::Kind,
        started_at: u64,
    ) -> AppResult<()> {
        self.ensure_healthy()?;
        if self.state.wallet_id.is_none() {
            return Err(
                std::io::Error::other("bind the wallet before checkpointing ingress").into(),
            );
        }
        if !matches!(
            kind,
            nostr_sdk::Kind::GiftWrap | nostr_sdk::Kind::EncryptedDirectMessage
        ) {
            return Err(std::io::Error::other("unsupported replay kind").into());
        }
        let entry = self
            .state
            .replay_checkpoints
            .entry(replay_key(relay, kind))
            .or_default();
        if started_at > *entry {
            *entry = started_at;
            self.persist()?;
        }
        Ok(())
    }

    pub fn merge_recovery_messages<I: IntoIterator<Item = RecoveryMessage>>(
        &mut self,
        messages: I,
    ) -> AppResult<Vec<RecoveryMessage>> {
        self.ensure_healthy()?;
        let mut merged = self.state.recovery_messages.clone();
        merged.extend(messages);
        normalize_recovery_messages(&mut merged);
        validate_assignments(&merged)?;
        self.state.recovery_messages = merged;
        self.persist()?;
        Ok(self.state.recovery_messages.clone())
    }

    /// Reserve the address and its reply in one durable commit, before any publish.
    pub fn store_reply(
        &mut self,
        reply: StoredReply,
        reservation: Option<RecoveryMessage>,
    ) -> AppResult<()> {
        self.ensure_healthy()?;
        if let Some(existing) = self.state.replies.get(&reply.request_id.to_hex()) {
            if existing.requester != reply.requester
                || existing.content != reply.content
                || existing.address_index != reply.address_index
                || existing.protocol != reply.protocol
            {
                return Err(
                    std::io::Error::other("conflicting reply for an existing request").into(),
                );
            }
            return Ok(());
        }
        let mut records = self.state.recovery_messages.clone();
        if let Some(record) = reservation {
            if record.wallet_id != self.state.wallet_id || record.wallet_id.is_none() {
                return Err(std::io::Error::other("reservation wallet identity mismatch").into());
            }
            records.push(record);
            validate_assignments(&records)?;
            normalize_recovery_messages(&mut records);
        }
        if let Some(index) = reply.address_index {
            if !records.iter().any(|record| {
                record.index == index
                    && record.receiver_pubkey == reply.requester.to_string()
                    && reply.content == format!("AddrRes:\n{}", record.content_given)
            }) {
                return Err(std::io::Error::other(
                    "reply does not match a durable address reservation",
                )
                .into());
            }
        } else if reply.content != "is not supported" {
            return Err(std::io::Error::other("unsupported reply content").into());
        }
        self.state.recovery_messages = records;
        self.state.inbox.remove(&reply.request_id.to_hex());
        self.state.replies.insert(reply.request_id.to_hex(), reply);
        self.persist()
    }

    pub fn reply(&self, id: nostr_sdk::EventId) -> Option<StoredReply> {
        self.state.replies.get(&id.to_hex()).cloned()
    }

    pub fn pending_replies(&self) -> Vec<StoredReply> {
        self.state
            .replies
            .values()
            .filter(|reply| !reply.delivered)
            .cloned()
            .collect()
    }

    pub fn complete_reply(&mut self, id: nostr_sdk::EventId) -> AppResult<()> {
        self.ensure_healthy()?;
        let reply = self
            .state
            .replies
            .get_mut(&id.to_hex())
            .ok_or_else(|| std::io::Error::other("reply was not reserved"))?;
        reply.delivered = true;
        self.state
            .processed_event_ids
            .insert(id.to_hex(), unix_now());
        self.prune_processed_events();
        self.persist()
    }

    fn prune_expired(&mut self) {
        self.prune_address_usage();
        self.prune_processed_events();
        normalize_recovery_messages(&mut self.state.recovery_messages);
    }

    fn prune_address_usage(&mut self) {
        let cutoff = unix_now().saturating_sub(self.settings.address_cache_ttl.as_secs());
        self.state.address_usage.retain(|_, e| {
            !e.unused || (!self.settings.address_cache_ttl.is_zero() && e.checked_at >= cutoff)
        });
    }

    fn prune_processed_events(&mut self) {
        let cutoff = unix_now().saturating_sub(self.settings.processed_event_cache_ttl.as_secs());
        self.state.processed_event_ids.retain(|_, seen| {
            !self.settings.processed_event_cache_ttl.is_zero() && *seen >= cutoff
        });
        let excess = self
            .state
            .processed_event_ids
            .len()
            .saturating_sub(self.settings.processed_event_cache_limit);
        let mut oldest: Vec<_> = self
            .state
            .processed_event_ids
            .iter()
            .map(|(id, seen)| (id.clone(), *seen))
            .collect();
        oldest.sort_by_key(|(_, seen)| *seen);
        for (id, _) in oldest.into_iter().take(excess) {
            self.state.processed_event_ids.remove(&id);
        }
    }

    fn persist(&mut self) -> AppResult<()> {
        self.ensure_healthy()?;
        let result = serde_json::to_vec_pretty(&self.state)
            .map_err(std::io::Error::other)
            .and_then(|encoded| write_state_file(&self.state_file, &encoded));
        if let Err(error) = result {
            self.failed = true;
            return Err(error.into());
        }
        Ok(())
    }
}

fn replay_key(relay: &nostr_sdk::RelayUrl, kind: nostr_sdk::Kind) -> String {
    format!("{}:{relay}", kind.as_u16())
}

fn validate_stored_request(id: &str, request: &StoredRequest) -> AppResult<()> {
    if id != request.request_id.to_hex()
        || !matches!(
            request.event.kind,
            nostr_sdk::Kind::GiftWrap | nostr_sdk::Kind::EncryptedDirectMessage
        )
        || (request.event.kind == nostr_sdk::Kind::EncryptedDirectMessage
            && request.event.id != request.request_id)
        || request.event.verify().is_err()
    {
        return Err(std::io::Error::other("invalid durable inbox request").into());
    }
    Ok(())
}

fn validate_saved_ingress(state: &PersistentCacheState) -> AppResult<()> {
    let mut bytes = 0usize;
    for (id, request) in &state.inbox {
        validate_stored_request(id, request)?;
        if state.replies.contains_key(id) {
            return Err(
                std::io::Error::other("request exists in both inbox and reply store").into(),
            );
        }
        bytes = bytes.saturating_add(serde_json::to_vec(request)?.len());
    }
    if state.inbox.len() > MAX_INBOX_REQUESTS || bytes > MAX_INBOX_BYTES {
        return Err(std::io::Error::other("saved inbox exceeds supported capacity").into());
    }
    for key in state.replay_checkpoints.keys() {
        let (kind, relay) = key
            .split_once(':')
            .ok_or_else(|| std::io::Error::other("invalid replay checkpoint"))?;
        if !matches!(kind, "4" | "1059") || nostr_sdk::RelayUrl::parse(relay).is_err() {
            return Err(std::io::Error::other("invalid replay checkpoint").into());
        }
    }
    Ok(())
}

fn validate_saved_replies(
    state: &PersistentCacheState,
    identity: &WalletIdentity,
) -> AppResult<()> {
    for (id, reply) in &state.replies {
        if id != &reply.request_id.to_hex() {
            return Err(std::io::Error::other("invalid saved request identity").into());
        }
        if let Some(index) = reply.address_index {
            let expected = identity.address(index)?.to_string();
            if reply.content != format!("AddrRes:\n{expected}")
                || !state.recovery_messages.iter().any(|record| {
                    record.index == index && record.receiver_pubkey == reply.requester.to_string()
                })
            {
                return Err(std::io::Error::other(
                    "saved reply does not match its wallet reservation",
                )
                .into());
            }
        } else if reply.content != "is not supported" {
            return Err(std::io::Error::other("invalid saved reply").into());
        }
    }
    Ok(())
}

fn validate_assignments(records: &[RecoveryMessage]) -> AppResult<()> {
    let mut assigned = BTreeMap::new();
    for record in records {
        if let Some(previous) = assigned.insert(
            record.index,
            (
                &record.receiver_pubkey,
                &record.content_given,
                &record.wallet_id,
            ),
        ) {
            if previous
                != (
                    &record.receiver_pubkey,
                    &record.content_given,
                    &record.wallet_id,
                )
            {
                return Err(std::io::Error::other(
                    "conflicting address reservations; restore a verified allocation history",
                )
                .into());
            }
        }
    }
    Ok(())
}

fn preserve_legacy_backup(dir: &Path, original: &[u8]) -> AppResult<()> {
    preserve_version_backup(dir, 1, original)
}

fn preserve_version_backup(dir: &Path, version: u32, original: &[u8]) -> AppResult<()> {
    let backup = dir.join(format!("state.v{version}.backup.json"));
    reject_symlink(&backup)?;
    match fs::read(&backup) {
        Ok(_) => verify_legacy_backup(&backup, original)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Publish a fully synced backup with an atomic, non-replacing link.
            // A crash during writing leaves only an uncommitted temporary file.
            let temp = create_synced_temp(&backup, original, &NEXT_TEMP)?;
            let result = fs::hard_link(&temp, &backup);
            let _ = fs::remove_file(&temp);
            match result {
                Ok(()) => (),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    reject_symlink(&backup)?;
                    verify_legacy_backup(&backup, original)?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(error) => return Err(error.into()),
    }
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn verify_legacy_backup(backup: &Path, original: &[u8]) -> AppResult<()> {
    // A prior migration may have stopped after publishing the backup.
    if fs::read(backup)? != original {
        return Err(std::io::Error::other("state version backup differs from the original snapshot; preserve both files and verify the complete history before retrying; the backup was not overwritten").into());
    }
    restrict_file_permissions(backup)?;
    File::open(backup)?.sync_all()?;
    Ok(())
}

fn reject_symlink(path: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(std::io::Error::other(
            "state paths must not be symbolic links",
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn private_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

fn ensure_cache_dir(path: &Path) -> std::io::Result<()> {
    reject_symlink(path)?;
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn restrict_file_permissions(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn normalize_recovery_messages(messages: &mut Vec<RecoveryMessage>) {
    messages.sort_by(|a, b| {
        a.index
            .cmp(&b.index)
            .then_with(|| a.timestamp.cmp(&b.timestamp))
            .then_with(|| a.receiver_pubkey.cmp(&b.receiver_pubkey))
    });
    messages.dedup();
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn write_state_file(path: &Path, encoded: &[u8]) -> std::io::Result<()> {
    write_state_file_with_counter(path, encoded, &NEXT_TEMP)
}

fn write_state_file_with_counter(
    path: &Path,
    encoded: &[u8],
    counter: &AtomicU64,
) -> std::io::Result<()> {
    let temp = create_synced_temp(path, encoded, counter)?;
    let result = (|| {
        reject_symlink(path)?;
        fs::rename(&temp, path)?;
        #[cfg(unix)]
        File::open(path.parent().expect("temp creation checked parent"))?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn create_synced_temp(
    path: &Path,
    encoded: &[u8],
    counter: &AtomicU64,
) -> std::io::Result<PathBuf> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("state path has no parent"))?;
    // A crashed process may leave a temp file, and its PID may later be reused.
    // Skip existing names without removing or trusting their contents.
    let mut collisions = 0;
    let (temp, mut file) = loop {
        let temp = parent.join(format!(
            ".state-{}-{}.tmp",
            std::process::id(),
            counter.fetch_add(1, Ordering::Relaxed)
        ));
        match private_options().write(true).create_new(true).open(&temp) {
            Ok(file) => break (temp, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                collisions += 1;
                if collisions == 128 {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
    };
    let result: std::io::Result<()> = (|| {
        file.write_all(encoded)?;
        file.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result?;
    Ok(temp)
}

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

        let mut cache = CacheStore::load(settings.clone()).unwrap();
        cache.cache_address_usage("bc1qcachetest", true).unwrap();
        assert_eq!(cache.cached_address_usage("bc1qcachetest"), Some(true));

        drop(cache);
        let mut reloaded = CacheStore::load(settings).unwrap();
        assert_eq!(reloaded.cached_address_usage("bc1qcachetest"), Some(true));
    }

    #[test]
    fn a_later_unused_observation_cannot_erase_known_use() {
        let dir = TestCacheDir::new("rasun-used-is-monotonic");
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.cache_address_usage("address", false).unwrap();
        cache.cache_address_usage("address", true).unwrap();
        assert_eq!(cache.cached_address_usage("address"), Some(false));
        drop(cache);
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        assert_eq!(cache.cached_address_usage("address"), Some(false));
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
        let mut cache = CacheStore::load(settings.clone()).unwrap();
        assert!(!cache.has_processed_event(event_id));
        cache.mark_processed_event(event_id).unwrap();
        assert!(cache.has_processed_event(event_id));

        drop(cache);
        let mut reloaded = CacheStore::load(settings).unwrap();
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
            wallet_id: None,
            msg_type: "AddrRes".to_string(),
            receiver_pubkey: "receiver".to_string(),
            content_given: "newer".to_string(),
            index: 2,
            timestamp: 20,
        };
        let older = RecoveryMessage {
            wallet_id: None,
            msg_type: "AddrRes".to_string(),
            receiver_pubkey: "receiver".to_string(),
            content_given: "older".to_string(),
            index: 1,
            timestamp: 10,
        };

        let mut cache = CacheStore::load(settings.clone()).unwrap();
        let merged = cache
            .merge_recovery_messages([newer.clone(), older.clone(), older.clone()])
            .unwrap();
        assert_eq!(merged, vec![older.clone(), newer.clone()]);

        drop(cache);
        let reloaded = CacheStore::load(settings).unwrap();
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

        let mut cache = CacheStore::load(settings).unwrap();
        cache.cache_address_usage("bc1qpermstest", true).unwrap();

        let dir_mode = fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(dir.path().join("state.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;

        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }

    fn identity() -> crate::wallet::WalletIdentity {
        crate::wallet::WalletIdentity::new(
            crate::test_support::TEST_XPUB,
            "m/0",
            crate::AddressNetwork::Signet,
            nostr_sdk::Keys::parse(
                "ce7a8c7348a127b1e31493d0ea54e981c0a130cff5772ed2f54cf3c59a35a3a9",
            )
            .unwrap()
            .public_key(),
        )
        .unwrap()
    }

    fn settings(dir: &TestCacheDir) -> CacheSettings {
        CacheSettings::new(dir.path().to_path_buf(), 60, 60, 16)
    }

    fn reservation(index: u32, timestamp: u64) -> RecoveryMessage {
        let identity = identity();
        RecoveryMessage {
            wallet_id: Some(identity.id().to_owned()),
            msg_type: "AddrRes".into(),
            receiver_pubkey: nostr_sdk::Keys::generate().public_key().to_string(),
            content_given: identity.address(index).unwrap().to_string(),
            index,
            timestamp,
        }
    }

    #[test]
    fn corrupt_and_unknown_state_are_preserved() {
        for raw in [b"{truncated".to_vec(), serde_json::to_vec(&serde_json::json!({
            "format_version":999, "address_usage":{}, "processed_event_ids":{}, "recovery_messages":[]
        })).unwrap()] {
            let dir = TestCacheDir::new("rasun-invalid-state");
            fs::write(dir.path().join("state.json"), &raw).unwrap();
            assert!(CacheStore::load(settings(&dir)).is_err());
            assert_eq!(fs::read(dir.path().join("state.json")).unwrap(), raw);
        }
    }

    #[test]
    fn initialization_is_explicit_and_wallet_binding_is_enforced() {
        let dir = TestCacheDir::new("rasun-state-binding");
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        assert!(cache.bind_wallet(&identity(), false, false).is_err());
        assert!(!dir.path().join("state.json").exists());
        cache.bind_wallet(&identity(), true, false).unwrap();
        drop(cache);
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.bind_wallet(&identity(), false, false).unwrap();
        let before = fs::read(dir.path().join("state.json")).unwrap();
        let other = crate::wallet::WalletIdentity::new(
            crate::test_support::TEST_XPUB,
            "m/1",
            crate::AddressNetwork::Signet,
            nostr_sdk::Keys::generate().public_key(),
        )
        .unwrap();
        assert!(cache.bind_wallet(&other, false, false).is_err());
        assert_eq!(fs::read(dir.path().join("state.json")).unwrap(), before);
    }

    #[test]
    fn second_allocator_is_rejected_until_first_drops() {
        let dir = TestCacheDir::new("rasun-state-lock");
        let first = CacheStore::load(settings(&dir)).unwrap();
        assert!(CacheStore::load(settings(&dir)).is_err());
        drop(first);
        assert!(CacheStore::load(settings(&dir)).is_ok());
    }

    #[test]
    fn failed_write_preserves_snapshot_and_blocks_further_work() {
        let dir = TestCacheDir::new("rasun-state-write-failure");
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.bind_wallet(&identity(), true, false).unwrap();
        let before = fs::read(dir.path().join("state.json")).unwrap();
        let moved = dir.path().with_extension("moved");
        fs::rename(dir.path(), &moved).unwrap();
        assert!(cache.cache_address_usage("address", true).is_err());
        assert!(cache.ensure_healthy().is_err());
        fs::rename(&moved, dir.path()).unwrap();
        assert_eq!(fs::read(dir.path().join("state.json")).unwrap(), before);
        assert!(cache.cache_address_usage("address", false).is_err());
    }

    #[test]
    fn abandoned_temp_file_does_not_prevent_a_later_snapshot() {
        let dir = TestCacheDir::new("rasun-stale-temp");
        let abandoned = dir.path().join(format!(".state-{}-0.tmp", process::id()));
        fs::write(&abandoned, b"incomplete old snapshot").unwrap();
        let path = dir.path().join("state.json");
        let counter = std::sync::atomic::AtomicU64::new(0);
        super::write_state_file_with_counter(&path, b"new snapshot", &counter).unwrap();
        assert_eq!(fs::read(path).unwrap(), b"new snapshot");
        assert_eq!(fs::read(abandoned).unwrap(), b"incomplete old snapshot");
    }

    #[test]
    fn migration_backup_is_complete_private_and_never_replaced() {
        let dir = TestCacheDir::new("rasun-atomic-backup");
        let original = b"complete legacy history";
        super::preserve_legacy_backup(dir.path(), original).unwrap();
        super::preserve_legacy_backup(dir.path(), original).unwrap();
        assert!(super::preserve_legacy_backup(dir.path(), b"different history").is_err());
        let backup = dir.path().join("state.v1.backup.json");
        assert_eq!(fs::read(&backup).unwrap(), original);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(backup).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn reservation_and_pending_reply_survive_restart_together() {
        let dir = TestCacheDir::new("rasun-reservation-restart");
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.bind_wallet(&identity(), true, false).unwrap();
        let record = reservation(9, 1);
        let reply = super::StoredReply {
            requester: record.receiver_pubkey.parse().unwrap(),
            request_id: nostr_sdk::EventId::from_byte_array([8; 32]),
            protocol: crate::CommunicationProtocol::Nip17,
            content: format!("AddrRes:\n{}", record.content_given),
            address_index: Some(9),
            delivered: false,
        };
        cache
            .store_reply(reply.clone(), Some(record.clone()))
            .unwrap();
        drop(cache);
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.bind_wallet(&identity(), false, false).unwrap();
        assert_eq!(cache.recovery_messages(), [record]);
        assert_eq!(cache.pending_replies(), std::slice::from_ref(&reply));
        cache.complete_reply(reply.request_id).unwrap();
        drop(cache);
        let cache = CacheStore::load(settings(&dir)).unwrap();
        assert!(cache.pending_replies().is_empty());
        assert!(cache.reply(reply.request_id).unwrap().delivered);
    }

    #[test]
    fn duplicate_request_cannot_change_its_protocol() {
        let dir = TestCacheDir::new("rasun-reply-protocol");
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.bind_wallet(&identity(), true, false).unwrap();
        let mut reply = super::StoredReply {
            requester: nostr_sdk::Keys::generate().public_key(),
            request_id: nostr_sdk::EventId::from_byte_array([42; 32]),
            protocol: crate::CommunicationProtocol::Nip17,
            content: "is not supported".into(),
            address_index: None,
            delivered: false,
        };
        cache.store_reply(reply.clone(), None).unwrap();
        reply.protocol = crate::CommunicationProtocol::Nip04;
        assert!(cache.store_reply(reply.clone(), None).is_err());
        assert_eq!(
            cache.reply(reply.request_id).unwrap().protocol,
            crate::CommunicationProtocol::Nip17
        );
    }

    #[test]
    fn equivalent_requester_encodings_are_normalized_before_conflict_checks() {
        use nostr_sdk::prelude::ToBech32;
        let dir = TestCacheDir::new("rasun-canonical-requester");
        let canonical = reservation(7, 100);
        let mut alternate = canonical.clone();
        alternate.receiver_pubkey = nostr_sdk::PublicKey::parse(&canonical.receiver_pubkey)
            .unwrap()
            .to_bech32()
            .unwrap();
        let raw = legacy_state(vec![canonical.clone(), alternate]);
        fs::write(dir.path().join("state.json"), raw).unwrap();
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.bind_wallet(&identity(), false, false).unwrap();
        // Normalization makes equivalent entries identical before deduplication.
        assert_eq!(cache.recovery_messages(), vec![canonical]);
    }

    #[test]
    fn documented_state_example_loads_and_keeps_its_exact_pending_reply() {
        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test-vectors/compatibility-vectors.json"
        ))
        .unwrap();
        let dir = TestCacheDir::new("rasun-state-vector");
        fs::write(
            dir.path().join("state.json"),
            serde_json::to_vec(&vectors["state_example"]).unwrap(),
        )
        .unwrap();
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.bind_wallet(&identity(), false, false).unwrap();
        let pending = cache.pending_replies();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].content,
            vectors["address_reply"].as_str().unwrap()
        );
        assert_eq!(pending[0].address_index, Some(0));
    }

    fn inbox_request() -> super::StoredRequest {
        let sender = nostr_sdk::Keys::generate();
        let recipient = nostr_sdk::Keys::generate();
        let event =
            crate::compose_nip04_direct_msg_event(&sender, recipient.public_key(), "DescReq", None)
                .unwrap();
        super::StoredRequest {
            request_id: event.id,
            event,
            received_at: 100,
        }
    }

    #[test]
    fn inbox_to_outbox_transition_is_atomic_and_survives_reload() {
        let dir = TestCacheDir::new("rasun-inbox-outbox");
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.bind_wallet(&identity(), true, false).unwrap();
        let request = inbox_request();
        cache.enqueue_request(request.clone()).unwrap();
        assert!(!cache.enqueue_request(request.clone()).unwrap());
        drop(cache);
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.bind_wallet(&identity(), false, false).unwrap();
        assert_eq!(cache.pending_requests(), std::slice::from_ref(&request));
        let mut reply = super::StoredReply {
            requester: request.event.pubkey,
            request_id: request.request_id,
            protocol: crate::CommunicationProtocol::Nip04,
            content: "invalid reply".into(),
            address_index: None,
            delivered: false,
        };
        assert!(cache.store_reply(reply.clone(), None).is_err());
        assert_eq!(cache.pending_requests(), std::slice::from_ref(&request));
        reply.content = "is not supported".into();
        cache.store_reply(reply.clone(), None).unwrap();
        assert_eq!(cache.pending_counts(), (0, 1));
        drop(cache);
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.bind_wallet(&identity(), false, false).unwrap();
        assert_eq!(cache.pending_counts(), (0, 1));
        assert_eq!(cache.reply(request.request_id), Some(reply));
        assert!(!cache.enqueue_request(request).unwrap());
    }

    #[test]
    fn oversized_inbox_request_does_not_modify_the_committed_snapshot() {
        let dir = TestCacheDir::new("rasun-inbox-capacity");
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.bind_wallet(&identity(), true, false).unwrap();
        let before = fs::read(dir.path().join("state.json")).unwrap();
        let sender = nostr_sdk::Keys::generate();
        let event = nostr_sdk::EventBuilder::new(
            nostr_sdk::Kind::EncryptedDirectMessage,
            "a".repeat(super::MAX_INBOX_BYTES),
        )
        .sign_with_keys(&sender)
        .unwrap();
        let request = super::StoredRequest {
            request_id: event.id,
            event,
            received_at: 1,
        };
        assert!(cache.enqueue_request(request).is_err());
        assert!(cache.pending_requests().is_empty());
        assert_eq!(fs::read(dir.path().join("state.json")).unwrap(), before);
        cache.ensure_healthy().unwrap();
    }

    #[test]
    fn inbox_backpressure_can_recover_after_queued_work_is_retired() {
        let dir = TestCacheDir::new("rasun-inbox-backpressure");
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.bind_wallet(&identity(), true, false).unwrap();
        let make_request = || {
            let event = nostr_sdk::EventBuilder::new(
                nostr_sdk::Kind::EncryptedDirectMessage,
                "a".repeat(super::MAX_INBOX_BYTES / 2),
            )
            .sign_with_keys(&nostr_sdk::Keys::generate())
            .unwrap();
            super::StoredRequest {
                request_id: event.id,
                event,
                received_at: 1,
            }
        };
        let first = make_request();
        let second = make_request();
        cache.enqueue_request(first.clone()).unwrap();
        let before = fs::read(dir.path().join("state.json")).unwrap();
        let error = cache.enqueue_request(second.clone()).unwrap_err();
        assert!(error.is::<super::InboxFull>());
        assert_eq!(fs::read(dir.path().join("state.json")).unwrap(), before);
        cache.retire_request(first.request_id).unwrap();
        cache.enqueue_request(second.clone()).unwrap();
        assert_eq!(cache.pending_requests(), [second]);
    }

    #[test]
    fn replay_checkpoints_are_monotonic_per_relay_and_protocol_and_persist() {
        let dir = TestCacheDir::new("rasun-replay-checkpoints");
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.bind_wallet(&identity(), true, false).unwrap();
        let relay = nostr_sdk::RelayUrl::parse("wss://relay.example.test").unwrap();
        cache
            .complete_replay(&relay, nostr_sdk::Kind::GiftWrap, 200)
            .unwrap();
        cache
            .complete_replay(&relay, nostr_sdk::Kind::GiftWrap, 100)
            .unwrap();
        drop(cache);
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.bind_wallet(&identity(), false, false).unwrap();
        assert_eq!(
            cache.replay_checkpoint(&relay, nostr_sdk::Kind::GiftWrap),
            200
        );
        assert_eq!(
            cache.replay_checkpoint(&relay, nostr_sdk::Kind::EncryptedDirectMessage),
            0
        );
        assert_eq!(
            cache.replay_checkpoint(
                &nostr_sdk::RelayUrl::parse("wss://another.example.test").unwrap(),
                nostr_sdk::Kind::GiftWrap
            ),
            0
        );
    }

    #[test]
    fn schema_two_upgrade_preserves_backup_and_requires_new_ingress_fields() {
        let dir = TestCacheDir::new("rasun-schema-three");
        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test-vectors/compatibility-vectors.json"
        ))
        .unwrap();
        let original = serde_json::to_vec(&vectors["state_v2_example"]).unwrap();
        fs::write(dir.path().join("state.json"), &original).unwrap();
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.bind_wallet(&identity(), false, false).unwrap();
        assert_eq!(
            fs::read(dir.path().join("state.v2.backup.json")).unwrap(),
            original
        );
        drop(cache);
        let mut current: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join("state.json")).unwrap()).unwrap();
        assert_eq!(current["format_version"], 3);
        assert_eq!(current["inbox"], serde_json::json!({}));
        current.as_object_mut().unwrap().remove("inbox");
        let damaged = serde_json::to_vec(&current).unwrap();
        fs::write(dir.path().join("state.json"), &damaged).unwrap();
        assert!(CacheStore::load(settings(&dir)).is_err());
        assert_eq!(fs::read(dir.path().join("state.json")).unwrap(), damaged);
    }

    #[test]
    fn relay_restore_validates_retained_legacy_replies_before_committing() {
        for problem in ["content", "request_id", "recipient", "missing_reservation"] {
            let dir = TestCacheDir::new("rasun-restore-invalid-reply");
            let record = reservation(0, 100);
            let request_id = nostr_sdk::EventId::from_byte_array([8; 32]);
            let mut reply = super::StoredReply {
                requester: record.receiver_pubkey.parse().unwrap(),
                request_id,
                protocol: crate::CommunicationProtocol::Nip17,
                content: format!("AddrRes:\n{}", record.content_given),
                address_index: Some(0),
                delivered: false,
            };
            match problem {
                "content" => reply.content = "AddrRes:\nwrong-wallet-address".into(),
                "request_id" => reply.request_id = nostr_sdk::EventId::from_byte_array([9; 32]),
                "recipient" => reply.requester = nostr_sdk::Keys::generate().public_key(),
                "missing_reservation" => {
                    reply.address_index = Some(1);
                    reply.content = format!("AddrRes:\n{}", identity().address(1).unwrap());
                }
                _ => unreachable!(),
            }
            let mut state: serde_json::Value =
                serde_json::from_slice(&legacy_state(vec![])).unwrap();
            state["replies"] = serde_json::json!({request_id.to_hex(): reply});
            let original = serde_json::to_vec(&state).unwrap();
            fs::write(dir.path().join("state.json"), &original).unwrap();
            let mut cache = CacheStore::load(settings(&dir)).unwrap();
            assert!(cache.needs_relay_recovery());
            assert!(
                cache
                    .restore_from_relays(&identity(), vec![record])
                    .is_err(),
                "{problem}"
            );
            assert_eq!(fs::read(dir.path().join("state.json")).unwrap(), original);
            assert!(cache.recovery_messages().is_empty());
            assert!(!dir.path().join("state.v1.backup.json").exists());
        }
    }

    #[test]
    fn clock_rollback_does_not_lower_allocation_index_and_conflicts_are_rejected() {
        let dir = TestCacheDir::new("rasun-monotonic-state");
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        let a = reservation(8, 200);
        let b = reservation(9, 100);
        let merged = cache
            .merge_recovery_messages([b.clone(), a, b.clone()])
            .unwrap();
        assert_eq!(merged.last().unwrap().index, 9);
        let mut conflicting = b;
        conflicting.receiver_pubkey = nostr_sdk::Keys::generate().public_key().to_string();
        assert!(cache.merge_recovery_messages([conflicting]).is_err());
        assert_eq!(cache.recovery_messages(), merged);
    }

    #[test]
    fn legacy_migration_validates_addresses_and_preserves_original_backup() {
        let dir = TestCacheDir::new("rasun-legacy-migration");
        let mut record = reservation(7, 100);
        record.wallet_id = None;
        let raw = serde_json::to_vec(&serde_json::json!({"format_version":1,"address_usage":{},"processed_event_ids":{},"recovery_messages":[record]})).unwrap();
        fs::write(dir.path().join("state.json"), &raw).unwrap();
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.bind_wallet(&identity(), false, false).unwrap();
        assert_eq!(
            fs::read(dir.path().join("state.v1.backup.json")).unwrap(),
            raw
        );
        assert_eq!(
            cache.recovery_messages()[0].wallet_id.as_deref(),
            Some(identity().id())
        );
    }

    #[cfg(unix)]
    #[test]
    fn existing_file_permissions_are_tightened() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TestCacheDir::new("rasun-existing-mode");
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.bind_wallet(&identity(), true, false).unwrap();
        drop(cache);
        let path = dir.path().join("state.json");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let _cache = CacheStore::load(settings(&dir)).unwrap();
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    fn legacy_state(records: Vec<RecoveryMessage>) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "format_version": 1, "address_usage": {}, "processed_event_ids": {},
            "recovery_messages": records,
        }))
        .unwrap()
    }

    #[test]
    fn interrupted_migration_resumes_and_legacy_replay_survives_restart() {
        let dir = TestCacheDir::new("rasun-resume-migration");
        let mut record = reservation(7, 100);
        record.wallet_id = None;
        let raw = legacy_state(vec![record]);
        fs::write(dir.path().join("state.json"), &raw).unwrap();
        fs::write(dir.path().join("state.v1.backup.json"), &raw).unwrap();
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.bind_wallet(&identity(), false, false).unwrap();
        assert!(cache.allows_legacy_recovery());
        drop(cache);
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        cache.bind_wallet(&identity(), false, false).unwrap();
        assert!(cache.allows_legacy_recovery());
        // Keeping a previously required migration flag does not break restarts.
        cache.bind_wallet(&identity(), false, true).unwrap();
        assert_eq!(
            fs::read(dir.path().join("state.v1.backup.json")).unwrap(),
            raw
        );
        assert_eq!(cache.recovery_messages()[0].index, 7);
    }

    #[test]
    fn incompatible_or_ambiguous_legacy_state_is_not_rewritten() {
        for problem in ["address", "backup", "empty", "initialize"] {
            let dir = TestCacheDir::new("rasun-unsafe-migration");
            let mut record = reservation(7, 100);
            record.wallet_id = None;
            if problem == "address" {
                record.content_given = "wrong-wallet-address".into();
            }
            let raw = legacy_state(if problem == "empty" {
                vec![]
            } else {
                vec![record]
            });
            fs::write(dir.path().join("state.json"), &raw).unwrap();
            if problem == "backup" {
                fs::write(
                    dir.path().join("state.v1.backup.json"),
                    b"different history",
                )
                .unwrap();
            }
            let mut cache = CacheStore::load(settings(&dir)).unwrap();
            assert!(
                cache
                    .bind_wallet(&identity(), problem == "initialize", false)
                    .is_err(),
                "{problem}"
            );
            assert_eq!(fs::read(dir.path().join("state.json")).unwrap(), raw);
            assert!(!cache.allows_legacy_recovery());
            if problem == "backup" {
                assert_eq!(
                    fs::read(dir.path().join("state.v1.backup.json")).unwrap(),
                    b"different history"
                );
            } else {
                assert!(!dir.path().join("state.v1.backup.json").exists());
            }
            if problem == "empty" {
                cache.bind_wallet(&identity(), false, true).unwrap();
                assert_eq!(
                    fs::read(dir.path().join("state.v1.backup.json")).unwrap(),
                    raw
                );
            }
        }
    }

    #[test]
    fn modern_state_without_identity_cannot_be_migrated_as_legacy() {
        let dir = TestCacheDir::new("rasun-unbound-modern");
        let mut raw: serde_json::Value = serde_json::from_slice(&legacy_state(vec![])).unwrap();
        raw["format_version"] = 2.into();
        let raw = serde_json::to_vec(&raw).unwrap();
        fs::write(dir.path().join("state.json"), &raw).unwrap();
        let mut cache = CacheStore::load(settings(&dir)).unwrap();
        assert!(cache.bind_wallet(&identity(), false, true).is_err());
        assert_eq!(fs::read(dir.path().join("state.json")).unwrap(), raw);
    }
}
