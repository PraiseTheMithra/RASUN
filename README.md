# RASUN

RASUN helps share Bitcoin receiving addresses through private Nostr messages.
It derives addresses from an extended public key and cannot spend Bitcoin.

Production qualification remains open. Review the
[security limitations](docs/PRIVACY_AND_SECURITY.md) and
[release checks](docs/DEVELOPMENT.md#release-verification) before real-fund use.

## Get RASUN

Install the CLI from a repository checkout.

```bash
cargo install --path crates/rasun-cli --locked
rasun --help
```

Follow the [Android guide](platforms/android/README.md) to build and configure the app.

## Try The Signet Demo

The demo credentials are public; never send real funds to this wallet.

```bash
rasun --demo --nostr-key 0 --initialize --cache-dir ./demo-state
```

Omit `--initialize` to resume.

## Set Up A Wallet

Use one allocator per dedicated receiving branch across all devices. Set `XPUB`
to the wallet's exported extended public key and `NOSTR_KEY` to the responder's
Nostr secret through a secret manager or service settings. Supply the same
configuration on every CLI launch.

RASUN supports native SegWit addresses. Use a mainnet xpub for Bitcoin or a
testnet tpub for Signet. `--derivation-path` is relative to the exported key and
defaults to `m/0`. Verify wallet derivation and its unused-address search limit.

Initialize a **new, never-used receiving branch** once.

```bash
rasun \
  --address-network bitcoin \
  --derivation-path m/0 \
  --cache-dir ./rasun-state \
  --initialize
```

Wait for `ready to accept address requests`. Restart with the same configuration
and data folder, omitting `--initialize`.

## Connection And Privacy Options

Defaults use public Nostr relays and `mempool.space`. These services can observe
connection timing and queried addresses.

| Option | Purpose |
| --- | --- |
| `--nostr-response-relays` | Request and reply relays |
| `--nostr-recovery-relays` | Encrypted allocation backups |
| `--address-indexer-base-url` | Compatible indexer on the wallet's network |
| `--proxy-port` | Local SOCKS proxy for Nostr and indexer requests |
| `--min-request-pow` | Required request proof of work |

Relay lists are quoted, space-separated URLs. Flags override environment
variables; `rasun --help` lists settings and hides secret environment values.

## Backups

`--cache-dir` or `RASUN_CACHE_DIR` selects the data folder. Default locations are
`$XDG_STATE_HOME/rasun`, `~/.local/state/rasun`, then `./.rasun-state`.
RASUN discovers compatible existing histories and prints the selected location.

The folder contains sensitive address assignments and pending work. Back up the
entire folder after RASUN exits. Store the Nostr secret and wallet configuration
separately. Restore only snapshots containing every committed allocation.

### Recover After Losing A Device

1. Prevent the replaced device from serving the branch.
2. Restore its Nostr secret, wallet key, derivation path, network and recovery relays.
3. Restore a complete local backup if available, then start without initialization
   or migration flags.

Without a local backup, start with an empty data folder and the same settings.
Every configured recovery relay must complete replay and retain the full history.
Relay recovery restores published assignments; unpublished work requires local state.

**Never initialize an existing branch to bypass missing history.** On-chain
activity cannot recover unpaid assignments. Retire the branch if its history is incomplete.

## Upgrading Existing Installations

Restart with the same configuration and data folder. Compatible state is validated,
backed up and migrated automatically; omit `--migrate-state` for routine upgrades.
Select conflicting histories with `--cache-dir`. Preserve corrupt or mismatched
files and restore a verified backup rather than resetting state.

## Request An Address

Obtain the responder's public key, response relays, network and access requirements.
Send an exact, case-sensitive `AddrReq` through NIP-17 or NIP-04. Append any
password directly, for example `AddrReqsecret`. The response is

```text
AddrRes:
<receiving address>
```

Assignments are stored by Nostr public key. New requests reuse an assigned address
only after an indexer reports no transaction activity. Send a new private message
to request another reply.

For development and interoperability, see the [developer guide](docs/DEVELOPMENT.md)
and [specification](docs/SPEC.md).
