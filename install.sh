#!/bin/sh

set -eu

REPOSITORY="${PLAND_REPOSITORY:-flamboh/pland}"
INSTALL_DIR="${PLAND_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${PLAND_VERSION:-latest}"

fail() {
  printf 'pland installer: %s\n' "$1" >&2
  exit 1
}

command -v curl >/dev/null 2>&1 || fail "curl is required"
command -v tar >/dev/null 2>&1 || fail "tar is required"

os=$(uname -s)
arch=$(uname -m)

case "$os-$arch" in
  Darwin-arm64) target="aarch64-apple-darwin" ;;
  Darwin-x86_64) target="x86_64-apple-darwin" ;;
  Linux-aarch64|Linux-arm64) target="aarch64-unknown-linux-musl" ;;
  Linux-x86_64|Linux-amd64) target="x86_64-unknown-linux-musl" ;;
  *) fail "unsupported platform: $os $arch" ;;
esac

archive="pland-$target.tar.gz"
if [ "$VERSION" = "latest" ]; then
  release_url="https://github.com/$REPOSITORY/releases/latest/download"
else
  release_url="https://github.com/$REPOSITORY/releases/download/$VERSION"
fi

temp_dir=$(mktemp -d 2>/dev/null || mktemp -d -t pland)
trap 'rm -rf "$temp_dir"' EXIT HUP INT TERM

printf 'Downloading pland for %s…\n' "$target"
curl --proto '=https' --tlsv1.2 -fsSL "$release_url/$archive" -o "$temp_dir/$archive"
curl --proto '=https' --tlsv1.2 -fsSL "$release_url/checksums.txt" -o "$temp_dir/checksums.txt"

expected=$(awk -v file="$archive" '$2 == file { print $1 }' "$temp_dir/checksums.txt")
[ -n "$expected" ] || fail "release checksum is missing for $archive"

if command -v sha256sum >/dev/null 2>&1; then
  actual=$(sha256sum "$temp_dir/$archive" | awk '{ print $1 }')
elif command -v shasum >/dev/null 2>&1; then
  actual=$(shasum -a 256 "$temp_dir/$archive" | awk '{ print $1 }')
else
  fail "sha256sum or shasum is required"
fi

[ "$actual" = "$expected" ] || fail "checksum verification failed for $archive"

tar -xzf "$temp_dir/$archive" -C "$temp_dir"
[ -f "$temp_dir/pland" ] || fail "release archive did not contain pland"

mkdir -p "$INSTALL_DIR"
install -m 755 "$temp_dir/pland" "$INSTALL_DIR/pland"

printf 'Installed pland to %s/pland\n' "$INSTALL_DIR"
"$INSTALL_DIR/pland" --version

case ":$PATH:" in
  *":$INSTALL_DIR:"*) ;;
  *) printf 'Add %s to PATH to run pland from any directory.\n' "$INSTALL_DIR" ;;
esac
