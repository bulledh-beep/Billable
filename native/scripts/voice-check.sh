#!/bin/bash
# Checks the copy of Billable that puts a voice message into words:
# `billable --transcribe-voice <file>` listens to one recording, prints the
# words and quits, with no window.
# Usage: scripts/voice-check.sh <path/to/Billable.app>
#
# A build Mac has nobody to allow Speech Recognition, so "not allowed" (3),
# "no speech model" (4) and "nothing heard" (5) pass here as well as words
# (0). What fails: a crash, a hang, a window, or "couldn't be tried" (6).
set -uo pipefail
APP="$1"
BIN="$APP/Contents/MacOS/billable"
[[ -x "$BIN" ]] || { echo "No executable at $BIN"; exit 1; }
WORK="$(mktemp -d)"
export BILLABLE_USER_DATA="$WORK/data"

# Stops a copy that doesn't quit by itself (macOS has no `timeout`).
limited() { perl -e 'alarm shift; exec @ARGV' "$@"; }

# A recording that isn't there can't be tried: 6, at once.
limited 30 "$BIN" --transcribe-voice "$WORK/nothing.caf"
CODE=$?
echo "A missing recording: exit $CODE"
[[ "$CODE" == 6 ]] || { echo "Expected 6 for a recording that isn't there"; exit 1; }

# A spoken sentence, made with the Mac's own voice (a system sound when the
# build Mac has no voice).
say -o "$WORK/voice.aiff" "Move the shoot to Thursday at ten" 2>/dev/null || cp /System/Library/Sounds/Ping.aiff "$WORK/voice.aiff"
limited 150 "$BIN" --transcribe-voice "$WORK/voice.aiff" > "$WORK/heard.txt"
CODE=$?
echo "A spoken sentence: exit $CODE, heard: $(cat "$WORK/heard.txt")"
case "$CODE" in
  0) [[ -s "$WORK/heard.txt" ]] || { echo "Exit 0 with no words"; exit 1; } ;;
  3 | 4 | 5) ;;
  *) echo "The listening copy of Billable failed"; exit 1 ;;
esac
