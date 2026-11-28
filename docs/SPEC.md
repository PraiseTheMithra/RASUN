# RASUN compatibility specification

RASUN implements the **`rasun-asun-1`** ASUN interoperability profile.
MUST, MUST NOT, SHOULD and MAY are requirements for implementations claiming this
profile. The executable examples are in
[compatibility-vectors.json](../test-vectors/compatibility-vectors.json).
Validation limits are documented in the [privacy and security assessment](PRIVACY_AND_SECURITY.md).

## Compatibility boundaries

Compatibility requirements depend on the interface being implemented.

1. A requester needs the message grammar, encryption, correlation and retry rules.
2. An alternate allocator needs those rules plus wallet derivation, reservations,
   recovery-key derivation, recovery records and publication ordering.
3. A binary replacing RASUN in place additionally needs the local JSON schema,
   migration, locking and durable-write rules.

An implementation MAY use a different local store if it preserves all allocation
and reply invariants and does not claim in-place JSON compatibility. Timings and
resource bounds below describe the RASUN defaults; they are not wire fields.
There is no wire negotiation or application version field in request plaintext.
Changing the grammar or the derivation namespace requires a separate profile.

## Service identity and wallet derivation

The service uses a stable secp256k1 Nostr secret scalar and its 32-byte x-only
public key. Public keys and event IDs emitted in JSON MUST be lowercase,
64-character hexadecimal strings. Recipient keys accepted from legacy recovery
records MAY be hex or `npub`; RASUN parses and converts them to canonical hex
before comparing assignments or looking up a requester.

Supported networks are `bitcoin` and `signet`. Bitcoin requires a mainnet BIP-32
extended public key; Signet requires a testnet extended public key. Signet
receiving addresses use `tb` Bech32. Paths are relative to the supplied extended
public key, not to a private master key. The default path is `m/0`. Hardened
public derivation is unsupported.

For child index `i`, derive the compressed public key at `XPUB/path/i` using
BIP-32 non-hardened derivation and encode native SegWit P2WPKH (witness version 0,
HASH160 of the compressed key, Bech32 checksum) on the selected network. Valid
indices are `0..2147483647`, inclusive. A derivation error MUST stop that decision;
an implementation MUST NOT silently substitute another child at the same index.

The wallet identifier is the lowercase hex SHA-256 of the following UTF-8 bytes.

```text
rasun:wpkh:v1:{network}:{xpub}:{path}:{service_pubkey}
```

No newline is included. `network` is the name above, `xpub` is the parsed key's
canonical Base58Check form, `path` is its canonical absolute display (`m` or
`m/0/1`, for example), and `service_pubkey` is lowercase hex. `v1` is the identity
namespace; it is independent of state schema version 3. A changed service key,
network, key export, or relative path changes the binding even if two exports
happen to derive the same scripts.

## Private-message envelopes

RASUN accepts NIP-17 with NIP-59 envelopes, and NIP-04. It MUST verify a supported outer
event's canonical ID and Schnorr signature before trusting that ID for rejection
caching, deduplication or PoW. An outer `p` tag MUST name the service recipient.
Unsupported kinds, wrong recipients and invalid envelopes MUST NOT allocate.

NIP-17 uses the following envelope structure.

- The outer event is kind 1059, signed by the gift-wrap key. Decrypt its content
  using NIP-44 with the recipient secret and outer author.
- The decrypted seal MUST be a valid signed kind-13 event with empty tags.
  Decrypt the seal content using NIP-44 with the recipient secret and seal author.
- The resulting unsigned rumor MUST have kind 14, a present and valid canonical
  event ID, a `pubkey` equal to the seal author, and a `p` tag naming the recipient.
  The authenticated sender is the seal author, never the outer author.
- The logical request ID is the rumor ID. Rewrapping an unchanged rumor MUST NOT
  create a new logical request. The envelope ID is the outer event ID.

For NIP-04, the event is signed kind 4; decrypt its content using NIP-04 with
the recipient secret and event author. The authenticated sender is the author,
and both logical request ID and envelope ID are the signed event ID.

