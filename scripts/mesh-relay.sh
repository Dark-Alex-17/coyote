#!/usr/bin/env bash
set -euo pipefail

# Local Reticulum daemon (rnsd) for Coyote mesh (Linux/macOS)
#
# Installs rnsd, writes the Reticulum config once, in the directory rnsd reads
# (/etc/reticulum, ~/.config/reticulum when it holds a config, else ~/.reticulum),
# and registers a user service that keeps the daemon running; every Coyote
# session on this host then attaches to its shared instance (Coyote's default;
# no mesh.rnsd needed).
#
# Usage examples:
#   bash scripts/mesh-relay.sh
#   bash scripts/mesh-relay.sh --relay relay.example.org:4242
#   BIN_DIR="$HOME/.local/bin" bash scripts/mesh-relay.sh --no-service
#
# Flags / Env:
#   --relay <host:port>  Also dial your team's relay (TCPClientInterface).
#   --version <X>        rns version to install (default: see --help).
#   --bin-dir <dir>      Where the rnsd command goes (default: /usr/local/bin or ~/.local/bin). Or set BIN_DIR.
#   --no-service         Skip the user service (systemd --user / launchd).
#   --keep-rnsd          Keep an older rnsd that is already installed instead of upgrading it to the pinned version.
#   --dry-run            Print the plan and write nothing.
#   --allow-root         Permit running as root.
#   COYOTE_MESH_ETC_RETICULUM=<dir>  Where the system config lives (default /etc/reticulum); for the test harness.
#
# Exit codes: 0 done or nothing to do; 1 usage; 2 unsupported OS or no way to
# install rnsd, or an existing config without the 127.0.0.1:4242 listener or with
# enable_transport off (nothing is installed as a service then); 3 service installed but
# it did not come up: 127.0.0.1:4242 stayed closed for 30 s, launchd kept the old agent
# loaded for 5 s, or the new service failed to start after the old one was stopped.

# Must track `ARG RNS_VERSION` in the root Dockerfile (the interop-verified version).
DEFAULT_RNS_SPEC="rns==1.6.2"

SERVICE_NAME="coyote-rnsd"
LAUNCHD_LABEL="com.coyote.rnsd"
LISTEN_PORT=4242
# The override exists for the test harness; operators get the documented 30 s.
READY_TIMEOUT="${COYOTE_MESH_READY_TIMEOUT:-30}"
# launchctl bootout returns before the agent is gone; the unload is polled in 0.25 s steps for this long.
LAUNCHD_UNLOAD_SECS=5
LAUNCHD_UNLOAD_STEPS=$((LAUNCHD_UNLOAD_SECS * 4))
# The override exists for the test harness, which cannot write under /etc.
ETC_RNS_DIR="${COYOTE_MESH_ETC_RETICULUM:-/etc/reticulum}"

usage() {
  echo "coyote mesh relay setup (Linux/macOS): install rnsd, the mesh service, write its config, and run it as a user service"
  echo
  echo "Options:"
  echo "  --relay <host:port>     Also connect to your team's relay"
  echo "  --version <X>           rns version to install (default: ${DEFAULT_RNS_SPEC#rns==})"
  echo "  --bin-dir <dir>         Where the mesh service command goes (default: /usr/local/bin or ~/.local/bin)"
  echo "  --no-service            Skip the user service"
  echo "  --keep-rnsd             Keep an older mesh service that is already installed instead of upgrading it to the pinned version"
  echo "  --dry-run               Print the plan and write nothing"
  echo "  --allow-root            Permit running as root"
  echo "  -h, --help              Show help"
}

log() {
  echo "[coyote-mesh] $*"
}

err() {
  echo "[coyote-mesh] Error: $*" >&2
}

need_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    err "required command '$1' not found"
    exit 2
  fi
}

TMP_FILE=""
cleanup() {
  if [[ -n "$TMP_FILE" ]]; then rm -f "$TMP_FILE"; fi
}

parse_args() {
  RELAY_HOST=""
  RELAY_PORT=""
  RNS_SPEC="$DEFAULT_RNS_SPEC"
  BIN_DIR="${BIN_DIR:-}"
  NO_SERVICE=0
  KEEP_RNSD=0
  DRY_RUN=0
  ALLOW_ROOT=0
  RELAY_ADDED=0
  RELAY_FOR_HAND_EDIT=0
  RNSD_RELOAD=""

  while [[ $# -gt 0 ]]; do
    case "$1" in
      --relay)
        if [[ $# -lt 2 ]]; then err "--relay needs host:port"; exit 1; fi
        if [[ "$2" =~ ^([A-Za-z0-9._-]+):([0-9]{1,5})$ ]]; then
          RELAY_HOST="${BASH_REMATCH[1]}"
          RELAY_PORT="${BASH_REMATCH[2]}"
        else
          err "--relay expects host:port, got '$2'"; exit 1
        fi
        if [[ "$RELAY_PORT" -lt 1 || "$RELAY_PORT" -gt 65535 ]]; then err "--relay port out of range: $RELAY_PORT"; exit 1; fi
        shift 2;;
      --version)
        if [[ $# -lt 2 || ! "$2" =~ ^[0-9][0-9A-Za-z.]*$ ]]; then err "--version expects an rns version such as ${DEFAULT_RNS_SPEC#rns==}"; exit 1; fi
        RNS_SPEC="rns==$2"; shift 2;;
      --bin-dir)
        if [[ $# -lt 2 ]]; then err "--bin-dir needs a directory"; exit 1; fi
        BIN_DIR="$2"; shift 2;;
      --no-service) NO_SERVICE=1; shift;;
      --keep-rnsd) KEEP_RNSD=1; shift;;
      --dry-run) DRY_RUN=1; shift;;
      --allow-root) ALLOW_ROOT=1; shift;;
      -h|--help) usage; exit 0;;
      *) err "unknown argument: $1"; usage >&2; exit 1;;
    esac
  done
}

detect_os() {
  case "$(uname -s)" in
    Linux) OS=linux;;
    Darwin) OS=darwin;;
    *) err "unsupported OS '$(uname -s)'; this script covers Linux and macOS"; exit 2;;
  esac
}

refuse_root() {
  if [[ "$(id -u)" -eq 0 && "$ALLOW_ROOT" -eq 0 ]]; then
    err "running as root is a usage error: the mesh service, its config and its user service belong to your user. Re-run without sudo, or pass --allow-root."
    exit 1
  fi
}

