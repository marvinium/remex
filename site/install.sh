#!/bin/sh
set -eu

RELEASE_URL=${REMEX_RELEASE_URL:-https://github.com/marvinium/remex/releases/latest/download}
SOURCE_INSTALL="cargo install --git https://github.com/marvinium/remex"
REX_DMG=https://blob.superlogical.com/download/rex-app/stable/latest.dmg
SKILL_URL=https://remex.run/skill.md
BIN_DIR="$HOME/.local/bin"
AGENT_HOMES=".claude .codex .gemini .copilot .config/opencode .agents"
CROSS_AGENT_HOME=.agents

say() {
  printf '%s\n' "$*"
}

fail() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

release_target() {
  os=$(uname -s)
  arch=$(uname -m)
  [ "$os" = Darwin ] || fail "prebuilt Remex runs on macOS only, not $os; build it with: $SOURCE_INSTALL"
  case "$arch" in
    arm64) printf '%s' aarch64-apple-darwin ;;
    x86_64) printf '%s' x86_64-apple-darwin ;;
    *) fail "no prebuilt Remex for $arch; build it with: $SOURCE_INSTALL" ;;
  esac
}

download() {
  curl -fsSL "$1" -o "$2" || fail "could not download $1"
}

install_binary() {
  mkdir -p "$BIN_DIR"
  cp "$1" "$BIN_DIR/.remex.new"
  chmod 755 "$BIN_DIR/.remex.new"
  mv -f "$BIN_DIR/.remex.new" "$BIN_DIR/remex"
}

install_skills() {
  mkdir -p "$1"
  rm -rf "$1/remex.new"
  cp -R "$tmp/release/skills/remex" "$1/remex.new"
  rm -rf "$1/remex"
  mv "$1/remex.new" "$1/remex"
}

set_up_rex() {
  if ! command -v rex >/dev/null 2>&1; then
    say "Rex is not on PATH: install it from $REX_DMG, then run rex skill setup in a Rex terminal"
  elif rex skill setup --autostart=false >/dev/null 2>&1; then
    say "Set up Rex's skill and hooks with rex skill setup"
  else
    say "rex skill setup failed; run it in a Rex terminal to see why"
  fi
}

target=$(release_target)
archive="remex-$target.tar.gz"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

download "$RELEASE_URL/$archive" "$tmp/$archive"
download "$RELEASE_URL/$archive.sha256" "$tmp/$archive.sha256"
(cd "$tmp" && shasum -a 256 -c "$archive.sha256" >/dev/null 2>&1) ||
  fail "$archive does not match its sha256; nothing was installed"
mkdir "$tmp/release"
tar -xzf "$tmp/$archive" -C "$tmp/release"
[ -f "$tmp/release/remex" ] && [ -f "$tmp/release/skills/remex/SKILL.md" ] ||
  fail "$archive lacks remex or skills/remex; nothing was installed"

install_binary "$tmp/release/remex"
skill_dirs=
for agent_home in $AGENT_HOMES; do
  [ -d "$HOME/$agent_home" ] || continue
  install_skills "$HOME/$agent_home/skills"
  skill_dirs="${skill_dirs:+$skill_dirs, }~/$agent_home/skills"
done
if [ -z "$skill_dirs" ]; then
  install_skills "$HOME/$CROSS_AGENT_HOME/skills"
  skill_dirs="~/$CROSS_AGENT_HOME/skills"
fi

say "Installed $("$BIN_DIR/remex" --version 2>/dev/null || echo remex) at ~/.local/bin/remex"
say "Installed the remex skill in $skill_dirs"
set_up_rex
case ":$PATH:" in
  *":$BIN_DIR:"*) ;;
  *)
    say "~/.local/bin is not on PATH; add it in your shell startup file:"
    say "  fish: fish_add_path ~/.local/bin"
    say '  sh:   export PATH="$HOME/.local/bin:$PATH"'
    ;;
esac
say "Next:"
say "  1. Set your model provider's API key, such as DEEPSEEK_API_KEY (the default) or OPENAI_API_KEY:"
say "     fish: set -Ux NAME key"
say "     zsh:  add export NAME=key to ~/.zshrc"
say "  2. Ask your coding agent to use Remex wingmen."
say "     If your agent loads no skills, tell it to read $SKILL_URL."
