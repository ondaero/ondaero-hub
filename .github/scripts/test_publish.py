import contextlib
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import publish


class Policy(unittest.TestCase):
    def test_stable(self):
        self.assertEqual(publish.plan("0.10.0", "12345678", "v0.10.0", False),
                         (["sha-1234567", "0.10.0"], ["0.10", "0", "latest"]))

    def test_dev_and_prereleases(self):
        self.assertEqual(publish.plan("1.2.3", "12345678", "", False), (["sha-1234567"], ["develop"]))
        for suffix in ("-alpha", "-beta.1", "-rc.1", ""):
            version = "1.2.3" + suffix
            self.assertEqual(publish.plan(version, "12345678", version, not suffix)[1], [])

    def test_wrong_release(self):
        with self.assertRaises(ValueError):
            publish.plan("1.2.3", "12345678", "v1.2.4", False)

    @patch("publish.lookup", side_effect=["one", None, None, "two"])
    def test_partial_conflict(self, _):
        with self.assertRaises(ValueError):
            publish.existing(["sha-1234567", "0.10.0"])

    @patch("publish.lookup", side_effect=[None, "one", None, None])
    def test_partial_recovery(self, _):
        self.assertEqual(publish.existing(["sha-1234567", "0.10.0"])[1], "one")

    @patch("publish.fetch", return_value={"annotations": {"org.opencontainers.image.version": "0.10.0"}})
    @patch("publish.lookup", side_effect=[None, None, "old", None, None, "old"])
    def test_no_downgrade(self, *_):
        self.assertEqual(publish.aliases_to_move(["0.9", "0", "latest"], "0.9.1", "new"), ["0.9"])

    @patch("publish.subprocess.run")
    def test_lookup_fails_closed(self, run):
        run.return_value = subprocess.CompletedProcess([], 1, "", "401: Unauthorized")
        with self.assertRaises(RuntimeError):
            publish.lookup("repo:tag")
        run.return_value = subprocess.CompletedProcess([], 1, "", "repo:tag: not found")
        self.assertIsNone(publish.lookup("repo:tag"))
        run.return_value = subprocess.CompletedProcess([], 0, json.dumps({"digest": "ok"}), "")
        self.assertEqual(publish.lookup("repo:tag"), "ok")


def said(text):
    """cosign prints an error twice."""
    return f"Error: {text}\nerror during command execution: {text}\n"


# Real output of cosign 3.1.7, shortened.
NO_SIGNATURE = said("no signatures found")
NO_ATTESTATION = said("no matching attestations: ")
ONLY_SIGNATURE = said("none of the attestations matched the predicate type: cyclonedx, "
                      "found: https://sigstore.dev/cosign/sign/v1")
WRONG = said("no matching attestations: failed to verify certificate identity: no matching "
             "CertificateIdentity found, last error: expected GithubWorkflowSHA to be \"1\", got \"2\"\n"
             "failed to verify certificate identity: no matching CertificateIdentity found")
NETWORK = ("WARNING: Could not fetch trusted_root.json from the TUF repository. Error from TUF: refused\n"
           + said("setting up clients and keys: dial tcp: lookup tuf-repo-cdn.sigstore.dev: connection refused"))


class Registry:
    """Stands for cosign, oras and gh. Each cosign check takes the next answer, then the last one."""

    def __init__(self, signature=(None,), attestation=(None,), seconds=1):
        self.answers = {"verify": list(signature), "verify-attestation": list(attestation)}
        self.seconds, self.now, self.calls = seconds, 0, []

    def run(self, args, timeout=None, **kwargs):
        self.calls.append(args)
        error = None
        if args[0] == "cosign" and args[1] in self.answers:
            if self.seconds > timeout:
                self.now += timeout
                raise subprocess.TimeoutExpired(args, timeout)
            self.now += self.seconds
            answers = self.answers[args[1]]
            error = answers.pop(0) if len(answers) > 1 else answers[0]
        return subprocess.CompletedProcess(args, 1 if error else 0, "", error or "verified\n")

    def sleep(self, seconds):
        self.now += seconds

    def count(self, *start):
        return sum(tuple(call[:len(start)]) == start for call in self.calls)

    @contextlib.contextmanager
    def active(self):
        with patch("publish.subprocess.run", self.run), \
                patch("publish.time.monotonic", lambda: self.now), \
                patch("publish.time.sleep", self.sleep), \
                contextlib.redirect_stdout(io.StringIO()), \
                contextlib.redirect_stderr(io.StringIO()) as self.log:
            yield self


