#!/usr/bin/env python3
"""Build the Flatpak of the server from this checkout and print the path of the bundle.

Needs flatpak-builder and the user remote "flathub", from which it installs the SDK:
flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
$BUILD_VERSION and the other variables of version.py set the version.
"""
import argparse
from pathlib import Path

from build_server import APP_ID, NAME, SERVER, read_version, run
from stage_linux import PACKAGING, fill_template


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--build-dir', type=Path, default=SERVER / 'build')
    build = parser.parse_args().build_dir.resolve()
    work = build / 'flatpak'
    manifest = work / f'{APP_ID}.yml'
    version = dict(line.split('=', 1) for line in read_version().splitlines())
    fill_template(PACKAGING / 'flatpak' / manifest.name, version | {'REPOSITORY': str(SERVER.parent)}, manifest)
    run('flatpak-builder', '--user', '--install-deps-from=flathub', '--force-clean', f'--state-dir={work}/state',
        f'--repo={work}/repo', work / 'app', manifest)
    output = build / 'cpack_artifacts' / f'{NAME}.flatpak'
    output.parent.mkdir(exist_ok=True)
    run('flatpak', 'build-bundle', '--runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo',
        work / 'repo', output, APP_ID)
    print(output)


if __name__ == '__main__':
    main()
