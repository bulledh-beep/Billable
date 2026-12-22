#!/bin/bash
# Tries FeedHQ's own Chrome profile and pictures with password boxes painted
# over, on a real Mac with Chrome (agents/examples/browser_check.rs).
# Usage: scripts/browser-check.sh <folder for the pictures>
set -euo pipefail
OUT="$1"
mkdir -p "$OUT"
WORK="$(mktemp -d)"
# One password box in the page, one in a frame, and a box that isn't one.
cat > "$WORK/index.html" <<'HTML'
<!doctype html><title>Sign in</title><body style="font:16px sans-serif;margin:40px">
<h1>Sign in</h1>
<p><input value="sam@example.com" style="width:300px;height:30px"></p>
<p><input type="password" value="hunter22" style="width:300px;height:30px"></p>
<iframe src="frame.html" style="width:400px;height:90px"></iframe>
<p>This text must stay readable.</p>
HTML
echo '<!doctype html><body><input type="password" value="hunter22" style="width:300px;height:30px">' > "$WORK/frame.html"
(cd "$WORK" && exec python3 -m http.server 8765 --bind 127.0.0.1 >/dev/null 2>&1) &
SERVER=$!
trap 'kill $SERVER; pgrep -lf "Google Chrome" | cut -c1-200 | head -5' EXIT
cargo build -p billable-agents --example browser_check
# A plain Chrome first: slow or stuck here is the build Mac, not Billable.
xattr -p com.apple.quarantine "/Applications/Google Chrome.app" 2>/dev/null | sed 's/^/quarantined: /' || true
perl -e 'alarm 60; exec @ARGV' open -na "Google Chrome" --args --user-data-dir="$WORK/plain" --no-first-run --no-default-browser-check about:blank || true
for n in $(seq 1 45); do
  if pgrep -f "Helper \(Renderer\).*$WORK/plain" >/dev/null || pgrep -f "Renderer.*--type=renderer" >/dev/null; then echo "plain Chrome was up after about $((n * 2)) s"; break; fi
  sleep 2
done
look() {
  screencapture -x -t jpg "$OUT/$1.jpg" && sips -Z 900 -s formatOptions 40 "$OUT/$1.jpg" >/dev/null
  echo "PICTURE $1"; base64 -b 180 -i "$OUT/$1.jpg"; echo "END $1"
}
look plain
pgrep -f "user-data-dir=$WORK/plain" | xargs kill 2>/dev/null || true
sleep 3
# Browsers send every name under .localhost to this Mac.
perl -e 'alarm 300; exec @ARGV' target/debug/examples/browser_check "$OUT" "http://app.localhost:8765/" "app.localhost" || FAILED=1
look after
for P in painted plain-page; do [ -f "$OUT/$P.jpg" ] && { cp "$OUT/$P.jpg" "$WORK/s.jpg"; sips -Z 900 -s formatOptions 50 "$WORK/s.jpg" >/dev/null; echo "PICTURE $P"; base64 -b 180 -i "$WORK/s.jpg"; echo "END $P"; }; done
if [ -n "${FAILED:-}" ]; then
  P=$(pgrep -f "MacOS/Google Chrome --profile-directory" | head -1)
  [ -n "$P" ] && sample "$P" 2 -mayDie 2>/dev/null | sed -n '1,60p'
  exit 1
fi
ls -la "$OUT" "$HOME/Library/Application Support/Google/Chrome/FeedHQ" | head -40
python3 - <<'PY'
import json, os
p = os.path.expanduser("~/Library/Application Support/Google/Chrome/FeedHQ/Preferences")
d = json.load(open(p))
print("name", d.get("profile", {}).get("name"), "| saves passwords", d.get("credentials_enable_service"), d.get("profile", {}).get("password_manager_enabled"))
PY
