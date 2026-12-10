#!/usr/bin/env bash
# sdk-run.sh <command> [args...]
#
# Run a command in the repo inside the $IMAGE container, with the SDK from
# $BUILD_DIR/sdk/output mounted read-only at /work/output and .envrc loaded
# by direnv, so cargo cross-builds for aarch64 against the SDK sysroot.
# $BUILD_DIR/cargo and $BUILD_DIR/target hold the cargo home and target dir.
# Variables named in $SDK_RUN_PASS_ENV (space-separated) are passed through
# by name, so their values never appear on a command line.
set -euo pipefail
: "${IMAGE:?}" "${BUILD_DIR:?}"
repo=$(git rev-parse --show-toplevel)

pass_env=()
for name in ${SDK_RUN_PASS_ENV:-}; do
  pass_env+=(-e "$name")
done

# The image's entrypoint creates a user as root; bypass it and run as the
# caller's user so every file written stays the caller's.
exec docker run --rm \
  --entrypoint bash \
  --user "$(id -u):$(id -g)" \
  -e HOME=/tmp \
  -e CARGO_HOME=/work/cargo \
  -e RUSTUP_HOME=/opt/rustup \
  -e CARGO_TARGET_DIR=/work/target \
  -e BUILDROOT_OUTPUT=/work/output \
  "${pass_env[@]}" \
  -v "$BUILD_DIR/sdk/output":/work/output:ro \
  -v "$BUILD_DIR/cargo":/work/cargo \
  -v "$BUILD_DIR/target":/work/target \
  -v "$repo":/work/rk-libs-rs \
  -w /work/rk-libs-rs \
  "$IMAGE" \
  -euo pipefail -c '
    direnv allow .
    # .envrc turns on incremental builds, which only bloat the cache here.
    exec direnv exec . env CARGO_INCREMENTAL=0 "$@"
  ' bash "$@"