resolve_paths() {
  if [[ -z "${HOME:-}" ]]; then err "HOME is not set"; exit 2; fi
  # rnsd's own order (RNS/Reticulum.py): /etc/reticulum when it holds a config, else
  # ~/.config/reticulum when it holds one, else ~/.reticulum. Reticulum does not read
  # XDG_CONFIG_HOME here, so neither does this.
  RNS_DIR_SYSTEM=0
  if [[ -f "$ETC_RNS_DIR/config" ]]; then
    RNS_DIR="$ETC_RNS_DIR"
    RNS_DIR_REASON="the mesh service reads $ETC_RNS_DIR because it holds a config"
    RNS_DIR_SYSTEM=1
  elif [[ -f "$HOME/.config/reticulum/config" ]]; then
    RNS_DIR="$HOME/.config/reticulum"
    RNS_DIR_REASON="the mesh service reads $HOME/.config/reticulum because it already holds a config"
  else
    RNS_DIR="$HOME/.reticulum"
    RNS_DIR_REASON="the mesh service reads $HOME/.reticulum (no config under $ETC_RNS_DIR or $HOME/.config/reticulum)"
  fi
  RNS_CONFIG="$RNS_DIR/config"

  # The venv follows how coyote itself resolves its config directory.
  if [[ -n "${COYOTE_CONFIG_DIR:-}" ]]; then
    COYOTE_CONFIG="$COYOTE_CONFIG_DIR"
  elif [[ -n "${XDG_CONFIG_HOME:-}" ]]; then
    COYOTE_CONFIG="$XDG_CONFIG_HOME/coyote"
  elif [[ "$OS" == "darwin" ]]; then
    COYOTE_CONFIG="$HOME/Library/Application Support/coyote"
  else
    COYOTE_CONFIG="$HOME/.config/coyote"
  fi
  VENV_DIR="$COYOTE_CONFIG/mesh/rns-venv"
  GUARD_DIR="$COYOTE_CONFIG/mesh/rnsd-guard"
  GUARD_FILE="$GUARD_DIR/sitecustomize.py"

  if [[ -z "$BIN_DIR" ]]; then
    if [[ -w "/usr/local/bin" ]]; then BIN_DIR="/usr/local/bin"; else BIN_DIR="$HOME/.local/bin"; fi
  fi
  case "$BIN_DIR" in
    /*) ;;
    *) BIN_DIR="$PWD/${BIN_DIR#./}";;
  esac
  RNSD="$BIN_DIR/rnsd"

  SYSTEMD_UNIT="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/$SERVICE_NAME.service"
  LAUNCHD_PLIST="$HOME/Library/LaunchAgents/$LAUNCHD_LABEL.plist"
  LAUNCHD_LOG="$HOME/Library/Logs/coyote-rnsd.log"
}

rnsd_works() {
  [[ -x "$1" ]] && "$1" --version >/dev/null 2>&1
}

python_ok() {
  command -v "$1" >/dev/null 2>&1 && "$1" -c 'import sys; sys.exit(0 if sys.version_info >= (3, 9) else 1)' >/dev/null 2>&1
}

find_python() {
  local candidate
  for candidate in python3 python; do
    if python_ok "$candidate"; then
      PYTHON="$(command -v "$candidate")"
      return 0
    fi
  done
  PYTHON=""
}

choose_rung() {
  INSTALL_RUNG=""
  EXISTING_RNSD=""
  PYTHON=""
  if rnsd_works "$RNSD"; then
    INSTALL_RUNG="present"
    EXISTING_RNSD="$RNSD"
  elif command -v rnsd >/dev/null 2>&1 && rnsd_works "$(command -v rnsd)"; then
    INSTALL_RUNG="present"
    EXISTING_RNSD="$(command -v rnsd)"
  elif command -v uv >/dev/null 2>&1; then
    INSTALL_RUNG="uv"
  elif command -v pipx >/dev/null 2>&1; then
    INSTALL_RUNG="pipx"
  else
    find_python
    if [[ -n "$PYTHON" ]]; then
      INSTALL_RUNG="venv"
    else
      err "no way to install the mesh service: need uv, pipx, or python3 >= 3.9 (e.g. 'curl -LsSf https://astral.sh/uv/install.sh | sh', or apt/brew install python3)"
      exit 2
    fi
  fi
}

# The first X.Y.Z in `$1 --version`; empty when there is none. A pre-release suffix
# (X.Y.Zrc1) is dropped, so such a build compares as its base version.
rnsd_version_of() {
  local line
  line="$("$1" --version 2>/dev/null | head -n 1 || true)"
  if [[ "$line" =~ ([0-9]+)\.([0-9]+)\.([0-9]+) ]]; then
    echo "${BASH_REMATCH[1]}.${BASH_REMATCH[2]}.${BASH_REMATCH[3]}"
  fi
}

# older, equal or newer: the installed X.Y.Z in $1 against the pinned X.Y.Z in $2.
version_verdict() {
  local have="$1" pin="$2" h p
  while [[ -n "$have" && -n "$pin" ]]; do
    h="${have%%.*}"
    p="${pin%%.*}"
    if (( 10#$h < 10#$p )); then echo "older"; return 0; fi
    if (( 10#$h > 10#$p )); then echo "newer"; return 0; fi
    if [[ "$have" == *.* ]]; then have="${have#*.}"; else have=""; fi
    if [[ "$pin" == *.* ]]; then pin="${pin#*.}"; else pin=""; fi
  done
  echo "equal"
}

# $1 followed through symlinks; readlink without -f, which macOS before 12.3 lacks.
resolve_link() {
  local path="$1" target hops=0
  while [[ -L "$path" && "$hops" -lt 10 ]]; do
    target="$(readlink "$path")"
    case "$target" in
      /*) path="$target";;
      *) path="$(dirname "$path")/$target";;
    esac
    hops=$((hops + 1))
  done
  echo "$path"
}

# The rnsd a shim written by write_shim calls (its second line is
# `exec "<venv>/bin/rnsd" "$@"`); $1 itself when it is a symlink or anything else.
shim_target() {
  local line="" pattern='^exec "(.+/bin/rnsd)" "\$@"$'
  if [[ -f "$1" && ! -L "$1" ]]; then
    { read -r _ && read -r line; } < "$1" 2>/dev/null || true
    if [[ "$line" =~ $pattern ]]; then
      echo "${BASH_REMATCH[1]}"
      return 0
    fi
  fi
  echo "$1"
}

# uv, pipx, venv or unknown: the tool that installed the rnsd at $1, by where the
# binary really lives (through symlinks and our own shim), else by asking uv and
# pipx what they manage.
rnsd_owner() {
  local target
  target="$(resolve_link "$1")"
  target="$(shim_target "$target")"
  if [[ "$target" == */uv/tools/* ]] || [[ -n "${UV_TOOL_DIR:-}" && "$target" == "${UV_TOOL_DIR}/"* ]]; then
    echo "uv"
  elif [[ -n "${PIPX_HOME:-}" && "$target" == "${PIPX_HOME}/venvs/"* ]] || [[ "$target" == "$HOME/.local/pipx/venvs/"* || "$target" == "$HOME/.local/share/pipx/venvs/"* ]]; then
    echo "pipx"
  elif [[ "$target" == "$VENV_DIR/"* ]]; then
    echo "venv"
  elif command -v uv >/dev/null 2>&1 && uv tool list 2>/dev/null | grep '^rns ' >/dev/null; then
    echo "uv"
  elif command -v pipx >/dev/null 2>&1 && pipx list 2>/dev/null | grep 'package rns ' >/dev/null; then
    echo "pipx"
  else
    echo "unknown"
  fi
}

upgrade_command() {
  case "$RNSD_OWNER" in
    uv) echo "uv tool install --force --python 3.12 \"$RNS_SPEC\"";;
    pipx) echo "pipx install --force \"$RNS_SPEC\"";;
    venv) echo "\"$VENV_DIR/bin/python\" -m pip install --quiet \"$RNS_SPEC\"";;
  esac
}

run_upgrade() {
  case "$RNSD_OWNER" in
    uv) uv tool install --force --python 3.12 "$RNS_SPEC";;
    pipx) pipx install --force "$RNS_SPEC";;
    venv) "$VENV_DIR/bin/python" -m pip install --quiet "$RNS_SPEC";;
  esac
}

# Sets EXISTING_VERSION, VERSION_VERDICT (older, equal, newer or unknown) and, when an
# upgrade is on the table, RNSD_OWNER, so the Install: line and install_rnsd agree.
inspect_existing_rnsd() {
  EXISTING_VERSION=""
  VERSION_VERDICT="unknown"
  RNSD_OWNER=""
  PIN_VERSION="${RNS_SPEC#rns==}"
  if [[ "$INSTALL_RUNG" != "present" ]]; then return 0; fi
  EXISTING_VERSION="$(rnsd_version_of "$EXISTING_RNSD")"
  if [[ -z "$EXISTING_VERSION" ]]; then return 0; fi
  if [[ ! "$PIN_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    log "Version: $RNS_SPEC is not X.Y.Z, so the installed mesh service $EXISTING_VERSION is kept as is"
    return 0
  fi
  VERSION_VERDICT="$(version_verdict "$EXISTING_VERSION" "$PIN_VERSION")"
  if [[ "$VERSION_VERDICT" == "older" && "$KEEP_RNSD" -eq 0 ]]; then
    RNSD_OWNER="$(rnsd_owner "$EXISTING_RNSD")"
  fi
}

describe_present() {
  case "$VERSION_VERDICT" in
    older)
      if [[ "$KEEP_RNSD" -eq 1 ]]; then
        echo "reuse $EXISTING_RNSD (already works; mesh service $EXISTING_VERSION kept by --keep-rnsd, the pin is $PIN_VERSION)"
      elif [[ "$RNSD_OWNER" == "unknown" ]]; then
        echo "reuse $EXISTING_RNSD (already works; mesh service $EXISTING_VERSION is older than the pin $PIN_VERSION and its installer is unknown; upgrade it yourself or pass --keep-rnsd)"
      else
        echo "upgrade the mesh service $EXISTING_VERSION -> $PIN_VERSION via $(upgrade_command)"
      fi;;
    newer) echo "reuse $EXISTING_RNSD (already works; mesh service $EXISTING_VERSION is newer than the version this script was tested with, $PIN_VERSION)";;
    *) echo "reuse $EXISTING_RNSD (already works)";;
  esac
}

describe_rung() {
  case "$INSTALL_RUNG" in
    present) describe_present;;
    uv) echo "uv tool install --python 3.12 \"$RNS_SPEC\"";;
    pipx) echo "pipx install \"$RNS_SPEC\"";;
    venv) echo "$PYTHON -m venv \"$VENV_DIR\" && pip install \"$RNS_SPEC\"";;
  esac
}

pipx_bin_dir() {
  local dir
  dir="$(pipx environment --value PIPX_BIN_DIR 2>/dev/null || true)"
  if [[ -z "$dir" ]]; then dir="${PIPX_BIN_DIR:-$HOME/.local/bin}"; fi
  echo "$dir"
}

# A working rnsd on PATH other than BIN_DIR's own entry, as an absolute path; empty when none.
rnsd_on_path() {
  local found
  found="$(command -v rnsd 2>/dev/null || true)"
  if [[ "$found" == /* && "$found" != "$RNSD" ]] && rnsd_works "$found"; then echo "$found"; fi
}

link_rnsd() {
  local real="$1"
  if [[ "$real" == "$RNSD" ]]; then return 0; fi
  mkdir -p "$BIN_DIR"
  ln -sfn "$real" "$RNSD"
  log "Linked $RNSD -> $real"
}

write_shim() {
  mkdir -p "$BIN_DIR"
  TMP_FILE="$(mktemp "$BIN_DIR/.rnsd.XXXXXX")"
  printf '#!/bin/sh\nexec "%s/bin/rnsd" "$@"\n' "$VENV_DIR" > "$TMP_FILE"
  chmod 755 "$TMP_FILE"
  mv "$TMP_FILE" "$RNSD"
  TMP_FILE=""
  log "Wrote shim $RNSD -> $VENV_DIR/bin/rnsd"
}

# An older rnsd is upgraded through its installer, or kept with the reason; a newer
# one earns one warning.
upgrade_or_warn() {
  local after
  case "$VERSION_VERDICT" in
    older)
      if [[ "$KEEP_RNSD" -eq 1 ]]; then return 0; fi
      if [[ "$RNSD_OWNER" == "unknown" ]]; then
        log "WARNING: the mesh service $EXISTING_VERSION at $EXISTING_RNSD is older than the pinned $PIN_VERSION and this script cannot tell what installed it; upgrade it yourself (for example: uv tool install --force --python 3.12 \"$RNS_SPEC\" or pipx install --force \"$RNS_SPEC\") and re-run, or pass --keep-rnsd"
        return 0
      fi
      log "Upgrading the mesh service $EXISTING_VERSION -> $PIN_VERSION with $RNSD_OWNER"
      if ! run_upgrade; then err "$RNSD_OWNER upgrade failed"; exit 2; fi
      after="$(rnsd_version_of "$EXISTING_RNSD")"
      # An empty $after (no X.Y.Z at all) is left to the --version check after install.
      if [[ -n "$after" && "$(version_verdict "$after" "$PIN_VERSION")" == "older" ]]; then
        log "WARNING: the mesh service still reports $after after the upgrade; check that $EXISTING_RNSD is the binary $RNSD_OWNER manages"
      fi
      ;;
    newer)
      log "WARNING: the mesh service $EXISTING_VERSION is newer than the version this script was tested with ($PIN_VERSION); continuing"
      ;;
  esac
}

install_rnsd() {
  local real="" found=""
  case "$INSTALL_RUNG" in
    present)
      log "Mesh service already installed: $EXISTING_RNSD"
      upgrade_or_warn
      link_rnsd "$EXISTING_RNSD"
      ;;
    uv)
      log "Installing $RNS_SPEC with uv (managed CPython 3.12)"
      if ! uv tool install --python 3.12 "$RNS_SPEC"; then err "uv tool install failed"; exit 2; fi
      real="$(uv tool dir --bin --color never)/rnsd"
      if ! rnsd_works "$real"; then
        found="$(rnsd_on_path)"
        if [[ -n "$found" ]]; then real="$found"; fi
      fi
      link_rnsd "$real"
      ;;
    pipx)
      log "Installing $RNS_SPEC with pipx"
      if ! pipx install "$RNS_SPEC"; then err "pipx install failed"; exit 2; fi
      real="$(pipx_bin_dir)/rnsd"
      if ! rnsd_works "$real"; then
        found="$(rnsd_on_path)"
        if [[ -n "$found" ]]; then real="$found"; fi
      fi
      link_rnsd "$real"
      log "Hint: 'pipx ensurepath' adds pipx's bin dir to PATH if it is not there yet"
      ;;
    venv)
      if rnsd_works "$VENV_DIR/bin/rnsd"; then
        log "Reusing venv $VENV_DIR"
      else
        # A venv that exists but cannot run rnsd is a failed earlier attempt.
        rm -rf "$VENV_DIR"
        mkdir -p "$(dirname "$VENV_DIR")"
        log "Creating venv $VENV_DIR with $PYTHON"
        if ! "$PYTHON" -m venv "$VENV_DIR"; then
          rm -rf "$VENV_DIR"
          err "could not create a venv; install your distribution's python3-venv package (Debian/Ubuntu: apt install python3-venv) or uv"
          exit 2
        fi
        log "Installing $RNS_SPEC into the venv"
        if ! "$VENV_DIR/bin/python" -m pip install --quiet "$RNS_SPEC"; then err "pip install into the venv failed"; exit 2; fi
      fi
      write_shim
      ;;
  esac

  if ! rnsd_works "$RNSD"; then
    err "$RNSD --version failed after install"
    exit 2
  fi
  log "Mesh service ready: $("$RNSD" --version 2>/dev/null | head -n 1) at $RNSD"

  case ":$PATH:" in
    *":${BIN_DIR}:"*) ;;
    *)
      log "Note: ${BIN_DIR} is not in PATH. Add it, e.g.:"
      log "  export PATH=\"${BIN_DIR}:\$PATH\""
      ;;
  esac
}

interfaces_text() {
  cat <<'EOF'
[interfaces]

  # Link-local discovery of other hosts on the same LAN.
  [[Coyote Local]]
    type = AutoInterface
    enabled = Yes

  # The TCP listener other hosts' rnsd dial when this host is their relay. It listens on
  # loopback only: for other hosts to dial it, set listen_ip to an
  # address they can reach and firewall the port. Sessions on this host attach over the
  # shared instance instead.
  [[Coyote Sessions]]
    type = TCPServerInterface
    enabled = Yes
    listen_ip = 127.0.0.1
    listen_port = 4242

    # Reticulum holds announces from unknown peers by default, which would delay a
    # brand-new Coyote identity's first announce. Off here, as on the repo's test relay.
    ingress_control = No
EOF
  if [[ -n "$RELAY_HOST" ]]; then
    cat <<EOF

  # Your team's relay: an rnsd reachable over the network. A propagation node there is optional.
  [[Team Relay]]
    type = TCPClientInterface
    enabled = Yes
    target_host = $RELAY_HOST
    target_port = $RELAY_PORT
EOF
  fi
}

settings_text() {
  cat <<'EOF'
[reticulum]

# Relay announces and paths between the Coyote sessions attached to it. A transport
# node also forwards traffic for any other Reticulum peer it hears on its interfaces.
enable_transport = True

# Coyote sessions announce hourly (3600 s plus a minute of slack, so the relay never counts
# a heartbeat as early): a transport node rate-limits announces per destination, Reticulum's
# defaults being announce_rate_target = 3600 s with an announce_rate_grace of 5 (RNS
# Interfaces/Interface.py, DEFAULT_AR_TARGET and DEFAULT_AR_GRACE), and past that grace it
# blocks a destination's rebroadcasts until an hour after its last accepted announce. Do not
# lower announce_rate_target here, nor default_ar_target in the [reticulum] section: team
# relays and community nodes keep the default.

# Every Coyote session on this host attaches to this daemon as a shared-instance client
# (Coyote's default; no mesh.rnsd needed), as do rnstatus, rnpath, Sideband and
# NomadNet. The three keys below are Reticulum's own defaults, written out so the contract
# is visible. On Linux and Android the shared instance is the abstract AF_UNIX socket
# rns/<instance_name>: instance_name is the key that matters there, and shared_instance_port
# is inert unless shared_instance_type = tcp. On macOS, BSD and Windows the shared instance
# is TCP 127.0.0.1:<shared_instance_port>. Any other local account on this host can attach
# to this daemon too, over the shared instance and 127.0.0.1:4242; that is inherent to
# Reticulum's shared-instance model.
share_instance = Yes
shared_instance_port = 37428
instance_name = default

[logging]

# rnsd applies its -v flags only when this section exists (Reticulum.py:502-510).
# 4 = LOG_INFO, the value RNS's own default config ships.
loglevel = 4

EOF
}

config_text() {
  cat <<'EOF'
# Reticulum configuration written by scripts/mesh-relay.sh for Coyote mesh.
# This daemon owns the interfaces; every Coyote session on this host attaches to its
# shared instance (Coyote's default; mesh.rnsd names another).
# Interface options: https://markqvist.github.io/Reticulum/manual/interfaces.html

EOF
  settings_text
  interfaces_text
}

firewall_warning() {
  local sentence="Firewall: the mesh service listens for sessions on the local network and forwards traffic for other sessions there (and on to the team relay when one is set)."
  if [[ "$OS" == "darwin" ]]; then
    log "$sentence macOS will ask whether python/rnsd may accept incoming connections; allow it, or sessions on the local network cannot find each other."
  else
    log "$sentence"
  fi
}

# True when the existing config holds an AutoInterface stanza that is not switched off
# with `enabled = No` before the next stanza header.
config_enables_autointerface() {
  local line in_auto=0 enabled=1
  while IFS= read -r line || [[ -n "$line" ]]; do
    if [[ "$line" =~ ^[[:space:]]*\[\[ ]]; then
      if [[ "$in_auto" -eq 1 && "$enabled" -eq 1 ]]; then return 0; fi
      in_auto=0; enabled=1
    elif [[ "$line" =~ ^[[:space:]]*type[[:space:]]*=[[:space:]]*AutoInterface ]]; then
      in_auto=1
    elif [[ "$line" =~ ^[[:space:]]*(interface_)?enabled[[:space:]]*=[[:space:]]*([Nn]o|[Ff]alse|0) ]]; then
      enabled=0
    fi
  done < "$RNS_CONFIG"
  [[ "$in_auto" -eq 1 && "$enabled" -eq 1 ]]
}

# The values ConfigObj's as_bool reads as true, which is how rnsd reads enabled and
# enable_transport; bash 3.2 has no case-insensitive regex match, hence the classes.
TRUE_VALUE='([Yy][Ee][Ss]|[Tt][Rr][Uu][Ee]|[Oo][Nn]|1)([[:space:]#]|$)'

# True for a target_host outside loopback, RFC1918, CGNAT (100.64/10), IPv4 link-local
# and IPv6 ULA and link-local. A name other than localhost counts as public: what it
# resolves to is not this script's to guess.
public_host() {
  local a b
  if [[ "$1" == "localhost" || "$1" == "::1" ]]; then return 1; fi
  if [[ "$1" =~ ^[Ff][CcDd][0-9A-Fa-f]{2}: || "$1" =~ ^[Ff][Ee][89AaBb][0-9A-Fa-f]: ]]; then return 1; fi
  if [[ "$1" =~ ^([0-9]{1,3})\.([0-9]{1,3})\.[0-9]{1,3}\.[0-9]{1,3}$ ]]; then
    a=$((10#${BASH_REMATCH[1]}))
    b=$((10#${BASH_REMATCH[2]}))
    if [[ "$a" -eq 10 || "$a" -eq 127 ]]; then return 1; fi
    if [[ "$a" -eq 172 && "$b" -ge 16 && "$b" -le 31 ]]; then return 1; fi
    if [[ "$a" -eq 192 && "$b" -eq 168 ]]; then return 1; fi
    if [[ "$a" -eq 100 && "$b" -ge 64 && "$b" -le 127 ]]; then return 1; fi
    if [[ "$a" -eq 169 && "$b" -eq 254 ]]; then return 1; fi
  fi
  return 0
}

# True for a listen_ip that still binds 127.0.0.1; empty means rnsd's default, 0.0.0.0.
loopback_listen_ip() {
  case "$1" in
    ""|127.0.0.1|0.0.0.0|localhost|::|::1) return 0;;
    *) return 1;;
  esac
}

# Folds one interface stanza into CONFIG_SERVES_SESSIONS and CONFIG_PUBLIC_DIALS: $1 its
# type, $2 1 when it is switched on, $3 its port (port over listen_port, as in RNS
# TCPInterface.py), $4 its target_host, $5 its listen_ip, $6 its device.
tally_stanza() {
  if [[ "$2" -ne 1 ]]; then return 0; fi
  if [[ "$1" == "TCPServerInterface" && "$3" == "$LISTEN_PORT" && -z "$6" ]] && loopback_listen_ip "$5"; then
    CONFIG_SERVES_SESSIONS=1
  fi
  if [[ "$1" == "TCPClientInterface" && -n "$4" ]] && public_host "$4"; then
    CONFIG_PUBLIC_DIALS=$((CONFIG_PUBLIC_DIALS + 1))
  fi
}

# Reads the existing config as rnsd would: CONFIG_SERVES_SESSIONS is 1 when an enabled
# TCPServerInterface listens on 127.0.0.1:$LISTEN_PORT, CONFIG_TRANSPORT is 1 when the
# [reticulum] section turns enable_transport on, and CONFIG_PUBLIC_DIALS counts the
# enabled TCPClientInterface stanzas that dial a public host. rnsd brings a stanza up only
# when enabled or interface_enabled is true, so a stanza without either stays off.
scan_existing_config() {
  local line section="" type="" enabled=0 listen_port="" port="" host="" ip="" device=""
  local true_key="^[[:space:]]*(interface_)?enabled[[:space:]]*=[[:space:]]*$TRUE_VALUE"
  local transport_key="^[[:space:]]*enable_transport[[:space:]]*=[[:space:]]*$TRUE_VALUE"
  CONFIG_SERVES_SESSIONS=0
  CONFIG_TRANSPORT=0
  CONFIG_PUBLIC_DIALS=0
  while IFS= read -r line || [[ -n "$line" ]]; do
    if [[ "$line" =~ ^[[:space:]]*\[ ]]; then
      tally_stanza "$type" "$enabled" "${port:-$listen_port}" "$host" "$ip" "$device"
      type=""; enabled=0; listen_port=""; port=""; host=""; ip=""; device=""
      if [[ "$line" =~ ^[[:space:]]*\[\[ ]]; then
        section="$section/"
      elif [[ "$line" =~ ^[[:space:]]*\[([^]]*)\] ]]; then
        section="${BASH_REMATCH[1]}"
      fi
    elif [[ "$section" == "reticulum" && "$line" =~ $transport_key ]]; then
      CONFIG_TRANSPORT=1
    elif [[ "$line" =~ ^[[:space:]]*type[[:space:]]*=[[:space:]]*([A-Za-z]+) ]]; then
      type="${BASH_REMATCH[1]}"
    elif [[ "$line" =~ $true_key ]]; then
      enabled=1
    elif [[ "$line" =~ ^[[:space:]]*listen_port[[:space:]]*=[[:space:]]*([0-9]+) ]]; then
      listen_port="${BASH_REMATCH[1]}"
    elif [[ "$line" =~ ^[[:space:]]*port[[:space:]]*=[[:space:]]*([0-9]+) ]]; then
      port="${BASH_REMATCH[1]}"
    elif [[ "$line" =~ ^[[:space:]]*target_host[[:space:]]*=[[:space:]]*([^[:space:]#]+) ]]; then
      host="${BASH_REMATCH[1]}"
    elif [[ "$line" =~ ^[[:space:]]*listen_ip[[:space:]]*=[[:space:]]*([^[:space:]#]+) ]]; then
      ip="${BASH_REMATCH[1]}"
    elif [[ "$line" =~ ^[[:space:]]*device[[:space:]]*= ]]; then
      device=1
    fi
  done < "$RNS_CONFIG"
  tally_stanza "$type" "$enabled" "${port:-$listen_port}" "$host" "$ip" "$device"
}

# An rnsd on this config would never open 127.0.0.1:$LISTEN_PORT or would not relay
# between sessions, so the run stops before installing a service that could only time out.
stop_unless_config_serves_coyote() {
  local gap=""
  if [[ "$CONFIG_SERVES_SESSIONS" -eq 0 ]]; then gap="has no [[Coyote Sessions]] stanza on 127.0.0.1:$LISTEN_PORT"; fi
  if [[ "$CONFIG_TRANSPORT" -eq 0 ]]; then
    if [[ -n "$gap" ]]; then gap="$gap and enable_transport is off"; else gap="has enable_transport off"; fi
  fi
  if [[ -z "$gap" ]]; then return 0; fi
  err "Your mesh service config at $RNS_CONFIG $gap, so this rnsd would not serve Coyote. Add the settings above (or move the file aside and run this script again), then run it again."
  exit 2
}

# True when the existing config opens with the header config_text writes.
config_is_own() {
  local first="" header=""
  IFS= read -r header < <(config_text) || true
  IFS= read -r first < "$RNS_CONFIG" || true
  [[ -n "$header" && "$first" == "$header" ]]
}

# The stanza interfaces_text adds for --relay, from the comment above it.
team_relay_text() {
  local text marker="  # Your team's relay"
  text="$(interfaces_text)"
  printf '%s%s\n' "$marker" "${text#*"$marker"}"
}

# The existing config without its [[Team Relay]] stanza (up to the next section header),
# without the comment this script writes above that stanza, and without trailing blank lines.
config_without_team_relay() {
  local line pending="" skipping=0
  local stanza='^[[:space:]]*\[\[Team Relay\]\]' comment="^[[:space:]]*# Your team's relay[ :]" blank='^[[:space:]]*$'
  while IFS= read -r line || [[ -n "$line" ]]; do
    if [[ "$line" =~ $stanza ]]; then
      skipping=1
      pending=""
      continue
    fi
    if [[ "$line" =~ ^[[:space:]]*\[ ]]; then skipping=0; fi
    if [[ "$skipping" -eq 1 ]]; then continue; fi
    if [[ "$line" =~ $blank || "$line" =~ $comment ]]; then
      pending="$pending$line"$'\n'
      continue
    fi
    printf '%s%s\n' "$pending" "$line"
    pending=""
  done < "$RNS_CONFIG"
}

service_label() {
  if [[ "$OS" == "darwin" ]]; then echo "$LAUNCHD_LABEL"; else echo "$SERVICE_NAME"; fi
}

restart_command() {
  if [[ "$OS" == "darwin" ]]; then
    echo "launchctl kickstart -k gui/$(id -u)/$LAUNCHD_LABEL"
  else
    echo "systemctl --user restart $SERVICE_NAME"
  fi
}

# --relay on a config this script wrote: the [[Team Relay]] stanza replaces the one the
# file holds, if any, in one owner-only atomic write, and RELAY_ADDED has the service step
# restart the daemon so it dials the relay.
add_team_relay() {
  local text
  text="$(config_without_team_relay)"$'\n\n'"$(team_relay_text)"
  if [[ "$text" == "$(cat "$RNS_CONFIG")" ]]; then
    log "$RNS_CONFIG already connects to $RELAY_HOST:$RELAY_PORT as its [[Team Relay]]; not touched"
    return 0
  fi
  if [[ "$DRY_RUN" -eq 1 ]]; then
    log "Would add [[Team Relay]] -> $RELAY_HOST:$RELAY_PORT to $RNS_CONFIG (mode 600):"
    echo
    team_relay_text
    echo
    return 0
  fi
  TMP_FILE="$(umask 077 && mktemp "$RNS_DIR/.config.XXXXXX")"
  printf '%s\n' "$text" > "$TMP_FILE"
  chmod 600 "$TMP_FILE"
  mv "$TMP_FILE" "$RNS_CONFIG"
  TMP_FILE=""
  RELAY_ADDED=1
}

write_config() {
  if [[ -f "$RNS_CONFIG" ]]; then
    scan_existing_config
    local own=0
    if [[ "$RNS_DIR_SYSTEM" -eq 0 && "$CONFIG_SERVES_SESSIONS" -eq 1 && "$CONFIG_TRANSPORT" -eq 1 ]] && config_is_own; then
      own=1
    fi
    if [[ -n "$RELAY_HOST" && "$own" -eq 1 ]]; then
      add_team_relay
      return 0
    fi
    if [[ "$own" -eq 1 ]]; then
      log "$RNS_CONFIG is the one this script wrote (already there); not touched"
      if [[ "$CONFIG_PUBLIC_DIALS" -gt 0 ]]; then
        local own_nodes="relays"
        if [[ "$CONFIG_PUBLIC_DIALS" -eq 1 ]]; then own_nodes="relay"; fi
        log "Note: this config also connects to $CONFIG_PUBLIC_DIALS public $own_nodes; they see your sessions online, with mesh.display_name when it is set."
      fi
      if config_enables_autointerface; then firewall_warning; fi
      return 0
    fi
    log "$RNS_CONFIG already exists, not touched. Make sure it carries these settings and stanzas:"
    echo
    settings_text
    interfaces_text
    echo
    if [[ "$CONFIG_PUBLIC_DIALS" -gt 0 ]]; then
      local nodes="relays"
      if [[ "$CONFIG_PUBLIC_DIALS" -eq 1 ]]; then nodes="relay"; fi
      log "Note: this config also connects to $CONFIG_PUBLIC_DIALS public $nodes; they see your sessions online, with mesh.display_name when it is set."
    fi
    stop_unless_config_serves_coyote
    if config_enables_autointerface; then firewall_warning; fi
    if [[ -n "$RELAY_HOST" ]]; then RELAY_FOR_HAND_EDIT=1; fi
    return 0
  fi
  if [[ "$DRY_RUN" -eq 1 ]]; then
    log "Would write $RNS_CONFIG (mode 600):"
    echo
    config_text
    echo
    firewall_warning
    return 0
  fi
  (
    umask 077
    mkdir -p "$RNS_DIR"
  )
  TMP_FILE="$(umask 077 && mktemp "$RNS_DIR/.config.XXXXXX")"
  config_text > "$TMP_FILE"
  mv "$TMP_FILE" "$RNS_CONFIG"
  TMP_FILE=""
  log "Wrote $RNS_CONFIG"
  firewall_warning
}

firewall_pointer_darwin() {
  log "If macOS asks whether Python may accept incoming connections, allow it, or sessions on the local network cannot find each other (the mesh service logs 'No multicast echoes received'); System Settings > Network > Firewall > Options. Nodes using only the loopback relay are unaffected."
}

# rnsd imports this as sitecustomize through PYTHONPATH; it drops a local client that
# stops reading instead of letting it stall every relay.
rnsd_guard_text() {
  cat <<'COYOTE_RNSD_GUARD'
# generated from scripts/rnsd-guard/sitecustomize.py; edit that file, then UPDATE_GOLDENS=1 cargo test --test scripts_pins
"""Socket timeouts for rnsd, loaded as sitecustomize through PYTHONPATH.

rnsd writes to each local client with a blocking sendall while holding a transport
lock, so a client that stops reading stalls every relay; its RPC loop serves one
control client at a time and waits on it forever. This module gives every socket
the process accepts a send timeout, and every RPC connection a receive timeout, so
the stuck client is dropped instead. It then runs the next sitecustomize on sys.path.
"""

import errno
import importlib.machinery
import importlib.util
import os
import select
import socket
import struct
import sys
import time

SEND_TIMEOUT = 10
CONTROL_RECV_TIMEOUT = 5

_WSAETIMEDOUT = 10060
_TIMEOUT_ERRNOS = {errno.EAGAIN, errno.EWOULDBLOCK, _WSAETIMEDOUT}
_DONTWAIT = getattr(socket, "MSG_DONTWAIT", 0)
# macOS reports a socket writable once this much send buffer is free (SO_SNDLOWAT),
# so a send no larger than this after a writable poll does not block there.
_SEND_CHUNK = 2048


def _log(message):
    print(f"[coyote-rnsd-guard] {message}", file=sys.stderr, flush=True)


def _timed_out(exc):
    return (
        isinstance(exc, (BlockingIOError, TimeoutError))
        or exc.errno in _TIMEOUT_ERRNOS
        or getattr(exc, "winerror", None) == _WSAETIMEDOUT
    )


def _describe(peer):
    if isinstance(peer, tuple):
        return f"{peer[0]}:{peer[1]}"
    return "a local program"


def _timeval(seconds):
    if os.name == "nt":
        return seconds * 1000
    return struct.pack("ll", seconds, 0)


def _set_timeout(sock, option, seconds):
    sock.setsockopt(socket.SOL_SOCKET, option, _timeval(seconds))


def _check_readback(option, seconds):
    want = _timeval(seconds)
    with socket.socket() as probe:
        probe.setsockopt(socket.SOL_SOCKET, option, want)
        if isinstance(want, int):
            got = probe.getsockopt(socket.SOL_SOCKET, option)
        else:
            got = probe.getsockopt(socket.SOL_SOCKET, option, len(want))
    if got != want:
        raise OSError(f"socket option {option} reads back {got!r}, not {want!r}")


def _wait_writable(sock, timeout):
    if hasattr(select, "poll"):
        poller = select.poll()
        poller.register(sock, select.POLLOUT)
        return bool(poller.poll(timeout * 1000))
    return bool(select.select([], [sock], [], timeout)[1])


class _GuardedSocket(socket.socket):
    __slots__ = ()

    def sendall(self, data, flags=0):
        if self.gettimeout() is not None:
            return super().sendall(data, flags)
        try:
            self._sendall_by_deadline(data, flags)
        except OSError as exc:
            if _timed_out(exc):
                try:
                    peer = self.getpeername()
                except OSError:
                    peer = None
                _log(f"dropped client {_describe(peer)}: it read nothing for {SEND_TIMEOUT} s")
            raise

    # SO_SNDTIMEO alone does not bound a blocking sendall: a send that times out after
    # copying some bytes returns a partial count and sendall blocks again, and macOS
    # restarts the wait whenever the peer's receive buffer grows and ignores
    # MSG_DONTWAIT. Small sends only after a writable poll, against one deadline, keep
    # the whole call within SEND_TIMEOUT.
    def _sendall_by_deadline(self, data, flags):
        view = memoryview(data).cast("B")
        deadline = time.monotonic() + SEND_TIMEOUT
        while view:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not _wait_writable(self, remaining):
                raise TimeoutError(
                    errno.ETIMEDOUT, f"the peer did not take the data within {SEND_TIMEOUT} s"
                )
            try:
                view = view[self.send(view[:_SEND_CHUNK], flags | _DONTWAIT):]
            except BlockingIOError:
                pass


def _guarded_accept(self):
    fd, addr = self._accept()
    sock = _GuardedSocket(self.family, self.type, self.proto, fileno=fd)
    if socket.getdefaulttimeout() is None and self.gettimeout():
        sock.setblocking(True)
    _set_timeout(sock, socket.SO_SNDTIMEO, SEND_TIMEOUT)
    return sock, addr


def _patch_accept():
    _check_readback(socket.SO_SNDTIMEO, SEND_TIMEOUT)
    socket.socket.accept = _guarded_accept


def _patch_control_listener():
    import multiprocessing.connection as connection

    class _GuardedConnection(connection.Connection):
        def __init__(self, handle, peer):
            super().__init__(handle)
            self._peer = peer

        def _recv(self, size, *args):
            try:
                return super()._recv(size, *args)
            except OSError as exc:
                if _timed_out(exc):
                    _log(
                        f"dropped control client {_describe(self._peer)}: "
                        f"it sent nothing for {CONTROL_RECV_TIMEOUT} s"
                    )
                raise

        def _send(self, buf, *args):
            try:
                return super()._send(buf, *args)
            except OSError as exc:
                if _timed_out(exc):
                    _log(
                        f"dropped control client {_describe(self._peer)}: "
                        f"it read nothing for {SEND_TIMEOUT} s"
                    )
                raise

    def accept(self):
        s, self._last_accepted = self._socket.accept()
        _set_timeout(s, socket.SO_RCVTIMEO, CONTROL_RECV_TIMEOUT)
        s.setblocking(True)
        return _GuardedConnection(s.detach(), self._last_accepted)

    _check_readback(socket.SO_RCVTIMEO, CONTROL_RECV_TIMEOUT)
    connection.SocketListener.accept = accept


def _install(patch):
    try:
        patch()
    except Exception as exc:
        _log(f"not active: {type(exc).__name__}: {exc}")
        return False
    return True


def _run_next_sitecustomize():
    here = os.path.dirname(os.path.abspath(__file__))
    for entry in sys.path:
        try:
            if os.path.samefile(entry or os.curdir, here):
                continue
        except OSError:
            pass
        spec = importlib.machinery.PathFinder.find_spec("sitecustomize", [entry])
        if spec is not None:
            module = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(module)
            return


if all([_install(_patch_accept), _install(_patch_control_listener)]):
    _log(
        f"on: a client that reads nothing for {SEND_TIMEOUT} s is dropped; "
        f"a control client that sends nothing for {CONTROL_RECV_TIMEOUT} s is dropped"
    )
_run_next_sitecustomize()
COYOTE_RNSD_GUARD
}

# PYTHONPATH splits on `:`, so the guard would not load on either platform. systemd also
# reads `"` and `%` inside Environment= as syntax, and a newline ends the line.
refuse_unsafe_guard_dir() {
  case "$GUARD_DIR" in
    *:*)
      err "the mesh service guard would live in $GUARD_DIR, and PYTHONPATH cannot carry a path holding a colon; set COYOTE_CONFIG_DIR to a directory without one"
      exit 2;;
  esac
  if [[ "$OS" != "linux" ]]; then return 0; fi
  case "$GUARD_DIR" in
    *'"'*|*%*|*$'\n'*)
      err "the mesh service guard would live in $GUARD_DIR, and a systemd unit cannot carry a path holding a double quote, a percent sign or a newline; set COYOTE_CONFIG_DIR to a directory without them"
      exit 2;;
  esac
}

# rnsd imports Python from here at startup, so nobody but the owner may write to it.
prepare_guard_dir() {
  (umask 022; mkdir -p "$GUARD_DIR")
  chmod 755 "$GUARD_DIR"
}

systemd_unit_text() {
  cat <<EOF
[Unit]
Description=Reticulum daemon for Coyote mesh
After=network.target

[Service]
ExecStart="$RNSD" --config "$RNS_DIR"
Environment=PYTHONUNBUFFERED=1
Environment="PYTHONPATH=$GUARD_DIR"
Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
EOF
}

# sed rather than ${text//x/y}: bash 3.2 keeps quotes inside the replacement literally,
# and bash 5.2 reads an unquoted `&` there as the matched text.
xml_escape() {
  printf '%s' "$1" | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g' -e 's/"/\&quot;/g'
}

launchd_plist_text() {
  local rnsd dir log guard
  rnsd="$(xml_escape "$RNSD")"
  dir="$(xml_escape "$RNS_DIR")"
  log="$(xml_escape "$LAUNCHD_LOG")"
  guard="$(xml_escape "$GUARD_DIR")"
  cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>$LAUNCHD_LABEL</string>
  <key>ProgramArguments</key>
  <array>
    <string>$rnsd</string>
    <string>--config</string>
    <string>$dir</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PYTHONUNBUFFERED</key>
    <string>1</string>
    <key>PYTHONPATH</key>
    <string>$guard</string>
  </dict>
  <key>StandardOutPath</key>
  <string>$log</string>
  <key>StandardErrorPath</key>
  <string>$log</string>
</dict>
</plist>
EOF
}

# Returns 1 when $1 already holds exactly the text $2.
definition_differs() {
  local path="$1" text="$2"
  if [[ -f "$path" ]] && [[ "$(cat "$path")" == "$text" ]]; then
    return 1
  fi
  return 0
}

# Writes $2 to $1 unless the file already holds exactly that text; returns 1 when nothing changed.
write_if_changed() {
  local path="$1" text="$2"
  if ! definition_differs "$path" "$text"; then
    return 1
  fi
  mkdir -p "$(dirname "$path")"
  TMP_FILE="$(mktemp "$(dirname "$path")/.$(basename "$path").XXXXXX")"
  printf '%s\n' "$text" > "$TMP_FILE"
  chmod 644 "$TMP_FILE"
  mv "$TMP_FILE" "$path"
  TMP_FILE=""
  return 0
}

port_open() {
  (exec 3<>"/dev/tcp/127.0.0.1/$LISTEN_PORT") 2>/dev/null
}

# Before the exit 3: which config the daemon read and the tail of its log. $1 is the
# log file on macOS; on Linux the journal is the log.
readiness_diagnostics() {
  local source="$1" reported=""
  log "The mesh service runs with --config $RNS_DIR, so it read $RNS_CONFIG"
  if [[ "$OS" == "linux" ]]; then
    if ! command -v journalctl >/dev/null 2>&1; then
      log "journalctl is not on PATH; read the service log with: $source"
      return 0
    fi
    log "Last 10 lines of $source:"
    journalctl --user -u "$SERVICE_NAME" -n 10 --no-pager || true
    reported="$(journalctl --user -u "$SERVICE_NAME" --no-pager 2>/dev/null | grep 'Configuration loaded from' | tail -n 1 || true)"
  else
    if [[ ! -f "$source" ]]; then return 0; fi
    log "Last 10 lines of $source:"
    tail -n 10 "$source"
    reported="$(grep 'Configuration loaded from' "$source" | tail -n 1 || true)"
  fi
  if [[ -n "$reported" ]]; then
    log "The mesh service reported: $reported"
  fi
}

wait_ready() {
  local waited=0
  log "Waiting for the mesh service on 127.0.0.1:$LISTEN_PORT"
  # Readiness is the relay port this script opens; Coyote itself attaches over the shared instance.
  while [[ "$waited" -lt "$READY_TIMEOUT" ]]; do
    if port_open; then
      log "The mesh service is listening on 127.0.0.1:$LISTEN_PORT"
      return 0
    fi
    sleep 1
    waited=$((waited + 1))
  done
  readiness_diagnostics "$1"
  err "the mesh service did not open 127.0.0.1:$LISTEN_PORT within ${READY_TIMEOUT}s. Logs: $1"
  exit 3
}

user_bus_reachable() {
  systemctl --user show-environment >/dev/null 2>&1 || systemctl --user is-system-running >/dev/null 2>&1
}

linger_hint() {
  log "Hint: 'loginctl enable-linger ${USER:-$(id -un)}' keeps it running when you are logged out"
  log "Logs: journalctl --user -u $SERVICE_NAME"
}

service_linux() {
  local guard unit
  guard="$(rnsd_guard_text)"
  unit="$(systemd_unit_text)"
  if [[ "$DRY_RUN" -eq 1 ]]; then
    local differs=0
    if definition_differs "$GUARD_FILE" "$guard"; then
      differs=1
      log "Would write $GUARD_FILE"
    else
      log "Guard: $GUARD_FILE already present with this content"
    fi
    if definition_differs "$SYSTEMD_UNIT" "$unit"; then
      differs=1
      log "Would write $SYSTEMD_UNIT:"
    else
      log "Service: $SYSTEMD_UNIT already present with this content"
    fi
    echo
    echo "$unit"
    echo
    if user_bus_reachable; then
      log "Would run: systemctl --user daemon-reload && systemctl --user enable --now $SERVICE_NAME (unless already active)"
      if [[ "$differs" -eq 1 ]] && systemctl --user is-active --quiet "$SERVICE_NAME"; then
        log "Would run: systemctl --user daemon-reload && systemctl --user restart $SERVICE_NAME"
      fi
    else
      log "No user session bus here; would write the unit and print how to enable it"
    fi
    linger_hint
    return 0
  fi

  local changed=0 reason="the new $GUARD_FILE takes effect"
  prepare_guard_dir
  if write_if_changed "$GUARD_FILE" "$guard"; then
    changed=1
    log "Wrote $GUARD_FILE"
  else
    log "$GUARD_FILE already present with this content"
  fi
  if write_if_changed "$SYSTEMD_UNIT" "$unit"; then
    changed=1
    reason="the new unit takes effect"
    log "Wrote $SYSTEMD_UNIT"
  else
    log "$SYSTEMD_UNIT already present with this content"
  fi

  if ! user_bus_reachable; then
    log "No user session bus (systemctl --user cannot connect). Enable the service from a login session with:"
    log "  systemctl --user daemon-reload && systemctl --user enable --now $SERVICE_NAME"
    linger_hint
    return 0
  fi
  systemctl --user daemon-reload
  if systemctl --user is-active --quiet "$SERVICE_NAME"; then
    if [[ "$changed" -eq 1 || "$RELAY_ADDED" -eq 1 ]]; then
      if [[ "$changed" -eq 1 ]]; then
        log "Restarting $SERVICE_NAME so $reason..."
      else
        log "Restarting $SERVICE_NAME so it connects to the new [[Team Relay]]..."
      fi
      if ! systemctl --user restart "$SERVICE_NAME"; then
        err "systemctl --user restart $SERVICE_NAME failed and the service may be stopped; check: systemctl --user status $SERVICE_NAME, then run: systemctl --user restart $SERVICE_NAME"
        exit 3
      fi
      RNSD_RELOAD="restarted"
    else
      log "$SERVICE_NAME is already running; not restarted"
    fi
  else
    systemctl --user enable --now "$SERVICE_NAME"
    log "Enabled and started $SERVICE_NAME"
    RNSD_RELOAD="started"
  fi
  linger_hint
  wait_ready "journalctl --user -u $SERVICE_NAME"
  if ! systemctl --user is-active --quiet "$SERVICE_NAME"; then
    log "WARNING: 127.0.0.1:$LISTEN_PORT is open but $SERVICE_NAME is not active; something else holds the port"
  fi
}

launchd_loaded() {
  launchctl print "gui/$(id -u)/$LAUNCHD_LABEL" >/dev/null 2>&1
}

# Bootstrapping while the old agent is still loaded fails with "Input/output error".
wait_launchd_unloaded() {
  local waited=0
  while launchd_loaded; do
    if [[ "$waited" -ge "$LAUNCHD_UNLOAD_STEPS" ]]; then
      err "launchd did not unload $LAUNCHD_LABEL within $LAUNCHD_UNLOAD_SECS s; run: launchctl bootout gui/$(id -u)/$LAUNCHD_LABEL, wait a moment, then launchctl bootstrap gui/$(id -u) \"$LAUNCHD_PLIST\""
      exit 3
    fi
    sleep 0.25
    waited=$((waited + 1))
  done
}

service_darwin() {
  local guard plist
  guard="$(rnsd_guard_text)"
  plist="$(launchd_plist_text)"
  if [[ "$DRY_RUN" -eq 1 ]]; then
    local differs=0
    if definition_differs "$GUARD_FILE" "$guard"; then
      differs=1
      log "Would write $GUARD_FILE"
    else
      log "Guard: $GUARD_FILE already present with this content"
    fi
    if definition_differs "$LAUNCHD_PLIST" "$plist"; then
      differs=1
      log "Would write $LAUNCHD_PLIST:"
    else
      log "Service: $LAUNCHD_PLIST already present with this content"
    fi
    echo
    echo "$plist"
    echo
    if launchd_loaded; then
      if [[ "$differs" -eq 1 ]]; then
        log "Would run: launchctl bootout gui/$(id -u)/$LAUNCHD_LABEL"
        log "Would wait for launchd to unload $LAUNCHD_LABEL (up to $LAUNCHD_UNLOAD_SECS s)"
        log "Would run: launchctl bootstrap gui/$(id -u) \"$LAUNCHD_PLIST\""
      else
        log "$LAUNCHD_LABEL is already loaded; nothing to do"
      fi
    else
      log "Would run: launchctl bootstrap gui/$(id -u) \"$LAUNCHD_PLIST\""
    fi
    log "Logs: $LAUNCHD_LOG"
    return 0
  fi

  local changed=0 reason="the new $GUARD_FILE takes effect"
  prepare_guard_dir
  if write_if_changed "$GUARD_FILE" "$guard"; then
    changed=1
    log "Wrote $GUARD_FILE"
  else
    log "$GUARD_FILE already present with this content"
  fi
  if write_if_changed "$LAUNCHD_PLIST" "$plist"; then
    changed=1
    reason="the new plist takes effect"
    log "Wrote $LAUNCHD_PLIST"
  else
    log "$LAUNCHD_PLIST already present with this content"
  fi
  if command -v plutil >/dev/null 2>&1; then plutil -lint "$LAUNCHD_PLIST"; fi
  mkdir -p "$(dirname "$LAUNCHD_LOG")"

  if launchd_loaded; then
    if [[ "$changed" -eq 1 ]]; then
      log "Restarting the mesh service agent so $reason (launchctl bootout, then bootstrap)..."
      # bootout answers "36: Operation now in progress" while the agent is still exiting; the poll below is the real check.
      launchctl bootout "gui/$(id -u)/$LAUNCHD_LABEL" || true
      wait_launchd_unloaded
      if ! launchctl bootstrap "gui/$(id -u)" "$LAUNCHD_PLIST"; then
        err "launchctl bootstrap failed and the mesh service agent is not loaded; run: launchctl bootstrap gui/$(id -u) \"$LAUNCHD_PLIST\""
        exit 3
      fi
      log "Bootstrapped $LAUNCHD_LABEL"
      RNSD_RELOAD="restarted"
    elif [[ "$RELAY_ADDED" -eq 1 ]]; then
      log "Restarting $LAUNCHD_LABEL so it connects to the new [[Team Relay]]..."
      if ! launchctl kickstart -k "gui/$(id -u)/$LAUNCHD_LABEL"; then
        err "launchctl kickstart -k gui/$(id -u)/$LAUNCHD_LABEL failed; check: launchctl print gui/$(id -u)/$LAUNCHD_LABEL, then run that kickstart again"
        exit 3
      fi
      RNSD_RELOAD="restarted"
    else
      log "$LAUNCHD_LABEL is already loaded; not restarted"
    fi
  else
    launchctl bootstrap "gui/$(id -u)" "$LAUNCHD_PLIST"
    log "Bootstrapped $LAUNCHD_LABEL"
    firewall_pointer_darwin
    RNSD_RELOAD="started"
  fi
  log "Logs: $LAUNCHD_LOG"
  wait_ready "$LAUNCHD_LOG"
  if ! launchd_loaded; then
    log "WARNING: 127.0.0.1:$LISTEN_PORT is open but $LAUNCHD_LABEL is not loaded; something else holds the port"
  fi
}

print_next_steps() {
  if [[ "$RELAY_ADDED" -eq 1 ]]; then
    case "$RNSD_RELOAD" in
      restarted) log "Added [[Team Relay]] -> $RELAY_HOST:$RELAY_PORT to $RNS_CONFIG and restarted $(service_label).";;
      started) log "Added [[Team Relay]] -> $RELAY_HOST:$RELAY_PORT to $RNS_CONFIG and started $(service_label).";;
      *) log "Added [[Team Relay]] -> $RELAY_HOST:$RELAY_PORT to $RNS_CONFIG. Restart the mesh service so it connects to the relay: $(restart_command)";;
    esac
  fi
  log "Diagnostics: 'rnstatus' shows the mesh service and what it is connected to"
  log "Matching coyote config: nothing to add; Coyote uses this mesh service by default (set mesh.rnsd only for a non-default mesh service or port)."
  if [[ "$RELAY_FOR_HAND_EDIT" -eq 0 ]]; then
    log "Next: start coyote and run \`.mesh on\`"
  elif [[ "$RNS_DIR_SYSTEM" -eq 1 ]]; then
    log "Next: add the [[Team Relay]] stanza above to $RNS_CONFIG, then restart the mesh service that reads it"
  else
    log "Next: add the [[Team Relay]] stanza above to $RNS_CONFIG, then $(restart_command)"
  fi
  if [[ -n "$RELAY_HOST" ]]; then
    log "A mailbox server is optional. If your team uses one, add its session address (not the relay host:port) to mesh.propagation_nodes in config.yaml; .mesh config show lists the mailbox servers seen, with their addresses."
  fi
}

main() {
  trap cleanup EXIT
  trap 'cleanup; exit 130' INT
  trap 'cleanup; exit 143' TERM

  parse_args "$@"
  need_cmd uname
  need_cmd mktemp
  detect_os
  refuse_root
  resolve_paths
  choose_rung

  log "OS: $OS"
  log "BIN_DIR: $BIN_DIR"
  inspect_existing_rnsd
  log "Install: $(describe_rung)"
  if [[ -f "$RNS_CONFIG" ]]; then
    log "Config: $RNS_CONFIG (already there)"
  else
    log "Config: $RNS_CONFIG (to be written)"
  fi
  log "Config dir: $RNS_DIR_REASON"
  if [[ "$NO_SERVICE" -eq 1 ]]; then
    log "Service: skipped (--no-service)"
  elif [[ "$RNS_DIR_SYSTEM" -eq 1 ]]; then
    log "Service: skipped; the mesh service reads the system config $RNS_CONFIG, so run it the way that config's owner intends (a user service here would start a second mesh service on --config $RNS_DIR)"
  elif [[ "$OS" == "linux" ]]; then
    refuse_unsafe_guard_dir
    log "Service: systemd user unit $SYSTEMD_UNIT"
  else
    refuse_unsafe_guard_dir
    log "Service: launchd agent $LAUNCHD_PLIST"
  fi

  if [[ "$DRY_RUN" -eq 1 ]]; then
    log "Dry run: nothing will be written"
  else
    install_rnsd
  fi

  write_config

  if [[ "$NO_SERVICE" -eq 0 && "$RNS_DIR_SYSTEM" -eq 0 ]]; then
    if [[ "$OS" == "linux" ]]; then service_linux; else service_darwin; fi
  fi

  print_next_steps
}

main "$@"
