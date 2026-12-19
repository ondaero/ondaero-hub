"""Exercise the real OCI round trip against two isolated runner-local repositories."""
import json
import os
from pathlib import Path
import tempfile
import tomllib
from unittest.mock import patch

import publish

repos = ("localhost:5000/hub/one", "localhost:5000/hub/two")
version = tomllib.loads(Path("Cargo.toml").read_text())["package"]["version"]
expected = json.loads(Path("release/index.json").read_bytes())["manifests"][0]["digest"]
execute = publish.command


def local(*args, **kwargs):
    if args[0] != "cosign":
        execute(*args, **kwargs)


with tempfile.TemporaryDirectory() as temp, patch.dict(os.environ, {
    "RELEASE_TAG": "v" + version,
    "GITHUB_OUTPUT": temp + "/outputs",
    "GITHUB_STEP_SUMMARY": temp + "/summary",
}), patch.object(publish, "REPOS", repos), patch.object(publish, "command", local):
    # Simulate a network interruption after only one immutable tag landed.
    execute("oras", "cp", "--from-oci-layout", "release:hub", repos[0] + ":" + version)
    publish.main()
    for repo in repos:
        assert publish.lookup(repo + ":" + version) == expected
        assert publish.lookup(repo + ":sha-" + os.environ["GITHUB_SHA"][:7]) == expected
