#!/bin/sh
# release-local.sh VERSION
#
# Build a release on this machine and put its four files into dist/:
#   teleportty-x86_64-linux       the executable (also what the updater downloads)
#   teleportty-x86_64-linux.sig   its signature, made with the release key
#   latest.json                   what the updater asks for
#   install.sh                    the first-install helper
# Nothing is uploaded; the command to publish is printed at the end.
#
# The release key is ~/.tauri/teleportty.key (override: TELEPORTTY_SIGNING_KEY;
# its password, if it has one: TAURI_SIGNING_PRIVATE_KEY_PASSWORD). Its public
# half is plugins.updater.pubkey in src-tauri/tauri.conf.json.
#
# Note: an executable built here needs a glibc at least as new as this
# machine's. Releases for others should come from the GitHub workflow, which
# builds on an older Ubuntu.
set -eu

[ $# -eq 1 ] || { echo "usage: release-local.sh VERSION   (e.g. 0.1.0)" >&2; exit 2; }
version="${1#v}"
root=$(cd "$(dirname "$0")/.." && pwd)
key="${TELEPORTTY_SIGNING_KEY:-$HOME/.tauri/teleportty.key}"
name="teleportty-x86_64-linux"

die() { echo "release-local.sh: $*" >&2; exit 1; }

[ -f "$key" ] || die "no signing key at $key"
grep -q "^version = \"$version\"\$" "$root/src-tauri/Cargo.toml" \
    || die "src-tauri/Cargo.toml is not at version $version"
grep -q "\"version\": \"$version\"" "$root/src-tauri/tauri.conf.json" \
    || die "src-tauri/tauri.conf.json is not at version $version"

(cd "$root/src-tauri" && cargo build --release)

mkdir -p "$root/dist"
cd "$root/dist"
rm -f "$name" "$name.sig" latest.json install.sh
cp "$root/src-tauri/target/release/teleportty" "$name"
[ "$("./$name" --version)" = "teleportty $version" ] || die "the built executable does not report $version"

# writes $name.sig
cargo tauri signer sign -f "$key" -p "${TAURI_SIGNING_PRIVATE_KEY_PASSWORD:-}" "$name" >/dev/null
[ -s "$name.sig" ] || die "signing did not produce $name.sig"

sh "$root/scripts/latest-json.sh" "$version" "$name.sig" > latest.json
cp "$root/install.sh" install.sh

echo "dist/ is ready:"
ls -l "$name" "$name.sig" latest.json install.sh
echo
echo "To publish (not run by this script):"
echo "  gh release create v$version --title v$version --generate-notes \\"
echo "    dist/$name dist/$name.sig dist/latest.json dist/install.sh"
