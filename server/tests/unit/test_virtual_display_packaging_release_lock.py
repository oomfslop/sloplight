"""Bind the checkout to the explicitly audited producer lock."""
import json
from pathlib import Path
import subprocess
import unittest

ROOT = Path(__file__).resolve().parents[2]


class DisplayPackagingReleaseLock(unittest.TestCase):
    def test_audited_release_identity(self):
        lock = json.loads((ROOT / "third-party/libvirtualdisplay-release/windows-x64.json").read_text())
        self.assertEqual(lock["repository"], "Nonary/libvirtualdisplay")
        self.assertEqual(lock["tag"], "v1.6.5")
        self.assertEqual(lock["source_revision"], "b6874684d82925d0d76f487d8e4ba3ec71c9721a")
        self.assertEqual(lock["archive_sha256"], "e37967d86c0102903bcff0bc40c5aece6653686165276c5e1045a7e11aad522d")
        self.assertEqual(lock["driver_ver"], "10/29/2026,1.6.5.0")

    def test_checkout_keeps_the_windows_producer_and_linux_bridge_pins_separate(self):
        tracked = subprocess.check_output(
            ["git", "ls-files", "--stage", "--", "third-party/libvirtualdisplay", "third-party/libvirtualdisplay-linux"],
            cwd=ROOT, text=True,
        )
        pins = {}
        for row in tracked.splitlines():
            attributes, path = row.split("\t", 1)
            mode, revision, stage = attributes.split()
            self.assertEqual((mode, stage), ("160000", "0"))
            pins[path] = revision
        lock = json.loads((ROOT / "third-party/libvirtualdisplay-release/windows-x64.json").read_text())
        self.assertEqual(pins["third-party/libvirtualdisplay"], lock["source_revision"])
        self.assertNotEqual(pins["third-party/libvirtualdisplay-linux"], lock["source_revision"])


if __name__ == "__main__":
    unittest.main()
