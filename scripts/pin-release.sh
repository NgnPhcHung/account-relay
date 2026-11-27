#!/bin/sh
# Pins a published release for plugin users: writes plugins/account-relay/release.env
# and the plugin.json version. Usage: scripts/pin-release.sh <X.Y.Z>
set -eu

DEFAULT_BASE='https://github.com/NgnPhcHung/account-relay/releases/download'
ASSET='account-relay-macos-universal'

fail() {
  printf 'pin-release: %s\n' "$1" >&2
  exit 1
}

version=${1:-}
case $version in '' | *[!0-9.]*) fail 'usage: scripts/pin-release.sh <X.Y.Z>' ;; esac
printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' \
  || fail 'usage: scripts/pin-release.sh <X.Y.Z>'

base=${RELAY_DOWNLOAD_BASE:-$DEFAULT_BASE}
case $base in
  https://*) proto='=https' ;;
  file://*) proto='=file' ;;
  *) fail 'RELAY_DOWNLOAD_BASE must start with https:// or file://' ;;
esac

url="$base/v$version/$ASSET.sha256"
sum_file=$(curl -fsL --proto "$proto" --proto-redir "$proto" "$url") \
  || fail "download failed (curl exit $?): $url"
sha=$(printf '%s\n' "$sum_file" | head -n 1 | cut -d ' ' -f 1)
case $sha in '' | *[!0-9a-f]*) fail "not a sha256: $url" ;; esac
[ "${#sha}" -eq 64 ] || fail "not a sha256: $url"

plugin=$(CDPATH='' cd -P -- "$(dirname -- "$0")/../plugins/account-relay" && pwd -P)
manifest="$plugin/.claude-plugin/plugin.json"
sed "s/\"version\": *\"[^\"]*\"/\"version\": \"$version\"/" "$manifest" > "$manifest.tmp"
grep -q "\"version\": \"$version\"" "$manifest.tmp" || {
  rm -f -- "$manifest.tmp"
  fail "no version field in $manifest"
}
mv -f -- "$manifest.tmp" "$manifest"
printf 'version=%s\nsha256=%s\n' "$version" "$sha" > "$plugin/release.env"
printf 'pinned %s\n' "$version"
