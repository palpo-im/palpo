#!/usr/bin/env bash
# Capture both failures before running any post-processing.
set -euo pipefail
checkout="${1:?Prepared checkout}"
raw="${2:?Raw JSONL path}"
status_file="${3:?Exit code path}"
export COMPLEMENT_BASE_IMAGE="${4:?Palpo image}"
unset COMPLEMENT_ENABLE_DIRTY_RUNS
printf '125\n' > "$status_file"
set +e
(
    cd -- "$checkout" || exit 125
    go test -p=1 -parallel=1 -tags=palpo_blacklist -json -count=1 -timeout 120m \
        ./tests/csapi ./tests ./tests/msc3930 ./tests/msc3967
) 2>&1 | tee "$raw"
statuses=("${PIPESTATUS[@]}")
set -e
status=${statuses[0]}
if (( statuses[1] != 0 )); then
    status=${statuses[1]}
fi
printf '%s\n' "$status" > "$status_file"
exit "$status"
