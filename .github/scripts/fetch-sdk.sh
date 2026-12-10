#!/usr/bin/env bash
# fetch-sdk.sh <release tag>
#
# Download dev-sdk.tar.zstd from that $SDK_REPO release with gh and unpack it
# into $BUILD_DIR/sdk, giving $BUILD_DIR/sdk/output/{host,staging}.
set -euo pipefail
: "${SDK_REPO:?}" "${BUILD_DIR:?}" "${RUNNER_TEMP:?}"
tag=${1:?release tag}

dl="$RUNNER_TEMP/sdk-download"
mkdir -p "$dl" "$BUILD_DIR/sdk"
gh release download "$tag" --repo "$SDK_REPO" --dir "$dl" \
  --pattern 'dev-sdk.tar.zstd*'
ls -l "$dl"
# A tarball over 2 GiB is published as .part-* pieces.
if [ -e "$dl/dev-sdk.tar.zstd" ]; then
  zstd -dc "$dl/dev-sdk.tar.zstd"
else
  cat "$dl"/dev-sdk.tar.zstd.part-* | zstd -dc
fi | tar -C "$BUILD_DIR/sdk" -xf -
rm -rf "$dl"
ls -l "$BUILD_DIR/sdk/output"
