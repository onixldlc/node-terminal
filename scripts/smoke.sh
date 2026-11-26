#!/usr/bin/env bash
# Starts node-terminal, a binary or an image, and runs smoke.py against it.
#
#   smoke.sh binary <path> <version>
#   smoke.sh image <image> <version>
#
# Output is captured and matched from variables, not piped into grep -q:
# grep exiting early kills the writer with SIGPIPE, which pipefail reports.
set -euo pipefail

mode=$1
subject=$2
version=$3
here=$(cd "$(dirname "$0")" && pwd)
token="smoke-$(od -An -tx1 -N12 /dev/urandom | tr -d ' \n')"
port=${SMOKE_PORT:-17022}
work=$(mktemp -d)
log="$work/node.log"
container=node-terminal-smoke

case $mode in
  binary)
    test "$("$subject" --version)" = "node-terminal $version"
    grep -q -- '--tls-name' <<<"$("$subject" --help)"
    echo "ok: $subject reports $version"
    XDG_CONFIG_HOME="$work" "$subject" --listen "127.0.0.1:$port" --token "$token" >"$log" 2>&1 &
    pid=$!
    stop() { kill "$pid" 2>/dev/null || true; }
    ;;
  image)
    test "$(docker run --rm "$subject" --version)" = "node-terminal $version"
    echo "ok: $subject reports $version"
    # What the shells in the image rely on, and the uid people mount keys for.
    docker run --rm --entrypoint bash "$subject" -c \
      'command -v ssh rz sz >/dev/null && test "$(id -u)" = 1000 && test -w ~/.config/node-terminal'
    echo "ok: ssh and lrzsz present, runs as uid 1000, config directory writable"
    # ping as the user, with the sysctl compose.yaml sets (podman has no NET_RAW).
    docker run --rm --sysctl "net.ipv4.ping_group_range=0 2147483647" --entrypoint ping "$subject" \
      -c 1 -W 2 127.0.0.1 >/dev/null
    echo "ok: ping works"
    docker rm -f "$container" >/dev/null 2>&1 || true
    docker run -d --name "$container" -p "127.0.0.1:$port:7022" \
      -e NODE_TERMINAL_TOKEN="$token" "$subject" >/dev/null
    stop() { docker rm -f "$container" >/dev/null 2>&1 || true; }
    ;;
  *)
    echo "usage: $0 binary|image <path|image> <version>" >&2
    exit 2
    ;;
esac
trap 'stop; rm -rf "$work"' EXIT

fingerprint=""
for _ in $(seq 1 30); do
  if [[ $mode == image ]]; then docker logs "$container" >"$log" 2>&1 || true; fi
  fingerprint=$(sed -n '/TLS certificate SHA-256: /{s/.*SHA-256: \([0-9A-F:]*\).*/\1/p;q;}' "$log")
  [[ -n $fingerprint ]] && break
  sleep 1
done
if [[ -z $fingerprint ]]; then
  echo "FAIL: the node never printed its certificate fingerprint" >&2
  cat "$log" >&2
  exit 1
fi
echo "ok: node started, certificate $fingerprint"

if ! python3 "$here/smoke.py" 127.0.0.1 "$port" "$token" \
  --version "$version" --fingerprint "$fingerprint"; then
  if [[ $mode == image ]]; then docker logs "$container" >"$log" 2>&1 || true; fi
  cat "$log" >&2
  exit 1
fi
echo "smoke test passed: $mode $subject"
