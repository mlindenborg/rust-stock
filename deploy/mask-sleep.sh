#!/bin/sh
# SS-61 AC4: prevent the host from suspending.
#
# A sleeping host drops the API connection, which the engine sees as a link
# failure and the operator sees as nothing at all. Masking the sleep targets is
# the durable fix; `systemctl suspend` still works deliberately, but no idle
# timeout can fire.
#
# Run as root on the deployment host. Verify afterwards — masking can be
# defeated by a vendor power-management profile, so the check is not optional.

set -eu

echo "==> Masking sleep targets"
systemctl mask sleep.target suspend.target hibernate.target hybrid-sleep.target

echo "==> Verifying"
status=$(systemctl status sleep.target 2>&1 || true)
printf '%s\n' "$status"
printf '%s\n' "$status" | grep -q "masked" || {
    echo "FAILED: sleep.target is not masked" >&2
    exit 1
}

echo "OK: host will not suspend on its own."
echo "Reminder: also disable any vendor/Bios-level power management, and confirm"
echo "the host clock is synced (docs/deployment-runbook.md §5) — a drifted clock"
echo "invalidates every latency this POC reports."