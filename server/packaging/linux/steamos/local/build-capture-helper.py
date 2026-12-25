#!/usr/bin/env python3
"""Build the small capture helper without the host's application linker flags."""
import argparse
import json
import pathlib
import re
import shutil
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--cargo', default='cargo', help='Cargo executable')
    parser.add_argument('--output', type=pathlib.Path, required=True)
    parser.add_argument('--readelf', default='readelf')
    args = parser.parse_args()
    workspace = pathlib.Path(__file__).resolve().parents[5]
    args.output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as target:
        messages = subprocess.run([
            args.cargo, 'build', '-p', 'linux-helpers', '--bin', 'vibeshine-kms-capture',
            '--profile', 'linux-helpers', '--locked', '--target-dir', target,
            '--message-format', 'json-render-diagnostics',
        ], cwd=workspace, check=True, stdout=subprocess.PIPE, text=True).stdout
        [executable] = filter(None, (json.loads(line).get('executable') for line in messages.splitlines()))
        shutil.copy2(executable, args.output)
    dynamic = subprocess.check_output([args.readelf, '-d', str(args.output)], text=True)
    needed = set(re.findall(r'\(NEEDED\).*\[([^]]+)\]', dynamic))
    if needed != {'libc.so.6'} or re.search(r'\((RPATH|RUNPATH)\)', dynamic):
        raise RuntimeError('Capture helper has unexpected runtime dependencies or a library search path')
    print(f'Built {args.output}; only system libc is required.')


if __name__ == '__main__':
    main()
