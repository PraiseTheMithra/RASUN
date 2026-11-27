# RASUN

RASUN is a Rust implementation of ASUN, "Address Sharing Using Nostr".

It listens for private Nostr requests, derives deposit addresses from a BIP-32 extended public key, and replies with an address that has not been observed on-chain. It also keeps a recovery log so the last shared address can be reconstructed after restart.

## What The Service Does

At a high level, RASUN:

1. Accepts an extended public key and derivation path.
2. Connects to a small set of Nostr relays.
3. Receives private requests such as `AddrReq`.
4. Reuses the last address shared with that requester if it is still unused.
5. Otherwise derives a fresh address, returns it, and records the result in a recovery log.

The project is designed to avoid handing the same address to many requesters while still being able to recover state after a crash or restart.

## Features

- NIP-17 private messages by default.
- NIP-04 support for compatibility, fallback, and demos.
- NIP-13 request proof-of-work enforcement.
- Request deduplication across multiple relays.
- Persistent cache for address checks, processed event IDs, and recovery messages.
- Configurable address indexer instead of a hardcoded public explorer.
- SOCKS5h proxy support for both Nostr traffic and address-indexer HTTP lookups.
- Randomized reply delay to reduce simple timing correlation.
- Recovery log replay on startup.

## How It Works

### Startup

On startup, RASUN:

1. Parses the xpub, derivation path, Nostr secret, relay list, privacy settings, and cache settings.
2. Derives a separate recovery key from the main Nostr secret using `m/695h`.
3. Loads the local persistent cache from `<cache-dir>/state.json`.
4. Connects to the configured recovery relays and fetches recovery messages.
5. Rebuilds the latest shared-address index from cached and relay-backed recovery state.
6. Initializes the wallet after that index, or at child index `0` when there is no recovery state yet.
7. Optionally checks whether later wallet addresses were already used outside RASUN.
8. Connects to the response relays and subscribes for private inbound requests.

### Request Handling

When an inbound request arrives, RASUN:

1. Deduplicates by event ID.
2. Validates NIP-13 proof of work if `--min-request-pow` is enabled.
3. Decrypts the request.
4. Applies a randomized delay window before request-triggered network activity.
5. Determines the message type.
6. Reuses the requester's last known address if it is still unused.
7. Otherwise derives a new address, backs it up to the recovery log, and returns it.

### Recovery

Recovery messages are private Nostr messages addressed to the derived recovery key. They let the service rebuild:

- the last shared address index overall
- the last address handed to a specific requester

The recovery state is stored both:

- on the configured recovery relays
- in the local persistent cache

That means the relay set remains the cross-host recovery source, while the local cache improves restart behavior and cold-start resilience.

## Nostr Protocols

### NIP-17

NIP-17 is the default private-message path for newly originated messages.

RASUN uses NIP-17 for:

- normal request/response traffic when the requester used NIP-17
- recovery-log writes by default

Benefits:

- modern encrypted DM flow
- gift wrapping
- better default privacy than legacy NIP-04

### NIP-04

NIP-04 is still supported for:

- legacy clients
- demos and compatibility testing
- fallback if a NIP-17 send attempt fails

Inbound request/response traffic mirrors the requester's protocol. Recovery writes use the configured outbound preference, which defaults to NIP-17.

## Supported Requests

Recognized request strings:

- `AddrReq`
- `AddrReq<reqpass>`
- `DescReq`
- `XpubReq`

Current behavior:

- `AddrReq` returns `AddrRes:\n<address>`
- `DescReq` returns `is not supported`
- `XpubReq` returns `is not supported`
- anything else is ignored

## Address Indexers

RASUN checks whether an address has already been used by querying a configurable address indexer.

Default public endpoints:

- Bitcoin: `https://mempool.space/api`
- Signet: `https://mempool.space/signet/api`

Supported indexer API shapes:

- `esplora-address`
  - GET `/address/<address>`
  - uses `chain_stats.tx_count + mempool_stats.tx_count`
  - this is the default because it is lighter than fetching the whole transaction list
- `esplora-address-txs`
  - GET `/address/<address>/txs`
  - compatible with older explorer-style flows

You can point RASUN at a self-hosted Esplora or mempool/electrs-compatible API with:

```bash
cargo run -- \
  --address-indexer-kind esplora-address \
  --address-indexer-base-url https://indexer.example.com/api
```

The CLI also exposes `--block-explorer-kind` and `--block-explorer-base-url` as visible aliases for the same settings.

## Cache And Persistent State

The local cache lives at:

```text
<cache-dir>/state.json
```

By default `cache-dir` resolves to:

- `$XDG_CACHE_HOME/rasun`
- otherwise `$HOME/.cache/rasun`
- otherwise `./.rasun-cache`

The cache stores:

- address-usage lookups
- processed inbound event IDs
- recovery messages

On Unix, RASUN now tightens local permissions for this state:

- cache directory: `0700`
- state file: `0600`

### Address Usage Cache

`--address-cache-ttl-secs` controls how long indexer responses are reused.

Default:

- `300` seconds

This lowers repeated HTTP lookups for the same address and reduces both latency and correlation surface.

### Processed Event Cache

`--processed-event-cache-ttl-secs` and `--processed-event-cache-limit` control inbound event dedupe persistence.

Defaults:

- TTL: `604800` seconds
- limit: `2048`

This prevents duplicate replies when the same event is delivered by multiple relays or after restart.

