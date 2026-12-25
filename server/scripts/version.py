#!/usr/bin/env python3
"""Prints the version of the build as KEY=VALUE lines, or its Windows file version.

The version is $BUILD_VERSION, the first argument, $TAG, or the highest release tag before HEAD.
"""
import argparse
import datetime
import os
from pathlib import Path
import re
import subprocess
import sys
import time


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
    number = min(int(match[2] or 1), 29)
    ordinals = {'alpha': number, 'beta': 30 + number, 'rc': 60 + number, 'stable': 99}
    return patch * 100 + ordinals.get(match[1].lower(), 90)


def create_file_version(version, major, minor, patch):
    """The last number grows every 2 minutes after the release tag, or is the prerelease number if there is no tag.

    It may not be lower than in older builds, Windows Installer would not replace their files.
    """
    if patch > 65534:
        return f'{major}.{minor}.{patch // 100}.{patch % 100}'
    build = encode_build(version, patch)
    tags = []
    for line in run_git('tag', '--merged', 'HEAD', '--format=%(refname:short)|%(creatordate:unix)').splitlines():
        tag, created = line.rsplit('|', 1)
        match = re.fullmatch(r'v?([0-9]+)\.([0-9]+)\.([0-9]+)([-.+].*)?', tag)
        if match and match.group(1, 2) == (major, minor):
            tags.append((int(match[3]), match[4], encode_build(tag, int(match[3])), int(created)))
    if re.search(r'-(daily|nightly)\.', version):
        starts = (
            [created for tag_patch, suffix, _, created in tags if tag_patch == patch and not suffix]
            or [created for tag_patch, suffix, _, created in tags if tag_patch == patch - 1 and not suffix])
        if not starts:
            sys.exit(f'{version} needs the tag {major}.{minor}.{patch} or the one before it, in a clone with history')
    else:
        starts = [created for _, _, tag_build, created in tags if tag_build == build]
    if not starts and (match := re.search(r'-[A-Za-z]+\.([0-9]+)', version)):
        return f'{major}.{minor}.{build}.{min(int(match[1]), 65534)}'
    now = int(time.time())
    start = min(starts) if starts else int(run_git('log', '-1', '--format=%ct') or now)
    revision = max(now - start, 0) // 120 + 1
    if revision > 65534:
        sys.exit(f'{version} is over 91 days old, Windows file versions cannot count further: use a newer version')
    return f'{major}.{minor}.{build}.{revision}'


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('version', nargs='?')
    parser.add_argument('--file-version', action='store_true')
    arguments = parser.parse_args()
    environment = os.environ.get
    build_version = environment('BUILD_VERSION') or arguments.version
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

    if arguments.file_version:
        print(create_file_version(version, major, minor, int(patch)))
        return
    if re.match(r'-(alpha|beta|rc)\.([3-9][0-9]|[0-9]{3})', prerelease, re.IGNORECASE):
        print(f'{version} will not sort before newer prereleases, their numbers go up to 29', file=sys.stderr)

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
