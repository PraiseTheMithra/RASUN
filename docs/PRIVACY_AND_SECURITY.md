# Privacy And Security Assessment

This document describes the main privacy and security properties of RASUN as currently implemented.

## Threat Model

RASUN is a networked address responder. That means its privacy surface is broader than "can someone read the message body?"

Relevant observers include:

- Nostr relays carrying request and recovery traffic
- blockchain indexers or block explorers used for address-usage checks
- local users or processes on the same machine
- a request sender trying to learn more than the returned address

The project is mainly trying to reduce:

- reuse of already-exposed deposit addresses
- accidental identity linkage caused by naive network behavior
- duplicated replies across relays
- loss of recovery state after restart

It does not try to solve:

- global passive traffic analysis
- xpub privacy if the xpub itself is compromised
- the broader privacy model of the operator's Bitcoin wallet outside the configured derivation branch

## Issues Assessed

### 1. Direct Public Explorer Correlation

Previous behavior:

- address checks were effectively tied to a fixed public explorer flow
- those requests were not routed through the configured proxy path

Why this matters:

- a public explorer can learn which addresses are being checked
- timing between inbound Nostr requests and outbound explorer lookups can leak activity patterns

Mitigations now implemented:

- address checks are routed through a configurable address-indexer abstraction
- the HTTP client can use the configured SOCKS5h proxy
- operators can point RASUN at a self-hosted Esplora-compatible backend
- address-check results are cached to reduce repeated lookups

Operational recommendation:

- prefer a self-hosted indexer
- if you use a public endpoint, use `--proxy-port`

### 2. Request/Response Timing Correlation

Current concern:

- even with encrypted DMs, very fast request-triggered responses are easy to correlate

Mitigations now implemented:

- RASUN applies a randomized response-delay window before request-triggered work
- the default window is currently 1.5 to 4.5 seconds
- operators can tune or disable it with `--response-delay-min-ms` and `--response-delay-max-ms`

Limits:

- this helps against simple timing correlation
- it does not defeat a powerful observer that sees every hop

### 3. Legacy NIP-04 Compatibility Risk

Current concern:

- NIP-04 exists for compatibility, but it is not the preferred privacy path
- NIP-04 does not get the NIP-44 padding behavior that the NIP-17 path benefits from

Mitigations now implemented:

- NIP-17 is the default for newly originated traffic
- NIP-04 is preserved only for inbound compatibility and send fallback

Operational recommendation:

- keep clients on NIP-17 wherever possible

### 3a. Fake Chat Padding Assessment

Idea assessed:

- append human-looking chat text or random suffixes to ASUN messages so their plaintext size looks less distinctive

Why this was not implemented:

- NIP-17 already uses NIP-44 encryption, and NIP-44 includes built-in padding, so the default path already reduces exact length leakage
- the ASUN request and response strings are machine-parsed, so arbitrary suffix text would break interoperability unless every participant implemented the same framing rules
- using fake "normal chat" text would leak confusing junk into generic Nostr DM clients and could make the traffic more suspicious rather than less
- there is no standard Nostr convention for disguising application payloads by appending fake conversation text to the plaintext

Decision:

- do not append fake chat text or random suffixes
- prefer NIP-17 over NIP-04 whenever possible
- rely on NIP-44 padding, response jitter, proxying, and relay hygiene for the safer privacy baseline

### 4. Duplicate Delivery Across Relays

Current concern:

- the same event can arrive more than once from different relays or after restart

Mitigations now implemented:

- processed inbound event IDs are persisted
- the responder will not reply repeatedly to the same event while the dedupe window is active

Why this matters:

- repeated replies leak more metadata
- duplicate responses also create noisy operational behavior

### 5. Sensitive Local State

Current concern:

- the local cache contains recovery state and activity metadata

Mitigations now implemented:

- persistent state is stored in a dedicated cache file
- on Unix, the cache directory is restricted to `0700`
- on Unix, the state file is restricted to `0600`

Operational recommendation:

- treat the cache directory as sensitive
- include it in local system-hardening and backup decisions

### 6. Secret Echoing On Startup

Previous behavior:

- supplied Nostr secrets were echoed to stdout at startup

Why this matters:

- terminal logs and shells are often less protected than the secret material itself

Mitigation now implemented:

- generated secrets are printed once so the operator can capture them
- externally supplied secrets are no longer echoed back

Operational recommendation:

- provide `--nostr-key` explicitly in production
- if you let RASUN generate a key, store it immediately and rotate intentionally rather than accidentally

## Remaining Risks

These are still important to understand:

- relays can still observe connection metadata and event timing
- the recovery log remains sensitive because it links requesters to handed-out addresses
- any compromised xpub reveals the monitored branch structure
- using the same wallet outside RASUN can erode the privacy model
- public indexers remain a trust and metadata leak point even when proxied

## Recommended Deployment Posture

For the strongest practical setup in this project's current shape:

1. Use NIP-17 as the default outbound protocol.
2. Use a small set of relays for response traffic.
3. Use a separate, carefully chosen relay set for recovery traffic.
4. Route traffic through Tor or another SOCKS proxy with `--proxy-port`.
5. Use a self-hosted Esplora-compatible indexer with `--address-indexer-base-url`.
6. Leave reply jitter enabled unless you have a strong operational reason not to.
7. Enable `--min-request-pow` if the responder is exposed to unsolicited traffic.
8. Keep the wallet branch dedicated to RASUN instead of mixing it with unrelated workflows.

## Summary

RASUN is now materially better than the older codebase in a few concrete ways:

- less direct indexer leakage
- less trivial timing correlation
- better local-state protection
- better replay resistance
- fewer unnecessary secret disclosures

The remaining privacy boundary is mostly operational rather than purely code-level: relay choice, proxying, wallet hygiene, and whether you rely on public infrastructure still matter a lot.
