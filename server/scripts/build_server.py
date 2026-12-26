#!/usr/bin/env python3
"""Build the server and what it needs, then print the paths of the results as JSON.

$BUILD_VERSION, $BRANCH, $COMMIT, $TAG and $RELEASE_DATE set the version, see version.py. $CC, $CXX, $CFLAGS,
$CXXFLAGS, $LDFLAGS, $NVCC and $NVCC_FLAGS work as usual.
"""
import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import urllib.request
import zipfile

from fetch_ffmpeg import fetch_ffmpeg

SERVER = Path(__file__).resolve().parents[1]
NAME = 'Vibeshine'
APP_ID = 'io.github.Nonary.vibeshine'
SYSTEM = platform.system()
MACHINE = {'AMD64': 'x86_64', 'arm64': 'aarch64', 'ARM64': 'aarch64'}.get(platform.machine(), platform.machine())


def add_arguments(parser):
    switch = argparse.BooleanOptionalAction
    parser.add_argument('--build-dir', type=Path, default=SERVER / 'build')
    parser.add_argument('--assets-dir', help='where the installed server finds its assets')
    parser.add_argument('--publisher-name', default='Nonary')
    parser.add_argument('--publisher-website', default='https://github.com/Nonary/vibeshine')
    parser.add_argument('--publisher-issue-url', default='https://github.com/Nonary/vibeshine/issues')
    parser.add_argument('--ffmpeg', type=Path, help='folder of a custom FFmpeg instead of the pinned one')
    parser.add_argument('--npm', default='npm')
    if SYSTEM == 'Darwin':
        parser.add_argument('--deployment-target', default='14.2', help='the oldest macOS the server runs on')
        parser.add_argument('--homebrew', action='store_true', help='build a plain program instead of an app')
    else:
        parser.add_argument('--pyrowave', action=switch, default=True)
    if SYSTEM == 'Linux':
        parser.add_argument('--cuda', action=switch, default=True)
        parser.add_argument('--cuda-pascal', action='store_true', help='also support GPUs from before Turing')
        parser.add_argument('--vulkan', action=switch, default=True)
        parser.add_argument('--tray', action=switch, default=True)
        parser.add_argument('--steamos', action='store_true')
        parser.add_argument('--flatpak', action='store_true', help='for /app, without helpers that need the system')
        parser.add_argument('--truehdr-dir', help='where the TrueHDR runtime will be installed, none without it')


def run(*command, **options):
    command = [str(argument) for argument in command]
    program = shutil.which(command[0]) or sys.exit(f'{command[0]} is needed')
    # stdout is for the results
    subprocess.run([program, *command[1:]], check=True, stdout=sys.stderr, **options)


def read_version(*arguments):
    return subprocess.run([sys.executable, Path(__file__).with_name('version.py'), *arguments],
                          check=True, stdout=subprocess.PIPE, text=True).stdout


def write_if_changed(path, text):
    if not path.exists() or path.read_text() != text:
        path.write_text(text)


def build_web_ui(output, npm):
    source = SERVER / 'src_assets/common/assets/web'
    index = output / 'index.html'
    generated = {'node_modules', 'dist', '.vite', '.cache', 'coverage'}
    inputs = [path for entry in source.iterdir() if entry.name not in generated
              for path in (entry.rglob('*') if entry.is_dir() else [entry])]
    if index.exists() and all(path.stat().st_mtime <= index.stat().st_mtime for path in inputs):
        return
    run(npm, 'ci', '--ignore-scripts', '--no-audit', '--no-fund', '--prefer-offline', cwd=source)
    run(npm, 'run', 'build', cwd=source, env=os.environ | {'SUNSHINE_WEB_OUTPUT_DIR': str(output)})


def find_library_dir(package):
    program = shutil.which('pkg-config') or sys.exit('pkg-config is needed')
    return Path(subprocess.run([program, '--variable=libdir', package],
                               check=True, stdout=subprocess.PIPE, text=True).stdout.strip())


