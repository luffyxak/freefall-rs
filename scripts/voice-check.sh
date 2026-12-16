#!/bin/sh
# Real speech-to-text check: runs the brain's Whisper on recorded clips
# (made with macOS `say`, from upstream Freefall's test fixtures) and checks
# the words that come back. Needs the model downloaded first:
#   freefall speech-model install whisper:base
# Usage: scripts/voice-check.sh path/to/freefall [whisper:base]
set -eu
BIN=${1:?path to the freefall binary}
SPEC=${2:-whisper:base}
DIR=$(cd "$(dirname "$0")/../brain/tests/fixtures/voice" && pwd)
fail=0
check() { # clip, then words that must appear (lower case)
  clip=$1; shift
  out=$("$BIN" transcribe "$DIR/$clip.wav" --stt "$SPEC" --stt-language en 2>/dev/null | tr 'A-Z' 'a-z') || out=""
  for w in "$@"; do
    case "$out" in *"$w"*) ;; *) echo "FAIL $clip: missing \"$w\" in \"$out\""; fail=1; return ;; esac
  done
  echo "ok   $clip: $out"
}
check search search button
check answer result label
check scroll scroll
check find find
check click click search
check en_open_type notes hello
check en_stop stop
if "$BIN" transcribe "$DIR/silence.wav" --stt "$SPEC" >/dev/null 2>&1; then
  echo "FAIL silence: something was heard"; fail=1
else
  echo "ok   silence: no speech heard"
fi
exit $fail
