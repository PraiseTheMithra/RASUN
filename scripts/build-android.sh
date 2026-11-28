#!/usr/bin/env bash
set -euo pipefail

# Run explicitly after resolving the workspace lockfile; see docs/DEVELOPMENT.md.
PROJECT_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$PROJECT_ROOT"

BINDINGS_ONLY=false
for argument in "$@"; do
    case "$argument" in
        --bindings-only) BINDINGS_ONLY=true ;;
        *) printf '%s\n' 'Usage: bash scripts/build-android.sh [--bindings-only]' >&2; exit 2 ;;
    esac
done

if ! "$BINDINGS_ONLY"; then
    : "${ANDROID_NDK_HOME:?Set ANDROID_NDK_HOME to your installed Android NDK directory}"
    if ! command -v cargo-ndk >/dev/null 2>&1; then
        printf '%s\n' 'Install cargo-ndk first; see docs/DEVELOPMENT.md.' >&2
        exit 1
    fi
fi

GENERATED_DIR="$PROJECT_ROOT/platforms/android/generated"
mkdir -p "$GENERATED_DIR/kotlin" "$GENERATED_DIR/jniLibs"
RUST_TARGET_DIR="$(cargo metadata --locked --no-deps --format-version 1 | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"
RUST_HOST="$(rustc -vV | python3 -c 'import sys; print(next(line.split(": ", 1)[1].strip() for line in sys.stdin if line.startswith("host: ")))')"
HOST_BUILD_DIR="$RUST_TARGET_DIR/$RUST_HOST/debug"

# A host library is used for metadata extraction; the Android app ships the
# separate cross-compiled library, built below from the same locked workspace.
cargo build --locked -p rasun-ffi --features bindgen --target "$RUST_HOST"
case "$(uname -s)" in
    Linux*) HOST_LIBRARY="$HOST_BUILD_DIR/librasun_ffi.so" ;;
    Darwin*) HOST_LIBRARY="$HOST_BUILD_DIR/librasun_ffi.dylib" ;;
    *) printf '%s\n' 'Run this script on Linux or macOS.' >&2; exit 1 ;;
esac
"$HOST_BUILD_DIR/rasun-bindgen" generate \
    --library "$HOST_LIBRARY" \
    --language kotlin \
    --config crates/rasun-ffi/bindgen.toml \
    --no-format \
    --out-dir "$GENERATED_DIR/kotlin"

if "$BINDINGS_ONLY"; then
    printf '%s\n' 'Kotlin bindings generated from the host library.'
    exit 0
fi

cargo ndk --platform 26 -t arm64-v8a -t x86_64 \
    -o "$GENERATED_DIR/jniLibs" \
    build --locked --release -p rasun-ffi --lib

printf '%s\n' 'Android native libraries and Kotlin bindings generated.' \
    'Next: cd platforms/android && ./gradlew :rasun:assembleRelease :demo:assembleDebug' \
    'Set RASUN_GOOGLE_MAVEN_URL if your connection needs a Google Maven mirror.'
