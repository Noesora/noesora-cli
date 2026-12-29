#!/bin/sh
# Package a built CLI binary together with the Apache-2.0 LICENSE and NOTICE.
# Usage: scripts/package-release.sh <binary> <output-dir> <asset-name>
set -eu
binary=${1:?binary path}
outdir=${2:?output directory}
asset=${3:-}
case $asset in
  '') echo "package-release: asset name is required" >&2; exit 2 ;;
  -*) echo "package-release: asset name must not start with '-': $asset" >&2; exit 2 ;;
  */*|*..*) echo "package-release: asset name must not contain '/' or '..': $asset" >&2; exit 2 ;;
esac
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
mkdir -p "$outdir"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
cp "$binary" "$stage/$asset"
cp "$root/LICENSE" "$stage/LICENSE"
cp "$root/NOTICE" "$stage/NOTICE"
tar -C "$stage" -czf "$outdir/$asset.tar.gz" "$asset" LICENSE NOTICE
