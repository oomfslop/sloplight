#!/usr/bin/env python3
"""Exercise the real FFmpeg loader with local, isolated archives."""
import hashlib
import io
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest


SERVER = Path(__file__).resolve().parents[2]


class FFmpegPackagePin(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="ffmpeg-package-pin-")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.source = self.root / "source"
        self.build = self.root / "build"
        self.release = self.root / "release"
        (self.source / "scripts").mkdir(parents=True)
        self.build.mkdir()
        self.release.mkdir()
        shutil.copyfile(SERVER / "scripts/fetch_ffmpeg.py", self.source / "scripts/fetch_ffmpeg.py")
        self.archive = self.release / "Linux-x86_64-ffmpeg.tar.gz"
        with tarfile.open(self.archive, "w:gz") as archive:
            content = b"pinned-new-encoder-package"
            entry = tarfile.TarInfo("ffmpeg/lib/libavcodec.a")
            entry.size = len(content)
            archive.addfile(entry, io.BytesIO(content))
        self.digest = hashlib.sha256(self.archive.read_bytes()).hexdigest()
        self.archive_bytes = self.archive.read_bytes()
        (self.source / "scripts/ffmpeg.json").write_text(json.dumps({"Linux-x86_64": {
            "version": "test-pin", "url": self.archive.as_uri(), "sha256": self.digest}}))

    def run_loader(self, platform="Linux-x86_64", expected=0):
        result = subprocess.run([sys.executable, self.source / "scripts/fetch_ffmpeg.py", self.build / "_deps", platform],
                                text=True, capture_output=True, timeout=30)
        if expected == 0:
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        else:
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        return result

    def test_ignores_legacy_extracted_cache(self):
        old = self.build / "_deps/ffmpeg/lib"
        old.mkdir(parents=True)
        (old / "libavcodec.a").write_bytes(b"stock-without-audio-encoders")
        selected = Path(self.run_loader().stdout.strip())
        self.assertIn(self.digest, str(selected))
        self.assertEqual((selected / "lib/libavcodec.a").read_bytes(), b"pinned-new-encoder-package")
        self.assertEqual((old / "libavcodec.a").read_bytes(), b"stock-without-audio-encoders")

    def test_checks_cached_archive_even_when_extracted_library_exists(self):
        selected = Path(self.run_loader().stdout.strip())
        (selected.parent / self.archive.name).write_bytes(b"corrupt cached archive")
        result = self.run_loader(expected=1)
        self.assertIn("checksum mismatch", result.stderr)

    def test_rejects_wrong_download_hash(self):
        self.archive.write_bytes(b"wrong release asset")
        result = self.run_loader(expected=1)
        self.assertIn("checksum mismatch", result.stderr)
        self.archive.write_bytes(self.archive_bytes)
        self.run_loader()

    def test_unpinned_platform_requires_explicit_override(self):
        result = self.run_loader("Linux-unsupported", expected=1)
        self.assertIn("No pinned FFmpeg archive", result.stderr)


if __name__ == "__main__":
    unittest.main()
