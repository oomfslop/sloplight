"""The Linux installer refuses packages that don't match the published checksums."""
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

SCRIPTS = Path(__file__).resolve().parents[1]


class LinuxInstallChecksums(unittest.TestCase):
    def test_user_initiated_checksums_fail_closed(self):
        bash = shutil.which('bash')
        if not bash and Path('C:/Program Files/Git/bin/bash.exe').exists():
            bash = 'C:/Program Files/Git/bin/bash.exe'
        if not bash:
            self.skipTest('Bash is required for the isolated installer integrity fixture')
        source = (SCRIPTS / 'linux_install.sh').read_text(encoding='utf-8')
        block = source[source.index('  # This is an explicit installation'):source.index('  # Verify against the release provenance manifest')]
        script = """set -euo pipefail
curl() { if [[ "$FIXTURE_AVAILABLE" == 0 ]]; then return 1; fi; printf '%s' "$FIXTURE_SUMS"; }
die() { echo "$*" >&2; exit 1; }
ok() { :; }
REPO_URL=https://example.invalid/repository
tag=2.0.1-daily.d20261012.1
asset_name=fixture.pkg.tar.zst
check() {
""" + block + "\n}\ncheck\n"
        with tempfile.TemporaryDirectory() as temp:
            package = Path(temp) / 'fixture.pkg.tar.zst'
            package.write_bytes(b'qualified-package')
            digest = hashlib.sha256(package.read_bytes()).hexdigest()
            env = dict(os.environ, local_package=str(package).replace(chr(92), '/'))
            for label, sums, available, expected in [
                ('valid', digest + '  fixture.pkg.tar.zst\n', '1', 0),
                ('wrong digest', '0' * 64 + '  fixture.pkg.tar.zst\n', '1', 1),
                ('absent package', digest + '  other.pkg.tar.zst\n', '1', 1),
                ('duplicate', (digest + '  fixture.pkg.tar.zst\n') * 2, '1', 1),
                ('unavailable', '', '0', 1),
            ]:
                with self.subTest(case=label):
                    env.update(FIXTURE_SUMS=sums, FIXTURE_AVAILABLE=available)
                    result = subprocess.run([bash, '-c', script], env=env, capture_output=True, text=True)
                    self.assertEqual(result.returncode, expected, result.stderr)

if __name__ == '__main__':
    unittest.main()
