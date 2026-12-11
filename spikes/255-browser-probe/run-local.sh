#!/usr/bin/env bash
# Run the local fixture scenarios. usage: run-local.sh [--naive] [--headed] [--compare]
#   CHROME=<path to chrome/chromium>   (default: chromium on PATH)
#   CARGO_TARGET_DIR is honoured.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
CHROME=${CHROME:-$(command -v chromium || command -v google-chrome)}
WORK=$(mktemp -d "${TMPDIR:-/tmp}/scitadel-255.XXXXXX")
SECRET="sekrit$RANDOM$RANDOM"
for port in 18301 18302 18303; do
  if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then echo "port $port busy: stop the old fixture server first" >&2; exit 1; fi
done
python3 "$HERE/fixtures.py" 18301 18302 18303 "$WORK/hits.txt" "$SECRET" > "$WORK/fx.out" 2>&1 &
FX=$!
trap 'kill $FX 2>/dev/null' EXIT
for _ in $(seq 50); do [ -s "$WORK/fx.out" ] && break; sleep 0.1; done
read -r _ PDF SI < "$WORK/fx.out"
cd "$HERE"
if [[ " $* " == *" --compare "* ]]; then
  cargo run -q --features compare --bin chromiumoxide_compare -- "$CHROME" "$WORK/profile-cox" \
    http://127.0.0.1:18301 http://localhost:18302 "$WORK/hits.txt"
  exit
fi
cargo build -q --bin probe
mkdir -p "$WORK/profile"
PROFILE_DIR="$WORK/profile" "${CARGO_TARGET_DIR:-$HERE/target}/debug/probe" local "$CHROME" \
  18301 18302 18303 "$WORK/hits.txt" "$SECRET" "$PDF" "$SI" "$@"
echo "scratch: $WORK"
