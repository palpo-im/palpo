# Palpo container releases

[中文](container-images.zh-CN.md) · [Compose](../deploy/docker/README.md)

Palpo publishes Linux amd64 and arm64 together. Snapshots go to
`ghcr.io/palpo-im/palpo` only. Published GitHub Releases also go to
`docker.io/palpo/palpo`. Both packages must allow anonymous pulls.

| Source | Tags in addition to `sha-<7 hex digits>` |
| --- | --- |
| Push to main or manual main snapshot | `edge`, `main` |
| Manual snapshot on another branch | Sanitized branch name, e.g. `release-1.x` |
| Stable `v0.6.0` | `0.6.0`, eligible `0.6`, `latest` |
| Stable `v1.2.3` | `1.2.3`, eligible `1.2`, `1`, `latest` |
| Backport `v1.1.1` after `v1.2.0` | `1.1.1`, eligible `1.1` |
| SemVer prerelease or GitHub prerelease | Exact version only, e.g. `1.2.0-rc.1` |
| Other release | Original tag if safe, e.g. `nightly` |
| Pull request to main | Runner-local build and version check only, no published tags |

Each floating tag advances only at the highest stable SemVer in its series
across all published releases. Major zero never gets a `0` tag. Only the highest
stable version can update `:latest`, and GitHub must also designate it as the
latest release. If these disagree the tag stays unchanged. Before the first
stable release, or to follow main, explicitly run
`docker pull ghcr.io/palpo-im/palpo:edge` (or use `:main`). If the snapshot
summary warns about a legacy `:latest`, publish a first stable release or
remove the obsolete tag from the affected registry.

SemVer drops the leading `v` and maps build metadata `+` to `_`. Other names
replace invalid character runs with `-` and drop leading dots and hyphens.
Reserved aliases and version-like branch names receive a `branch-` or
`release-` prefix. Choose distinct names after normalization.

## Pin and upgrade

Copy the **manifest digest for your registry** from the release notes or
Actions summary. Replace the placeholder below with all 64 hex digits.

```sh
docker pull ghcr.io/palpo-im/palpo@sha256:<digest>
```

In `deploy/docker/.env`, set `PALPO_IMAGE=ghcr.io/palpo-im/palpo@sha256:<digest>`.
Follow the [upgrade procedure](../deploy/docker/README.md#upgrading) when
changing pins. Keep the previous digest for rollback. Rebuilding the same
commit can change its digest.

## Publish and recover

1. In Actions secrets set `DOCKERHUB_USERNAME` to the token owner's Docker ID
   and `DOCKERHUB_TOKEN` to a Docker Hub access token with read/write access
   to `palpo/palpo`. To rotate, create a replacement, update the secrets,
   verify a release run including anonymous pulls, then revoke the old token.
   Missing credentials, login errors or failed pushes fail the release.
2. Publish a GitHub Release. A stable version tag push starts the separate
   binary workflow, which dispatches image publication after publishing its
   draft with the Actions token. A tag push alone never builds images.
3. To retry, run **Publish container images** from main with the exact
   `release_tag` (including any `v`). The workflow rejects missing or draft
   releases, tests and builds the tag commit, then checks it again under the
   publication lock. Leaving the field empty publishes a branch snapshot.
4. Check the summary for both platforms, pull commands, tags and digests.
   Each index is signed with Cosign. Release runs pull anonymously from both
   registries and run `/var/palpo/palpo --version`. A failure can leave a
   partial publication. Fix the cause and rerun the same release. Only the
   `palpo-docker-images` marker block in its notes is replaced.
