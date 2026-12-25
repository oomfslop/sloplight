#!/usr/bin/env python3
"""Builds the macOS app and packs it into a DMG. Needs `pip install dmgbuild`.

Set APPLE_CODESIGN_IDENTITY to a "Developer ID" identity to sign the app for other Macs, it's signed ad hoc otherwise.
The DMG of a signed app is notarized with the keychain profile "notarytool-password", see
https://developer.apple.com/documentation/security/customizing-the-notarization-workflow?language=objc
"""
import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess

from build_server import NAME, SERVER, add_arguments, build_server

FILES = SERVER / 'src_assets/macos/build'


def run(*command):
    subprocess.run(command, check=True)


def create_app(app, executable, info_plist):
    shutil.rmtree(app, ignore_errors=True)
    contents = app / 'Contents'
    (contents / 'MacOS').mkdir(parents=True)
    shutil.copy(executable, contents / 'MacOS' / app.stem)
    shutil.copy(info_plist, contents)
    ignored = shutil.ignore_patterns('web', '.DS_Store', '._*')
    for assets in ('common', 'macos'):
        shutil.copytree(SERVER / 'src_assets' / assets / 'assets', contents / 'Resources/assets', ignore=ignored, dirs_exist_ok=True)
    shutil.copy(FILES / 'sunshine.icns', contents / 'Resources')
    embed_libraries(contents / 'MacOS' / app.stem, contents / 'Frameworks')


def embed_libraries(executable, frameworks):
    """Copies the libraries that aren't part of macOS into the app, and points everything to the copies."""
    frameworks.mkdir()
    files = [executable]
    for file in files:
        listing = subprocess.run(['otool', '-L', file], check=True, stdout=subprocess.PIPE, text=True).stdout
        arguments = []
        for name in re.findall(r'^\t(.+) \(compatibility version', listing, re.MULTILINE):
            if name.startswith(('/usr/lib/', '/System/')):
                continue
            embedded = f'@executable_path/../Frameworks/{Path(name).name}'
            arguments += ['-change', name, embedded]
            library = Path(name).resolve(strict=True)
            copy = frameworks / library.name
            if not copy.exists():
                shutil.copyfile(library, copy)
                copy.chmod(0o755)
                files.append(copy)
            link = frameworks / Path(name).name
            if not link.exists():
                link.symlink_to(copy.name)
        if file != executable:
            arguments += ['-id', f'@executable_path/../Frameworks/{file.name}']
        run('install_name_tool', *arguments, file)


def sign_app(app, identity):
    # The hardened runtime loads only libraries signed by the same team, ad hoc signatures have none
    options = ['--timestamp', '--options=runtime'] if identity else ['--timestamp=none']
    libraries = [file for file in sorted((app / 'Contents/Frameworks').iterdir()) if not file.is_symlink()]
    for item in (*libraries, app):
        run('/usr/bin/codesign', '--verbose=2', '--force', '--sign', identity or '-', *options, item)
    run('/usr/bin/codesign', '--verify', '--deep', '--strict', '--verbose=2', app)


def create_dmg(app, dmg):
    import dmgbuild
    dmgbuild.build_dmg(str(dmg), app.stem, settings={
        'format': 'UDZO',
        'files': [str(app)],
        'symlinks': {'Applications': '/Applications'},
        'icon': str(FILES / 'sunshine.icns'),
        'background': str(FILES / 'sunshine-background-72dpi.jpg'),
        'window_rect': ((400, 100), (500, 365)),
        'icon_size': 128,
        'text_size': 16,
        'icon_locations': {app.name: (133, 200), 'Applications': (378, 200)},
        'license': {'default-language': 'en_US', 'licenses': {'en_US': str(SERVER / 'LICENSE')}},
    })


def notarize_dmg(dmg):
    run('xcrun', 'notarytool', 'submit', dmg, '--keychain-profile', 'notarytool-password', '--wait', '--timeout', '15m')
    run('xcrun', 'stapler', 'staple', '-v', dmg)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    add_arguments(parser)
    parser.add_argument('--skip-notarize', action='store_true')
    options = parser.parse_args()
    if options.homebrew:
        parser.error('--homebrew builds no app')
    results = build_server(options)
    app = options.build_dir / f'{NAME}.app'
    dmg = options.build_dir / f'{NAME}.dmg'
    identity = os.environ.get('APPLE_CODESIGN_IDENTITY')
    create_app(app, results['server'], results['info_plist'])
    sign_app(app, identity)
    create_dmg(app, dmg)
    if identity and not options.skip_notarize:
        notarize_dmg(dmg)
