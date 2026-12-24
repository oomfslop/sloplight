"""Daily file versions keep counting from one real release tag across commits."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

SCRIPT = Path(__file__).resolve().parents[4] / 'scripts/version.py'


class DailyVersionTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix='daily-version-contract-')
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name) / 'repo'
        self.root.mkdir()
        self.git('init', '--quiet')
        shutil.copy(SCRIPT, self.root)
        self.git('add', '.')

    def git(self, *arguments, age=0):
        date = f'{int(time.time()) - age} +0000'
        subprocess.run(['git', '-c', 'user.name=Version contract', '-c', 'user.email=version-contract@example.invalid',
                        '-c', 'commit.gpgsign=false', '-c', 'tag.gpgsign=false', *arguments], cwd=self.root, check=True,
                       env={**os.environ, 'GIT_COMMITTER_DATE': date})

    def release(self, age):
        self.git('commit', '--quiet', '-m', 'release', age=age)
        self.git('tag', '2.0.0')
        self.git('commit', '--quiet', '--allow-empty', '-m', 'later')

    def get_file_version(self, version, root=None):
        environment = {name: value for name, value in os.environ.items() if name != 'BUILD_VERSION'}
        return subprocess.run([sys.executable, 'version.py', '--file-version', version], cwd=root or self.root,
                              env=environment, text=True, capture_output=True)

    def test_new_commits_and_days_count_from_the_release(self):
        self.release(age=86461)
        for version, expected in [('2.0.0-nightly.d20261011.aaaaaaaaaaaa', '2.0.90.721\n'),
                                  ('2.0.0-nightly.d20261012.bbbbbbbbbbbb', '2.0.90.721\n'),
                                  ('2.0.1-nightly.d20261012.bbbbbbbbbbbb', '2.0.190.721\n')]:
            self.assertEqual(self.get_file_version(version).stdout, expected)

    def test_release_tag_is_required(self):
        self.release(age=600)
        self.assertIn('needs the tag', self.get_file_version('2.0.2-nightly.d20261011.aaaaaaaaaaaa').stderr)
        clone = self.root.parent / 'clone'
        subprocess.run(['git', 'clone', '--quiet', '--depth=1', '--no-tags', self.root.as_uri(), str(clone)], check=True)
        self.assertIn('needs the tag', self.get_file_version('2.0.0-nightly.d20261011.aaaaaaaaaaaa', clone).stderr)

    def test_overflow_is_rejected(self):
        self.release(age=65534 * 120)
        result = self.get_file_version('2.0.0-nightly.d20261011.aaaaaaaaaaaa')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('over 91 days', result.stderr)


if __name__ == '__main__':
    unittest.main()
