#!/usr/bin/env bash
set -euo pipefail
source_dir="${1:?Complement source directory}"
log="${2:?Log file}"
results="${3:?Result summary file}"
scripts="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo="$(git -C "$scripts" rev-parse --show-toplevel)"

# Invalidate a previous result before any preparation or build can fail.
printf '125\n' > "$log.exit-code"
: > "$log.jsonl"
: > "$results"
: > "$log"
: > "$log.fixture"
source "$scripts/complement/prepare.sh"
prepare_local_complement "$source_dir" "$log.fixture"

image=complement-palpo-test
DOCKER_BUILDKIT=1 docker build --tag "$image" --file "$scripts/complement/Dockerfile.github" "$repo"

status=0
bash "$scripts/complement/run.sh" "$COMPLEMENT_SRC" "$log.jsonl" "$log.exit-code" "$image" || status=$?
# Preserve the suite status even when processing its diagnostics fails.
summary_status=0
jq -Rrc 'fromjson? | select(.Output != null) | .Output' "$log.jsonl" > "$log" || summary_status=$?
jq -Rrc 'fromjson? | select(.Test != null and
    (.Action == "pass" or .Action == "fail" or .Action == "skip")) | {Action, Test}' "$log.jsonl" \
    | jq -sc 'sort_by((if .Action == "fail" then 0 elif .Action == "skip" then 1 else 2 end), .Test)[]' > "$results" \
    || summary_status=$?
if (( status != 0 )); then
    exit "$status"
fi
exit "$summary_status"
