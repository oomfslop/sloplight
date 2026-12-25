#!/usr/bin/env python3
"""Build the server for Windows and pack it as the portable ZIP, then print the path of the ZIP."""
import argparse
import os
from pathlib import Path
import platform
import re
import shutil
import struct
import subprocess
import sys

from build_server import NAME, SERVER, add_arguments, build_server
from stage_windows import stage_windows


def read_pe(path):
    """Returns the machine and the names of the imported DLLs"""
    data = path.read_bytes()

    def read(layout, offset):
        return struct.unpack_from('<' + layout, data, offset)

    try:
        header, = read('I', 0x3c)
        if data[:2] != b'MZ' or data[header:header + 4] != b'PE\0\0':
            raise ValueError('no signature')
        machine, section_count, optional_size = read('HH12xH', header + 4)
        optional = header + 24
        directories = optional + {0x10b: 96, 0x20b: 112}[read('H', optional)[0]]
        table = optional + optional_size
        table_end = table + 40 * section_count
        sections = [read('4I', table + 40 * i + 8) for i in range(section_count)]
        if any(size and not table_end <= start <= len(data) - size for _, _, size, start in sections):
            raise ValueError('a section is outside of the file')

        def locate(address):
            return next(start + address - base for virtual_size, base, size, start in sections
                        if base <= address < base + max(virtual_size, size))

        imports = []
        if table - directories >= 16 and (address := read('I', directories + 8)[0]):
            descriptor = locate(address)
            while name := read('I', descriptor + 12)[0]:
                name = locate(name)
                imports.append(data[name:data.index(b'\0', name)].decode('ascii').lower())
                descriptor += 20
        return machine, imports
    except (ValueError, KeyError, StopIteration, struct.error) as error:
        sys.exit(f'{path} is not a valid program or DLL: {error!r}')


def find_redistributables(architecture):
    """The folders with compiler runtimes that packages may have copies of"""
    roots = [Path(root) for root in [os.environ.get('VCToolsRedistDir')] if root]
    installer = Path(os.environ['ProgramFiles(x86)'], 'Microsoft Visual Studio/Installer/vswhere.exe')
    if installer.exists():
        installations = subprocess.run([installer, '-products', '*', '-sort', '-property', 'installationPath'],
                                       check=True, stdout=subprocess.PIPE, text=True).stdout
        for installation in installations.splitlines():
            roots += sorted(Path(installation, 'VC/Redist/MSVC').glob('[0-9]*'), reverse=True,
                            key=lambda path: [int(number) for number in path.name.split('.')])
    folders = [folder for root in roots for folder in (root / architecture).glob('Microsoft.VC*.CRT')]
    if compiler := shutil.which('gcc'):
        folders.append(Path(compiler).parent)
    return folders


def bundle_runtimes(stage, machine, redistributables):
    """Adds the compiler runtimes, and fails if a program needs a DLL that is neither in the ZIP nor in Windows"""
    windows = Path(os.environ.get('SystemRoot', 'C:/Windows')).resolve()
    images = [*stage.glob('*.exe'), *stage.glob('*.dll'), *stage.glob('tools/*.exe')]
    for image in images:
        image_machine, imports = read_pe(image)
        if image_machine != machine:
            sys.exit(f'{image} is for another architecture: {image_machine:#x}')
        for name in imports:
            if name == 'nvcuda.dll':
                # Part of the NVIDIA driver. The server only loads the importer for RTX HDR.
                if image == stage / 'nvngx_truehdr.dll':
                    continue
                sys.exit(f'{image} would not start without an NVIDIA GPU')
            if re.match(r'(api|ext)-ms-win-', name) or (image.parent / name).exists() or (stage / name).exists():
                continue
            if name == 'ucrtbased.dll' or re.match(r'(msvcp|msvcr|vcruntime|concrt|vcomp)[0-9]+d[._]', name):
                sys.exit(f'{image} is a debug build, {name} may not be distributed')
            if re.match(r'(msvcp|msvcr|vcruntime|concrt|vcomp)[0-9]|lib(gcc|stdc\+\+|winpthread)', name):
                runtime = next((folder / name for folder in redistributables if (folder / name).exists()
                                and windows not in (folder / name).resolve().parents), None)
                if runtime:
                    images.append(Path(shutil.copy2(runtime, stage / name)))
                    continue
            elif (windows / 'System32' / name).exists():
                continue
            sys.exit(f'{image} needs {name}, which is neither in the package nor in Windows')


def create_portable(stage, machine, redistributables):
    """Turns the folder into a ZIP next to it"""
    if (stage / 'config').exists():
        sys.exit(f'{stage}/config must not be in the package, it can have credentials')
    bundle_runtimes(stage, machine, redistributables)
    source = SERVER / 'packaging/windows/portable'
    (stage / 'config').mkdir()
    shutil.copy2(source / 'sunshine.conf', stage / 'config')
    shutil.copy2(source / 'README-portable.txt', stage)
    (stage / 'start-portable.cmd').write_text((source / 'start-portable.cmd').read_text(), newline='\r\n')
    return shutil.make_archive(str(stage), 'zip', stage.parent, stage.name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    add_arguments(parser)
    options = parser.parse_args()
    results = build_server(options)
    version = results['version']
    if not version['BUILD_VERSION']:
        sys.exit('Packages need an explicit BUILD_VERSION')
    stage = options.build_dir.resolve() / 'packages' / '-'.join(
        [NAME, 'Windows', platform.machine(), version['PROJECT_VERSION_FULL'], 'portable'])
    stage_windows(options, results, stage)
    machine, architecture = (0xaa64, 'arm64') if platform.machine() == 'ARM64' else (0x8664, 'x64')
    print(create_portable(stage, machine, find_redistributables(architecture)))


if __name__ == '__main__':
    main()
