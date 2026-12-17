#!/bin/sh
set -eu

REMEX_REPO=marvinium/remex
DIR="$HOME/.config/remex-sandbox"
GATEWAY_TOML="$HOME/.config/openshell/gateway.toml"
OPENSHELL_SERVICE=nvidia/openshell/openshell
IMAGE=remex-sandbox:local
PROVIDER=remex
CONNECT_WAIT_SECONDS=30

say() {
  printf '%s\n' "$*" >&2
}

fail() {
  say "error: $*"
  exit 1
}

require_macos() {
  [ "$(uname -s)" = Darwin ] || fail "this script sets up macOS only"
}

require_docker() {
  command -v docker >/dev/null 2>&1 || fail "Docker is missing; run: brew install colima docker && colima start"
  docker info >/dev/null 2>&1 || fail "Docker is not running; run: colima start"
}

docker_socket() {
  host=$(docker context inspect --format '{{.Endpoints.docker.Host}}')
  case "$host" in
    unix://*) printf '%s' "${host#unix://}" ;;
    *) fail "Docker must listen on a unix socket, not $host" ;;
  esac
}

install_openshell() {
  command -v openshell >/dev/null 2>&1 && return 0
  say "Installing OpenShell"
  curl -LsSf https://raw.githubusercontent.com/NVIDIA/OpenShell/main/install.sh | sh
  command -v openshell >/dev/null 2>&1 || fail "openshell is not on PATH yet; open a new terminal and rerun"
}

