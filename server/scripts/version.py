#!/usr/bin/env python3
"""Prints the version of the build as KEY=VALUE lines.

The version is $BUILD_VERSION, the first argument, $TAG, or the highest release tag before HEAD.
"""
import datetime
import os
from pathlib import Path
import re
import subprocess
import sys


def run_git(*arguments):
    try:
        result = subprocess.run(['git', *arguments], cwd=Path(__file__).parent, stdout=subprocess.PIPE, text=True)
    except FileNotFoundError:
        return ''
    return result.stdout.strip() if result.returncode == 0 else ''


def find_release_tag():
    for pattern in ('[0-9]*.[0-9]*.[0-9]*', 'v[0-9]*.[0-9]*.[0-9]*'):
        for tag in run_git('tag', '--merged', 'HEAD', '--sort=-version:refname', '--list', pattern).splitlines():
            if re.fullmatch(r'v?[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]+)?', tag):
                return tag
    sys.exit('No release tag before HEAD, set BUILD_VERSION')


def encode_build(version, patch):
    """Windows Installer compares only three numbers, so the third one also has the prerelease."""
    if patch > 654:
        return patch
    match = re.search(r'-([A-Za-z]+)(?:\.([0-9]+))?', version)
    if not match:
        return patch * 100 + 99
    number = int(match[2] or 1)
    if number > 29:
        print(f'Prerelease number {number} is over 29, newer {match[1]} builds will not sort after it', file=sys.stderr)
        number = 29
    ordinals = {'alpha': number, 'beta': 30 + number, 'rc': 60 + number, 'stable': 99}
    return patch * 100 + ordinals.get(match[1].lower(), 90)


def main():
    environment = os.environ.get
    build_version = environment('BUILD_VERSION') or ''.join(sys.argv[1:2])
    commit = environment('COMMIT')
    release_date = environment('RELEASE_DATE')
    git_branch = ''
    version = build_version or environment('TAG')
    if not version:
        version = find_release_tag()
        git_branch = run_git('rev-parse', '--abbrev-ref', 'HEAD')
    if not build_version:
        commit = commit or run_git('rev-parse', 'HEAD')
        release_date = release_date or run_git('log', '-1', '--format=%cI')
    release_date = release_date or datetime.datetime.now(datetime.timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')

    version = version.removeprefix('v')
    suffix = r'[0-9A-Za-z]+(?:[.-][0-9A-Za-z]+)*'
    match = re.fullmatch(rf'(([0-9]+)\.([0-9]+)\.([0-9]+))((?:-{suffix})?(?:\+{suffix})?)', version)
    if not match:
        sys.exit(f"Invalid version '{version}', expected major.minor.patch with an optional prerelease and metadata")
    numeric, major, minor, patch, prerelease = match.groups()
    if numeric == '0.0.0':
        sys.exit('0.0.0 is older than every release, installing it would be a downgrade: set BUILD_VERSION')

    for name, value in {
        'BUILD_VERSION': build_version,
        'GITHUB_BRANCH': environment('BRANCH'),
        'GITHUB_CLONE_URL': environment('CLONE_URL'),
        'GITHUB_COMMIT': commit,
        'GITHUB_TAG': environment('TAG'),
        'PROJECT_RELEASE_DATE': release_date,
        'PROJECT_RELEASE_DAY': datetime.date.fromisoformat(release_date[:10]),
        'PROJECT_VERSION': version,
        'PROJECT_VERSION_BRANCH': git_branch or environment('BRANCH') or 'unknown',
        'PROJECT_VERSION_BUILD': encode_build(version, int(patch)),
        'PROJECT_VERSION_FULL': version,
        'PROJECT_VERSION_MAJOR': major,
        'PROJECT_VERSION_MINOR': minor,
        'PROJECT_VERSION_NUMERIC': numeric,
        'PROJECT_VERSION_PATCH': patch,
        'PROJECT_VERSION_PRERELEASE': prerelease,
    }.items():
        print(f'{name}={"" if value is None else value}')


main()
