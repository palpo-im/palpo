"""Plan Palpo image tags under the publication lock and update release notes."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import quote

GHCR = "ghcr.io/palpo-im/palpo"
HUB = "docker.io/palpo/palpo"
NUMBER = r"(0|[1-9][0-9]*)"
IDENT = r"(?:0|[1-9][0-9]*|[0-9A-Za-z-]*[A-Za-z-][0-9A-Za-z-]*)"
SEMVER = re.compile(
    rf"v?{NUMBER}\.{NUMBER}\.{NUMBER}(-{IDENT}(?:\.{IDENT})*)?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?"
)


def stable(release):
    match = SEMVER.fullmatch(release["tag_name"])
    if match and not match[4] and not release["draft"] and not release["prerelease"]:
        return tuple(map(int, match.groups()[:3]))
    return None


def safe(value):
    return re.sub(r"[^A-Za-z0-9_.-]+", "-", value).lstrip(".-")[:128]


def named_tag(value, prefix):
    tag = safe(value)
    if (not tag or tag in {"latest", "main", "edge"} or tag.startswith("sha-")
            or re.fullmatch(r"[0-9]+(?:\.[0-9]+)?", tag) or SEMVER.fullmatch(tag)):
        tag = (prefix + "-" + tag)[:128]
    return tag


def tags(short, branch, release=None, history=(), latest=None):
    sha = "sha-" + short
    if release is None:
        return ["edge", "main", sha] if branch == "main" else [named_tag(branch, "branch"), sha]
    name = release["tag_name"]
    if not SEMVER.fullmatch(name):
        return [named_tag(name, "release"), sha]
    version = name.removeprefix("v").replace("+", "_")
    if len(version) > 128:
        raise ValueError("SemVer exceeds the OCI tag length limit")
    result = [version, sha]
    current = stable(release)
    if current:
        versions = [v for item in history if (v := stable(item))]
        major, minor, _ = current
        if not any(v > current and v[:2] == current[:2] for v in versions):
            result.append(f"{major}.{minor}")
        if major and not any(v > current and v[0] == major for v in versions):
            result.append(str(major))
        if latest == name and not any(v > current for v in versions):
            result.append("latest")
    return result


def api(path, *args, data=None):
    endpoint = f"repos/{os.environ['GITHUB_REPOSITORY']}/{path}"
    proc = subprocess.run(["gh", "api", endpoint, *args], input=data, text=True,
                          capture_output=True, timeout=120)
    if proc.returncode:
        if path == "releases/latest" and "(HTTP 404)" in proc.stderr:
            return None
        raise RuntimeError(f"GitHub API failed for {path}: {proc.stderr}")
    return json.loads(proc.stdout)


def resolve(tag):
    encoded = quote(tag, safe="")
    release = api("releases/tags/" + encoded)
    if release["draft"] or release["tag_name"] != tag:
        raise ValueError("Expected an existing published release")
    ref = api("git/ref/tags/" + encoded)
    if ref["ref"] != "refs/tags/" + tag:
        raise ValueError("Unexpected release ref")
    obj = ref["object"]
    while obj["type"] == "tag":
        obj = api("git/tags/" + obj["sha"])["object"]
    if obj["type"] != "commit" or not re.fullmatch("[0-9a-f]{40}", obj["sha"]):
        raise ValueError("Release tag must resolve to a commit")
    return release, obj["sha"]


def output(**values):
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as stream:
        for key, value in values.items():
            print(f"{key}={value}", file=stream)


def prepare():
    tag = os.environ["RELEASE_TAG"]
    sha = os.environ["GITHUB_SHA"]
    if tag:
        release, revision = resolve(tag)
        if os.environ["GITHUB_EVENT_NAME"] == "release" and revision != sha:
            raise ValueError("Release tag moved after publication")
        output(revision=revision, version=tags(revision[:7], "", release)[0])
    else:
        if not os.environ["GITHUB_REF"].startswith("refs/heads/"):
            raise ValueError("Select a branch or supply release_tag")
        output(revision=sha, version="sha-" + sha[:7])


def summary(message):
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as stream:
        print(message, file=stream)


def plan():
    tag = os.environ["RELEASE_TAG"]
    short = os.environ["SHORT"]
    latest = api("releases/latest")
    if tag:
        release, revision = resolve(tag)
        if revision != os.environ["REVISION"]:
            raise ValueError("Release tag changed during build")
        pages = api("releases?per_page=100", "--paginate", "--slurp")
        history = [item for page in pages for item in page]
        names = tags(short, "", release, history, latest and latest["tag_name"])
        output(release_id=release["id"])
    else:
        names = tags(short, os.environ["GITHUB_REF_NAME"])
        if latest is None:
            for image in (GHCR, HUB):
                result = subprocess.run(["docker", "buildx", "imagetools", "inspect",
                                         image + ":latest"], capture_output=True)
                if result.returncode == 0:
                    warning = (f"Legacy {image}:latest exists. Publish the first stable "
                               "GitHub Release to take ownership or remove the old tag.")
                    print("::warning::" + warning)
                    summary(warning)
    output(tags=" ".join(names))


def update(body, report):
    start = "<!-- palpo-docker-images:start -->"
    end = "<!-- palpo-docker-images:end -->"
    block = f"{start}\n{report.strip()}\n{end}"
    if start not in body and end not in body:
        return body.rstrip() + "\n\n" + block if body.strip() else block
    if body.count(start) != 1 or body.count(end) != 1 or body.index(end) < body.index(start):
        raise ValueError("Malformed image markers in release notes")
    return body.partition(start)[0] + block + body.partition(end)[2]


def notes():
    path = "releases/" + os.environ["RELEASE_ID"]
    release = api(path)
    if release["draft"] or release["tag_name"] != os.environ["RELEASE_TAG"]:
        raise ValueError("Release changed during publication")
    report = Path(os.environ["REPORT"]).read_text(encoding="utf-8")
    body = update(release["body"] or "", report)
    if body != release["body"]:
        api(path, "--method", "PATCH", "--input", "-", data=json.dumps({"body": body}))


if __name__ == "__main__":
    {"prepare": prepare, "plan": plan, "notes": notes}[sys.argv[1]]()
