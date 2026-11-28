#!/usr/bin/env bash
# Explicit operator-run verification; no public relays or indexers are contacted.
set -euo pipefail

PROJECT_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$PROJECT_ROOT"

RESOLVE=false
DEVICE=false
ANDROID_ONLY=false
for argument in "$@"; do
    case "$argument" in
        --resolve) RESOLVE=true ;;
        --device) DEVICE=true ;;
        --android-only) ANDROID_ONLY=true ;;
        *) printf '%s\n' 'Usage: bash scripts/verify-android.sh [--resolve] [--device] [--android-only]' >&2; exit 2 ;;
    esac
done

if "$ANDROID_ONLY" && "$RESOLVE"; then
    printf '%s\n' '--android-only cannot be combined with --resolve; dependency changes require a full native build.' >&2
    exit 2
fi

: "${ANDROID_HOME:?Set ANDROID_HOME to the installed Android SDK directory}"
: "${ANDROID_NDK_HOME:?Set ANDROID_NDK_HOME to the installed Android NDK directory}"

LOG_DIR="$PROJECT_ROOT/target/diagnostics/android-verification"
mkdir -p "$LOG_DIR"

run_check() {
    local label="$1"
    shift
    printf 'Running %s; log: %s/%s.log\n' "$label" "$LOG_DIR" "$label"
    if "$@" > "$LOG_DIR/$label.log" 2>&1; then
        printf 'PASS %s\n' "$label"
    else
        local status=$?
        tail -n 60 "$LOG_DIR/$label.log" >&2
        printf 'FAIL %s (exit %s)\n' "$label" "$status" >&2
        return "$status"
    fi
}

if "$RESOLVE"; then
    # Restrict resolution to the reviewed security/runtime and binding packages.
    # Inspect the resulting Cargo.lock diff before committing it.
    run_check dependency-resolution cargo update \
        -p uniffi -p rustls -p tokio -p rustls-webpki -p rustls-pki-types \
        -p rustls-platform-verifier -p aws-lc-rs -p aws-lc-sys \
        -p webpki-roots@1 -p webpki-root-certs \
        -p hyper -p hyper-util -p zeroize -p url -p negentropy -p tungstenite
    run_check remaining-security-resolution cargo update \
        -p quinn-proto -p quinn-udp -p secp256k1@0.29 -p rand@0.10
fi

if "$ANDROID_ONLY"; then
    # Reuse the previously verified native libraries for Kotlin/config-only edits.
    # Regenerate Kotlin so changed UniFFI platform settings are always applied.
    run_check kotlin-bindings bash scripts/build-android.sh --bindings-only
else
    run_check rust-check cargo check --workspace --all-targets --features rasun-ffi/bindgen --locked
    run_check rust-tests cargo test --workspace --locked
    run_check rust-clippy cargo clippy --workspace --all-targets --features rasun-ffi/bindgen --locked -- -D warnings
    run_check rust-format cargo fmt --all -- --check
    run_check android-rust-dependencies cargo tree --locked --target aarch64-linux-android -p rasun-ffi --edges normal
    run_check native-build bash scripts/build-android.sh
fi

GRADLE_ARGUMENTS=(-p platforms/android --console=plain)
if [[ -n "${RASUN_GOOGLE_MAVEN_URL:-}" ]]; then
    GRADLE_ARGUMENTS+=("-PrasunGoogleMavenUrl=$RASUN_GOOGLE_MAVEN_URL")
fi
run_check android-build platforms/android/gradlew "${GRADLE_ARGUMENTS[@]}" \
    :rasun:assembleRelease :demo:assembleDebug :demo:assembleDebugAndroidTest \
    :rasun:lintRelease :demo:lintDebug
run_check android-dependencies platforms/android/gradlew "${GRADLE_ARGUMENTS[@]}" \
    :demo:dependencies --configuration debugRuntimeClasspath

APK="$PROJECT_ROOT/platforms/android/demo/build/outputs/apk/debug/demo-debug.apk"
AAR="$PROJECT_ROOT/platforms/android/rasun/build/outputs/aar/rasun-release.aar"
run_check native-packaging python3 scripts/check-android-artifacts.py "$AAR" "$APK"
run_check zip-alignment "$ANDROID_HOME/build-tools/36.0.0/zipalign" -c -P 16 4 "$APK"

if "$DEVICE"; then
    run_check android-device platforms/android/gradlew "${GRADLE_ARGUMENTS[@]}" :demo:connectedDebugAndroidTest
else
    printf '%s\n' 'Device tests were not run. Connect a phone/emulator and repeat with --device.'
fi

printf 'Verification logs: %s\n' "$LOG_DIR"
printf '%s\n' 'Passing builds and offline lifecycle tests do not establish live TLS/proxy/relay behavior or clear outstanding dependency advisories.'
