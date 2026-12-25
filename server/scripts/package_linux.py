#!/usr/bin/env python3
"""Build the server for Linux and pack it as a DEB, or with --steamos as a bundle for SteamOS users.

Prints the path of the package. Next to the bundle is the folder with its files.
"""
import argparse
import hashlib
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

from build_server import MACHINE, NAME, add_arguments, build_server, run
from stage_linux import stage_linux, stage_steamos

DEPENDENCIES = [
    'debianutils', 'libcap2-bin', 'libdrm2', 'libgbm1', 'iproute2', 'jq', 'kmod', 'libkscreen-bin | libkf5screen-bin',
    'make', 'libnuma1', 'libopus0', 'libpulse0', 'pulseaudio-utils', 'python3 (>= 3.9)', 'libva2', 'libva-drm2',
    'libwayland-client0', 'libx11-6', 'socat', 'util-linux', 'wayland-utils', 'x11-utils',
]


def create_debian_version(version):
    """Prereleases sort before their release, and stable.N builds after it"""
    return re.sub(r'^([0-9.]+)-(stable(?=\.|$))?', lambda match: match[1] + ('+stable' if match[2] else '~'), version)


def find_library_dependencies(programs):
    with tempfile.TemporaryDirectory() as folder:
        # dpkg-shlibdeps only works in the source of a package
        control = Path(folder, 'debian/control')
        control.parent.mkdir()
        control.write_text('Source: vibeshine\n\nPackage: vibeshine\nArchitecture: any\n')
        output = subprocess.run(['dpkg-shlibdeps', '--ignore-missing-info', '-O', *programs], cwd=folder, check=True,
                                stdout=subprocess.PIPE, text=True).stdout
    return output.strip().removeprefix('shlibs:Depends=').split(', ')


def create_deb(options, version, stage, output):
    metadata = stage / 'DEBIAN'
    files = {path: path.read_bytes() for path in sorted(stage.rglob('*'))
             if path.is_file() and not path.is_symlink() and metadata not in path.parents}
    programs = [path for path, data in files.items() if data.startswith(b'\x7fELF')]
    fields = {
        'Package': 'vibeshine',
        'Version': create_debian_version(version['PROJECT_VERSION_FULL']),
        'Architecture': {'x86_64': 'amd64', 'aarch64': 'arm64'}[MACHINE],
        'Maintainer': 'https://github.com/Nonary/vibeshine/issues',
        'Installed-Size': sum(-(-len(data) // 1024) for data in files.values()),
        'Depends': ', '.join(DEPENDENCIES + find_library_dependencies(programs)),
        'Recommends': 'dkms' + (', python3-pyside6.qtwidgets' if options.tray else ''),
        'Section': 'devel',
        'Priority': 'optional',
        'Homepage': 'https://github.com/Nonary/vibeshine',
        'Description': 'Self-hosted game stream host for Moonlight\n Self-hosted game stream host for Moonlight',
    }
    (metadata / 'control').write_text(''.join(f'{name}: {value}\n' for name, value in fields.items()))
    (metadata / 'md5sums').write_text(''.join(
        f'{hashlib.md5(data).hexdigest()}  {path.relative_to(stage)}\n' for path, data in files.items()))
    run('dpkg-deb', '--root-owner-group', '-Zxz', '--build', stage, output)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    add_arguments(parser)
    options = parser.parse_args()
    build = options.build_dir.resolve()
    if not options.steamos and options.cuda and MACHINE == 'x86_64' and not options.truehdr_dir:
        options.truehdr_dir = f'/usr/lib/{MACHINE}-linux-gnu/vibeshine/truehdr'
    results = build_server(options)
    version = results['version']
    if options.steamos:
        stage = build / f'packages/{NAME}-SteamOS-{version["PROJECT_VERSION_FULL"]}-{MACHINE}'
        stage_steamos(results, stage)
        output = stage.with_name(f'{stage.name}.tar.gz')
        run('tar', '--owner=root:0', '--group=root:0', '-C', stage.parent, '-czf', output, stage.name)
    else:
        stage = build / 'packages/deb'
        shutil.rmtree(stage, ignore_errors=True)
        stage_linux(results, stage, f'usr/lib/{MACHINE}-linux-gnu', scripts=stage / 'DEBIAN')
        output = build / 'cpack_artifacts' / f'{NAME}.deb'
        output.parent.mkdir(exist_ok=True)
        create_deb(options, version, stage, output)
    print(output)


if __name__ == '__main__':
    main()
