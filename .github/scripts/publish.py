"""Promote one signed OCI index. Only a missing tag is writable as an immutable ref."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import tomllib

from layout import INDEX, read, check, validate

REPOS = ("docker.io/jokertrup/ondaero-hub", "ghcr.io/ondaero/ondaero-hub")
ISSUER = "https://token.actions.githubusercontent.com"
IDENTITY = (r"^https://github\.com/ondaero/ondaero-hub/\.github/workflows/"
            r"docker-publish\.yml@refs/(heads/main|tags/v?[0-9][0-9A-Za-z.-]*)$")
# Docker Hub lists a new signature a few seconds after accepting it. One index in one
# registry gets this long, for both checks together, before the publication fails.
VISIBLE_SECONDS = 120
PAUSES = (2, 4, 8, 15)
# What cosign 3.1.7 says when the registry lists no signature, no attestation, or only the
# other one of the two. Matched as a whole: a wrong identity also starts with
# "no matching attestations:", but a reason follows.
NOT_VISIBLE = re.compile(r"no signatures found|no matching attestations:|"
                         r"none of the attestations matched the predicate type: \S+, found: \S+")


def plan(version, sha, tag, prerelease):
    check(re.fullmatch(r"\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?", version), "unsupported Cargo version")
    fixed = ["sha-" + sha[:7]]
    if not tag:
        return fixed, ["develop"]
    check(tag in (version, "v" + version), "release tag must match Cargo.toml")
    fixed.append(version)
    if prerelease or "-" in version:
        return fixed, []
    major, minor, _ = version.split(".")
    return fixed, [f"{major}.{minor}", major, "latest"]


def command(*args, stdout=None, stderr=None, timeout=None):
    result = subprocess.run(args, stdout=stdout, stderr=stderr, timeout=timeout, text=True)
    if result.stderr:
        print(result.stderr, end="", file=sys.stderr, flush=True)
    result.check_returncode()


def lookup(ref):
    result = subprocess.run(["oras", "manifest", "fetch", "--descriptor", ref],
                            text=True, capture_output=True)
    if result.returncode:
        # Do not interpret timeouts, throttling, or authentication failures as absence.
        if re.search(r"(: not found|MANIFEST_UNKNOWN|NAME_UNKNOWN)\s*$", result.stderr.strip()):
            return None
        raise RuntimeError(result.stderr)
    return json.loads(result.stdout)["digest"]


def fetch(ref):
    data = subprocess.check_output(["oras", "manifest", "fetch", ref])
    return json.loads(data)


def not_visible(stderr):
    """The error text if cosign found nothing to verify yet, None for any other failure."""
    found = re.search(r"^Error: (.*?)(?=^error during command execution: |\Z)", stderr or "",
                      re.MULTILINE | re.DOTALL)
    text = found[1].strip() if found else ""
    return text if NOT_VISIBLE.fullmatch(text) else None


def wait_verified(deadline, *args, stdout=None):
    """Return only after cosign itself succeeds. Wait for a missing signature, nothing else."""
    attempt, reason = 0, "no answer yet"
    while True:
        attempt += 1
        try:
            command(*args, stdout=stdout, stderr=subprocess.PIPE,
                    timeout=max(1, deadline - time.monotonic()))
            return
        except subprocess.TimeoutExpired:
            raise RuntimeError(f"cosign did not finish within the {VISIBLE_SECONDS} s limit, "
                               f"{attempt} attempts, before that: {reason}") from None
        except subprocess.CalledProcessError as error:
            reason = not_visible(error.stderr)
            if reason is None:
                raise
        pause = PAUSES[min(attempt, len(PAUSES)) - 1]
        if time.monotonic() + pause >= deadline:
            raise RuntimeError(f"not visible within the {VISIBLE_SECONDS} s limit, "
                               f"{attempt} attempts: {reason}")
        print(f"Attempt {attempt}: not visible yet ({reason}), next in {pause} s", flush=True)
        time.sleep(pause)


def verify(ref, sha):
    policy = ["--certificate-identity-regexp", IDENTITY, "--certificate-oidc-issuer", ISSUER,
              "--certificate-github-workflow-sha", sha, ref]
    deadline = time.monotonic() + VISIBLE_SECONDS
    wait_verified(deadline, "cosign", "verify", *policy)
    wait_verified(deadline, "cosign", "verify-attestation", "--type", "cyclonedx", *policy,
                  stdout=subprocess.DEVNULL)


def inspect(root, expected, version, sha):
    # ORAS may also record untagged descriptors in the layout's top-level catalog.
    catalog = json.loads((root / "index.json").read_bytes())["manifests"]
    head = next((d for d in catalog if d["digest"] == expected and d["mediaType"] == INDEX), None)
    check(head is not None, "missing expected multi-platform index")
    manifest = json.loads(read(root, head))
    labels = manifest["annotations"]
    check(labels["org.opencontainers.image.revision"] == sha, "commit mismatch or short SHA collision")
    check(labels["org.opencontainers.image.version"] == version, "version mismatch")
    entries = manifest["manifests"]
    check(len(entries) == 4, "unexpected platform or evidence count")
    # Check both platforms, their configs, compressed layers, and in-toto subjects.
    for arch in ("amd64", "arm64"):
        image, = [d for d in entries if d["platform"]["architecture"] == arch]
        evidence, = [d for d in entries if d.get("annotations", {}).get(
            "vnd.docker.reference.digest") == image["digest"]]
        validate(root, arch, [image, evidence])
    return entries


def download(repo, expected, root, version, sha):
    command("oras", "cp", "--to-oci-layout", f"{repo}@{expected}", f"{root}:hub")
    return inspect(root, expected, version, sha)


def existing(fixed):
    refs = {repo: {} for repo in REPOS}
    for repo in REPOS:
        for tag in fixed:
            refs[repo][tag] = lookup(f"{repo}:{tag}")
    found = {value for tags in refs.values() for value in tags.values() if value}
    check(len(found) <= 1, "conflicting immutable tags, refusing to overwrite")
    return refs, next(iter(found), None)


def aliases_to_move(aliases, version, expected):
    move = []
    for tag in aliases:
        current = {repo: lookup(f"{repo}:{tag}") for repo in REPOS}
        if tag != "develop":
            for repo, ref in current.items():
                if ref and ref != expected:
                    old = fetch(f"{repo}@{ref}")["annotations"]["org.opencontainers.image.version"]
                    check(re.fullmatch(r"\d+\.\d+\.\d+", old), "unknown stable alias version")
                    if tuple(map(int, old.split("."))) > tuple(map(int, version.split("."))):
                        break
                    check(old != version, "stable alias conflicts with candidate")
            else:
                move.append(tag)
            continue
        move.append(tag)
    return move


def main():
    sha = os.environ["GITHUB_SHA"]
    version = tomllib.loads(Path("Cargo.toml").read_text())["package"]["version"]
    fixed, aliases = plan(version, sha, os.getenv("RELEASE_TAG"), os.getenv("PRERELEASE") == "true")
    refs, prior = existing(fixed)
    root = Path("release")
    if prior:
        # A development build and a release may name the same commit. Only reuse a
        # signed, previously tested index for this precise workflow and commit.
        repo = next(repo for repo in REPOS if prior in refs[repo].values())
        verify(f"{repo}@{prior}", sha)
        root = Path("recovered")
        download(repo, prior, root, version, sha)
        expected = prior
    else:
        expected = json.loads((root / "index.json").read_bytes())["manifests"][0]["digest"]
        inspect(root, expected, version, sha)

    if "develop" in aliases:
        tip = subprocess.check_output(["gh", "api", "repos/ondaero/ondaero-hub/commits/main",
                                       "--jq", ".sha"], text=True).strip()
        if tip != sha:
            aliases.remove("develop")
    move = aliases_to_move(aliases, version, expected)

    for repo in REPOS:
        ref = f"{repo}@{expected}"
        if expected not in refs[repo].values():
            stage = f"{repo}:candidate-{os.environ['GITHUB_RUN_ID']}"
            command("oras", "cp", "--from-oci-layout", f"{root}:hub", stage)
            check(lookup(stage) == expected, "registry changed index")
            command("cosign", "sign", "--yes", ref)
            command("cosign", "attest", "--yes", "--type", "cyclonedx",
                    "--predicate", "cargo.cdx.json", ref)
        verify(ref, sha)
        with tempfile.TemporaryDirectory() as temp:
            entries = download(repo, expected, Path(temp), version, sha)

    for tag in fixed + move:
        for repo in REPOS:
            ref = f"{repo}:{tag}"
            current = lookup(ref)
            if current != expected:
                check(tag not in fixed or not current, f"refusing to replace {ref}")
                command("oras", "tag", f"{repo}@{expected}", tag)
            check(lookup(ref) == expected, f"wrong index at {ref}")
            check(fetch(ref)["manifests"] == entries, f"platform mismatch at {ref}")

    with open(os.environ["GITHUB_OUTPUT"], "a") as out:
        print(f"digest={expected}", file=out)
        print(f"tag={fixed[-1]}", file=out)
        print(f"latest={'true' if 'latest' in move else 'false'}", file=out)
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as out:
        print(f"Verified signatures, SBOM and provenance in both registries for `{expected}`", file=out)
        print("Tags: " + ", ".join(fixed + move), file=out)
        for entry in entries:
            arch = entry["platform"]["architecture"]
            if arch != "unknown":
                print(f"- linux/{arch} `{entry['digest']}`", file=out)


if __name__ == "__main__":
    main()
