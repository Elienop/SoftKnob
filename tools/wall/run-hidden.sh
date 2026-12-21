#!/bin/sh
# Runs a command on a HIDDEN display: a private KWin on its virtual backend, so the app's check
# windows never appear on your desktop and never take focus while you work there.
# Meant to run INSIDE the wall; use run-check.sh, which does both.
# Usage: run-hidden.sh <command...>
RT=${XDG_RUNTIME_DIR:?no XDG_RUNTIME_DIR}
SOCK=wl-check-$$-$(date +%s%N)
LOG=$(mktemp /tmp/wl-check-kwin.XXXXXX)
/usr/bin/kwin_wayland --virtual --width 1600 --height 900 --no-lockscreen --no-global-shortcuts \
  --no-kactivities --socket "$SOCK" >"$LOG" 2>&1 &
K=$!
i=0
while [ ! -S "$RT/$SOCK" ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done
if [ ! -S "$RT/$SOCK" ]; then
  echo "run-hidden: the hidden display did not start; see $LOG" >&2
  kill $K 2>/dev/null
  exit 9
fi
WAYLAND_DISPLAY=$SOCK DISPLAY= "$@"
rc=$?
kill $K 2>/dev/null
wait $K 2>/dev/null
rm -f "$RT/$SOCK" "$RT/$SOCK.lock" "$LOG"
exit $rc
