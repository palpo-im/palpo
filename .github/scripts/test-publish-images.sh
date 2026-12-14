#!/usr/bin/env bash
# Exercise the publisher without a Docker daemon or registry credentials.
set -euo pipefail
export RUNNER_TEMP
RUNNER_TEMP=$(mktemp -d)
trap 'rm -rf "$RUNNER_TEMP"' EXIT
export GITHUB_STEP_SUMMARY="$RUNNER_TEMP/summary"
export REVISION=abcdef0123456789
mkdir "$RUNNER_TEMP/digests"
touch "$RUNNER_TEMP/digests/$(printf '%064d' 1)" "$RUNNER_TEMP/digests/$(printf '%064d' 2)"

docker() {
    echo "$*" >> "$RUNNER_TEMP/log"
    case "$1 $2 ${3:-}" in
        "buildx imagetools create") [[ $4 == -t ]] ;;
        "buildx imagetools inspect")
            printf '{"digest":"sha256:%064d","manifests":[{"platform":{"os":"linux","architecture":"amd64"}},{"platform":{"os":"linux","architecture":"%s"}}]}\n' 3 "$ARCH"
            ;;
        "pull "*|"run "*)
            [[ -d "$DOCKER_CONFIG" && ! -e "$DOCKER_CONFIG/config.json" ]]
            ;;
        *) return 1 ;;
    esac
}
cosign() {
    [[ $1 == sign && $3 == *@sha256:* ]]
}
export -f docker cosign
export ARCH=arm64 IMAGES=ghcr.io/palpo-im/palpo RELEASE_TAG='' TAGS='edge main sha-abcdef0'
publisher="$(dirname "$0")/publish-images.sh"
bash "$publisher"
[[ $(grep -c 'imagetools inspect' "$RUNNER_TEMP/log") == 3 ]]
if grep -Eq 'docker.io/|^pull |^run |latest' "$RUNNER_TEMP/log"; then exit 1; fi

export IMAGES="$IMAGES,docker.io/palpo/palpo" RELEASE_TAG=v1.2.3 TAGS='1.2.3 sha-abcdef0 1.2 1 latest'
bash "$publisher"
[[ $(grep -c 'imagetools inspect' "$RUNNER_TEMP/log") == 13 ]]
[[ $(grep -c '^pull ' "$RUNNER_TEMP/log") == 2 ]]
[[ $(grep -c -- '--version' "$RUNNER_TEMP/log") == 2 ]]
[[ $(grep -c '@sha256:' "$RUNNER_TEMP/images.md") == 2 ]]
if ARCH=arm bash "$publisher"; then
    echo 'Accepted a manifest missing arm64' >&2
    exit 1
fi
