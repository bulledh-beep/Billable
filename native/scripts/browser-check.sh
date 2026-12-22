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
# Browsers send every name under .localhost to this Mac.
perl -e 'alarm 300; exec @ARGV' target/debug/examples/browser_check "$OUT" "http://app.localhost:8765/" "app.localhost"
ls -la "$OUT" "$HOME/Library/Application Support/Google/Chrome/FeedHQ" | head -40
python3 - <<'PY'
import json, os
p = os.path.expanduser("~/Library/Application Support/Google/Chrome/FeedHQ/Preferences")
d = json.load(open(p))
print("name", d.get("profile", {}).get("name"), "| saves passwords", d.get("credentials_enable_service"), d.get("profile", {}).get("password_manager_enabled"))
PY
