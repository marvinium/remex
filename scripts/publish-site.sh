#!/usr/bin/env bash
set -euo pipefail
cd "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

site="${CARGO_TARGET_DIR:-target}/site"
bash scripts/site.sh "$site"
remote="$(git remote get-url origin)"
revision="$(git rev-parse --short HEAD)"
cd "$site"
rm -rf .git
git init -q -b gh-pages
git add -A
git commit -q -m "site: build of $revision"
git push -f "$remote" gh-pages
rm -rf .git
echo "published $revision to the gh-pages branch of $remote"
