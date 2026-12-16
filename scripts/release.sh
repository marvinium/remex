#!/usr/bin/env bash
set -euo pipefail
cd "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

REPO=marvinium/remex
TARGETS=(aarch64-apple-darwin x86_64-apple-darwin)
target_dir=${CARGO_TARGET_DIR:-target}
dist="$target_dir/dist"

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
[ -n "$version" ] || { echo "error: Cargo.toml states no version" >&2; exit 1; }

installed=$(rustup target list --installed)
missing=()
for target in "${TARGETS[@]}"; do
  grep -qxF "$target" <<<"$installed" || missing+=("$target")
done
if [ "${#missing[@]}" -gt 0 ]; then
  echo "error: missing Rust targets; run: rustup target add ${missing[*]}" >&2
  exit 1
fi

rm -rf "$dist"
mkdir -p "$dist"
files=()
for target in "${TARGETS[@]}"; do
  cargo build --release --locked --target "$target"
  archive="remex-$target.tar.gz"
  stage="$dist/stage-$target"
  mkdir -p "$stage/skills"
  cp "$target_dir/$target/release/remex" "$stage/remex"
  cp -R skills/remex "$stage/skills/remex"
  COPYFILE_DISABLE=1 tar -czf "$dist/$archive" --exclude .DS_Store -C "$stage" remex skills
  (cd "$dist" && shasum -a 256 "$archive" > "$archive.sha256")
  rm -rf "$stage"
  files+=("$dist/$archive" "$dist/$archive.sha256")
done

echo "Built remex $version in $dist. To publish, run:"
echo "gh release create v$version --repo $REPO --title v$version --generate-notes ${files[*]}"
