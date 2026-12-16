#!/usr/bin/env bash
set -euo pipefail
cd "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

site_url=https://remex.run
skill=skills/remex/SKILL.md
references_dir=skills/remex/references
references=(setup configuration contract security troubleshooting)

fill() {
  python3 -I -c 'import sys, pathlib as p
src, dst, root, site_url = sys.argv[1:]
page = p.Path(src).read_text()
for part in ("head", "nav", "footer"):
    page = page.replace("@" + part.upper() + "@", p.Path("site/" + part + ".html").read_text().rstrip("\n"))
page = page.replace("@ROOT@", root).replace("@SITE_URL@", site_url)
p.Path(dst).parent.mkdir(parents=True, exist_ok=True)
p.Path(dst).write_text(page)' "$@" "$site_url"
}

fail() {
  echo "error: $1" >&2
  exit 1
}

[[ -f "$skill" ]] || fail "$skill is missing"
for name in "${references[@]}"; do
  [[ -f "$references_dir/$name.md" ]] || fail "$references_dir/$name.md is missing"
done
for source in "$references_dir"/*.md; do
  name="$(basename "$source" .md)"
  [[ " ${references[*]} " == *" $name "* ]] || fail "$source is not in the references list of scripts/site.sh"
done

out="${1:-target/site}"
rm -rf "$out"
fill site/index.html "$out/index.html" ''
cp site/site.css site/replay.js site/copy.js site/mark.svg site/favicon.svg site/og.png "$out/"
cp site/install.sh "$out/install.sh"
fill site/robots.txt "$out/robots.txt" ''
fill site/sitemap.xml "$out/sitemap.xml" ''
fill site/llms.txt "$out/llms.txt" ''
printf '%s\n' "${site_url#https://}" > "$out/CNAME"
: > "$out/.nojekyll"
cp "$skill" "$out/skill.md"
mkdir -p "$out/references"
for name in "${references[@]}"; do
  cp "$references_dir/$name.md" "$out/references/$name.md"
done
{
  sed '/^## /,$d' "$out/llms.txt"
  awk 'NR == 1 && /^---$/ { front = 1; next } front && /^---$/ { front = 0; next } !front' "$skill"
  for name in "${references[@]}"; do
    echo
    cat "$references_dir/$name.md"
  done
} > "$out/llms-full.txt"
echo "built $out; preview with: python3 -m http.server -d $out"