def fetch_minhook(cache):
    """The ARM64 MinHook, which is a DLL"""
    sha256 = 'e719959d824511e27395a82aeda994caad53a67ee5894ba5fc2f4bf1fa41e38e'
    directory = cache / f'minhook-{sha256}'
    if not directory.exists():
        url = 'https://github.com/m417z/minhook-detours/releases/download/v1.0.6/minhook-detours-1.0.6.zip'
        with urllib.request.urlopen(url, timeout=60) as response:
            data = response.read()
        digest = hashlib.sha256(data).hexdigest()
        if digest != sha256:
            sys.exit(f'{url} has the checksum {digest}, expected {sha256}')
        temporary = directory.with_suffix('.tmp')
        shutil.rmtree(temporary, ignore_errors=True)
        zipfile.ZipFile(io.BytesIO(data)).extractall(temporary)
        temporary.rename(directory)
    return next(directory.rglob('minhook-detours.ARM64.Release.dll'))


def fetch_truehdr(directory):
    tool = SERVER / 'tools/linux_truehdr/fetch_runtime.py'
    if not directory.exists():
        run(sys.executable, tool, directory)
    provenance = (directory / 'runtime-provenance.txt').read_text().split('sha256=')[1].strip()
    if provenance not in tool.read_text():
        sys.exit(f'{directory} is not the pinned TrueHDR runtime, delete it')


def write_info_plist(path, version, deployment_target):
    text = (SERVER / 'src_assets/macos/build/Info.plist.in').read_text()
    for name, value in {
        'PROJECT_FQDN': APP_ID,
        'CMAKE_PROJECT_NAME': NAME,
        'PROJECT_VERSION': version,
        'CMAKE_OSX_DEPLOYMENT_TARGET': deployment_target,
    }.items():
        text = text.replace(f'@{name}@', value)
    write_if_changed(path, text)


