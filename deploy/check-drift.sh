#!/usr/bin/env bash
# SS-16 drift check: fail if chrony's System time error exceeds the threshold.
# Threshold chosen to keep spec §9/§16 latency claims credible: 20 ms.
# SS-5 drift guard classifies slewing vs stepping; here we only gate on it.
set -euo pipefail

THRESHOLD_MS="${1:-20}"

if ! command -v chronyc >/dev/null 2>&1; then
  echo "chronyc not found — install chrony first" >&2
  exit 2
fi

# 'System time' line, seconds -> milliseconds via awk (no bc dependency).
ERR_MS=$(chronyc tracking | awk -F: '/System time/ {gsub(/ /,"",$2); print $2 * 1000}')

if [ -z "$ERR_MS" ]; then
  echo "could not parse chrony 'System time'" >&2
  exit 2
fi

STATUS=$(awk -v e="$ERR_MS" -v t="$THRESHOLD_MS" 'BEGIN { printf (e<0?-e:e) > t ? "FAIL" : "OK" }')
echo "chrony System time error: ${ERR_MS} ms (threshold ${THRESHOLD_MS} ms) -> ${STATUS}"
[ "$STATUS" = "OK" ]