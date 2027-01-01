#!/usr/bin/env bash
# Fetch only the source of TinyASR, at the commit in Cargo.lock, and have
# Cargo use it in place of the repository. That also holds over 1 GB of
# models, which every CI job would otherwise fetch and cache.
# Remove this once TinyASR comes from crates.io.
#
# For CI only: it writes the checkout's Cargo configuration.

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
url=https://github.com/dkaraush/tinyasr
rev="$(sed -n "s|^source = \"git+$url?rev=\([0-9a-f]*\)#.*|\1|p" "$repo_root/Cargo.lock")"
sources="$RUNNER_TEMP/cargo-sources"

git clone --filter=blob:none --no-checkout "$url" "$sources/tinyasr"
cd "$sources/tinyasr"
git sparse-checkout set --no-cone /Cargo.toml /src/
git checkout --detach "$rev"
echo '{"files":{}}' >.cargo-checksum.json

mkdir -p "$repo_root/.cargo"
cat >"$repo_root/.cargo/config.toml" <<EOF
[source."git+$url?rev=$rev"]
git = "$url"
rev = "$rev"
replace-with = "local"

[source.local]
directory = "$sources"
EOF
