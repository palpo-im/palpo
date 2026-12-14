#!/usr/bin/env bash
set -euo pipefail

IFS=, read -ra images <<< "$IMAGES"
read -ra tags <<< "$TAGS"
files=("$RUNNER_TEMP"/digests/*)
[[ ${#files[@]} == 2 ]]
report="$RUNNER_TEMP/images.md"
printf '### Container images\n\nCommit `%s` · linux/amd64 and linux/arm64\n\nTags: `%s`\n' "$REVISION" "$TAGS" > "$report"

for image in "${images[@]}"; do
    args=()
    for tag in "${tags[@]}"; do
        args+=(-t "$image:$tag")
    done
    for file in "${files[@]}"; do
        [[ ${file##*/} =~ ^[a-f0-9]{64}$ ]]
        args+=("$image@sha256:${file##*/}")
    done
    docker buildx imagetools create "${args[@]}"

    digest=""
    for tag in "${tags[@]}"; do
        manifest=$(docker buildx imagetools inspect "$image:$tag" --format '{{json .Manifest}}')
        actual=$(jq -er '
            [.manifests[].platform | select(.os == "linux") | .architecture] as $arches
            | select(($arches | index("amd64")) != null and ($arches | index("arm64")) != null)
            | .digest | select(test("^sha256:[0-9a-f]{64}$"))
        ' <<< "$manifest")
        [[ -z "$digest" || "$digest" == "$actual" ]]
        digest=$actual
    done
    cosign sign --yes "$image@$digest"
    printf '\n#### %s\n\n```sh\ndocker pull %s:%s\ndocker pull %s@%s\n```\n' \
        "$image" "$image" "${tags[0]}" "$image" "$digest" >> "$report"

    if [[ -n "$RELEASE_TAG" ]]; then
        (
            DOCKER_CONFIG=$(mktemp -d)
            export DOCKER_CONFIG
            trap 'rm -rf "$DOCKER_CONFIG"' EXIT
            docker pull "$image:${tags[0]}"
            docker run --rm --pull=never "$image@$digest" /var/palpo/palpo --version
        )
    fi
done
cat "$report" >> "$GITHUB_STEP_SUMMARY"
