#!/bin/sh
# Stands in for `claude`: records how it was launched, then waits for SIGTERM.
# The token itself is never written, only its length.
RS=$(printf '\036')
US=$(printf '\037')

args=''
sep=''
for a in "$@"; do
  args="$args$sep$a"
  sep=$US
done

if [ -n "${RELAY_SESSION_FILE:-}" ]; then
  printf '{"session_id":"sid-1","cwd":"%s"}' "$(pwd)" >"$RELAY_SESSION_FILE"
fi
log() {
  # the log line is the tests' ready signal, so it must come after everything else is set up
  if [ -n "${FAKE_LOG:-}" ]; then
    printf '%s\n' "label=${RELAY_LABEL:-}${RS}tokenlen=${#CLAUDE_CODE_OAUTH_TOKEN}${RS}pid=${RELAY_PID:-}${RS}session=${RELAY_SESSION_FILE:-}${RS}claudecode=${CLAUDECODE:--}${RS}cwd=$(pwd)${RS}args=$args" >>"$FAKE_LOG"
  fi
}
if [ -n "${FAKE_EXIT:-}" ]; then
  log
  exit "$FAKE_EXIT"
fi

# sleep runs in the background so the TERM trap fires at once; it also ends a test that never sends TERM
sleeper=''
trap 'kill "$sleeper" 2>/dev/null; exit 0' TERM
/bin/sleep 15 &
sleeper=$!
log
wait "$sleeper"
exit 9
