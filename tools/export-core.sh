#!/usr/bin/env bash
# Export a local compiler-matched SDK for Rust consumers that do not build
# native code. Not a stable Rust ABI or part of the public ConPTY ZIP.
set -euo pipefail
cd "$(dirname "$0")/.."
triple=$(rustc -vV | sed -n 's/^host: //p' | tr -d '\r')
case "$triple" in
    x86_64-pc-windows-msvc|aarch64-pc-windows-msvc) ;;
    *) echo "Use the native Windows x64 or ARM64 MSVC Rust toolchain" >&2; exit 1 ;;
esac
mkdir -p target/core-sdk
log=$(mktemp target/core-sdk/build.XXXXXX)
trap 'rm -f "$log"' EXIT
# An unwind-capable rlib can also be used by Rust's test harness. Core has
# no Cargo dependencies, so there is one build script and one library.
CARGO_PROFILE_RELEASE_PANIC=unwind cargo build --locked --release --lib --target-dir target \
    --message-format=json-render-diagnostics > "$log"
out=$(sed -n 's/.*"out_dir":"\([^"]*\)".*/\1/p' "$log" | sed 's|\\\\|/|g')
[[ -n $out && -f $out/headless_host.lib && -f $out/obj/host.res ]] || {
    echo 'Could not locate the active Core build output' >&2; exit 1;
}
manifest=terminal/src/host/exe/openconsole.exe.manifest
rlib=target/release/libopenconsole_rs_core.rlib
# Cargo fingerprints the --extern path, not changes inside a native archive.
# Use a new path for different SDK contents, even with the same compiler.
id=$(sha256sum "$rlib" "$out/headless_host.lib" "$out/obj/host.res" "$manifest" | cut -c1-64 | sha256sum | cut -c1-24)
dir="target/core-sdk/$id"
mkdir -p "$dir"
cp "$rlib" "$out/headless_host.lib" "$out/obj/host.res" "$manifest" LICENSE-Microsoft-Terminal "$dir/"
rustc -vV > "$dir/rustc.txt"
# Consumers can opt into new APIs while still accepting older SDKs.
printf '%s\n' title > "$dir/features"
printf '%s\n' "$id" > target/core-sdk/active
cp tools/configure-core.sh target/core-sdk/
bash target/core-sdk/configure-core.sh
