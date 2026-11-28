# Development and service integration

## Code ownership

| Package | Responsibilities |
| --- | --- |
| `rasun-core` | Protocol, allocation, persistence, recovery and lifecycle |
| `rasun-cli` | Configuration, state discovery, logging and signals |
| `rasun-ffi` | UniFFI bindings and a dedicated Rust runtime thread |

Hosts supply credentials, state paths, logging and runtime ownership. The core
uses BDK offline with Electrum and sled defaults disabled. The native adapter
runs the non-`Send` engine and Tokio runtime on one worker thread.

## Build and test

Core and CLI declare Rust 1.85; the FFI crate and generator require 1.88.
Run from the repository root.

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets --features rasun-ffi/bindgen --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --features rasun-ffi/bindgen --locked -- -D warnings
git diff --check
```

Cached dependencies permit `--offline`. Tests use temporary state and local
HTTP and WebSocket fixtures requiring loopback access. Qualify declared minimum
compilers separately. See the [Android build guide](../platforms/android/README.md#build-manually)
for cross-compilation and device checks.

Resolve changed dependencies without `--locked`, then inspect `Cargo.lock`.
Use targeted updates. Rebuild bindings and native artifacts after changes to
Rust code or UniFFI configuration.

## Service integration

### Rust lifecycle

Create [ServiceConfig](../crates/rasun-core/src/service.rs) with explicit credentials,
wallet and connection settings. Select `RunMode::Production` or `RunMode::SignetDemo`;
public fixtures require demo mode. Validate delays with `ResponseJitter::try_new`.

`ServiceEngine::create(config)` validates configuration, selects TLS and returns
`(engine, handle)` without opening state or connections. Drive `engine.run().await`
to completion on a local task or runtime thread supporting non-`Send` futures.
Dropping that future cancels execution abruptly.

| Handle method | Behavior |
| --- | --- |
| `request_stop()` | Permanently requests shutdown |
| `set_network_available(false)` | Cancels active work and closes connections while retaining state and its lock |
| `set_network_available(true)` | Reconnects and replays checkpoints |
| `status()` and `subscribe_status()` | Expose coalesced phase, backlog and connection counts |

Dropping all handles requests shutdown; the CLI forwards Ctrl-C and SIGTERM.
Shutdown halts ingress, allows active work up to ten seconds, and preserves
queued work. Await runner completion before reopening state. Synchronous atomic
commits finish once entered.

### Service phases

| Phase | Meaning |
| --- | --- |
| `Starting` | Local startup pending |
| `Recovering` | Recovering allocations or establishing replay |
| `Ready` | A connected response relay completed both protocol history queries |
| `Offline` | Networking suspended or no response relay connected |
| `Blocked` | Execution failed; preserve state and inspect the cause |
| `Stopping` | Cleaning up workers and clients |
| `Stopped` | Shutdown reported; await completion for lock release |

Readiness covers response subscriptions. Qualify indexer freshness, recovery
availability, delivery and retention separately. Coalesced updates can omit
intermediate phases.

### Durable processing and replay

Accepted requests persist before network work. Reservations and exact replies
commit atomically; failed work remains pending. The
[specification](SPEC.md#durable-ingress-and-lifecycle) defines capacity, retry
pacing and checkpoints. Follow its [migration rules](SPEC.md#local-state-schema-and-lifecycle)
when opening state.

## Native API lifecycle

1. Build `ServiceOptions` and call `validate_options`. Use an absolute app-private
   path on Android. Validation opens no state or connections.
2. Await `start_service`, then observe `status` or `next_status`; recovery is asynchronous.
3. Forward connectivity through `set_network_available`, independently of screen changes.
4. Call `request_stop`, await `wait_stopped`, then dispose of the wrapper.
   Kotlin's `stopAndClose` performs this under `NonCancellable`.

`next_status(previous)` coalesces updates and returns `None` after completion
when no newer snapshot exists. Collector cancellation leaves the engine running.
Configuration errors are typed and redacted; runtime failures use `ServiceFailed`.

Run only one allocator per branch across CLI and Android hosts.

## Release verification

Run the workspace checks and `bash scripts/verify-android.sh`. Android verification
covers both native ABIs, APK and AAR builds, lint, dependency reports and 16 KiB
alignment. Add `--device` for native lifecycle, encrypted settings and foreground
service tests on a connected phone or emulator.

Logs are under `target/diagnostics/android-verification` and
`target/diagnostics/android-device`. Live TLS, proxy routing, relay interoperability
and [release risks](PRIVACY_AND_SECURITY.md#remaining-release-risks) require qualification.
