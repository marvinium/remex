#!/usr/bin/env bash
set -euo pipefail
cd "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

REPO=marvinium/remex
TARGET=aarch64-apple-darwin
LATEST_URL="https://github.com/$REPO/releases/latest/download"
USAGE="usage: scripts/release.sh [--publish vX.Y.Z]"
target_dir=${CARGO_TARGET_DIR:-target}
dist="$target_dir/dist"
archive="remex-$TARGET.tar.gz"

fail() {
  echo "error: $1" >&2
  exit 1
}

sha256_of() {
  shasum -a 256 "$1" | cut -d ' ' -f 1
}

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
[ -n "$version" ] || fail "Cargo.toml states no version"

publish=false
case "$#:${1:-}" in
  0:) ;;
  2:--publish) publish=true tag=$2 ;;
  *) fail "$USAGE" ;;
esac
if $publish; then
  [ "$tag" = "v$version" ] || fail "tag '$tag' is not v$version, the version in Cargo.toml"
fi

rm -rf "$dist"
mkdir -p "$dist"
cargo build --release --locked --target "$TARGET"
stage="$dist/stage"
mkdir -p "$stage/skills"
cp "$target_dir/$TARGET/release/remex" "$stage/remex"
cp -R skills/remex "$stage/skills/remex"
COPYFILE_DISABLE=1 tar -czf "$dist/$archive" --exclude .DS_Store -C "$stage" remex skills
(cd "$dist" && shasum -a 256 "$archive" > "$archive.sha256")
rm -rf "$stage"

if ! $publish; then
  echo "Built Remex $version in $dist. To release it, run: git tag v$version; git push origin main v$version"
  exit 0
fi

gh release create "$tag" --repo "$REPO" --verify-tag --title "$tag" --generate-notes --latest \
  "$dist/$archive" "$dist/$archive.sha256"

latest="$dist/latest"
mkdir -p "$latest"
curl -fsSL --retry 5 --retry-all-errors "$LATEST_URL/$archive" -o "$latest/$archive"
curl -fsSL --retry 5 --retry-all-errors "$LATEST_URL/$archive.sha256" -o "$latest/$archive.sha256"
expected=$(sha256_of "$dist/$archive")
[ "$(sha256_of "$latest/$archive")" = "$expected" ] \
  || fail "the latest release archive does not match $dist/$archive; the site is not published"
[ "$(cut -d ' ' -f 1 "$latest/$archive.sha256")" = "$expected" ] \
  || fail "the latest release sha256 does not match $dist/$archive; the site is not published"
rm -rf "$latest"
echo "Released $tag: $LATEST_URL/$archive matches the local build"

bash scripts/publish-site.sh
