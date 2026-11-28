# Privacy and security

Use the [specification](SPEC.md) for exact requirements and the
[README](../README.md) for operation and recovery.

## Deployment Contract

Run one allocator per dedicated receiving branch. State binds the Nostr identity,
xpub, path and network; mismatches block startup. Directory locks protect one
path, so prevent concurrent writers across hosts and directories.

Keep the branch's identity, wallet configuration and complete history. Initialize
only unused branches. On-chain activity cannot reconstruct unpaid assignments.
Public demo credentials are restricted to Signet.

## Address Safety And Durability

Fresh indexer checks authorize issuance and reuse; observations of use persist.
Reservations and exact replies commit before publication. Invalid authenticated
history, conflicts and persistence errors stop issuance. Retries preserve committed replies.
Restoring a snapshot missing allocations can permit address reuse.

Snapshots use private temporary files, file sync, atomic rename and Unix directory
sync. Directory mode is `0700` and state-file mode is `0600`. Final-path symlinks
are rejected; corrupt and unsupported files are preserved.

Allocation state contains plaintext requester mappings, replies and usage history.
Incoming envelopes remain encrypted; snapshots exclude plaintext request passwords.
Protect state backups and store the Nostr secret separately.

Android encrypts settings with AES-GCM and a non-exportable Keystore key.
Accessing saved settings requires that key; runtime secrets remain in memory.
Allocation records remain plaintext. App data is excluded from automatic backup.

## Relay Acceptance And Recovery

Publication requires at least one recovery acknowledgement before sending the
address and at least one response acknowledgement before completion. Ambiguity
retains the reply for retry. Delivery and future retention remain unguaranteed.

Missing-history restoration requires matching records and completed replay from
every configured recovery relay. Bound local state can resume during outages.
EOSE cannot prove retention, and stale snapshots are undetected. Relay restoration
recovers published assignments; unpublished replies, processed IDs and lookup
observations require local backups.

## Message Privacy And Authentication

Recovery defaults to NIP-17; responses mirror the inbound protocol. Both NIP-17
and NIP-04 requests are accepted. Recovery encryption is configurable, and failures
preserve the selected protocol.

Envelopes, seals, recipients and logical IDs are validated. Recovery reads
authenticate as the derived recipient on a separate connection; publications use
the main identity.

Relays observe timing and message sizes despite padding and jitter. NIP-04 also
exposes sender relationships. Signatures authenticate senders; passwords filter
requests and PoW raises request cost.

## Indexer Privacy, Errors, And Timing

Public indexers observe addresses and timing. Chain identity and freshness require
external verification; false unused results can permit unsafe reuse.
`--proxy-port` uses SOCKS5h for indexer HTTP and SOCKS for Nostr.

Application errors and routine logs redact secrets, requester mappings, URLs and
response bodies. Review dependency debug and trace logs before export.

## Remaining Release Risks

- Nostr and binding-generator dependencies retain advisories. Migrations and
  advisory and license checks remain open.
- Unpaid allocations and durable histories are unbounded; sender quotas,
  compaction and health metrics are unimplemented.
- Replay depends on relay retention, result limits and clock skew. Independent
  clients, authenticated relays, DNS, TLS, proxies, lost acknowledgements and
  sustained load require live testing.
- Crash durability, power loss, ancestor ownership, filesystem races, network
  storage and non-Linux behavior require qualification.
- Declared Rust toolchains and physical devices require validation. See
  [release checks](DEVELOPMENT.md#release-verification).
