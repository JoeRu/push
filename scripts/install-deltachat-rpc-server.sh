#!/bin/sh
# Install a pinned, checksum-verified deltachat-rpc-server for the Push
# Delta Chat channel.
#
# Usage: scripts/install-deltachat-rpc-server.sh [install-dir]
# Default install dir: $PUSH_HOME/bin (PUSH_HOME defaults to ~/.push).
set -eu

version="2.73.0"
base="https://github.com/chatmail/core/releases/download/v$version"

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)
    asset="deltachat-rpc-server-x86_64-linux"
    sha="f231da493dc6aa26291042d562b16db3ad0a01d4c1aa905b7e27cb3e123f85f6" ;;
  Linux-aarch64 | Linux-arm64)
    asset="deltachat-rpc-server-aarch64-linux"
    sha="7d963f769909003a796dcb8d2d5f30123b0c505e84db24d9bacc39ebb288bc54" ;;
  Darwin-arm64)
    asset="deltachat-rpc-server-aarch64-macos"
    sha="5dc66b3347bbce8ea29422bdfafbc57b6b895ac9b0111c235377a4076f54bb7a" ;;
  Darwin-x86_64)
    asset="deltachat-rpc-server-x86_64-macos"
    sha="9ffce66afe80d073733c4b5db752038a9767821b842e265b42043b99db97ee95" ;;
  *)
    echo "install-deltachat-rpc-server: unsupported platform $(uname -s)-$(uname -m)" >&2
    echo "Install it with: pip install deltachat-rpc-server" >&2
    exit 1 ;;
esac

dir="${1:-${PUSH_HOME:-$HOME/.push}/bin}"
mkdir -p "$dir"
tmp="$(mktemp "$dir/.deltachat-rpc-server.XXXXXX")"
trap 'rm -f "$tmp"' EXIT

curl -fsSL "$base/$asset" -o "$tmp"

if command -v sha256sum >/dev/null 2>&1; then
  actual="$(sha256sum "$tmp" | cut -d' ' -f1)"
else
  actual="$(shasum -a 256 "$tmp" | cut -d' ' -f1)"
fi
if [ "$actual" != "$sha" ]; then
  echo "install-deltachat-rpc-server: checksum mismatch for $asset" >&2
  exit 1
fi

chmod 0755 "$tmp"
mv "$tmp" "$dir/deltachat-rpc-server"
trap - EXIT
echo "installed $dir/deltachat-rpc-server $("$dir/deltachat-rpc-server" --version 2>&1)"
echo "set deltachat.rpc_server = \"$dir/deltachat-rpc-server\" or put $dir on PATH"
