#!/bin/sh
# Measures which lines of the app its self-test runs, and writes the LCOV report that the
# SonarQube scan reads (`sonar.rust.lcov.reportPaths` in ../sonar-project.properties).
# Usage: tools/coverage.sh          (from any folder; what it needs: README.md beside this file)
#
# How: it builds a second copy of the program with rustc's own line counters
# (`-C instrument-coverage`, for this crate only, not its dependencies), runs the self-test with
# that copy inside the wall, and turns the counts into a report with LLVM's `llvm-profdata` and
# `llvm-cov`. The real monitor is never used: the self-test talks only to the app's own stand-in
# for ddcutil and kscreen-doctor (see README.md). The build and the self-test run inside the
# wall; `llvm-profdata`, `llvm-cov` and `awk` run outside it, on the files that run wrote.
#
# What it writes, all under app/target/ (which git ignores):
#   coverage/lcov.info        the report, with file names relative to the project folder
#   coverage/self-test.json   the self-test's own report from this run
#   coverage/softknob.profdata, and the counted copy of the program under coverage/release/
# With CARGO_TARGET_DIR set, the build goes to $CARGO_TARGET_DIR/coverage instead; the report
# stays where it is. The counted copy is never the program in target/release. Do not install it
# and do not start it outside the wall: it is slower, and each run writes a count file (into
# the current folder unless LLVM_PROFILE_FILE says otherwise).
#
# It deletes the previous report as its first step and writes the new one only after the build
# and every self-test step have passed: a report from a failed run would describe a different
# run than the one you meant. Run one copy of this script at a time.
set -eu

T=$(dirname "$(readlink -f "$0")")
ROOT=$(dirname "$T")
OUT=$ROOT/app/target/coverage
BUILD=${CARGO_TARGET_DIR:-$ROOT/app/target}/coverage
BIN=$BUILD/release/softknob

mkdir -p "$OUT"
# First, before anything that can stop the script: an older report must not survive a run that
# fails further down.
rm -f "$OUT/lcov.info" "$OUT/lcov.part" "$OUT/lcov.full" "$OUT/softknob.profdata" \
  "$OUT/self-test.json"

for tool in llvm-profdata llvm-cov; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "coverage: $tool was not found on PATH (it comes with LLVM)" >&2
    exit 2
  fi
done

PROF=$(mktemp -d "$OUT/counts.XXXXXX")

cd "$ROOT/app"
"$T/wall/run-walled.sh" cargo rustc --release --locked --bin softknob --target-dir "$BUILD" -- \
  -C instrument-coverage

# %p and %m give every copy of the app that the self-test starts its own count file.
LLVM_PROFILE_FILE="$PROF/softknob-%p-%m.profraw" \
  "$T/wall/run-check.sh" "$BIN" --self-test "$OUT/self-test.json"

llvm-profdata merge -sparse "$PROF"/*.profraw -o "$OUT/softknob.profdata"
rm -f "$PROF"/*.profraw
rmdir "$PROF"

# llvm-cov exports every file the counted copy names, by full path (a folder argument would
# filter nothing). Only this crate is counted, so those are its own files; the report gets them
# relative to the project folder, so the scan matches them to its own file list.
# Separate steps, not a pipe: a pipe would hide a failure of llvm-cov behind awk's success. The
# report takes its final name only when it is complete. The prefix goes to awk through the
# environment because `awk -v` would rewrite a backslash in it.
llvm-cov export "$BIN" -instr-profile="$OUT/softknob.profdata" -format=lcov >"$OUT/lcov.full"
ROOT_PREFIX="$ROOT/" awk '
  BEGIN { root = ENVIRON["ROOT_PREFIX"] }
  index($0, "SF:" root) == 1 { $0 = "SF:" substr($0, length(root) + 4) }
  { print }' "$OUT/lcov.full" >"$OUT/lcov.part"
rm -f "$OUT/lcov.full"
mv -f "$OUT/lcov.part" "$OUT/lcov.info"

echo "coverage: wrote $OUT/lcov.info"
TOTALS=$(llvm-cov report "$BIN" -instr-profile="$OUT/softknob.profdata")
printf '%s\n' "$TOTALS" | tail -n 1