class Visibility(unittest.TestCase):
    def verify(self, **kwargs):
        with Registry(**kwargs).active() as registry:
            try:
                publish.verify("repo@sha256:1", "1")
                return registry, None
            except (RuntimeError, subprocess.CalledProcessError) as error:
                return registry, error

    def test_immediate(self):
        registry, error = self.verify()
        self.assertIsNone(error)
        self.assertEqual((len(registry.calls), registry.now), (2, 2))

    def test_delayed(self):
        for late in (NO_SIGNATURE, NO_ATTESTATION, ONLY_SIGNATURE):
            with self.subTest(late):
                registry, error = self.verify(signature=(late, late, None), attestation=(late, None))
                self.assertIsNone(error)
                self.assertEqual((registry.count("cosign", "verify"),
                                  registry.count("cosign", "verify-attestation")), (3, 2))

    def test_other_errors_fail_at_once(self):
        for text in (WRONG, NETWORK, said("no signatures found: 401 Unauthorized"), "Killed\n", "\n"):
            with self.subTest(text):
                registry, error = self.verify(signature=(text, None))
                self.assertIsInstance(error, subprocess.CalledProcessError)
                self.assertEqual(len(registry.calls), 1)
                self.assertIn(text, registry.log.getvalue())
                registry, error = self.verify(attestation=(text, None))
                self.assertIsInstance(error, subprocess.CalledProcessError)
                self.assertEqual(len(registry.calls), 2)

    def test_wrong_after_a_delay(self):
        registry, error = self.verify(signature=(NO_SIGNATURE, WRONG, None))
        self.assertIsInstance(error, subprocess.CalledProcessError)
        self.assertEqual(len(registry.calls), 2)

    def test_never_visible(self):
        for kwargs in ({"signature": (NO_SIGNATURE,)}, {"attestation": (ONLY_SIGNATURE,)}):
            with self.subTest(kwargs):
                registry, error = self.verify(**kwargs)
                self.assertRegex(str(error), r"not visible within the 120 s limit, \d+ attempts")
                self.assertGreater(len(registry.calls), 5)
                self.assertLessEqual(registry.now, publish.VISIBLE_SECONDS)

    def test_silent_cosign(self):
        registry, error = self.verify(seconds=1000)
        self.assertIn("did not finish", str(error))
        self.assertEqual(registry.now, publish.VISIBLE_SECONDS)
        registry, error = self.verify(signature=(NO_SIGNATURE,), seconds=70)
        self.assertRegex(str(error), "did not finish .* 2 attempts, before that: no signatures found")


class Outcome(unittest.TestCase):
    """The whole promotion: tags, outputs and the summary appear only after every check."""

    def promote(self, **kwargs):
        tags = {}

        def lookup(ref):
            repo, _, tag = ref.rpartition(":")
            return "new" if tag.startswith("candidate-") else tags.get((repo, tag))

        registry = Registry(**kwargs)
        run = registry.run

        def tagging(args, **options):
            if args[:2] == ("oras", "tag"):
                tags[args[2].split("@")[0], args[3]] = "new"
            return run(args, **options)

        registry.run = tagging
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "release").mkdir()
            (root / "release/index.json").write_text('{"manifests": [{"digest": "new"}]}')
            (root / "Cargo.toml").write_text('[package]\nversion = "1.2.3"\n')
            before = os.getcwd()
            os.chdir(root)
            try:
                with patch.dict(os.environ, {"GITHUB_SHA": "12345678", "GITHUB_RUN_ID": "1",
                                             "RELEASE_TAG": "1.2.3", "PRERELEASE": "false",
                                             "GITHUB_OUTPUT": str(root / "outputs"),
                                             "GITHUB_STEP_SUMMARY": str(root / "summary")}), \
                        patch("publish.lookup", lookup), patch("publish.inspect", return_value=[]), \
                        patch("publish.download", return_value=[]), \
                        patch("publish.fetch", return_value={"manifests": []}), registry.active():
                    try:
                        publish.main()
                        error = None
                    except (RuntimeError, subprocess.CalledProcessError) as caught:
                        error = caught
            finally:
                os.chdir(before)
            written = [name for name in ("outputs", "summary") if (root / name).exists()]
        return error, tags, written

    def test_published_after_a_delay(self):
        error, tags, written = self.promote(signature=(NO_SIGNATURE, None), attestation=(ONLY_SIGNATURE, None))
        self.assertIsNone(error)
        self.assertEqual({tag for _, tag in tags}, {"sha-1234567", "1.2.3", "1.2", "1", "latest"})
        self.assertEqual(len(tags), 10)
        self.assertEqual(written, ["outputs", "summary"])

    def test_nothing_is_announced_on_failure(self):
        for name, kwargs in {
            "never visible": {"signature": (NO_SIGNATURE,)},
            "no attestation": {"attestation": (ONLY_SIGNATURE,)},
            "wrong signature": {"signature": (WRONG,)},
            "network": {"attestation": (NETWORK,)},
            "silent cosign": {"seconds": 1000},
            "second registry": {"signature": (None, WRONG)},
        }.items():
            with self.subTest(name):
                error, tags, written = self.promote(**kwargs)
                self.assertIsNotNone(error)
                self.assertEqual((tags, written), ({}, []))
