"""Guard against publishing a broken quick start or silently drifting Compose defaults."""
import hashlib
from pathlib import Path
import subprocess
import sys
import unittest


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "install.sh"


class InstallerTest(unittest.TestCase):
    def test_quick_start(self):
        command = "curl -fsSL https://raw.githubusercontent.com/ondaero/ondaero-hub/main/install.sh | sudo bash"
        for doc in ("README.md", "docs/docker.md"):
            self.assertIn(command, (ROOT / doc).read_text(encoding="utf-8"))

    def test_compose_pin(self):
        script = SCRIPT.read_text(encoding="utf-8")
        compose = (ROOT / "compose.yaml").read_text(encoding="utf-8")
        self.assertIn("compose_sha=" + hashlib.sha256(compose.encode()).hexdigest(), script)
        self.assertIn("image=docker.io/jokertrup/ondaero-hub:latest", script)
        self.assertNotIn(b"\r", SCRIPT.read_bytes())

    @unittest.skipUnless(sys.platform == "linux", "Linux installer")
    def test_bash_syntax(self):
        subprocess.run(["bash", "-n", SCRIPT], check=True)
