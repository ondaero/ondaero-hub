import json
import subprocess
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
