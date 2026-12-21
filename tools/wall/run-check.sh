#!/bin/sh
# The way to run any check of the app: inside the wall AND on a hidden display.
# Usage: run-check.sh <command...>
#   e.g. (from app/) ../tools/wall/run-check.sh target/release/softknob --self-test target/self-test.json
W=$(dirname "$(readlink -f "$0")")
exec "$W/run-walled.sh" "$W/run-hidden.sh" "$@"
