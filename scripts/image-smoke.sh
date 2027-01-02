#!/usr/bin/env bash
# Smoke test for a built coyote image: proves the entrypoint contract (rnsd beside
# the main command with its socket guard loaded, TERM/INT delivered to the main
# command and not to rnsd, exit-code passthrough, config rendering and its guards).
#
# Usage: image-smoke.sh <image>
set -euo pipefail

usage() {
  echo "usage: $0 <image>" >&2
  exit 2
}

[[ $# -eq 1 ]] || usage
image="$1"
[[ -n "$image" ]] || usage

suffix="$$-$(date +%s)"
t="coyote-smoke-main-$suffix"
i="coyote-smoke-int-$suffix"
scratch="$(mktemp -d)"
label="coyote-smoke=$suffix"

# A `timeout`-killed docker client leaves its container behind (`--rm` fires only
# when the client sees the exit), so the sweep goes by label before the names.
cleanup() {
  docker ps -aq --filter "label=$label" | xargs -r docker rm -f >/dev/null 2>&1 || true
  docker rm -f "$t" "$i" >/dev/null 2>&1 || true
  rm -rf "$scratch"
}
trap cleanup EXIT

ok() {
  echo "ok: $*"
}

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

fail_with_logs() {
  local container="$1"
  shift
  echo "FAIL: $*" >&2
  echo "--- docker logs $container (last 40 lines)" >&2
  docker logs "$container" 2>&1 | tail -n 40 >&2 || true
  exit 1
}

wait_exec() {
  local container="$1" probe="$2" deadline
  deadline=$(( $(date +%s) + 30 ))
  while (( $(date +%s) < deadline )); do
    if docker exec "$container" bash -c "$probe" >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  return 1
}

# A 90 s ceiling on the `docker run --rm` steps where `timeout` exists (Linux CI;
# macOS has none), so an entrypoint that never returns fails the smoke (exit 124)
# instead of hanging it.
bounded() {
  if command -v timeout >/dev/null 2>&1; then
    timeout 90 "$@"
  else
    "$@"
  fi
}

# 1. The passthrough branch: the Docker Sandboxes keep-alive shape, where rnsd must start too.
docker run -d --name "$t" --label "$label" "$image" sh -c 'sleep infinity' >/dev/null
ok "started $t"

# 2. The coyote binary is on PATH and runs as uid 1000.
version="$(docker exec "$t" coyote --version)" || fail_with_logs "$t" "coyote --version failed"
[[ -n "$version" ]] || fail_with_logs "$t" "coyote --version printed nothing"
ok "coyote --version: $version"

# 3. rnsd came up; its 4242 TCPServerInterface answers.
wait_exec "$t" 'exec 3<>/dev/tcp/127.0.0.1/4242' \
  || fail_with_logs "$t" "127.0.0.1:4242 did not answer within 30 s"
ok "rnsd listens on 127.0.0.1:4242"

# 3b. rnsd imported the guard from /opt/coyote/rnsd-guard: it prints its `on:` line to
#     rnsd's stderr, the container's, before rnsd opens any interface. `docker logs` is
#     captured before grep for the pipefail reason given at step 8.
rnsd_logs="$(docker logs "$t" 2>&1)"
grep -qF '[coyote-rnsd-guard] on:' <<<"$rnsd_logs" \
  || fail_with_logs "$t" "rnsd's stderr has no [coyote-rnsd-guard] on: line; the guard did not load"
! grep -qF '[coyote-rnsd-guard] not active' <<<"$rnsd_logs" \
  || fail_with_logs "$t" "the rnsd guard loaded but reported itself not active"
ok "rnsd loaded the socket guard"

# 4. Process model: tini is PID 1, rnsd and the main child are uid 1000, rnsd owns its session.
ps_table="$(docker exec "$t" ps -eo pid,user,comm)"
pid1_comm="$(docker exec "$t" ps -o comm= -p 1)"
[[ "$pid1_comm" == "tini" ]] || fail_with_logs "$t" "PID 1 is $pid1_comm, not tini:"$'\n'"$ps_table"
ok "PID 1 is tini"
uid_comm="$(docker exec "$t" ps -eo uid=,comm=)"
grep -Eq '^ *1000 +rnsd$' <<<"$uid_comm" || fail_with_logs "$t" "no rnsd owned by uid 1000:"$'\n'"$ps_table"
grep -Eq '^ *1000 +sleep$' <<<"$uid_comm" || fail_with_logs "$t" "no sleep (main child) owned by uid 1000:"$'\n'"$ps_table"
ok "rnsd and the main child run as uid 1000"
rnsd_row="$(docker exec "$t" ps -eo pid=,sid=,comm= | awk '$3 == "rnsd"')"
[[ -n "$rnsd_row" ]] || fail_with_logs "$t" "no rnsd row in ps:"$'\n'"$ps_table"
read -r rnsd_pid rnsd_sid _ <<<"$rnsd_row"
[[ "$rnsd_pid" == "$rnsd_sid" ]] || fail_with_logs "$t" "rnsd pid $rnsd_pid is not its own session leader (sid $rnsd_sid)"
ok "rnsd is a session leader (pid $rnsd_pid == sid)"
exec_uid="$(docker exec "$t" id -u)"
[[ "$exec_uid" == "1000" ]] || fail "docker exec runs as uid $exec_uid, not 1000"
ok "container user is uid 1000"

# 5. The interpreter rnsd runs under, found via its shebang.
docker exec "$t" bash -c '"$(sed -n "1s/^#!//p" "$(command -v rnsd)")" -c "import ssl, cryptography"' \
  || fail_with_logs "$t" "rnsd's interpreter cannot import ssl and cryptography"
ok "rnsd's python imports ssl and cryptography"

# 5b. The shared instance Coyote attaches to by default answers on its abstract
# socket (Linux: @rns/default; the 37428 port is inert there).
rnsd_python="$(docker exec "$t" bash -c 'sed -n "1s/^#!//p" "$(command -v rnsd)"')"
wait_exec "$t" "'$rnsd_python' -c 'import socket; s = socket.socket(socket.AF_UNIX); s.connect(\"\\0rns/default\")'" \
  || fail_with_logs "$t" "the shared instance @rns/default did not answer within 30 s"
ok "rnsd's shared instance answers on @rns/default"

# 6. The rendered config: logging section and shared instance present, loopback listener only,
# no opt-in stanzas.
config="$(docker exec "$t" cat /home/agent/.reticulum/config)"
for needle in '[logging]' 'loglevel = 4' 'ingress_control = No' 'listen_ip = 127.0.0.1' \
  'share_instance = Yes' 'shared_instance_port = 37428' 'instance_name = default'; do
  grep -qF -- "$needle" <<<"$config" || fail "rendered config lacks \`$needle\`:"$'\n'"$config"
done
for absent in 'AutoInterface' 'Team Relay' 'share_instance = No'; do
  ! grep -qF -- "$absent" <<<"$config" || fail "rendered config must not contain \`$absent\` by default:"$'\n'"$config"
done
ok "rendered config has the logging section, the shared-instance keys and the loopback listener only"

# 7. docker's default grace is 10 s before SIGKILL; TERM must reach the main child well inside it.
start=$(date +%s)
docker stop "$t" >/dev/null
elapsed=$(( $(date +%s) - start ))
[[ "$elapsed" -lt 10 ]] || fail_with_logs "$t" "docker stop took ${elapsed}s"
exit_code="$(docker inspect --format '{{.State.ExitCode}}' "$t")"
[[ "$exit_code" == "143" ]] || fail_with_logs "$t" "exit code after docker stop is $exit_code, not 143"
ok "docker stop took ${elapsed}s and exited 143"

# 8. INT reaches the main command (tini -g, foreground child with default dispositions)
#    and not rnsd, which exits on SIGINT (RNS Reticulum.py:418): a command that handles
#    INT keeps running with its daemon, one that does not dies of it as under plain docker.
#    `docker logs` is captured before grep: under pipefail a `grep -q` that exits on its
#    first match would leave `docker logs` dead of SIGPIPE and the pipeline failed.
docker run -d --name "$i" --label "$label" "$image" bash -c 'trap "echo main-got-INT" INT; while :; do sleep 1; done' >/dev/null
wait_exec "$i" 'exec 3<>/dev/tcp/127.0.0.1/4242' \
  || fail_with_logs "$i" "127.0.0.1:4242 did not answer within 30 s in the INT container"
docker kill -s INT "$i" >/dev/null
trapped=0
deadline=$(( $(date +%s) + 10 ))
while (( $(date +%s) < deadline )); do
  logs="$(docker logs "$i" 2>&1)"
  if grep -q 'main-got-INT' <<<"$logs"; then
    trapped=1
    break
  fi
  sleep 1
done
[[ "$trapped" == "1" ]] || fail_with_logs "$i" "the main command's INT trap did not fire within 10 s"
comms="$(docker exec "$i" ps -eo comm=)"
grep -qx rnsd <<<"$comms" || fail_with_logs "$i" "rnsd did not survive an INT the main command handled"
ok "INT reaches the main command and leaves rnsd running"
docker rm -f "$i" >/dev/null
docker run -d --name "$i" --label "$label" "$image" sh -c 'sleep 999' >/dev/null
wait_exec "$i" 'exec 3<>/dev/tcp/127.0.0.1/4242' \
  || fail_with_logs "$i" "127.0.0.1:4242 did not answer within 30 s in the unhandled-INT container"
docker kill -s INT "$i" >/dev/null
deadline=$(( $(date +%s) + 10 ))
while (( $(date +%s) < deadline )); do
  [[ "$(docker inspect -f '{{.State.Running}}' "$i")" == "true" ]] || break
  sleep 1
done
[[ "$(docker inspect -f '{{.State.Running}}' "$i")" == "false" ]] \
  || fail_with_logs "$i" "the unhandled-INT container was still running 10 s after the INT"
rc="$(docker inspect -f '{{.State.ExitCode}}' "$i")"
[[ "$rc" == "130" ]] || fail_with_logs "$i" "INT on an unhandled main command gave exit $rc, not 130"
ok "INT on an unhandled main command exits 130"
docker rm -f "$i" >/dev/null

# 9. The main child's exit status is the container's exit status.
set +e
bounded docker run --rm --label "$label" "$image" sh -c 'exit 7' 2>"$scratch/exit7.stderr"
rc=$?
set -e
[[ "$rc" != "124" ]] || fail "the exit-code passthrough container did not exit within 90 s:"$'\n'"$(cat "$scratch/exit7.stderr")"
[[ "$rc" == "7" ]] || fail "exit code passthrough gave $rc, not 7:"$'\n'"$(cat "$scratch/exit7.stderr")"
ok "exit code 7 passes through"

# 10. The opt-out leaves no rnsd behind.
set +e
bounded docker run --rm --label "$label" -e COYOTE_MESH_RNSD=0 "$image" bash -c 'sleep 1; ! pgrep -x rnsd' 2>/dev/null
rc=$?
set -e
[[ "$rc" != "124" ]] || fail "the COYOTE_MESH_RNSD=0 container did not exit within 90 s"
[[ "$rc" == "0" ]] || fail "rnsd ran despite COYOTE_MESH_RNSD=0"
ok "COYOTE_MESH_RNSD=0 starts no rnsd"

# 11. Only ~/.reticulum and /tmp need to be writable for rnsd to start.
set +e
read_only_err="$(bounded docker run --rm --label "$label" --read-only --tmpfs /home/agent/.reticulum --tmpfs /tmp "$image" \
  bash -c 'for _ in {1..60}; do exec 3<>/dev/tcp/127.0.0.1/4242 && exit 0; sleep 0.5; done; exit 1' 2>&1 >/dev/null)"
rc=$?
set -e
[[ "$rc" != "124" ]] || fail "the read-only container did not exit within 90 s:"$'\n'"$read_only_err"
[[ "$rc" == "0" ]] || fail "rnsd did not come up on a read-only root with tmpfs mounts:"$'\n'"$read_only_err"
ok "rnsd comes up on a read-only root"

# 12. A malformed relay value warns and is dropped from the config; the main child is unaffected.
#     stdout is the `cat` of the rendered config, stderr the entrypoint's own lines.
set +e
bad_relay_config="$(bounded docker run --rm --label "$label" -e COYOTE_MESH_RELAY=bad "$image" sh -c 'cat ~/.reticulum/config' 2>"$scratch/bad-relay.stderr")"
rc=$?
set -e
[[ "$rc" != "124" ]] || fail "the COYOTE_MESH_RELAY=bad container did not exit within 90 s:"$'\n'"$(cat "$scratch/bad-relay.stderr")"
[[ "$rc" == "0" ]] || fail "COYOTE_MESH_RELAY=bad changed the main child's exit code to $rc:"$'\n'"$(cat "$scratch/bad-relay.stderr")"
grep -q 'WARNING:' "$scratch/bad-relay.stderr" || fail "COYOTE_MESH_RELAY=bad produced no WARNING:"$'\n'"$(cat "$scratch/bad-relay.stderr")"
grep -qF '[[Coyote Sessions]]' <<<"$bad_relay_config" || fail "COYOTE_MESH_RELAY=bad left no rendered config:"$'\n'"$bad_relay_config"
! grep -qF 'Team Relay' <<<"$bad_relay_config" || fail "COYOTE_MESH_RELAY=bad still wrote a Team Relay stanza:"$'\n'"$bad_relay_config"
ok "a malformed COYOTE_MESH_RELAY warns, writes no relay stanza and never blocks the main child"

# 13. COYOTE_MESH_LAN=1 adds the AutoInterface and says what a transport node on the LAN does.
set +e
lan_config="$(bounded docker run --rm --label "$label" -e COYOTE_MESH_LAN=1 "$image" sh -c 'cat ~/.reticulum/config' 2>"$scratch/lan.stderr")"
rc=$?
set -e
[[ "$rc" != "124" ]] || fail "the COYOTE_MESH_LAN=1 container did not exit within 90 s:"$'\n'"$(cat "$scratch/lan.stderr")"
[[ "$rc" == "0" ]] || fail "COYOTE_MESH_LAN=1 run failed with $rc:"$'\n'"$(cat "$scratch/lan.stderr")"
grep -qF 'type = AutoInterface' <<<"$lan_config" || fail "COYOTE_MESH_LAN=1 rendered no AutoInterface:"$'\n'"$lan_config"
grep -qF 'COYOTE_MESH_LAN=1:' "$scratch/lan.stderr" || fail "COYOTE_MESH_LAN=1 printed no LAN note:"$'\n'"$(cat "$scratch/lan.stderr")"
ok "COYOTE_MESH_LAN=1 renders the AutoInterface and prints the LAN note"

# 14. An existing config is never overwritten and the entrypoint says which variables it
#     left unapplied. The outer run (RNSD=0) renders nothing; the nested entrypoint is the
#     real one meeting a pre-existing file.
set +e
existing_stdout="$(bounded docker run --rm --label "$label" -e COYOTE_MESH_RNSD=0 "$image" sh -c 'mkdir -p ~/.reticulum; printf "# mine\n" > ~/.reticulum/config; env -u COYOTE_MESH_RNSD COYOTE_MESH_LAN=1 /usr/local/bin/coyote-entrypoint sh -c "cat ~/.reticulum/config"' 2>"$scratch/existing.stderr")"
rc=$?
set -e
[[ "$rc" != "124" ]] || fail "the existing-config container did not exit within 90 s:"$'\n'"$(cat "$scratch/existing.stderr")"
[[ "$rc" == "0" ]] || fail "the existing-config run failed with $rc:"$'\n'"$(cat "$scratch/existing.stderr")"
[[ "$existing_stdout" == "# mine" ]] || fail "an existing config was rewritten; it now reads:"$'\n'"$existing_stdout"
grep -qF 'config exists; COYOTE_MESH_LAN not applied' "$scratch/existing.stderr" \
  || fail "no note about the unapplied COYOTE_MESH_LAN on an existing config:"$'\n'"$(cat "$scratch/existing.stderr")"
ok "an existing config is kept and the unapplied variable is named"

# 15. A missing template warns and skips rnsd; the main child still runs with its own status.
set +e
no_template_err="$(bounded docker run --rm --label "$label" --tmpfs /opt/coyote "$image" sh -c 'exit 0' 2>&1 >/dev/null)"
rc=$?
set -e
[[ "$rc" != "124" ]] || fail "the missing-template container did not exit within 90 s:"$'\n'"$no_template_err"
[[ "$rc" == "0" ]] || fail "a missing template changed the main child's exit code to $rc:"$'\n'"$no_template_err"
grep -q 'WARNING:' <<<"$no_template_err" || fail "a missing template produced no WARNING:"$'\n'"$no_template_err"
grep -q 'rnsd not started' <<<"$no_template_err" || fail "a missing template did not skip rnsd:"$'\n'"$no_template_err"
ok "a missing template warns, skips rnsd and never blocks the main child"

echo "all image smoke assertions passed for $image"