Responses MUST use the inbound request's protocol. A response includes an `e`
tag containing the logical request ID (in the rumor for NIP-17, in the event for
NIP-04). The parser exposes the first `e` tag as `reply_to`. Requests may omit
`e` tags. Responses target the authenticated sender even when requests include
multiple `p` tags.

NIP-17 output uses NIP-44 version 2, a fresh gift-wrap key and randomized seal and
wrap timestamps as in the locked SDK. RASUN adds no application timestamp expiry
check. No error may cause an automatic NIP-17-to-NIP-04 downgrade. The explicit
sender secret supplied to a send operation MUST determine the author in both
protocols, independently of a transport client's configured signer.

When configured minimum PoW is positive, the outer signed event MUST have a
NIP-13 nonce tag. RASUN uses the highest recognized advertised difficulty (an
unsigned 8-bit integer); it MUST meet the configured minimum, and the actual
event ID MUST have at least that many leading zero bits. With minimum zero,
nonce tags are not required. For NIP-17, PoW applies to the outer wrapper,
while deduplication applies to the inner rumor.

## Request and response plaintext

Plaintext is UTF-8, matched exactly and case-sensitively. Let `P` be the configured
password string, possibly empty. Concatenation inserts no separator.

| Request plaintext | Response plaintext |
| --- | --- |
| `AddrReq` + `P` | `AddrRes:` + LF (`0x0a`) + address |
| `DescReq` + `P` | `is not supported` |
| `XpubReq` + `P` | `is not supported` |
| Anything else | No response |

Responses have no trailing newline. There is no trimming, case folding, JSON
wrapper, application padding, busy response or automatic password negotiation.
The password is appended directly to the operation token. An invalid request consumes no
reservation; a supported but unimplemented request has a durable reply with no
address reservation. Requesters MUST validate the response sender, correlation
and expected address network before using it.

## Allocation and idempotency

Allocation decisions MUST be serialized for a wallet branch. Let `H` be the
maximum validated reserved child index across local and recovered history.
Initially the next fresh candidate is zero if history is empty, otherwise `H+1`.
Timestamps MUST NOT determine `H` or reservation selection for a requester.

For a logical request already in the durable reply store, return its committed
content, recipient, protocol and index. A pending request retries that reply;
a completed request is ignored by RASUN. In either case it MUST NOT allocate or
recheck usage. Committed replies remain immutable after payment to their addresses.

For a new `AddrReq`, choose the requester's reservation with the highest index.
Reuse it only if a fresh indexer lookup says unused. Otherwise scan fresh
candidates in increasing order until one is unused. Every candidate MUST be
checked, including after an unused gap. An operation examines at most 1,000
candidates. A failed lookup MUST NOT authorize issuance or permanently skip its
unreserved candidate. Known-used candidates may be skipped locally.

The indexer MUST satisfy the configured backend's conditions before reporting an
address unused.

- For `esplora-address`, `GET {root}/address/{address}` returns JSON with both
  `chain_stats.tx_count` and `mempool_stats.tx_count` as unsigned 64-bit integers
  equal to zero. Missing, negative, fractional or out-of-range counts fail.
- For `esplora-address-txs`, `GET {root}/address/{address}/txs` returns an empty JSON
  array. A nonempty array marks the address used; any other JSON type fails.

Counts MUST be checked separately without addition. Redirects, HTTP errors,
malformed, oversized or truncated bodies and timeouts fail closed. The root is an
HTTP or HTTPS URL without a query or fragment. RASUN disables redirects and caps
bodies at 2 MiB. Connection, read and total timeouts are 5, 10 and 20 seconds,
respectively. Chain identity requires independent verification regardless of
root selection or proxy configuration.

An observation of use persists in local state, even if a later observation says unused
(for example after a reorganization or a late concurrent HTTP response). Unused
observations may expire and MUST NOT replace a live check. Malicious indexer
responses can consume available indices, and stale or dishonest unused answers can
defeat safety. A dedicated branch and trustworthy, correct-network indexer are
deployment assumptions.

