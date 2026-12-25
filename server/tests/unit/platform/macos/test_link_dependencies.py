"""Configure the actual dependency fragments without downloading or linking SDKs.

This checks target/library composition, not a native Apple linker invocation.
"""

import argparse
import hashlib
import io
import json
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--cmake', default='cmake')
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[4]
    tests = (root / 'tests/CMakeLists.txt').read_text()
    # Evaluate the standalone component dependency declarations too.
    preamble = tests[tests.index('set(SUNSHINE_TEST_FFMPEG_PLATFORM_LIBRARIES'):tests.index('# Test categories')]
    common = r'''
cmake_minimum_required(VERSION 3.20)
project(LinkDependencies NONE)
set(WIN32 FALSE)
set(UNIX TRUE)
set(APPLE TRUE)
set(CMAKE_SYSTEM_NAME Darwin)
set(CMAKE_SYSTEM_PROCESSOR arm64)
# The automatic path is given a populated archive cache. No network access.
'''
    with tempfile.TemporaryDirectory() as temporary:
        directory = Path(temporary)
        # Exercise the real dependency module against a controlled release pin.
        # The archive is intentionally minimal: this test configures link lists,
        # but never links or executes a Darwin binary.
        archive = directory / 'Darwin-arm64-ffmpeg.tar.gz'
        with tarfile.open(archive, 'w:gz') as tar:
            content = b'FFmpeg link fixture\n'
            entry = tarfile.TarInfo('ffmpeg/lib/libavcodec.a')
            entry.size = len(content)
            tar.addfile(entry, io.BytesIO(content))
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()

        fragments = directory / 'cmake/dependencies'
        fragments.mkdir(parents=True)
        shutil.copyfile(root / 'cmake/dependencies/ffmpeg.cmake', fragments / 'ffmpeg.cmake')
        scripts = directory / 'scripts'
        scripts.mkdir()
        shutil.copyfile(root / 'scripts/fetch_ffmpeg.py', scripts / 'fetch_ffmpeg.py')
        release = json.loads((root / 'scripts/ffmpeg.json').read_text())
        release['Darwin-arm64']['sha256'] = digest
        (scripts / 'ffmpeg.json').write_text(json.dumps(release))

        for mode in ('automatic', 'supplied', 'override', 'linux', 'windows'):
            source = directory / mode
            source.mkdir()
            build = source / 'build'
            archives = build / '_deps/ffmpeg'
            (archives / 'lib').mkdir(parents=True)
            (archives / 'lib/libavcodec.a').touch()
            if mode == 'automatic':
                pinned = build / '_deps' / f'ffmpeg-{digest}'
                pinned.mkdir(parents=True)
                shutil.copyfile(archive, pinned / archive.name)
            code = common
            if mode != 'automatic':
                code += f'set(FFMPEG_PREPARED_BINARIES "{archives}")\n'
            if mode == 'override':
                code += 'set(FFMPEG_PLATFORM_LIBRARIES custom-platform-library)\n'
            elif mode == 'linux':
                code += 'set(APPLE FALSE)\n'
            elif mode == 'windows':
                code += 'set(APPLE FALSE)\nset(WIN32 TRUE)\n'
            code += f'include("{fragments}/ffmpeg.cmake")\n'
            code += preamble
            if mode in ('automatic', 'supplied'):
                code += r'''
foreach(framework CoreFoundation CoreMedia CoreVideo VideoToolbox AudioToolbox)
    foreach(variable FFMPEG_PLATFORM_LIBRARIES FFMPEG_LIBRARIES SUNSHINE_TEST_FFMPEG_PLATFORM_LIBRARIES)
        if(NOT "-framework ${framework}" IN_LIST ${variable})
            message(FATAL_ERROR "${variable} is missing ${framework}")
        endif()
    endforeach()
endforeach()
'''
            elif mode == 'override':
                code += r'''
if(NOT FFMPEG_PLATFORM_LIBRARIES STREQUAL "custom-platform-library")
    message(FATAL_ERROR "Caller platform override was replaced")
endif()
'''
            else:
                code += r'''
if(FFMPEG_LIBRARIES MATCHES "framework")
    message(FATAL_ERROR "Apple frameworks leaked onto another platform")
endif()
'''
            (source / 'CMakeLists.txt').write_text(code)
            subprocess.run([args.cmake, '-S', str(source), '-B', str(build)], check=True)
            if mode == 'automatic':
                # Cached archives must still be checked; a stale or tampered
                # cache may not satisfy the production release pin.
                (pinned / archive.name).write_bytes(b'tampered archive')
                result = subprocess.run(
                    [args.cmake, '-S', str(source), '-B', str(build)],
                    capture_output=True, text=True,
                )
                if result.returncode == 0 or 'FFmpeg archive checksum mismatch' not in result.stderr:
                    raise AssertionError('Tampered FFmpeg archive was not rejected by its checksum')

    print('Apple archive/component framework checks passed')


if __name__ == '__main__':
    main()
