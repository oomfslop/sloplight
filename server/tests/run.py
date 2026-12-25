#!/usr/bin/env python3
"""Run the tests that are scripts, or only those whose path contains one of the arguments.

A test that exits with 77 is skipped.
"""
from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time

SERVER = Path(__file__).resolve().parents[1]
DISPLAY = SERVER / 'third-party/libvirtualdisplay-linux'
MANUAL = {
    'packaging/linux/steamos/tests/test-gamescope-repaint.py': 'needs the source of a patched Gamescope',
    'packaging/linux/test_deb_upgrade.sh': 'installs a DEB',
    'packaging/windows/bootstrapper/tests/test_gamepad_bundle_metadata.ps1': 'test_driver_selections.ps1 runs it',
    'packaging/windows/bootstrapper/tests/test_install_success.ps1': 'needs an installer build',
    'packaging/windows/bootstrapper/tests/test_msi_driver_selections.ps1': 'needs an MSI',
    'packaging/windows/test_display_release_trust.ps1': 'needs the released display driver',
    'packaging/windows/test_gamepad_published_package.ps1': 'needs a published package',
    'packaging/windows/test_msi_upgrade.ps1': 'installs an MSI',
}
# These compile against .NET Framework or start Windows PowerShell
WINDOWS = {
    'packaging/windows/bootstrapper/test_layout.ps1',
    'packaging/windows/bootstrapper/tests/test_bootstrap_migration.ps1',
    'packaging/windows/bootstrapper/tests/test_bootstrap_rollback.ps1',
    'packaging/windows/bootstrapper/tests/test_driver_selections.ps1',
    'packaging/windows/bootstrapper/tests/test_gamepad_certificate_consent.ps1',
    'packaging/windows/bootstrapper/tests/test_upgrade_classification.ps1',
    'packaging/windows/test_driver_install_safety.ps1',
    'packaging/windows/test_driver_interop_environment.ps1',
    'packaging/windows/test_gamepad_certificate_crypto.ps1',
    'packaging/windows/test_gamepad_cleanup_paths.ps1',
    'packaging/windows/test_optional_display_guard.ps1',
    'tests/integration/test_windows_portable_launcher.py',
}
TOOLS = {
    'packaging/windows/bootstrapper/tests/test_bootstrap_migration.ps1': ['candle'],
    'packaging/windows/bootstrapper/tests/test_bootstrap_rollback.py': ['dotnet'],
    'packaging/windows/bootstrapper/tests/test_driver_selections.ps1': ['candle'],
    'packaging/windows/bootstrapper/tests/test_legacy_uninstall.py': ['dotnet'],
    'tests/unit/test_cuda_release_policy.py': ['nproc'],
    'tests/integration/test_web_build.py': ['cmake', 'ninja'],
    'tests/integration/test_windows_portable_launcher.py': ['clang', 'lld-link'],
    'tests/integration/test_windows_portable_packaging.py': ['clang', 'lld-link'],
}


def find_skip_reason(name):
    if name in MANUAL:
        return MANUAL[name]
    if name in WINDOWS and os.name != 'nt':
        return 'needs Windows'
    if sys.platform != 'linux' and (name.startswith('packaging/linux/') or '/platform/linux/' in name
                                    or name.endswith('.sh')):
        return 'needs Linux'
    if os.name == 'nt' and (name.startswith('tests/unit/') and name.endswith('.py')
                            or name.endswith(('/test_daily_versioninfo.py', '/test_web_build.py'))):
        return 'needs a Unix'
    missing = [tool for tool in TOOLS.get(name, []) if not shutil.which(tool)]
    return f'needs {" and ".join(missing)}' if missing else None


def read_package_flags(*arguments):
    return subprocess.run(['pkg-config', *arguments], check=True, stdout=subprocess.PIPE, text=True).stdout.split()


def run_test(name, command):
    start = time.monotonic()
    # Not a pipe: what a test leaves running could keep that open
    with tempfile.TemporaryFile('w+', errors='replace') as output:
        # A session of its own, so that signals to its process group don't reach the other tests
        process = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=output, stderr=subprocess.STDOUT,
                                   env=os.environ | {'GIT_CONFIG_GLOBAL': os.devnull}, start_new_session=True)
        try:
            code = process.wait(600)
        except subprocess.TimeoutExpired:
            code = 'timeout'
            if os.name == 'nt':
                process.kill()
            else:
                os.killpg(process.pid, signal.SIGKILL)
            process.wait()
        output.seek(0)
        text = output.read()
    status = {0: 'ok', 77: 'skipped'}.get(code, 'FAILED')
    print(f'{status:8}{time.monotonic() - start:6.1f} s  {name}', flush=True)
    return status, f'{text}\nNot done after 600 s' if code == 'timeout' else text