One index MUST NOT belong to different recipients, addresses or wallet IDs.
Reservations never expire or become available to another recipient. The final
normal child index may be issued; thereafter fresh allocation fails, but startup,
retries and reuse of existing unused reservations MUST remain possible.
The same exhausted state applies when the final child was used externally.

## Durable ingress and lifecycle

An accepted request MUST be committed to a durable inbox before jitter, indexer
work or publication. Store its original encrypted signed event, logical request
ID and local receipt time; deduplicate by logical ID. The allocation and reply commit
MUST atomically remove the inbox entry and save its exact reply. Failed lookups
retain inbox work; failed publication retains the outbox reply. A changed access
policy MAY retire saved requests after revalidation. Invalid saved envelopes or
logical IDs MUST stop execution, rather than authorize allocation.

The inbox limit is 1,024 entries and 8 MiB of serialized entry values.
Reaching either limit MUST pause ingress without evicting requests or advancing a
checkpoint past the unaccepted event. The engine drains accepted requests with
publication connections available, then resumes replay when the inbox is empty.
A request that cannot fit even an empty inbox blocks execution explicitly.
Ingress and a single allocation worker run
concurrently so network waits do not prevent durable receipt.

Response replay uses separate checkpoints per relay and protocol kind. A missing
checkpoint requests all retained history. Each live query has a unique ID; only
EOSE for that ID from its relay may commit the query's local start time, after all
EVENTs accepted before that EOSE have been durably saved. Event timestamps MUST NOT move
checkpoints. Query lower bounds are `min(checkpoint, now).saturating_sub(173400)`
seconds to cover gift-wrap backdating and clock skew. CLOSED, timeout, lag and
foreign or stale EOSE MUST NOT checkpoint unseen work. Lag restarts replay.

Completed queries refresh after five minutes; incomplete ones retry after ten
seconds with submission backoff capped at sixty seconds. Relay retention and
result caps remain external assumptions. Valid retained requests absent from the
reply store may be served. Durable replies keep their committed identity and
allocation throughout replay.

