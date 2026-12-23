#!/usr/bin/env bash
# Run in Git Bash at the repository root with the matching native toolchain.
set -euo pipefail

tag=$(tr -d '\r\n' < terminal.version)
asset=Microsoft.Windows.Console.ConPTY.1.25.260930003.nupkg
package_sha256=6d6f8b008c655d814c498d8205d4012dcd4d0b6dfc1096461d0a185d1e3caf03
arch=${1:?expected x64 or arm64}
case "$arch" in
    x64)   dll_sha256=feeef341d891643c62d30b6b07800bc70f0bc148f44cb8c3bee84aa557ae805a ;;
    arm64) dll_sha256=151a02355227710c20c9f8f1eaf68ac4668aa09cdc921adc7ec661804d8eb1bf ;;
    *) echo "Unsupported architecture: $arch" >&2; exit 1 ;;
esac
archive=openconsole-rs-windows-$arch.zip

cargo build --release --locked --bin OpenConsole
bsdtar="${SYSTEMROOT:-$SystemRoot}/System32/tar.exe"
mkdir -p target/package target/dist
curl.exe --fail --silent --show-error --location --proto '=https' --proto-redir '=https' \
    "https://github.com/microsoft/terminal/releases/download/$tag/$asset" -o "target/$asset"
echo "$package_sha256  target/$asset" | sha256sum --check
# Do not extract Microsoft's OpenConsole.exe or any other architecture.
"$bsdtar" -xOf "target/$asset" "runtimes/win-$arch/native/conpty.dll" > target/package/conpty.dll
echo "$dll_sha256  target/package/conpty.dll" | sha256sum --check
cp target/release/OpenConsole.exe LICENSE-Microsoft-Terminal target/package/
MSYS2_ARG_CONV_EXCL='*' cmd.exe /d /c 'tools\verify-conpty.cmd' "$arch"

# conpty.dll is a verified test fixture, not part of this distribution.
"$bsdtar" -a -cf "target/dist/$archive" -C target/package OpenConsole.exe LICENSE-Microsoft-Terminal
(cd target/dist && sha256sum "$archive" > "$archive.sha256")
