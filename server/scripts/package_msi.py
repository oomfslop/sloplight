#!/usr/bin/env python3
"""Build the server for Windows and pack it as an MSI, then print the path of the MSI."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import subprocess
import sys
import time
import uuid
import xml.etree.ElementTree as ET

from build_server import NAME, SERVER, add_arguments, build_server, run
from stage_windows import run_powershell, stage_windows


def create_product_code():
    """A UUIDv7, so that newer packages sort after older ones"""
    value = time.time_ns() // 1_000_000 << 80 | secrets.randbits(80)
    value = value & ~(0xf << 76 | 3 << 62) | 7 << 76 | 2 << 62
    return f'{{{uuid.UUID(int=value)}}}'.upper()


def create_definitions(version):
    """The variables of the WiX sources that depend on the version. `version` is from version.py."""
    full = version['PROJECT_VERSION_FULL']
    if int(version['PROJECT_VERSION_PATCH']) > 654:
        sys.exit(f'Windows Installer cannot order {full}, the patch version goes up to 654')
    return {
        'ProductVersion': '.'.join(version[f'PROJECT_VERSION_{part}'] for part in ('MAJOR', 'MINOR', 'BUILD')) + '.0',
        'VibeshineSemVer': full,
        'PrValidation': int(bool(re.search(r'-pr-validation($|[.+])', full))),
        # Nothing may change what the system trusts while these are installed unattended
        'DailyUnsignedDriverPolicy': int(bool(re.search(r'-(daily|nightly)\.', full))),
    }


def find_feature(path):
    for prefix, feature in {
        'drivers/sudovda/': 'sudovda',
        'drivers/sunshine/': 'virtual_display_driver',
        'drivers/usbip-win2/': 'usbip_transport',
        'drivers/vhf-gamepad/cleanup.ps1': 'assets',
        'drivers/vhf-gamepad/': 'virtual_gamepad_driver',
        'scripts/add-firewall-rule.bat': 'firewall',
        'scripts/delete-firewall-rule.bat': 'firewall',
        'scripts/autostart-service.bat': 'autostart',
        'scripts/': 'assets',
        'tools/audio-info.exe': 'audio',
        'tools/dxgi-info.exe': 'dxgi',
    }.items():
        if path.startswith(prefix):
            return feature
    if not path.startswith('assets/'):
        return 'application'
    return 'Unspecified' if (SERVER / 'src_assets/common' / path).exists() else 'assets'


def create_id(path):
    """Windows Installer and older packages know the files by these"""
    replaced = len(re.findall(r'[^\w./]', path, re.ASCII))
    parts = re.sub(r'[^\w./]', '_', path, flags=re.ASCII).split('/')
    name = '.'.join(parts)
    if len(name) <= 60 and replaced * 100 // len(name) <= 33:
        return f'P_{name}'
    digest = hashlib.sha1(path.encode()).hexdigest()[:7]
    return f'H_{digest}_{parts[-1][:52]}{"..." if len(parts[-1]) > 52 else ""}'


def write_file_list(stage, output):
    wix = ET.Element('Wix', xmlns='http://schemas.microsoft.com/wix/2006/wi')
    root = ET.SubElement(ET.SubElement(wix, 'Fragment'), 'Directory', Id='TARGETDIR', Name='SourceDir')
    root = ET.SubElement(root, 'Directory', Id='ProgramFiles64Folder')
    root = ET.SubElement(root, 'Directory', Id='INSTALL_ROOT', Name='Sunshine')
    folders = {}
    for file in sorted(stage.rglob('*')):
        if file.is_dir():
            continue
        path = file.relative_to(stage).as_posix()
        feature = find_feature(path)
        parent, folder = root, feature
        *names, _ = path.split('/')
        for name in names:
            folder += f'/{name}'
            if folder not in folders:
                folders[folder] = ET.SubElement(parent, 'Directory', Id=f'CM_D{create_id(folder)}', Name=name)
            parent = folders[folder]
        identifier = create_id(f'{feature}/{path}')
        component = ET.SubElement(parent, 'Component', Id=f'CM_C{identifier}', Guid='*', Feature=f'CM_C_{feature}')
        ET.SubElement(component, 'File', Id=f'CM_F{identifier}', Source=str(file), KeyPath='yes')
    ET.indent(wix)
    ET.ElementTree(wix).write(output, encoding='utf-8', xml_declaration=True)


def build_bootstrapper(build, version, *arguments):
    run_powershell('packaging/windows/bootstrapper/build_bootstrapper.ps1', '-BuildDir', build,
                   '-FileVersion', version['PROJECT_FILE_VERSION'], '-DisableSignPath', *arguments)


def create_msi(options, results, stage, output):
    test_package = options.gamepad_test_package
    certificate = {'thumbprint': 'none', 'subject': 'No local gamepad certificate', 'driver_ver': 'none'}
    if test_package:
        certificate = json.loads(subprocess.run(
            ['powershell', '-NoLogo', '-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File',
             SERVER / 'scripts/read_gamepad_certificate_identity.ps1', '-PackageRoot', test_package],
            check=True, stdout=subprocess.PIPE, text=True).stdout)
    definitions = create_definitions(results['version']) | {
        'ProductCode': create_product_code(),
        'ServiceProgram': next(tool for tool in results['tools'] if tool.stem == 'sunshinesvc'),
        'VibeshineAppId': f'{NAME}.{NAME}',
        'UsbIpTransportBundled': int((stage / 'drivers/usbip-win2').exists()),
        'VhfGamepadDriverBundled': int((stage / 'drivers/vhf-gamepad/install.ps1').exists()),
        'VhfGamepadAllowLocalTest': int(bool(test_package)),
        'LocalGamepadCertificateThumbprint': certificate['thumbprint'],
        'LocalGamepadCertificateSubject': certificate['subject'],
        'LocalGamepadDriverVersion': certificate['driver_ver'],
    }
    work = output.parent / 'wix'
    shutil.rmtree(work, ignore_errors=True)
    work.mkdir()
    write_file_list(stage, work / 'files.wxs')
    sources = SERVER / 'packaging/windows/wix'
    extensions = ['-ext', 'WixUtilExtension', '-ext', 'WixFirewallExtension']
    run(options.wix / 'candle.exe', '-nologo', '-arch', 'x64', *extensions,
        *(f'-d{name}={value}' for name, value in definitions.items()), '-out', f'{work}{os.sep}',
        work / 'files.wxs', sources / 'product.wxs', sources / 'custom_actions.wxs')
    run(options.wix / 'light.exe', '-nologo', '-cultures:en-US', *extensions, '-ext', 'WixUIExtension',
        '-out', output, *sorted(work.glob('*.wixobj')))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    add_arguments(parser)
    parser.add_argument('--wix', type=Path, help='folder with the programs of WiX 3.14',
                        default=Path(os.environ.get('WIX', 'C:/Program Files (x86)/WiX Toolset v3.14'), 'bin'))
    parser.add_argument('--gamepad-driver', action='store_true', help='add the virtual gamepad driver')
    parser.add_argument('--gamepad-test-package', type=Path,
                        help='add this self-signed build of the virtual gamepad driver')
    parser.add_argument('--installer', action='store_true', help='also build the setup program around the MSI')
    options = parser.parse_args()
    results = build_server(options)
    version = results['version']
    build = options.build_dir.resolve()
    stage = build / 'packages/msi'
    stage_windows(options, results, stage)
    build_bootstrapper(build, version, '-UninstallOnly')
    shutil.copy2(build / 'cpack_artifacts/uninstall.exe', stage)
    output = build / 'cpack_artifacts' / f'{NAME}.msi'
    create_msi(options, results, stage, output)
    if options.installer:
        build_bootstrapper(build, version, '-MsiPath', output)
    print(output)


if __name__ == '__main__':
    main()