`ServiceEngine` owns this lifecycle and the directory lock. `ServiceHandle`
provides stop, network availability hints and status. Stop ceases ingress and
gives active work ten seconds to finish before cancellation; pending work remains
durable. Network suspension cancels active work and closes clients, then replays
on resume. Client cleanup precedes lock release. See
[service integration](DEVELOPMENT.md#service-integration)
for API semantics, phase meanings and qualification limits.

## Commit and publication ordering

Before any outbound publication, atomically commit the exact pending reply and,
for a fresh address, its reservation. A reuse reply references the existing
reservation. A conflicting replacement for the same request ID MUST fail,
including a protocol change. Delivered state may only advance after publication.

Address replies follow this publication order.

```text
durable reservation + pending reply
    -> recovery record accepted by >= 1 recovery relay
    -> response accepted by >= 1 response relay
    -> durable delivered=true
```

The unsupported-feature reply skips the recovery step. Sends have 20-second
deadlines. Zero relay acceptances is failure even if the SDK call returns an
output object. Any ambiguous result or error leaves the reply pending. Once a
persistence error occurs, further issuance and publication MUST stop until storage
is repaired and the process restarted.

Retries MAY create different signed envelopes, ciphertext and timestamps. The
saved application content and logical parent MUST stay unchanged. Relay
acknowledgement records acceptance. Recipient delivery and retention require
separate verification, and retries can produce multiple deliveries. The timer tries one
pending reply every 30 seconds, rotating through the pending set; restart and
inbound replay also trigger retries. New valid requests receive configured
timing jitter (default 1.5–4.5 seconds); pending retries do not.

## Recovery identity and plaintext records

The recovery key MUST use the following derivation.

1. Let `s` be the 32-byte service secret, big-endian.
2. Compute `I = HMAC-SHA512(key="Bitcoin seed", data=s)`. Retain `I[32:64]` as
   the BIP-32 root chain code, but replace the root private scalar with `s`.
3. Derive the single hardened child `695'` (`0x800002b7`).
   `J = HMAC-SHA512(chain_code, 0x00 || s || ser32(0x800002b7))`, with `ser32`
   big-endian. The child scalar is `(parse256(J[0:32]) + parse256(s)) mod n`,
   subject to normal BIP-32 invalid-child checks.
4. Use this child's secret as the Nostr recovery secret; its x-only public key
   is the backup recipient. The service identity remains the backup sender.

Allocation backups are private messages whose plaintext is a JSON object.

| Field | Type and meaning |
| --- | --- |
| `wallet_id` | Wallet identifier string; absent or null only in legacy records |
| `msg_type` | Exact string `AddrRes` |
| `receiver_pubkey` | Requester's public key, canonical hex on output |
| `content_given` | Exact derived address, without the `AddrRes:` prefix |
| `index` | Unsigned child index, at most 2147483647 |
| `timestamp` | Unsigned 64-bit Unix seconds; informational only |

JSON whitespace and field order are insignificant. Readers tolerate additional
fields. Missing required fields or incorrect types are invalid. The configured
outbound protocol selects recovery encryption, defaulting to NIP-17; recovery
reads query both kinds 4 and 1059 addressed to the recovery key, without an author
filter (gift-wrap authors are ephemeral).

History-reading connections MUST authenticate with the derived recovery key when
a relay requires NIP-42. Publication connections use the main service identity;
the recovery message author remains the main service key for both protocols.

Decrypt and authenticate every candidate. Ignore messages not from the original
service identity, malformed or unauthenticated envelopes and records explicitly
bound to another wallet. For matching records, verify type, requester key, index
range and exact address derivation. Legacy records are accepted during missing-
history restoration or when persisted legacy compatibility is enabled; their
addresses MUST match. Canonicalize requester keys and bind accepted legacy
records to the configured wallet ID before conflict checks.

Invalid authenticated matching record plaintext MUST fail startup, including
when another relay succeeds or a local cache exists. It MUST NOT be treated as
mere relay unavailability. Conflicting assignments across any observed matching
records also fail. Exact duplicates may be removed. Records are sorted by index,
timestamp, then requester for stable storage; allocation uses maximum index.

EOSE for the specific subscription marks that relay's query complete. A CLOSED
with `auth-required:` waits for automatic NIP-42 authentication and retries the
same subscription after success; it does not mark history complete. Other CLOSED,
authentication failure, lag, shutdown or timeout before EOSE are incomplete.
Queries have a 10-second deadline; unsubscribe cleanup is bounded to one second.
Every validated allocation seen before interruption MUST participate in a
successful merge, including after a timeout. A missing
local history additionally requires every configured recovery relay to complete
its query and at least one matching record before restoration can commit. A
partial replay MUST NOT initialize or migrate missing allocation history. An
unavailable relay can hold a higher unpaid reservation absent from the other relays.
An intact bound local cache may resume despite all relay queries being unavailable.

The union MUST be validated before committing. Recovery adds history; it MUST
NOT discard local observations, processed IDs or replies. Retained replies MUST pass the same request-ID,
content, derivation and reservation checks as ordinary local-state binding,
before restoration creates a backup or commits state. EOSE is not proof that
the relay retained all records. Relay-only restoration cannot restore logical
request IDs or unpublished pending replies, because allocation backups do not
contain those fields. Thus cross-host replay idempotency requires the local
reply store as well. No implementation can reconstruct unpaid, forgotten
reservations from on-chain scanning.

## Local state schema and lifecycle

`state.json` schema 3 is a JSON object. Integer timestamps are unsigned Unix
seconds. The fixture contains a complete example with a synthetic request ID.

| Field | Type and constraints |
| --- | --- |
| `format_version` | Integer `3`; reader also recognizes `1` and `2` |
| `wallet_id` | Required binding for schemas 2 and 3; absent or null is invalid on bind |
| `address_usage` | Object keyed by address; value `{ "unused": boolean, "checked_at": u64 }` |
| `processed_event_ids` | Object mapping hex envelope or logical IDs to `u64` processing times |
| `recovery_messages` | Array of allocation records above |
| `replies` | Object keyed by hex logical request ID; defaults to `{}` when absent |
| `legacy_recovery` | Boolean, defaults to `false` when absent |
| `inbox` | Required in schema 3; object keyed by hex logical request ID |
| `replay_checkpoints` | Required in schema 3; object mapping `kind:relay-url` to `u64` query-start seconds |

Each inbox entry has `request_id` (hex ID equal to its map key), `event` (the
complete signed encrypted Nostr event object), and `received_at` (`u64` Unix
seconds). Supported event kinds are 4 and 1059; signatures are validated on load and
the inner logical identity is authenticated again before processing. Kind-4
request IDs equal their event IDs. A request MUST NOT coexist in inbox and reply
store. Replay keys use kind `4` or `1059`, a colon and the canonical relay URL,
for example `1059:wss://relay.example/`. Schemas 1 and 2 initialize these maps empty;
missing maps in a schema-3 snapshot are invalid.

Each reply is an object containing `requester` (hex public key), `request_id`
(hex ID equal to the map key), `protocol` (exact JSON enum string **`Nip17`** or
**`Nip04`**), `content` (exact plaintext), `address_index` (index or JSON null),
and `delivered` (boolean). CLI and wire names `nip17` and `nip04` are lowercase;
they MUST NOT be substituted for the JSON enum strings.

An indexed reply MUST match its derived address and a reservation for the same
requester and index. A null-index reply MUST be exactly `is not supported`. Saved
records, reply keys, content and binding MUST be validated before serving.
Processed IDs normally expire after seven days or above 2,048 entries. Unused
observations normally expire after 300 seconds. A corresponding TTL or entry limit of zero
disables that disposable cache. Reservations and logical replies do not expire.

The allocator MUST hold an exclusive directory lock for its lifetime. JSON
writers use a private newly created sibling temp file, write and sync the whole
snapshot, atomically replace `state.json`, and sync the parent directory on Unix.
An abandoned temp file MUST NOT be overwritten or mistaken for committed state;
RASUN skips up to 128 colliding temp names. Unix directory permissions are `0700`
and state-file permissions are `0600`. Final directory, state and lock symlinks
are rejected. The lock covers one directory.

Startup follows the state format and initialization intent.

- A new branch requires explicit `--initialize`, with no existing state. A present state
  cannot be bypassed with this flag.
- Bound schema 3 is validated and resumed, optionally merging relay observations.
- Bound schema 2 is validated and preserved exactly as `state.v2.backup.json`,
  then upgraded to schema 3 with empty ingress maps. Readers without schema-3
  support MUST reject it to preserve its inbox and checkpoints.
- Compatible nonempty schema 1 requires derivation and conflict validation. Preserve the
  exact original as `state.v1.backup.json`, bind and upgrade atomically. Persist
  `legacy_recovery=true`. The backup MUST be fully synced before its final name
  becomes visible and MUST be published without replacing an existing file.
  RASUN uses a same-directory hard link from the private temp file and fails
  closed when the filesystem does not support it. An existing different backup
  MUST NOT be overwritten.
- Missing state or empty unbound schema-1 history normally restores from relays.
  `--migrate-state` explicitly confirms a genuinely empty legacy branch.
- Corrupt, unknown-version or mismatched state MUST be preserved and startup MUST
  fail. Schema-1 files lack a binding to the Nostr service key.

An explicit state directory (CLI before environment) is authoritative. Otherwise
discover XDG state and XDG cache paths; reuse one existing history
in place and reject two distinct histories. Never choose by modification time.
Snapshot rollback or starting another writer can violate allocation safety;
neither is repaired by a fresh indexer query.

## Conformance evidence and remaining assumptions

[Compatibility vectors](../test-vectors/compatibility-vectors.json) cover service
and wallet identities, recovery derivation, boundary child indices, message bytes,
schema-3 state and schema-2 migration. Independent Python calculations verify
cryptographic constants; [core regression tests](../crates/rasun-core/src) consume the fixtures.

Run the [workspace checks](DEVELOPMENT.md#build-and-test). Deployment assumes one
allocator, complete history and an honest indexer on the correct network.
Production qualification follows the
[security requirements](PRIVACY_AND_SECURITY.md#remaining-release-risks).
