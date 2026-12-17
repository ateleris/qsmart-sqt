#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Ateleris GmbH
# SPDX-License-Identifier: ESA-PL-permissive-2.4
# Runs inside the ci build image (ci/Dockerfile); cwd is the repo checkout.
# Builds the static release binaries and packages them into dist/:
#   sqt-reporter-<version>-x86_64-linux-musl.tar.gz   binary + LICENSE + NOTICE + README.md
#   sqt-runner-<version>-x86_64-linux-musl.tar.gz     binary + LICENSE + NOTICE + README.md
#   sqt-reporter-<version>.cdx.json, sqt-runner-<version>.cdx.json   (from sbom/)
#   bin/sqt-reporter, bin/sqt-runner                  build context for the images
#
# Usage: ci/release-build.sh <version>   (version without the leading "v")
# Expects ci/supply-chain.sh to have written sbom/. SOURCE_DATE_EPOCH (the tag
# commit time) fixes the archive timestamps so the tarballs are reproducible.
# Expects SQT_BUILD_DESCRIBE and SQT_BUILD_COMMIT to name the released tag and
# commit: the build image has no git, so the release workflow passes them, and
# the binaries carry them (SRS-CDR-001).
set -euo pipefail

VERSION="${1:?usage: release-build.sh <version>}"
TARGET=x86_64-unknown-linux-musl
: "${SOURCE_DATE_EPOCH:?set SOURCE_DATE_EPOCH to the tag commit time}"
: "${SQT_BUILD_DESCRIBE:?set SQT_BUILD_DESCRIBE to git describe of the released commit}"
: "${SQT_BUILD_COMMIT:?set SQT_BUILD_COMMIT to the released commit}"

# The tag must match the crate versions.
for crate in sqt-types sqt-reporter sqt-runner; do
  v=$(sed -n 's/^version = "\(.*\)"/\1/p' "$crate/Cargo.toml" | head -1)
  if [ "$v" != "$VERSION" ]; then
    echo "::error::$crate is version $v, tag says $VERSION" >&2
    exit 1
  fi
done

# Keep build paths out of the binaries.
export RUSTFLAGS="--remap-path-prefix=$PWD=/build --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"
cargo build --locked --release --target "$TARGET" --bin sqt-reporter --bin sqt-runner

TARGET_DIR="${CARGO_TARGET_DIR:-target}"
rm -rf dist && mkdir -p dist/bin
for bin in sqt-reporter sqt-runner; do
  install -m 0755 "$TARGET_DIR/$TARGET/release/$bin" "dist/bin/$bin"
  # SRS-CDR-001: the release identifier and the delivered artefact must name
  # the same commit, so the binary must print the stamp it was built with.
  stamp=$("dist/bin/$bin" --version)
  for expected in "$SQT_BUILD_DESCRIBE" "$SQT_BUILD_COMMIT"; do
    case "$stamp" in
      *"$expected"*) ;;
      *)
        echo "::error::$bin --version does not name '$expected': $stamp" >&2
        exit 1
        ;;
    esac
  done
  # A dynamically linked binary lists its libraries as "name => path".
  if ldd "dist/bin/$bin" 2>&1 | grep -q '=>'; then
    echo "::error::$bin is dynamically linked:" >&2
    ldd "dist/bin/$bin" >&2
    exit 1
  fi

  stage="dist/stage/$bin-$VERSION"
  mkdir -p "$stage"
  cp "dist/bin/$bin" LICENSE NOTICE README.md "$stage/"
  tar --sort=name --mtime="@$SOURCE_DATE_EPOCH" --owner=0 --group=0 --numeric-owner \
    -C dist/stage -cf - "$bin-$VERSION" | gzip -n -9 > "dist/$bin-$VERSION-x86_64-linux-musl.tar.gz"

  cp "sbom/$bin.cdx.json" "dist/$bin-$VERSION.cdx.json"
done
cp LICENSE NOTICE dist/bin/
rm -rf dist/stage
# This runs as root in the container; the image step runs on the runner host.
chmod -R a+rwX dist
ls -l dist dist/bin
