#!/bin/sh
# Writes dist/greet-cli-0.1.0.tar.gz and dist/manifest.json, then prints the
# manifest's SHA-256. Needs GNU tar, gzip and sha256sum.
# Usage: ./pack.sh <https URL the archive will be served from>
set -eu
url=${1:?usage: ./pack.sh <archive url>}
cd "$(dirname "$0")"
archive=dist/greet-cli-0.1.0.tar.gz
mkdir -p dist
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner --mode=0755 \
    -cf - bin/greet.cjs | gzip -n > "$archive"
sha256=$(sha256sum "$archive" | cut -d' ' -f1)
size=$(wc -c < "$archive" | tr -d ' ')
sed -e "s|@URL@|$url|" -e "s|@SHA256@|$sha256|" -e "s|\"@SIZE@\"|$size|" \
    manifest.template.json > dist/manifest.json
sha256sum dist/manifest.json
