#!/bin/sh
# Copyright Morgan Metz
# Licensed under the PolyForm Noncommercial License 1.0.0.
# See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

# Stub sources for every target each crate under crates/ declares, so cargo can read the workspace's
# manifests before any real source is copied in (Dockerfile.api's dependency-cache stage). The
# targets come from each Cargo.toml, not a list kept here: a declared target whose file is missing
# makes every manifest unreadable, and a hand-kept list broke the build each time a crate gained one.
set -eu

for manifest in crates/*/Cargo.toml; do
    dir=${manifest%/Cargo.toml}
    mkdir -p "$dir/src"
    : > "$dir/src/lib.rs"
    echo 'fn main() {}' > "$dir/src/main.rs"
    awk '
        function flush() {
            if (kind != "" && name != "") {
                if (path == "") {
                    if (kind == "bin") path = "src/bin/" name ".rs"
                    else if (kind == "test") path = "tests/" name ".rs"
                    else if (kind == "bench") path = "benches/" name ".rs"
                    else path = "examples/" name ".rs"
                }
                print path
            }
            kind = ""; name = ""; path = ""
        }
        /^[ \t]*\[/ {
            flush()
            if (match($0, /^[ \t]*\[\[(bin|test|bench|example)\]\]/)) {
                kind = $0
                sub(/^[ \t]*\[\[/, "", kind)
                sub(/\]\].*$/, "", kind)
            }
            next
        }
        kind != "" && /^[ \t]*name[ \t]*=/ { v = $0; sub(/^[^"]*"/, "", v); sub(/".*$/, "", v); name = v }
        kind != "" && /^[ \t]*path[ \t]*=/ { v = $0; sub(/^[^"]*"/, "", v); sub(/".*$/, "", v); path = v }
        END { flush() }
    ' "$manifest" | while IFS= read -r target; do
        case $target in
            /* | *..*) echo "stub-targets: refusing target path $target in $manifest" >&2; exit 1 ;;
        esac
        mkdir -p "$dir/$(dirname "$target")"
        echo 'fn main() {}' > "$dir/$target"
    done
done
