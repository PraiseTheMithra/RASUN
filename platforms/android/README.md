# RASUN on Android

The app runs a Bitcoin or Signet responder with a wallet public key and Nostr
identity. It requires Android 8.0 (API 26) or newer on `arm64-v8a` or `x86_64`.

## Set up a responder

1. Select the network, enter the wallet's extended public key and relative path
   (default `m/0`), and use a dedicated receiving branch.
2. Import the branch's Nostr secret or generate one for a new branch. Set response
   and recovery relays, then save settings.
3. Back up the secret, wallet key, path, network and relay configuration outside
   the phone.
4. Choose **Initialize a new receiving branch** only for an unused branch.
   Otherwise start with the saved configuration. Allow notifications.

Wait for **Ready to share addresses**, then use **Copy public request details**.
Share request passwords privately. Advanced settings configure the indexer, SOCKS
proxy, password, PoW, delays and recovery encryption.

Only one device may serve a branch. Wallet identity locks after allocation history
exists; edit connection and access settings while stopped.

## Daily use and recovery

The foreground service survives screen changes. Stop it from the app or
notification. Reopen and start explicitly after reboot or process termination.

Settings use Android Keystore AES-GCM. Settings and plaintext allocation records
live under `noBackupFilesDir/rasun`, excluded from automatic backup. Credentials
must be re-entered on a replacement phone.

Prevent the replaced device from serving the branch, restore the same identity,
wallet and relays, then start. Recovery requires complete records and replay from
every recovery relay. Unpublished work requires local state.
Never initialize an existing branch to bypass unavailable history.

See the [security limitations](../../docs/PRIVACY_AND_SECURITY.md) and
[release checks](../../docs/DEVELOPMENT.md#release-verification).

## Build manually

Use Rust 1.88+ with `rustfmt` and `clippy`, Python 3, JDK 17, SDK platform 37,
Build Tools 36.0.0, NDK r28+ and `cargo-ndk`. Run from the repository root.

```bash
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk --locked
```

Set `ANDROID_HOME` and `ANDROID_NDK_HOME`. Gradle can read `sdk.dir` from the
ignored `local.properties`; native builds require `ANDROID_NDK_HOME`.

```bash
bash scripts/build-android.sh
platforms/android/gradlew -p platforms/android :rasun:assembleRelease :demo:assembleDebug
```

Rebuild Kotlin bindings and both native ABIs after Rust or UniFFI changes.
Gradle requires native entry points matching the generated bindings.
Run `bash scripts/verify-android.sh` for workspace, build, lint and packaging checks;
add `--device` with a phone or emulator. Logs use
`target/diagnostics/android-verification`.

For Kotlin-only changes, `--android-only` reuses native libraries.
`bash scripts/build-android.sh --bindings-only` regenerates Kotlin alone.

| Artifact | Path relative to this directory |
| --- | --- |
| Library | `rasun/build/outputs/aar/rasun-release.aar` |
| App | `demo/build/outputs/apk/debug/demo-debug.apk` |

Install and launch the matching build.

```bash
platforms/android/gradlew -p platforms/android :demo:installDebug
"$ANDROID_HOME/platform-tools/adb" shell am start -n org.rasun.demo/.MainActivity
```

## Library integration

Initialize the system certificate verifier before generated `startService` calls.

```kotlin
RasunAndroid.initialize(context.applicationContext)
```

Direct AAR consumers require the dependencies in the
[library's Gradle configuration](rasun/build.gradle.kts). Follow the
[native lifecycle](../../docs/DEVELOPMENT.md#native-api-lifecycle) for shutdown and disposal.

Store distribution requires review of the declared
[special-use foreground service](https://developer.android.com/develop/background-work/services/fgs/service-types#special-use).

## Device verification

- Run `:demo:connectedDebugAndroidTest` for offline native lifecycle, settings
  encryption, damaged-file handling and foreground restart.
- Send `AddrReq` from an independent client to an isolated Signet responder.
  Verify readiness, wallet derivation, live TLS and relay interoperability.
- Check rotation, process restart, notification stop, connectivity changes and
  interrupted publication. Preserve identity and committed assignments.
- Verify Rust and JNA loading on a 16 KiB-page device, and qualify proxy routing.

## Plugin download troubleshooting

Google Maven is the default. Select a mirror with `RASUN_GOOGLE_MAVEN_URL` or
`-PrasunGoogleMavenUrl=https://YOUR_MIRROR`; the property takes precedence.
Reuse it for builds and installs.
