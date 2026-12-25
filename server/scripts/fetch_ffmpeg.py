#!/usr/bin/env python3
"""Download and unpack the prebuilt FFmpeg pinned in ffmpeg.json, then print its folder."""
import argparse
import hashlib
import http.client
import json
from pathlib import Path
import platform
import socket
import sys
import tarfile
import tempfile
import time
import urllib.request


def move(source, target):
    for attempt in range(20):
        try:
            source.replace(target)
            return
        except OSError:
            # Another build can be faster, and virus scanners keep new files open for a moment on Windows
            if target.exists():
                return
            if attempt == 19:
                raise
            time.sleep(0.5)


def fetch_ffmpeg(cache, platform_name):
    release = json.loads(Path(__file__).with_name('ffmpeg.json').read_text()).get(platform_name)
    if not release:
        sys.exit(f'No pinned FFmpeg archive for {platform_name}, a custom build is needed')
    url, sha256 = release['url'], release['sha256']
    directory = cache / f'ffmpeg-{sha256}'
    archive = directory / url.rsplit('/', 1)[1]
    ffmpeg = directory / 'ffmpeg'
    directory.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix='fetch-', dir=directory) as temporary:
        temporary = Path(temporary).resolve()

        def check(path):
            digest = hashlib.sha256(path.read_bytes()).hexdigest()
            if digest != sha256:
                sys.exit(f'FFmpeg archive checksum mismatch: {path} from {url} has {digest}, expected {sha256}')

        if not archive.exists():
            print(f'Downloading FFmpeg {release["version"]} from {url}', file=sys.stderr)
            download = temporary / archive.name
            try:
                urllib.request.urlretrieve(url, download)
            except (OSError, http.client.HTTPException) as error:
                sys.exit(f'Failed to download {url}: {error}')
            check(download)
            move(download, archive)
        check(archive)

        if not ffmpeg.exists():
            with tarfile.open(archive) as tar:
                for member in tar:
                    if not (member.isfile() or member.isdir()):
                        sys.exit(f'{archive} has a link or special file: {member.name}')
                    if temporary not in (temporary / member.name / '_').resolve().parents:
                        sys.exit(f'{archive} has a file outside of its folder: {member.name}')
                tar.extraction_filter = getattr(tarfile, 'data_filter', None)
                tar.extractall(temporary)
            if not (temporary / 'ffmpeg/lib/libavcodec.a').is_file():
                sys.exit(f'{archive} has no ffmpeg/lib/libavcodec.a')
            move(temporary / 'ffmpeg', ffmpeg)
    if not (ffmpeg / 'lib/libavcodec.a').is_file():
        sys.exit(f'{ffmpeg} is incomplete, delete it')
    return ffmpeg


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('cache', type=Path, help='folder for the archive and the unpacked FFmpeg')
    parser.add_argument('platform', nargs='?', default=f'{platform.system()}-{platform.machine()}')
    args = parser.parse_args()
    socket.setdefaulttimeout(60)
    print(fetch_ffmpeg(args.cache, args.platform).as_posix())
