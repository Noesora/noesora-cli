#!/bin/sh
# Package a built CLI binary together with the Apache-2.0 LICENSE and NOTICE.
# Usage: scripts/package-release.sh <binary> <output-dir> <asset-name>
set -eu
binary=${1:?binary path}
outdir=${2:?output directory}
asset=${3:?asset name}
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
mkdir -p "$outdir"
stage=$(mktemp -d)
cp "$binary" "$stage/$asset"
cp "$root/LICENSE" "$stage/LICENSE"
cp "$root/NOTICE" "$stage/NOTICE"
tar -C "$stage" -czf "$outdir/$asset.tar.gz" "$asset" LICENSE NOTICE
rm -rf "$stage"
