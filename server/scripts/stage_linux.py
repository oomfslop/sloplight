#!/usr/bin/env python3
"""Collect the files that a Linux package installs, without its maintainer scripts"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys

from build_server import APP_ID, NAME, SERVER, run

PACKAGING = SERVER / 'packaging/linux'


def install(source, target, mode=0o644):
    """Copies into the target if it ends with a slash, like `install` does"""
    source = Path(source)
    path = Path(target)
    if str(target).endswith('/'):
        path = path / source.name
    path.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source, path)
    path.chmod(mode)


def install_tree(source, target):
    for path in Path(source).rglob('*'):
        relative = path.relative_to(source)
        if path.is_file() and '__pycache__' not in relative.parts:
            install(path, target / relative)


def fill_template(source, values, target, mode=0o644):
    text = re.sub('@([A-Z0-9_]+)@', lambda match: values[match[1]], source.read_text())
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(text)
    target.chmod(mode)


def read_pkg_config(*arguments):
    return subprocess.run(['pkg-config', *arguments], check=True, stdout=subprocess.PIPE, text=True).stdout.strip()


def compile_cpp(source, output, *arguments):
    flags = [flag for name in ('CXXFLAGS', 'LDFLAGS') for flag in shlex.split(os.environ.get(name, ''))]
    run(os.environ.get('CXX', 'c++'), '-std=gnu++20', '-O3', '-DNDEBUG', '-s', *flags, source, '-o', output, *arguments)


def is_module_source(path):
    return path.suffix in ('.c', '.h') and not path.name.endswith('.mod.c')


def create_driver_id(source, version):
    """Lets the installer notice that the sources of the installed kernel module are others"""
    files = [path for path in source.iterdir()
             if is_module_source(path) or path.name in ('Makefile', 'build-module', 'dkms.conf.in')]
    text = ''.join(f'{path.name}:{hashlib.sha256(path.read_bytes()).hexdigest()}\n' for path in sorted(files))
    return hashlib.sha256(f'{text}package-version:{version}\n'.encode()).hexdigest()


def stage_module(source, target, values):
    for path in source.iterdir():
        if is_module_source(path) or path.suffix == '.py' or path.name.startswith(('Makefile', 'README', 'LICENSE')):
            install(path, target / path.name)
    install(source / 'build-module', target / 'build-module', 0o755)
    fill_template(source / 'dkms.conf.in', values, target / 'dkms.conf')


def stage_kwin_bridge(source, stage, folder, *flags):
    library = 'libvibeshine-kwin-gpu.so'
    (stage / folder).mkdir(parents=True, exist_ok=True)
    compile_cpp(source / 'kwin_gpu_interposer.cpp', stage / folder / library, '-shared', '-fPIC', *flags,
                f'-Wl,-soname,{library}', *shlex.split(read_pkg_config('--cflags', '--libs', 'libdrm', 'gbm')), '-ldl')
    # The loader accepts it in KWin, which has capabilities, only with this bit
    (stage / folder / library).chmod(0o4755)
    for unit, name in (('plasma-kwin_wayland', 'vibeshine-kwin-gpu'),
                       ('plasma-login-kwin_wayland', 'vibeshine-login-kwin-gpu')):
        fill_template(source / f'packaging/{name}.conf.in', {'VIBESHINE_KWIN_GPU_LIBRARY_NAME': library},
                      stage / f'usr/lib/systemd/user/{unit}.service.d/vibeshine-kwin-gpu.conf')


def stage_kwin_bridge_refresh(stage, folder):
    """Arch updates KWin at any time, so its bridge is only activated after a check of the installed KWin"""
    source = PACKAGING / 'Arch'
    install(source / 'vibeshine-kwin-bridge-rebuild', f'{stage}/usr/libexec/vibeshine/', 0o755)
    for name in ('95-vibeshine-kwin-bridge.hook', '00-vibeshine-kwin-bridge-deactivate.hook'):
        install(source / name, f'{stage}/usr/share/libalpm/hooks/')
    install(source / 'vibeshine-kwin-build.conf', f'{stage}/usr/lib/sysusers.d/')
    install(source / 'kwin_bridge_abi.h', f'{stage}/{folder}/')
    for unit in ('plasma-kwin_wayland', 'plasma-login-kwin_wayland'):
        install(source / 'vibeshine-kwin-local-gpu.conf', f'{stage}/usr/lib/systemd/user/{unit}.service.d/')


def stage_truehdr(source, target):
    install_tree(source / 'nvvfx/libs', target / 'nvvfx/libs')
    for pattern in ('libnvVFXVideoFrameGeneration.so', 'libnvVFXVideoSuperRes.so', 'libnvidia-ngx-vsr.so*'):
        for path in (target / 'nvvfx/libs').glob(pattern):
            path.unlink()
    install_tree(source / 'nvidia_vfx.libs', target / 'nvidia_vfx.libs')
    install_tree(source / 'nvidia_vfx-0.2.0.0.dist-info/licenses', target / 'licenses')
    install(source / 'runtime-provenance.txt', f'{target}/')


def stage_assets(target):
    for name in ('common', 'linux'):
        for path in (SERVER / 'src_assets' / name / 'assets').iterdir():
            if path.is_dir() and path.name != 'web':
                install_tree(path, target / path.name)
            elif path.is_file():
                install(path, f'{target}/')


def stage_icons(share, tray):
    icons = share / 'icons/hicolor/scalable'
    install(SERVER / 'sunshine.svg', icons / f'apps/{APP_ID}.svg')
    if tray:
        install(SERVER / 'sunshine.svg', icons / f'status/{APP_ID}-tray.svg')
        for state in ('playing', 'pausing', 'locked'):
            install(SERVER / f'src_assets/common/assets/tray/sunshine-{state}.svg',
                    icons / f'status/{APP_ID}-{state}.svg')


def stage_linux(results, stage, libraries='usr/lib', arch=False, scripts=None):
    """`results` are those of build_server(). The maintainer scripts go to `scripts`."""
    os.umask(0o022)
    version = results['version']
    numeric = version['PROJECT_VERSION_NUMERIC']
    helpers = stage / 'usr/libexec/vibeshine'
    share = stage / 'usr/share'
    data = share / 'vibeshine'
    units = stage / 'usr/lib/systemd'
    display = SERVER / 'third-party/libvirtualdisplay-linux/linux'
    drm = display / 'vibeshine-drm'
    ds5 = SERVER / 'third-party/libvirtualgamepad/linux/vibeshine-ds5'
    values = version | {
        'PROJECT_NAME': NAME,
        'PROJECT_FQDN': APP_ID,
        'SUNSHINE_EXECUTABLE_PATH': '/usr/bin/vibeshine',
        'CMAKE_INSTALL_FULL_BINDIR': '/usr/bin',
        'CMAKE_INSTALL_FULL_DATAROOTDIR': '/usr/share',
        'VIBESHINE_PRIVILEGED_LIBEXEC_INSTALL_DIR': '/usr/libexec/vibeshine',
        'VIBESHINE_SYSUSERS_INSTALL_DIR': '/usr/lib/sysusers.d',
        'VIBESHINE_DRM_SOURCE_INSTALL_DIR': f'/usr/src/vibeshine-drm-{numeric}',
        'VIBESHINE_DS5_SOURCE_INSTALL_DIR': f'/usr/src/vibeshine-ds5-{numeric}',
        'VIBESHINE_DRM_SOURCE_ID': create_driver_id(drm, numeric),
        'VIBESHINE_BASE_POSTINST': (SERVER / 'src_assets/linux/misc/postinst').read_text(),
    }

    program = f'vibeshine-{version["PROJECT_VERSION"]}'
    install(results['server'], stage / 'usr/bin' / program, 0o755)
    (stage / 'usr/bin/vibeshine').symlink_to(program)
    misc = SERVER / 'src_assets/linux/misc'
    install(misc / 'vibeshine-mangohud', stage / 'usr/bin/vibeshine-mangohud', 0o755)

    # Its capabilities must not be on the public program, so it has to be another inode
    install(results['server'], helpers / 'vibeshine-host', 0o750)
    for helper in map(Path, results['helpers']):
        install(helper, helpers / helper.name, 0o700 if helper.name == 'vibeshine-session-broker' else 0o755)
    for path in (display / 'packaging/vibeshine-vkms', display / 'packaging/vibeshine-vkms-quiesce',
                 PACKAGING / 'vibeshine-global-limiter.py', PACKAGING / 'vibeshine-machine-host',
                 PACKAGING / 'vibeshine-session-controller', PACKAGING / 'Arch/vibeshine-package-preflight'):
        install(path, helpers / path.name, 0o755)
    compile_cpp(display / 'vkms_peercred.cpp', helpers / 'vibeshine-vkms-peercred')
    fill_template(PACKAGING / 'vibeshine-ds5-install.in', values, helpers / 'vibeshine-ds5-install', 0o755)
    fill_template(display / 'packaging/vibeshine-drm-install.in', values, helpers / 'vibeshine-drm-install', 0o755)

    stage_module(drm, stage / f'usr/src/vibeshine-drm-{numeric}', values)
    (stage / f'usr/src/vibeshine-drm-{numeric}/vibeshine_drm_version.h').write_text(
        f'#define VIBESHINE_DRM_VERSION "{numeric}"\n')
    stage_module(ds5, stage / f'usr/src/vibeshine-ds5-{numeric}', values)

    for name in ('vibeshine-vkms.service', 'vibeshine-drm-setup.service', 'vibeshine-vkms-control.socket',
                 'vibeshine-vkms-control@.service'):
        fill_template(display / f'packaging/{name}.in', values, units / 'system' / name)
    for name in ('vibeshine-session-exec.socket', 'vibeshine-session-exec@.service',
                 'vibeshine-session-controller.service', 'vibeshine.service'):
        install(PACKAGING / name, units / 'system' / name)
    for unit in ('plasma-kwin_wayland', 'plasma-login-kwin_wayland'):
        install(PACKAGING / 'vibeshine-kwin-session-environment.conf', f'{units}/user/{unit}.service.d/')

    for source, target in (
        (display / 'packaging/vibeshine-vkms.sysusers', 'usr/lib/sysusers.d/vibeshine-vkms.conf'),
        (PACKAGING / 'vibeshine.sysusers', 'usr/lib/sysusers.d/vibeshine.conf'),
        (PACKAGING / '70-vibeshine-ds5.conf', 'usr/lib/modules-load.d/'),
        (misc / '60-sunshine.conf', 'usr/lib/modules-load.d/'),
        (misc / '60-sunshine.rules', 'usr/lib/udev/rules.d/'),
        (PACKAGING / '70-vibeshine-uinput.rules', 'usr/lib/udev/rules.d/'),
        (PACKAGING / 'firewalld/vibeshine.xml', 'usr/lib/firewalld/services/'),
        (PACKAGING / 'ufw/vibeshine', 'etc/ufw/applications.d/'),
        (PACKAGING / 'pipewire/50-vibeshine-audio.conf', 'usr/share/pipewire/pipewire.conf.d/'),
        (PACKAGING / 'Arch/vibeshine.install', 'usr/share/vibeshine/arch-package-hooks'),
        (PACKAGING / 'Arch/00-vibeshine-quiesce.hook', 'usr/share/libalpm/hooks/'),
        (PACKAGING / 'prelogin/apps.json', 'usr/share/vibeshine/prelogin/'),
    ):
        install(source, f'{stage}/{target}')
    for name in ('upgrade-2.0-lifecycle', 'upgrade-2.0.1-lifecycle', 'upgrade-2.0.2-fuse-scan'):
        install(SERVER / f'scripts/linux/migrations/{name}.sh', f'{data}/installer-migrations/')
    stage_assets(data)

    for name in (f'{APP_ID}.desktop', f'{APP_ID}.terminal.desktop'):
        fill_template(PACKAGING / name, values, share / 'applications' / name)
    fill_template(PACKAGING / f'{APP_ID}.kwin.desktop.in', values, share / f'applications/{APP_ID}.kwin.desktop')
    fill_template(PACKAGING / f'{APP_ID}.metainfo.xml', values, share / f'metainfo/{APP_ID}.metainfo.xml')
    stage_icons(share, results['tray'])
    if results['tray']:
        install(PACKAGING / 'vibeshine-tray.py', stage / 'usr/bin/vibeshine-tray', 0o755)
        for folder in (share / 'applications', stage / 'etc/xdg/autostart'):
            fill_template(PACKAGING / 'vibeshine-tray.desktop.in', values, folder / 'vibeshine-tray.desktop')

    if arch:
        folder = 'usr/lib/vibeshine/kwin-bridge'
        stage_kwin_bridge(display, stage, folder, '-DVIBESHINE_KWIN_NATIVE_ALLOCATOR=1')
        stage_kwin_bridge_refresh(stage, folder)
    # Older versions of libdrm can't describe the virtual display's faux bus
    elif 'DRM_BUS_FAUX' in Path(read_pkg_config('--variable=includedir', 'libdrm'), 'xf86drm.h').read_text():
        stage_kwin_bridge(display, stage, libraries)
    if truehdr := results.get('truehdr'):
        stage_truehdr(Path(truehdr), stage / results['truehdr_dir'].lstrip('/'))
    if scripts:
        for name in ('preinst', 'postinst', 'prerm', 'postrm'):
            fill_template(PACKAGING / f'vibeshine-{name}.in', values, scripts / name, 0o755)


def find_libraries(program):
    """The libraries that the program needs and SteamOS may not have"""
    paths = {}
    for line in subprocess.run(['ldd', program], check=True, stdout=subprocess.PIPE, text=True).stdout.splitlines():
        if match := re.match(r'\s*(\S+) => (\S+)', line):
            paths[match[1]] = Path(match[2])
    pending, found = [Path(program)], {}
    while pending:
        dynamic = subprocess.run(['objdump', '-p', pending.pop()], check=True, stdout=subprocess.PIPE, text=True).stdout
        for name in re.findall(r'NEEDED\s+(\S+)', dynamic):
            # Those of the system, of the graphics drivers and of the session
            if name in found or re.match(
                r'ld-linux|lib(c|m|mvec|dl|pthread|rt|resolv|util|nss_[^.]+)\.so|'
                r'lib(gio|glib|gmodule|gobject|gthread)-2\.0\.so|'
                r'lib(EGL|GL|GLX|GLdispatch|OpenGL|GLES[^.]*|glapi|gbm|drm[^.]*|vulkan|va[^.]*|wayland[^.]*'
                r'|pipewire.*|pulse.*)\.so', name):
                continue
            if name not in paths or not paths[name].exists():
                sys.exit(f'{program} needs {name}, which is not installed')
            found[name] = paths[name]
            pending.append(paths[name])
    return found.values()


def stage_steamos(results, stage):
    """`results` are those of build_server()"""
    os.umask(0o022)
    shutil.rmtree(stage, ignore_errors=True)
    install(results['server'], stage / 'bin/vibeshine', 0o755)
    install(SERVER / 'src_assets/linux/misc/vibeshine-mangohud', stage / 'bin/vibeshine-mangohud', 0o755)
    libraries = stage / 'lib'
    libraries.mkdir()
    for library in find_libraries(results['server']):
        while library.is_symlink():
            link = libraries / library.name
            library = library.parent / library.readlink()
            if not link.is_symlink():
                link.symlink_to(library.name)
        install(library, libraries / library.name)
    stage_assets(stage / 'share/vibeshine')
    source = PACKAGING / 'steamos'
    target = stage / 'share/vibeshine/steamos'
    for name in ('install-user.sh', 'uninstall-user.sh', 'check-host.sh', 'vibeshine-steamos-session'):
        install(source / name, target / name, 0o755)
    for name in ('vibeshine-steamos.service', 'README.md', 'AUDIT.md'):
        install(source / name, target / name)
    for name in ('gamescope', 'local', 'sysext'):
        install_tree(source / name, target / name)
    for name in ('LICENSE', 'NOTICE'):
        install(SERVER / name, stage / 'share/licenses/vibeshine' / name)


def stage_flatpak(results, stage):
    """`results` are those of build_server(), `stage` is /app"""
    os.umask(0o022)
    source = PACKAGING / 'flatpak'
    misc = SERVER / 'src_assets/linux/misc'
    share = stage / 'share'
    data = share / 'vibeshine'
    install(results['server'], stage / 'bin/vibeshine', 0o755)
    for program in (misc / 'vibeshine-mangohud', *(source / 'scripts').iterdir()):
        install(program, stage / 'bin' / program.name, 0o755)
    stage_assets(data)
    install(source / 'apps.json', f'{data}/')
    install(misc / '60-sunshine.rules', f'{data}/udev/rules.d/')
    install(misc / '60-sunshine.conf', f'{data}/modules-load.d/')
    install(source / f'app-{APP_ID}.service', f'{data}/systemd/user/')
    install(source / f'{APP_ID}.desktop', f'{share}/applications/')
    fill_template(PACKAGING / f'{APP_ID}.metainfo.xml',
                  results['version'] | {'PROJECT_NAME': NAME, 'PROJECT_FQDN': APP_ID},
                  share / f'metainfo/{APP_ID}.metainfo.xml')
    stage_icons(share, results['tray'])


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('results', type=Path, help='file with the output of build_server.py')
    parser.add_argument('stage', type=Path)
    parser.add_argument('--libdir', default='usr/lib', help='folder of the KWin bridge')
    parser.add_argument('--arch', action='store_true', help='check the KWin bridge after updates with pacman')
    parser.add_argument('--flatpak', action='store_true', help='for a sandboxed app')
    options = parser.parse_args()
    results = json.loads(options.results.read_text())
    if options.flatpak:
        stage_flatpak(results, options.stage)
    else:
        stage_linux(results, options.stage, options.libdir, options.arch)
