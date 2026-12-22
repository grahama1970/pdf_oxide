#!/usr/bin/env bash
# Scoped fast gate (make smokes-cli-fast): runs the test files listed in
# tests/gate_fast_files.txt in a CLEAN origin/main export, never the working
# tree. The full suite takes ~17 min; the Stop-hook limit is 120 s.
# Usage: bash scripts/gate_fast.sh [--help]. Env: GATE_DIR (export with .venv and .head).
# Rebuild: git archive origin/main into GATE_DIR; echo "$(git rev-parse origin/main)" > GATE_DIR/.head;
#          uv venv; maturin develop --release.
# Env GATE_TIMEOUT (default 120) overrides the pytest time limit.
# PASS requires pytest exit status 0 (timeout gives 124, any failure nonzero), not just output text.
set -u
[[ "${1:-}" == "--help" ]] && { sed -n 2,9p "$0"; exit 0; }
REPO="$(cd "$(dirname "$0")/.." && pwd)"
D="${GATE_DIR:-/mnt/storage12tb/pdfox-c1/gate}"
LIST="$REPO/tests/gate_fast_files.txt"
[[ -x "$D/.venv/bin/pytest" ]] || { echo "FAIL: $D/.venv missing; see header for rebuild"; exit 1; }
[[ -s "$LIST" ]] || { echo "FAIL: $LIST missing"; exit 1; }
[[ "$(cd "$D" && pwd -P)" != "$(cd "$REPO" && pwd -P)" ]] || { echo "FAIL: GATE_DIR is the working tree, not a clean export"; exit 1; }
[[ -s "$D/.head" ]] || { echo "FAIL: $D/.head missing (no recorded origin/main commit for this export)"; exit 1; }
HEAD_SHA="$(tr -d '[:space:]' < "$D/.head")"
git -C "$REPO" merge-base --is-ancestor "$HEAD_SHA" origin/main 2>/dev/null \
  || { echo "FAIL: export commit $HEAD_SHA is not an ancestor of origin/main"; exit 1; }
cd "$D" || exit 1
mapfile -t F < <(sed 's#^#tests/#' "$LIST")
for f in "${F[@]}"; do [[ -f "$f" ]] || { echo "FAIL: listed test missing in export: $f"; exit 1; }; done
LOG="$(mktemp)"; trap 'rm -f "$LOG"' EXIT
timeout "${GATE_TIMEOUT:-120}" .venv/bin/pytest "${F[@]}" -q -p no:cacheprovider > "$LOG" 2>&1
rc=$?
grep -v text_raster "$LOG" | tail -3 | cut -c1-160
if [[ $rc -eq 0 ]]; then echo "PASS (${#F[@]} files, export ${HEAD_SHA:0:8})"; exit 0; fi
echo "FAIL (pytest exit $rc$([[ $rc -eq 124 ]] && echo ", timed out at ${GATE_TIMEOUT:-120}s"))"; exit 1