gateway_toml() {
  printf '%s\n' '[openshell]' 'version = 2' '' '[openshell.gateway]' 'compute_driver = "docker"' ''
  printf '%s\n' '[openshell.drivers.docker]' "socket_path = \"$1\""
  case "$1" in
    */.colima/*) printf '%s\n' 'grpc_endpoint = "https://host.docker.internal:17670"' ;;
  esac
  printf '%s\n' 'allow_driver_config = true' 'enable_bind_mounts = true' ''
  printf '%s\n' '[openshell.drivers.docker.resource_admission]' 'enabled = false'
}

missing_gateway_lines() {
  have=$(tr -d ' \t' <"$GATEWAY_TOML")
  gateway_toml "$1" | grep ' = ' | while IFS= read -r line; do
    want=$(printf '%s' "$line" | tr -d ' ')
    printf '%s\n' "$have" | grep -qxF "$want" || printf '  %s\n' "$line"
  done
}

configure_gateway() {
  socket=$(docker_socket)
  if [ -f "$GATEWAY_TOML" ]; then
    missing=$(missing_gateway_lines "$socket")
    [ -z "$missing" ] || fail "$GATEWAY_TOML lacks these lines; add them, run brew services restart $OPENSHELL_SERVICE, then rerun:
$missing"
  else
    mkdir -p "$(dirname "$GATEWAY_TOML")"
    gateway_toml "$socket" >"$GATEWAY_TOML"
    say "Wrote $GATEWAY_TOML"
    brew services restart "$OPENSHELL_SERVICE" >/dev/null
  fi
  waited=0
  until openshell status 2>/dev/null | grep -q Connected; do
    waited=$((waited + 1))
    [ "$waited" -le "$CONNECT_WAIT_SECONDS" ] || fail "the OpenShell gateway is not connected; check openshell status"
    sleep 1
  done
}

status_field() {
  printf '%s' "$STATUS" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"
}

read_remex_endpoint() {
  command -v remex >/dev/null 2>&1 || fail "install Remex first: brew install marvinium/tap/remex"
  STATUS=$(remex status --json) || fail "remex status failed; fix the Remex config first"
  provider=$(status_field provider)
  base_url=$(status_field base_url)
  key_source=$(status_field api_key_source)
  case "$key_source" in
    env:?*) key_env=${key_source#env:} ;;
    *) fail "Remex's provider $provider has no key in this shell; export it, then rerun" ;;
  esac
  scheme=${base_url%%://*}
  rest=${base_url#*://}
  hostport=${rest%%/*}
  case "$hostport" in
    *:*)
      host=${hostport%:*}
      port=${hostport##*:}
      ;;
    *)
      host=$hostport
      case "$scheme" in
        http) port=80 ;;
        *) port=443 ;;
      esac
      ;;
  esac
  case "$host" in
    localhost | *.localhost | 127.* | 0.0.0.0 | '')
      fail "the sandbox cannot reach $base_url on this Mac; point Remex at a remote provider"
      ;;
  esac
  profile_id=$(printf 'remex-%s' "$provider" | tr 'A-Z_' 'a-z-')
}

write_provider_profile() {
  cat >"$DIR/provider.yaml" <<EOF
id: $profile_id
display_name: Remex model API
description: Model API that Remex calls
category: inference
inference_capable: true
credentials:
  - name: api_key
    description: Model API key
    env_vars: [$key_env]
    required: true
    auth_style: bearer
    header_name: authorization
discovery:
  credentials: [api_key]
endpoints:
  - host: $host
    port: $port
    protocol: rest
    access: read-write
    enforcement: enforce
binaries: [/usr/local/bin/remex]
EOF
}

register_provider() {
  openshell profile lint -f "$DIR/provider.yaml" >/dev/null
  if openshell profile describe "$profile_id" >/dev/null 2>&1; then
    openshell profile update -f "$DIR/provider.yaml" "$profile_id" >/dev/null
  else
    openshell profile import -f "$DIR/provider.yaml" >/dev/null
  fi
  openshell provider delete "$PROVIDER" >/dev/null 2>&1 || true
  openshell provider create --name "$PROVIDER" --type "$profile_id" --from-existing >/dev/null
  say "Provider $PROVIDER sends $key_env only to $host:$port"
}

write_once() {
  if [ -f "$1" ]; then
    cat >/dev/null
  else
    cat >"$1"
    say "Wrote $1"
  fi
}

write_policy() {
  write_once "$DIR/policy.yaml" <<'EOF'
version: 1

filesystem_policy:
  include_workdir: true
  read_only: [/bin, /usr, /lib, /proc, /dev/urandom, /etc, /var/log]
  read_write: [/tmp, /dev/null]

landlock:
  compatibility: hard_requirement
EOF
}

write_dockerfile() {
  write_once "$DIR/Dockerfile" <<EOF
FROM rust:1-bookworm AS build
ARG REMEX_REV
RUN git init -q /src \\
    && git -C /src fetch -q --depth 1 https://github.com/$REMEX_REPO "\$REMEX_REV" \\
    && git -C /src checkout -q FETCH_HEAD
WORKDIR /src
ENV CARGO_BUILD_JOBS=1 CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
RUN cargo build --release --locked --bin remex

FROM debian:bookworm-slim
RUN apt-get update \\
    && apt-get install -y --no-install-recommends bash ca-certificates curl git \\
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/remex /usr/local/bin/remex
RUN useradd --create-home --uid 1000 --shell /bin/bash agent \\
    && mkdir -p /sandbox/.local/share/remex \\
    && chown -R agent:agent /sandbox
USER agent
EOF
}

build_image() {
  rev=$(curl -fsSL -H 'Accept: application/vnd.github.sha' "https://api.github.com/repos/$REMEX_REPO/commits/main") ||
    fail "cannot look up the latest Remex commit"
  say "Building $IMAGE from Remex $rev; the first build takes several minutes"
  docker build -t "$IMAGE" --build-arg "REMEX_REV=$rev" "$DIR" >&2
}

write_launcher() {
  cat >"$DIR/run" <<'EOF'
#!/bin/sh
set -eu
dir="$HOME/.config/remex-sandbox"
name=$(printf %s "$(basename "$PWD")" | tr -c 'A-Za-z0-9_.-' '-')
sum=$(printf %s "$PWD" | cksum | cut -d ' ' -f 1)
volume="remex-$name-$sum"
docker volume create "$volume" >/dev/null
mounts="{\"type\":\"bind\",\"source\":\"$PWD\",\"target\":\"/sandbox/project\",\"read_only\":false}"
mounts="$mounts,{\"type\":\"volume\",\"source\":\"$volume\",\"target\":\"/sandbox/.local/share/remex\",\"read_only\":false}"
if [ -d "$HOME/.config/remex" ]; then
  mounts="$mounts,{\"type\":\"bind\",\"source\":\"$HOME/.config/remex\",\"target\":\"/sandbox/.config/remex\",\"read_only\":true}"
fi
exec openshell sandbox create --no-keep --tty \
  --from remex-sandbox:local --provider remex \
  --policy "$dir/policy.yaml" \
  --driver-config-json "{\"docker\":{\"mounts\":[$mounts]}}" \
  -- sh -c 'cd /sandbox/project && exec remex "$@"' remex "$@"
EOF
  chmod +x "$DIR/run"
}

main() {
  require_macos
  require_docker
  read_remex_endpoint
  install_openshell
  configure_gateway
  mkdir -p "$DIR"
  write_provider_profile
  register_provider
  write_policy
  write_dockerfile
  build_image
  write_launcher
  say "Done. In a project directory, run: $DIR/run"
}

main "$@"
