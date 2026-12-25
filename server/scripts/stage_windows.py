"""Collects the files that the Windows packages install"""
import json
from pathlib import Path
import shutil
import sys

from build_server import SERVER, run


def run_powershell(script, *arguments):
    run('powershell', '-NoLogo', '-NonInteractive', '-NoProfile', '-ExecutionPolicy', 'Bypass',
        '-File', SERVER / script, *arguments)


def copy_files(files, target):
    target.mkdir(parents=True, exist_ok=True)
    for file in files:
        shutil.copy2(file, target)


def stage_windows(options, results, stage):
    """`results` are those of build_server(). Downloads the drivers and the TrueHDR runtime."""
    build = options.build_dir.resolve()
    assets = SERVER / 'src_assets'
    packaging = SERVER / 'packaging/windows'
    shutil.rmtree(stage, ignore_errors=True)
    stage.mkdir(parents=True)
    shutil.copy2(results['server'], stage)
    copy_files([tool for tool in results['tools'] if tool.stem != 'sunshinesvc'], stage / 'tools')
    if minhook := results.get('minhook'):
        shutil.copy2(minhook, stage)
    truehdr = build / 'truehdr-runtime'
    run_powershell('scripts/download_truehdr_runtime_release.ps1', '-OutDir', truehdr)
    copy_files([truehdr / 'vibeshine_truehdr.dll', truehdr / 'nvngx_truehdr.dll'], stage)
    copy_files([packaging / 'dualsense_usbip_NOTICES.txt'], stage / 'licenses')

    shutil.copytree(assets / 'common/assets', stage / 'assets', ignore=shutil.ignore_patterns('web'))
    shutil.copytree(assets / 'windows/assets', stage / 'assets', dirs_exist_ok=True)
    scripts = assets / 'windows/misc'
    copy_files([scripts / 'sunshine-setup.ps1'], stage / 'scripts')
    for name in ('service', 'migration', 'path', 'autostart', 'firewall'):
        shutil.copytree(scripts / name, stage / 'scripts', dirs_exist_ok=True)

    drivers = stage / 'drivers'
    # Some have another case in the source folder, and updates must replace the installed ones
    copy_files([assets / 'windows/drivers/sudovda' / name for name in (
        'install.ps1', 'uninstall.bat', 'SudoVDA.inf', 'SudoVDA.dll', 'sudovda.cat', 'sudovda.cer', 'nefconc.exe')],
        drivers / 'sudovda')
    # Without the driver, uninstalling must still remove the device that an older package with it made
    copy_files([assets / 'windows/drivers/vhf-gamepad/cleanup.ps1'], drivers / 'vhf-gamepad')
    display = drivers / 'sunshine'
    shutil.copytree(assets / 'windows/drivers/sunshine', display)
    lock = SERVER / 'third-party/libvirtualdisplay-release/windows-x64.json'
    release = json.loads(lock.read_text())
    prebuilt = build / f'libvirtualdisplay-release-{release["tag"]}'
    run_powershell('scripts/download_libvirtualdisplay_release.ps1', '-Repository', release['repository'],
                   '-Tag', release['tag'], '-OutDir', prebuilt, '-LockPath', lock)
    run_powershell('packaging/windows/virtual_display_driver/refresh_driver_package.ps1', '-Build',
                   '-VulkanLayerX86BuildDir', build / 'vulkan-layer-x86',
                   '-LibVirtualDisplayDir', SERVER / 'third-party/libvirtualdisplay',
                   '-PrebuiltPackageDir', prebuilt, '-PackageDir', display)
    # Only for x64
    if 'minhook' not in results:
        usbip = drivers / 'usbip-win2'
        run_powershell('scripts/download_usbip_transport.ps1', '-OutDir', usbip,
                       '-CacheDir', build / 'usbip-downloads')
        copy_files([packaging / 'usbip_transport' / name for name in ('install.ps1', 'package.ps1', 'LICENSE.txt')],
                   usbip)

    for path in stage.rglob('*'):
        if path.is_file() and not path.stat().st_size:
            sys.exit(f'{path} is empty')
