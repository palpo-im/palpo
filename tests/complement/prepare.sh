#!/usr/bin/env bash
# Keep the audited suite inputs identical across full and mixed-peer runs.
set -euo pipefail
fixture="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"

prepare_complement() (
    local checkout=$1 evidence revision tree
    evidence="$(cd -- "$(dirname -- "$2")" && pwd)/$(basename -- "$2")"
    local patches=(
        registration-uiaa
        public-rooms-pagination
        device-list-query-keys
        device-list-signed-keys
        restricted-join-power-levels
    )
    revision="$(jq -er '.complement_revision' "$fixture/suite-baseline.json")"
    cd -- "$checkout"
    if [[ "$(git rev-parse HEAD)" != "$revision" ]]; then
        echo "Expected Complement at $revision" >&2
        exit 1
    fi
    if [[ -n "$(git status --porcelain)" ]]; then
        echo "Complement checkout must be pristine" >&2
        exit 1
    fi
    for name in "${patches[@]}"; do
        git apply --index "$fixture/patches/$name.patch"
    done
    cp "$fixture/overlays/public_rooms_pagination_test.go" tests/csapi/
    git add -- tests/csapi/public_rooms_pagination_test.go
    tree="$(git write-tree)"
    printf 'complement_revision=%s\ncomplement_patched_tree=%s\n' "$revision" "$tree" | tee "$evidence"
    go test ./internal/instruction -count=1
    go test ./tests/csapi/public_rooms_pagination_test.go -count=1
)

# Apply patches only in a disposable checkout. Local edits stay in the original.
prepare_local_complement() {
    local source=$1 evidence=$2 revision
    revision="$(jq -er '.complement_revision' "$fixture/suite-baseline.json")"
    git -C "$source" cat-file -e "$revision^{commit}" || {
        echo "Fetch Complement revision $revision into $source first" >&2
        return 1
    }
    temporary="$(mktemp -d)"
    trap 'rm -rf -- "$temporary"' EXIT
    COMPLEMENT_SRC="$temporary/complement"
    git clone --quiet --no-checkout -c core.autocrlf=false -- "$source" "$COMPLEMENT_SRC"
    git -C "$COMPLEMENT_SRC" checkout --quiet --detach "$revision"
    prepare_complement "$COMPLEMENT_SRC" "$evidence"
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    prepare_complement "${1:?Disposable checkout}" "${2:?Evidence path}"
fi