### Recovery Cache

Recovery messages are mirrored locally after fetch and after successful backup writes. This lets the service restart with warm state even if relays are slow or temporarily unavailable.

## Privacy And Security Model

RASUN improves privacy, but it does not make address sharing magically anonymous. The main concerns are:

- relay-level metadata and timing
- correlation between inbound requests and outbound address-indexer traffic
- local exposure of recovery state or operator secrets
- address reuse if the same wallet is used outside RASUN

Implemented mitigations:

- NIP-17 is the default private-message protocol.
- NIP-04 remains available only for compatibility and fallback.
- Request-triggered work is delayed by a randomized response window by default.
- NIP-17 payloads already benefit from NIP-44 padding, which partially obscures plaintext length.
- Address-indexer HTTP requests can use the same SOCKS5h proxy as Nostr traffic.
- Address checks are cached to reduce repeated outbound lookups.
- Self-hosted custom indexers are supported.
- Processed inbound events are cached to prevent duplicate responses.
- Cache state is persisted with restrictive permissions on Unix.
- User-supplied Nostr secrets are no longer echoed back on startup.
- Optional NIP-13 proof of work can make unsolicited scraping or spam more expensive.

Remaining risks:

- relays still see connection metadata unless you use a privacy-preserving network path
- response jitter reduces simple correlation but does not defeat a global observer
- NIP-17 still leaks only a limited amount of message-size information; NIP-04 leaks more because it does not have NIP-44-style padding
- self-hosting your indexer is better than relying on a public explorer
- an xpub still reveals wallet structure and future addresses within that branch
- the recovery log is sensitive and should only be sent to relays you trust for that role
- NIP-04 has weaker privacy properties than NIP-17 and should be kept as a fallback path
The detailed assessment lives in [docs/PRIVACY_AND_SECURITY.md](docs/PRIVACY_AND_SECURITY.md).

## Configuration

### Core Wallet Settings

- `--extended-public-key`
- `--derivation-path`
- `--address-network bitcoin|signet`
- `--reqpass`

### Nostr Settings

- `--nostr-key`
- `--nostr-response-relays`
- `--nostr-recovery-relays`
- `--outbound-protocol nip17|nip04`

### Privacy And Abuse Controls

- `--proxy-port`
- `--min-request-pow`
- `--response-delay-min-ms`
- `--response-delay-max-ms`

### Address Indexer Settings

- `--address-indexer-kind`
- `--address-indexer-base-url`

### Cache Settings

- `--cache-dir`
- `--address-cache-ttl-secs`
- `--processed-event-cache-ttl-secs`
- `--processed-event-cache-limit`

## Running

Minimal run:

```bash
cargo run
```

More explicit example:

```bash
cargo run -- \
  --extended-public-key <your_xpub> \
  --derivation-path m/0 \
  --nostr-key <your_nsec_or_hex_secret> \
  --nostr-response-relays "wss://relay.damus.io wss://relay.snort.social" \
  --nostr-recovery-relays "wss://relay.damus.io wss://relay.snort.social" \
  --address-network signet \
  --outbound-protocol nip17 \
  --proxy-port 9050 \
  --address-indexer-kind esplora-address \
  --address-indexer-base-url https://mempool.space/signet/api \
  --reqpass secret
```

Self-hosted privacy-oriented example:

```bash
cargo run -- \
  --extended-public-key <your_xpub> \
  --nostr-key <your_nsec_or_hex_secret> \
  --proxy-port 9050 \
  --nostr-response-relays "wss://relay1.example wss://relay2.example" \
  --nostr-recovery-relays "wss://recovery1.example wss://recovery2.example" \
  --address-indexer-kind esplora-address \
  --address-indexer-base-url https://indexer.example.com/api \
  --min-request-pow 16 \
  --response-delay-min-ms 1500 \
  --response-delay-max-ms 4500
```

To inspect every supported option:

```bash
cargo run -- --help
```

## Operational Notes

- If `--nostr-key` is omitted, RASUN generates a fresh Nostr identity and prints the generated secret once at startup.
- If `--nostr-key` is supplied, the service prints the public keys but hides the provided secret.
- If later wallet addresses were already used outside RASUN, the service prints a warning and advances until it finds the next unused address.
- If an address-indexer request fails, startup and request handling continue where possible, but no fresh unused-address decision can be made from that failed lookup.
- Fewer response relays usually improve privacy. Recovery relays can be broader because they serve a different durability role.

## Project Layout

- `src/main.rs`: runtime bootstrap, request loop, address response flow
- `src/responder.rs`: ASUN request classification and inbound notification handling
- `src/communication.rs`: NIP-17/NIP-04 composition, parsing, and send helpers
- `src/recovery.rs`: recovery message model and relay-backed replay
- `src/wallet.rs`: wallet derivation and address-usage checks
- `src/indexer.rs`: configurable address-indexer backends
- `src/privacy.rs`: response jitter and related helpers
- `src/cache.rs`: in-memory and persistent cache state
- `src/args.rs`: CLI parsing and defaults

## Development

Format:

```bash
cargo fmt --all
```

Run tests:

```bash
cargo test --locked --offline
```

The current suite covers:

- NIP-17 and NIP-04 communication
- NIP-13 proof-of-work checks
- recovery message round-trips
- cache persistence and permissions
- address-indexer parsing and configuration
- response-jitter bounds
- request/response flow behavior