def build_server(options):
    """Returns the paths of the results, and the version as version.py prints it"""
    build = options.build_dir.resolve()
    build.mkdir(parents=True, exist_ok=True)
    version = dict(line.split('=', 1) for line in read_version().splitlines())
    web_ui = build / 'web_ui'
    build_web_ui(web_ui, options.npm)
    ffmpeg = options.ffmpeg or fetch_ffmpeg(build / '_deps', f'{SYSTEM}-{platform.machine()}')
    opus = find_library_dir('opus')
    results = {'version': version, 'web_ui': web_ui, 'ffmpeg': ffmpeg.resolve()}
    features = [name for name in ('pyrowave', 'vulkan', 'steamos', 'cuda') if getattr(options, name, False)]
    target = {'Windows': f'{MACHINE}-pc-windows-gnu', 'Darwin': f'{MACHINE}-apple-darwin'}.get(
        SYSTEM, f'{MACHINE}-unknown-linux-gnu')
    environment = os.environ | {
        'FFMPEG_DIR': str(results['ffmpeg']),
        'WEB_UI_DIR': str(web_ui),
        'OPUS_LIB_DIR': str(opus),
        'OPUS_LIB_STATIC': str((opus / 'libopus.a').exists() and not getattr(options, 'homebrew', False)).lower(),
        'PROJECT_NAME': NAME,
        'PROJECT_VERSION': version['PROJECT_VERSION_FULL'],
        'PROJECT_VERSION_PRERELEASE': version['PROJECT_VERSION_PRERELEASE'],
        'PROJECT_VERSION_COMMIT': version['GITHUB_COMMIT'],
        'PROJECT_VERSION_BRANCH': version['PROJECT_VERSION_BRANCH'],
        'PROJECT_RELEASE_DATE': version['PROJECT_RELEASE_DATE'],
        'PUBLISHER_NAME': options.publisher_name,
        'PUBLISHER_WEBSITE': options.publisher_website,
        'PUBLISHER_ISSUE_URL': options.publisher_issue_url,
    }
    if shutil.which('ninja'):
        environment.setdefault('CMAKE_GENERATOR', 'Ninja')
    if SYSTEM == 'Windows':
        assets = 'assets'
        if MACHINE == 'aarch64':
            target += 'llvm'
            results['minhook'] = fetch_minhook(build / '_deps')
        file_version = read_version('--file-version', version['PROJECT_VERSION_FULL']).strip()
        version['PROJECT_FILE_VERSION'] = file_version
        libraries = find_library_dir('sqlite3')
        environment |= {
            'APP_USER_MODEL_ID': f'{NAME}.{NAME}',
            'PROJECT_FILE_VERSION': file_version,
            'VIGEMBUS_PACKAGED_VERSION': '1.21.442.0',
            'SQLITE3_LIB_DIR': str(libraries),
            'SQLITE3_STATIC': '1',
            'MINHOOK_LIBRARY': str(results['minhook'].with_suffix('.lib') if 'minhook' in results
                                   else libraries / 'libMinHook.a'),
        }
        # Cargo builds its build scripts with MSVC, which doesn't know the flags
        for name in ('CC', 'CXX', 'CFLAGS', 'CXXFLAGS'):
            if value := environment.pop(name, None):
                environment[f'{name}_{target.replace("-", "_")}'] = value
    else:
        # Cargo's own link arguments come after libraries that these flags may have to come before
        linker = build / 'cargo-linker'
        flags = ' '.join(environment.get(name, '') for name in ('CXXFLAGS', 'LDFLAGS'))
        write_if_changed(linker, f'#!/bin/sh\nexec {environment.get("CC", "cc")} {flags} "$@"\n')
        linker.chmod(0o755)
        environment[f'CARGO_TARGET_{target.replace("-", "_").upper()}_LINKER'] = str(linker)
    if SYSTEM == 'Darwin':
        environment['MACOSX_DEPLOYMENT_TARGET'] = options.deployment_target
        assets = '../Resources/assets'
        results['info_plist'] = build / 'Info.plist'
        write_info_plist(results['info_plist'], version['PROJECT_VERSION'], options.deployment_target)
        if options.homebrew:
            if not options.assets_dir:
                sys.exit('--homebrew needs --assets-dir')
            environment['INFO_PLIST'] = str(results['info_plist'])
    if SYSTEM == 'Linux':
        assets = 'share/vibeshine' if options.steamos else f'/{"app" if options.flatpak else "usr"}/share/vibeshine'
        results['tray'] = options.tray
        if options.tray:
            environment['TRAY_PREFIX'] = APP_ID
        if options.cuda_pascal:
            if not options.cuda:
                sys.exit('--cuda-pascal needs --cuda')
            features.append('cuda-pascal')
        if options.truehdr_dir:
            if not options.cuda or MACHINE != 'x86_64':
                sys.exit('--truehdr-dir needs --cuda on x86-64')
            results['truehdr'] = build / 'truehdr-runtime'
            fetch_truehdr(results['truehdr'])
            results['truehdr_dir'] = options.truehdr_dir
            environment['TRUEHDR_RUNTIME_DIR'] = options.truehdr_dir
    environment['ASSETS_DIR'] = options.assets_dir or assets

    cargo = shutil.which('cargo') or shutil.which('cargo', path=Path.home() / '.cargo/bin') or 'cargo'
    output = build / 'cargo/release'
    arguments = ['--locked', '--target-dir', build / 'cargo']
    builds = [['-p', 'server', '--release', '--features', ','.join(features)]]
    suffix = ''
    if SYSTEM == 'Windows':
        # The default toolchain links with MSVC
        arguments += ['--target', target]
        output = build / 'cargo' / target / 'release'
        suffix = '.exe'
        results['tools'] = [output / f'{name}.exe' for name in (
            'audio-info', 'dxgi-info', 'sloplight_launchables', 'sunshine_display_helper',
            'sunshine_end_stream_hotkey', 'sunshine_wgc_capture', 'sunshinesvc')]
        builds.append(['-p', 'windows-tools', '-p', 'display-helper', '-p', 'wgc-capture', '--release'])
    if SYSTEM == 'Linux' and not options.steamos and not options.flatpak:
        profile = 'linux-helpers'
        # Two builds, else the features that the server needs of the common dependencies would add libraries
        # to the other helpers. CUDA kernels would only be compiled a second time.
        builds += [
            ['-p', 'linux-helpers', '-p', 'desktop-helpers', '--profile', profile],
            ['-p', 'game-helpers', '--profile', profile, '--features',
             ','.join(f'server/{feature}' for feature in features if not feature.startswith('cuda'))],
        ]
        results['helpers'] = [build / 'cargo' / profile / f'vibeshine-{name}' for name in (
            'app-focus', 'app-supervisor', 'display-observer', 'display-power', 'kwin-session-environment',
            'profile-import', 'provider-scan', 'session-broker', 'session-exec', 'steam-launch', 'touch-map')]
    for command in builds:
        run(cargo, 'build', *command, *arguments, cwd=SERVER.parent, env=environment)
    results['server'] = output / f'sunshine{suffix}'
    return results


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    add_arguments(parser)
    print(json.dumps(build_server(parser.parse_args()), default=str, indent=2))
