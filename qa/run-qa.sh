#!/usr/bin/env bash
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

REPORT_DIR="$REPO_ROOT/target/qa-reports"
mkdir -p "$REPORT_DIR"

STAMP="$(date +%Y%m%d-%H%M%S)"
REPORT="$REPORT_DIR/qa-$STAMP.md"
GPU_MD="$REPORT_DIR/gpu-matrix-$STAMP.md"
E2E_MD="$REPORT_DIR/e2e-matrix-$STAMP.md"

export QS_GPU_MATRIX_MD="$GPU_MD"
export QS_E2E_REPORT_MD="$E2E_MD"

RESULTS=()
OVERALL=0

run_tier() {
  local name="$1"
  shift
  local start_s end_s elapsed status
  start_s="$(date +%s)"
  echo ""
  echo "==================== QA TIER: $name ===================="
  if "$@"; then
    status="PASS"
  else
    status="FAIL"
    OVERALL=1
  fi
  end_s="$(date +%s)"
  elapsed="$((end_s - start_s))s"
  RESULTS+=("| \`$name\` | **$status** | $elapsed |")
  echo "---- $name: $status ($elapsed) ----"
}

run_tier "qa-fast" just qa-fast
run_tier "qa-net" just qa-net
run_tier "qa-tui" just qa-tui
run_tier "qa-gpu" just qa-gpu
if [[ -d qa/browser/node_modules ]]; then
  run_tier "qa-e2e" just qa-e2e
else
  RESULTS+=("| \`qa-e2e\` | **SKIP** (run \`just qa-browser-setup\`) | 0s |")
fi

{
  echo "# QuicStreamer Automated QA Report"
  echo ""
  echo "- **Timestamp:** \`$STAMP\`"
  echo "- **Commit:** \`$(git rev-parse --short HEAD 2>/dev/null || echo unknown)\`"
  echo "- **Result:** $([[ $OVERALL -eq 0 ]] && echo "**PASS**" || echo "**FAIL**")"
  echo ""
  echo "## Tier Summary"
  echo ""
  echo "| Tier | Status | Duration |"
  echo "| --- | --- | --- |"
  printf "%s\n" "${RESULTS[@]}"
  echo ""
  if [[ -f "$GPU_MD" ]]; then
    cat "$GPU_MD"
    echo ""
  fi
  if [[ -f "$E2E_MD" ]]; then
    cat "$E2E_MD"
    echo ""
  fi
} > "$REPORT"

cp "$REPORT" "$REPORT_DIR/latest.md"
echo ""
echo "Saved QA report to $REPORT (and $REPORT_DIR/latest.md)"
exit "$OVERALL"