def main():
    # Not every code page of Windows has all characters of the output
    sys.stdout.reconfigure(errors='replace')
    powershell = shutil.which('powershell' if os.name == 'nt' else 'pwsh')
    interpreters = {
        '.py': [sys.executable],
        '.sh': ['bash'],
        '.ps1': [powershell, '-NoLogo', '-NoProfile', '-NonInteractive',
                 *(['-ExecutionPolicy', 'Bypass'] if os.name == 'nt' else []), '-File'],
    }
    tests, skipped = {}, {}
    for folder in ('packaging', 'scripts', 'tests', 'tools'):
        for path in sorted((SERVER / folder).rglob('test[-_]*')):
            if path.suffix not in interpreters:
                continue
            name = path.relative_to(SERVER).as_posix()
            if name.startswith('packaging/linux/flatpak/deps/'):
                # Submodules
                continue
            reason = find_skip_reason(name) or (path.suffix == '.ps1' and not powershell and 'needs PowerShell')
            if reason:
                skipped[name] = reason
            else:
                tests[name] = [*interpreters[path.suffix], path]
    with tempfile.TemporaryDirectory() as directory:
        if sys.platform == 'linux':
            compiler = os.environ.get('CXX', 'c++')
            peercred = Path(directory) / 'peercred'
            subprocess.run([compiler, '-std=c++20', DISPLAY / 'linux/vkms_peercred.cpp', '-o', peercred], check=True)
            routing = DISPLAY / 'tests/linux/test-kwin-gpu-routing.cpp'
            drm = Path(read_package_flags('--variable=includedir', 'libdrm')[0]) / 'xf86drm.h'
            name = routing.relative_to(SERVER).as_posix()
            if 'DRM_BUS_FAUX' in drm.read_text():
                program = Path(directory) / 'kwin-gpu-routing'
                subprocess.run([compiler, '-std=c++20', routing, '-o', program,
                                *read_package_flags('--cflags', '--libs', 'libdrm', 'gbm')], check=True)
                tests[name] = [program]
            else:
                skipped[name] = 'needs a newer libdrm'
            driver = DISPLAY / 'linux/vibeshine-drm'
            for test, *arguments in (
                ('test-kwin-gpu-bridge-contract.py', DISPLAY / 'linux'),
                ('test-native-dumb-allocation.py', driver),
                ('test-vibeshine-drm-build-module.sh', driver / 'build-module', driver / 'dkms.conf.in'),
                ('test-vibeshine-drm-contract.py', driver),
                ('test-vibeshine-drm-install.sh', DISPLAY / 'linux/packaging/vibeshine-drm-install.in'),
                ('test-vibeshine-vkms.sh', DISPLAY / 'linux/packaging/vibeshine-vkms'),
                ('test-vkms-peercred.py', peercred),
            ):
                path = DISPLAY / 'tests/linux' / test
                tests[path.relative_to(SERVER).as_posix()] = [*interpreters[path.suffix], path, *arguments]
        filters = sys.argv[1:]
        tests = {name: command for name, command in tests.items()
                 if not filters or any(part in name for part in filters)}
        if not tests:
            sys.exit('No tests to run')
        with ThreadPoolExecutor(os.cpu_count()) as pool:
            results = dict(zip(tests, pool.map(run_test, tests, tests.values())))
    skipped |= {name: output.strip() for name, (status, output) in results.items() if status == 'skipped'}
    failed = {name: output for name, (status, output) in results.items() if status == 'FAILED'}
    for name, reason in skipped.items():
        if not filters or any(part in name for part in filters):
            print(f'skipped           {name}: {reason}')
    for name, output in failed.items():
        print(f'\n== {name}\n{output}')
    passed = sum(status == 'ok' for status, _ in results.values())
    print(f'{passed} passed, {len(failed)} failed, {len(skipped)} skipped')
    if failed:
        sys.exit('\n'.join(failed))


if __name__ == '__main__':
    main()
