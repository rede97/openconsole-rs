#!/usr/bin/env bash
# Installed inside an exported SDK. Only run this from a trusted build.
set -euo pipefail
cd "$(dirname "$0")"
id=$(tr -d '\r\n' < active)
[[ $id =~ ^[0-9a-f]{24}$ ]] || { echo 'Invalid Core SDK identifier' >&2; exit 1; }
if ! rustc -vV | diff --strip-trailing-cr "$id/rustc.txt" -; then
    echo 'This SDK requires the exact Rust toolchain and target it was built with.' >&2
    exit 1
fi
triple=$(sed -n 's/^host: //p' "$id/rustc.txt" | tr -d '\r')
sdk=$(cygpath -am "$id")
cat > core.toml <<EOF
[env]
OPENCONSOLE_CORE_SDK = { value = "$sdk", force = true }
[target.$triple]
rustflags = ["-Ctarget-feature=+crt-static", "--extern=openconsole_rs_core=$sdk/libopenconsole_rs_core.rlib", "-Ldependency=$sdk", "-Lnative=$sdk"]
rustdocflags = ["--extern=openconsole_rs_core=$sdk/libopenconsole_rs_core.rlib", "-Ldependency=$sdk", "-Lnative=$sdk"]
EOF
printf 'Core SDK: %s\n' "$(cygpath -am core.toml)"
