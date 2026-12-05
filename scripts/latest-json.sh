#!/bin/sh
# latest-json.sh VERSION SIGNATURE_FILE > latest.json
#
# The file the updater reads (tauri-plugin-updater's static JSON format): the
# newest version, where its executable is, and the signature of that file.
# Used by release-local.sh and by .github/workflows/release.yml.
set -eu

# The one place in the release tooling that names where releases are published.
REPO="unacowa/teleportty"

[ $# -eq 2 ] || { echo "usage: latest-json.sh VERSION SIGNATURE_FILE" >&2; exit 2; }
version="$1"
signature=$(tr -d '\n' < "$2")
[ -n "$signature" ] || { echo "latest-json.sh: $2 is empty" >&2; exit 1; }

cat <<JSON
{
  "version": "$version",
  "notes": "https://github.com/$REPO/releases/tag/v$version",
  "pub_date": "$(date -u +%Y-%m-%dT%H:%M:%SZ)",
  "platforms": {
    "linux-x86_64": {
      "signature": "$signature",
      "url": "https://github.com/$REPO/releases/download/v$version/teleportty-x86_64-linux"
    }
  }
}
JSON
