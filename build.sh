#!/usr/bin/env bash
# Builds bin/node-terminal.
#
# Options:
#   --static   a fully static musl binary that runs on any Linux of this
#              architecture (needs musl-tools and the *-linux-musl target)
#   --zip      also pack out/node-terminal-linux-<arch>.zip (binary, README,
#              systemd unit)
#
# Needs a Rust toolchain and a C compiler (build-essential). No toolchain? Use
# the Dockerfile (see README). CARGO_TARGET_DIR is honoured.
set -euo pipefail

static=0
zip=0
for arg in "$@"; do
  case "$arg" in
    --static) static=1 ;;
    --zip) zip=1 ;;
    -h|--help) sed -n '2,11p' "$0"; exit 0 ;;
    *) echo "unknown option $arg (try --help)" >&2; exit 2 ;;
  esac
done
cd "$(dirname "$0")"

target_dir="${CARGO_TARGET_DIR:-target}"
arch="$(uname -m)"

if [[ $static == 1 ]]; then
  triple="$arch-unknown-linux-musl"
  if ! rustup target list --installed 2>/dev/null | grep -qx "$triple"; then
    rustup target add "$triple"
  fi
  cargo build --release --locked -p node-terminal --target "$triple"
  bin_dir="$target_dir/$triple/release"
else
  cargo build --release --locked -p node-terminal
  bin_dir="$target_dir/release"
fi
mkdir -p bin
cp "$bin_dir/node-terminal" bin/

if [[ $zip == 1 ]]; then
  command -v zip >/dev/null || { echo "error: --zip needs the zip command" >&2; exit 1; }
  name="node-terminal-linux-$arch"
  rm -rf "out/$name" "out/$name.zip"
  mkdir -p "out/$name"
  cp bin/node-terminal packaging/node-terminal.service "out/$name/"
  cp packaging/README.txt "out/$name/"
  (cd out && zip -qr "$name.zip" "$name" && rm -r "$name")
fi

echo
bin/node-terminal --version
ls -lh bin/node-terminal
if [[ $zip == 1 ]]; then ls -lh out/*.zip; fi
echo "run it:  bin/node-terminal --listen 0.0.0.0:7022"
