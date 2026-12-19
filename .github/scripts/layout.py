"""Assemble one OCI index from native BuildKit layouts without changing any blobs."""
import hashlib
import io
import json
from pathlib import Path
import shutil
import sys
import tarfile

INDEX = "application/vnd.oci.image.index.v1+json"
MANIFEST = "application/vnd.oci.image.manifest.v1+json"


def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def check(condition, why):
    if not condition:
        raise ValueError(why)


def read(root, desc):
    algo, key = desc["digest"].split(":")
    check(algo == "sha256" and len(key) == 64 and key.isalnum(), "unexpected blob path")
    data = (root / "blobs" / algo / key).read_bytes()
    check(digest(data) == desc["digest"] and len(data) == desc["size"], "corrupt blob")
    return data


def validate(root, arch, entries=None):
    if entries is None:
        entries = json.loads((root / "index.json").read_bytes())["manifests"]
    if len(entries) == 1 and entries[0]["mediaType"] == INDEX:
        entries = json.loads(read(root, entries[0]))["manifests"]
    image, = [d for d in entries if d["platform"]["architecture"] == arch]
    evidence, = [d for d in entries if d != image]
    check(image["platform"]["os"] == "linux", "wrong platform")
    check(evidence["annotations"]["vnd.docker.reference.digest"] == image["digest"], "wrong subject")
    kinds = set()
    files = set()
    for desc in (image, evidence):
        check(desc["mediaType"] == MANIFEST, "expected an OCI manifest")
        manifest = json.loads(read(root, desc))
        config = json.loads(read(root, manifest["config"]))
        if desc == image:
            check(config["architecture"] == arch and config["os"] == "linux", "wrong config")
            size = sum(layer["size"] for layer in manifest["layers"])
            print(f"linux/{arch} | {image['digest']} | {size:,} bytes (compressed layers)")
        for layer in manifest["layers"]:
            data = read(root, layer)
            if desc == image:
                # Enforce the scratch file list even for files hidden by later layers.
                with tarfile.open(fileobj=io.BytesIO(data), mode="r:*") as archive:
                    for item in archive:
                        if not item.isdir():
                            check(item.isfile(), "unexpected runtime link or device")
                            files.add(item.name.removeprefix("./"))
            if desc == evidence:
                statement = json.loads(data)
                check(any(s["digest"].get("sha256") == image["digest"][7:]
                          for s in statement["subject"]),
                      f"wrong subject for {statement['predicateType']}: {statement['subject']}")
                check(statement["predicate"], "empty predicate")
                kinds.add(statement["predicateType"])
    check(files == {"ondaero-hub", "etc/ssl/certs/ca-certificates.crt"}, "unexpected runtime files")
    check("https://spdx.dev/Document" in kinds, f"missing SPDX SBOM: {kinds}")
    check(any(k.startswith("https://slsa.dev/provenance/") for k in kinds), "missing provenance")
    return [image, evidence]


def index(entries, **kwargs):
    return json.dumps(dict(schemaVersion=2, mediaType=INDEX, manifests=entries, **kwargs),
                      separators=(",", ":")).encode()


def assemble(version, revision):
    root = Path("release")
    entries = []
    for arch in ("amd64", "arm64"):
        source = Path(arch)
        entries.extend(validate(source, arch))
        shutil.copytree(source / "blobs", root / "blobs", dirs_exist_ok=True)
    data = index(entries, annotations={"org.opencontainers.image.version": version,
                                       "org.opencontainers.image.revision": revision})
    ref = digest(data)
    (root / "blobs/sha256" / ref[7:]).write_bytes(data)
    (root / "oci-layout").write_text('{"imageLayoutVersion":"1.0.0"}')
    (root / "index.json").write_bytes(index([dict(mediaType=INDEX, digest=ref, size=len(data),
                                                 annotations={"org.opencontainers.image.ref.name": "hub"})]))
    print(f"Index {ref}")


if __name__ == "__main__":
    if len(sys.argv) == 2:
        target = Path(sys.argv[1])
        native, attestations = validate(target, sys.argv[1])
        # Load just the runnable manifest into the local engine for smoke tests.
        Path("runtime").mkdir()
        shutil.copy(target / "oci-layout", "runtime")
        Path("runtime/blobs").symlink_to(target.resolve() / "blobs", target_is_directory=True)
        Path("runtime/index.json").write_bytes(index([native]))
    else:
        assemble(*sys.argv[1:])
