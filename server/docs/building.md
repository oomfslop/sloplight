# Building
Sunshine binaries are built using [CMake](https://cmake.org) and requires `cmake` > 3.25.
The browser interface is built with Node.js and npm. CMake's `web_ui` target
installs the locked dependencies with lifecycle scripts disabled, generates the
design tokens, type-checks the Vue source, writes the production bundle to
`<build-dir>/web_ui` and embeds it into the `sunshine` executable, so the
interface always matches the server binary. npm is required to configure the
project.

For frontend-only development, run `npm ci --ignore-scripts` and `npm run dev`
from `src_assets/common/assets/web`. Use `npm run build` for a production bundle.

## Building Locally

### Compiler
It is recommended to use one of the following compilers:

| Compiler    | Version |
|:------------|:--------|
| GCC         | 14+     |
| Clang       | 17+     |
| Apple Clang | 15+     |

### Linux release CUDA compatibility

Linux release packages pin CUDA Toolkit **12.9.1** (runfile build **575.57.08**)
to retain Maxwell, Pascal (including GTX 1070), and Volta GPU targets. CUDA 13
cannot compile those targets. Use GCC 14 as the CUDA host compiler; older
supported builders may use GCC 13. The runfile installs only the toolkit,
not a GPU driver.

The shared Linux build script uses the pinned runfile in `build/cuda` by
default, ignoring a newer system toolkit. It rejects an incompatible cached
toolkit. Arch's PKGBUILD downloads architecture-specific, SHA-256-verified
runfiles into its source directory and explicitly selects GCC 14. Arch CI
installs the signed, versioned GCC 14 packages from the Arch Linux Archive,
because rolling Arch repositories no longer provide them. Manual Arch package
builds also need the `gcc14` build dependency installed.

Release packaging enables `SUNSHINE_REQUIRE_CUDA_PASCAL=ON`, which requires
CUDA 12.9 and the `sm_61` target. Flatpak retains its existing 12.9.1 pin.
When changing toolchain versions, run
`python3 tests/unit/test_cuda_release_policy.py` and build the affected
packages locally before publishing. Developer builds can leave that option
off to use newer CUDA toolkits with a reduced set of GPU targets.

### Dependencies

Install [Rust](https://rustup.rs) and the packages for your platform.

#### Linux
Dependencies vary depending on the distribution. You can reference our
[linux_build.sh](https://github.com/LizardByte/Sunshine/blob/master/scripts/linux_build.sh) script for a list of
dependencies we use in Debian-based, Fedora-based and Arch-based distributions. Please submit a PR if you would like to extend the
script to support other distributions.

##### KMS Capture
Do **not** add file capabilities to the `vibeshine` binary. On Linux the public `/usr/bin/vibeshine`
must stay unprivileged; KMS capture runs inside the private `/usr/libexec/vibeshine/vibeshine-host`,
which the package installs with exactly `cap_sys_admin,cap_sys_nice=p`, and the package hook
verifies that the public binary has no capabilities. Install through the Arch package (or follow the
staged-install recipe in `AGENTS.md`) rather than running a capability-patched build directly.

##### CUDA Toolkit
CUDA-enabled builds require CUDA Toolkit **12.0 or newer**. The native
[local build/deploy script](linux/local-development.md#build-settings) uses an
installed toolkit and compiler; it does not pin CUDA 13 or GCC 15. Choose a
host compiler supported by that toolkit and a C++ compiler/standard library
that meets the project's C++23 requirements.

The selected toolkit determines which GPU generations can be targeted. Release
packages deliberately use **CUDA 12.9.1 with GCC 14**, as described above, to
cover both older and newer GPUs. This release pin is not the minimum for local
builds. CUDA 13 removes compilation support for Maxwell, Pascal, and Volta;
upgrading the toolkit can therefore reduce GPU compatibility. See NVIDIA's
[CUDA 13 release notes](https://docs.nvidia.com/cuda/archive/13.0.0/cuda-toolkit-release-notes/index.html)
and [CUDA compatibility guide](https://docs.nvidia.com/deploy/cuda-compatibility/index.html).

The native Arch/CachyOS release package uses a private build-time toolkit and
does not require users to install the CUDA toolkit to run Vibeshine.

> [!NOTE]
> To install older versions, select the appropriate run file based on your desired CUDA version and architecture
> according to [CUDA Toolkit Archive](https://developer.nvidia.com/cuda-toolkit-archive)

#### macOS
Use [Homebrew](https://brew.sh) to install dependencies.

```bash
dependencies=(
  "cmake"
  "ninja"
  "node"
  "opus"
  "pkg-config"
  "rust"
)
brew install "${dependencies[@]}"
```

#### Windows

> [!WARNING]
> Cross-compilation is not supported on Windows. You must build on the target architecture.

First, you need to install [MSYS2](https://www.msys2.org).

For AMD64 startup "MSYS2 UCRT64" (or for ARM64 startup "MSYS2 CLANGARM64") then execute the following commands.

##### Update all packages
```bash
pacman -Syu
```

##### Set toolchain variable
For UCRT64:
```bash
export TOOLCHAIN="ucrt-x86_64"
```

For CLANGARM64:
```bash
export TOOLCHAIN="clang-aarch64"
```

##### Install dependencies
```bash
dependencies=(
  "git"
  "mingw-w64-${TOOLCHAIN}-cmake"
  "mingw-w64-${TOOLCHAIN}-onevpl"
  "mingw-w64-${TOOLCHAIN}-opus"
  "mingw-w64-${TOOLCHAIN}-python"
  "mingw-w64-${TOOLCHAIN}-toolchain"
)
if [[ "${MSYSTEM}" == "UCRT64" ]]; then
  dependencies+=(
    "mingw-w64-${TOOLCHAIN}-MinHook"
    "mingw-w64-${TOOLCHAIN}-nsis"
  )
fi
pacman -S "${dependencies[@]}"
```

Add the Rust target the host links with, `aarch64-pc-windows-gnullvm` on ARM64:
```bash
rustup target add x86_64-pc-windows-gnu
```

Creating an MSI requires WiX Toolset v3.14 (e.g. `choco install wixtoolset`).

### Clone
Ensure [git](https://git-scm.com) is installed on your system, then clone the repository using the following command:

```bash
git clone https://github.com/lizardbyte/sunshine.git --recurse-submodules
cd sunshine
mkdir build
```

### Build

```bash
cmake -B build -G Ninja -S .
ninja -C build
```

> [!TIP]
> Available build options can be found in
> [options.cmake](https://github.com/LizardByte/Sunshine/blob/master/cmake/prep/options.cmake).

### Package

@tabs{
  @tab{Linux | @tabs{
    @tab{deb | ```bash
      # builds the server too, into build/cpack_artifacts/Vibeshine.deb
      BUILD_VERSION=2.0.0 CC=gcc-14 CXX=g++-14 python3 scripts/package_linux.py
      ```}
    @tab{rpm | ```bash
      cpack -G RPM --config ./build/CPackConfig.cmake
      ```}
  }}
  @tab{macOS | @tabs{
    @tab{dmg | ```bash
      # builds the server too
      python3 -m venv build/venv
      build/venv/bin/pip install dmgbuild
      build/venv/bin/python scripts/package_macos.py
      ```}
  }}
  @tab{Windows | @tabs{
    @tab{MSI | ```bash
      BUILD_VERSION=2.0.0 python3 scripts/package_msi.py
      ```}
    @tab{Portable | ```bash
      BUILD_VERSION=2.0.0 python3 scripts/package_portable.py
      ```}
  }}
}

### Windows MSI

`scripts/package_msi.py` builds the server and creates `build/cpack_artifacts/Vibeshine.msi`.
Set `BUILD_VERSION`, and run it in the MSYS2 shell. `--wix` is the folder with the WiX programs,
if they are in another place. `--installer` also creates the setup program around the MSI, and
`--gamepad-driver` adds the virtual gamepad driver.

### Windows portable package

`scripts/package_portable.py` builds the server and creates
`Vibeshine-Windows-<architecture>-<version>-portable.zip` in `build/packages`.
Set `BUILD_VERSION`, and run it in the MSYS2 shell.

It fails if a program needs a DLL that is neither in the ZIP nor in Windows, or is
a debug build. Compiler runtimes come from the redistributables of Visual Studio or
the MinGW folder, never from System32.

Extract the complete ZIP to a private folder writable by the Windows user, then
run `start-portable.cmd`. The launcher starts the host as the current user with
physical-display defaults and configuration, pairing keys and logs in `config`.
The packaged `README-portable.txt` describes setup and upgrade steps. Firewall
policy must already permit Moonlight; the launcher changes no firewall rules.
Virtual display, virtual controller and virtual audio features require separately
installed drivers. Elevated applications and secure desktops cannot be controlled
by this ordinary-user path.

Creating an archive is a packaging check. Before publishing it, build and extract
the actual Windows runtime on a clean standard-user account without optional
drivers, pair a normal Moonlight client and verify physical-desktop video, audio,
keyboard/mouse, reconnect and clean exit. Check that no elevation prompt or
machine setup occurs and that a second launch preserves pairing/configuration.

### Remote Build
It may be beneficial to build remotely in some cases. This will enable easier building on different operating systems.

1. Fork the project
2. Activate workflows
3. Trigger the *CI* workflow manually
4. Download the artifacts/binaries from the workflow run summary

<div class="section_buttons">

| Previous                              |                            Next |
|:--------------------------------------|--------------------------------:|
| [Troubleshooting](troubleshooting.md) | [Contributing](contributing.md) |

</div>

<details style="display: none;">
  <summary></summary>
  [TOC]
</details>
