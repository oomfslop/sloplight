# Vibeshine Flatpak

Vibeshine is a self-hosted game-stream host for Moonlight. This directory contains the Flatpak
manifest and support files for the `io.github.Nonary.vibeshine` application ID.

Flatpak builds do not support direct KMS capture or the managed HDR virtual-display driver. Prefer
the native Arch/CachyOS package when those features are required.

## Build

Needs `flatpak-builder` and about 10 GB of disk space. Submodules must be checked out.

```bash
flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
python3 scripts/package_flatpak.py
flatpak install --user --reinstall build/cpack_artifacts/Vibeshine.flatpak
flatpak run --command=additional-install.sh io.github.Nonary.vibeshine
```

The last command installs the user service, udev rules and kernel module configuration on the host.

Project documentation, releases, and issue tracking are available at
[Nonary/vibeshine](https://github.com/Nonary/vibeshine).
