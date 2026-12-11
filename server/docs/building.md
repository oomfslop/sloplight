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

#### FreeBSD
> [!CAUTION]
> Sunshine support for FreeBSD is experimental and may be incomplete or not work as expected

##### Install dependencies
```sh
pkg install -y \
  audio/opus \
  audio/pulseaudio \
  devel/cmake \
  devel/evdev-proto \
  devel/git \
  devel/libayatana-appindicator \
  devel/libevdev \
  devel/libnotify \
  devel/ninja \
  devel/pkgconf \
  ftp/curl \
  graphics/libdrm \
  graphics/wayland \
  multimedia/libva \
  net/miniupnpc \
  ports-mgmt/pkg \
  security/openssl \
  shells/bash \
  x11/libX11 \
  x11/libxcb \
  x11/libXfixes \
  x11/libXrandr \
  x11/libXtst
```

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
You can either use [Homebrew](https://brew.sh) or [MacPorts](https://www.macports.org) to install dependencies.

##### Homebrew
```bash
dependencies=(
  "boost"  # Optional
  "cmake"
  "doxygen"  # Optional, for docs
  "graphviz"  # Optional, for docs
  "icu4c"  # Optional, if boost is not installed
  "miniupnpc"
  "ninja"
  "openssl@3"
  "opus"
  "pkg-config"
)
brew install "${dependencies[@]}"
```

If there are issues with an SSL header that is not found:

@tabs{
  @tab{ Intel | ```bash
    ln -s /usr/local/opt/openssl/include/openssl /usr/local/include/openssl
    ```}
  @tab{ Apple Silicon | ```bash
    ln -s /opt/homebrew/opt/openssl/include/openssl /opt/homebrew/include/openssl
    ```
  }
}

##### MacPorts
```bash
dependencies=(
  "cmake"
  "curl"
  "doxygen"  # Optional, for docs
  "graphviz"  # Optional, for docs
  "libopus"
  "miniupnpc"
  "ninja"
  "pkgconfig"
)
sudo port install "${dependencies[@]}"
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
  "mingw-w64-${TOOLCHAIN}-boost"  # Optional
  "mingw-w64-${TOOLCHAIN}-cmake"
  "mingw-w64-${TOOLCHAIN}-cppwinrt"
  "mingw-w64-${TOOLCHAIN}-curl-winssl"
  "mingw-w64-${TOOLCHAIN}-doxygen"  # Optional, for docs... better to install official Doxygen
  "mingw-w64-${TOOLCHAIN}-graphviz"  # Optional, for docs
  "mingw-w64-${TOOLCHAIN}-libjpeg-turbo"
  "mingw-w64-${TOOLCHAIN}-libpng"
  "mingw-w64-${TOOLCHAIN}-libwebp"
  "mingw-w64-${TOOLCHAIN}-miniupnpc"
  "mingw-w64-${TOOLCHAIN}-onevpl"
  "mingw-w64-${TOOLCHAIN}-openssl"
  "mingw-w64-${TOOLCHAIN}-opus"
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

Install [Rust](https://rustup.rs) and the target the host links with, `aarch64-pc-windows-gnullvm` on ARM64:
```bash
rustup target add x86_64-pc-windows-gnu
```

Creating a WiX installer requires the [.NET SDK](https://dotnet.microsoft.com/download).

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
  @tab{FreeBSD | @tabs{
    @tab{pkg | ```bash
      cpack -G FREEBSD --config ./build/CPackConfig.cmake
      ```}
  }}
  @tab{Linux | @tabs{
    @tab{deb | ```bash
      cpack -G DEB --config ./build/CPackConfig.cmake
      ```}
    @tab{rpm | ```bash
      cpack -G RPM --config ./build/CPackConfig.cmake
      ```}
  }}
  @tab{macOS | @tabs{
    @tab{DragNDrop | ```bash
      cpack -G DragNDrop --config ./build/CPackConfig.cmake
      ```}
  }}
  @tab{Windows | @tabs{
    @tab{Installer | ```bash
      cpack -G WIX --config ./build/CPackConfig.cmake
      # note: MSI packaging requires WiX Toolset v3 to be installed (e.g. `choco install wixtoolset`)
      ```}
    @tab{WiX Installer | ```bash
      cpack -G WIX --config ./build/CPackConfig.cmake
      ```}
    @tab{Portable | ```bash
      cmake --build build --target package_portable --parallel 2
      ```}
  }}
}

### Windows portable package

The opt-in `package_portable` target builds the runtime and creates
`Vibeshine-Windows-<architecture>-<version>-portable.zip` in `build/cpack_artifacts`.
Configure with an explicit `BUILD_VERSION` and `SUNSHINE_ASSETS_DIR=assets`.
The default Windows package target still creates the WiX installer.

The ZIP stage rejects existing user configuration, missing runtime/UI files,
unbundled PE imports and debug compiler runtimes. The native host, listed runtime
helpers, explicitly loaded libraries and resolved DLL imports must pass basic
PE header checks, match the configured x86, AMD64 or ARM64 target, and have a
complete section table with every nonempty raw section after that table and
within the file. Zero-filled sections and trailing data are allowed. This is
not complete Windows loader or ABI validation, and does not cover managed
plugins or optional driver installer payloads. The installed
product's `uninstall.exe` is excluded; remove a portable copy by deleting its
folder after stopping the host. Release compiler DLLs must come
from redistributable payloads; Visual Studio release CRT directories and the
MinGW compiler directory are searched automatically. Additional directories can
be supplied as a CMake list with `SUNSHINE_PORTABLE_REDISTRIBUTABLE_DIRS`.
A developer's System32 CRT is not a redistributable source.

Extract the complete ZIP to a private folder writable by the Windows user, then
run `start-portable.cmd`. The launcher starts the host as the current user with
physical-display defaults and configuration, pairing keys and logs in `config`.
The packaged `README-portable.txt` describes setup and upgrade steps. Firewall
policy must already permit Moonlight; the launcher changes no firewall rules.
Virtual display, virtual controller and virtual audio features require separately
installed drivers. Elevated applications and secure desktops cannot be controlled
by this ordinary-user path.

Existing non-PR Windows CI builds with a nonempty nonzero release/nightly version
also build this target and recheck the extracted ZIP with the configured packaging
hook. The separate `ci-portable-Windows` CI artifact is unsigned, is not included
in the MSI/Setup or nightly public assets, and does not establish native runtime
acceptance. Ordinary branch pushes retain their existing package-build skip;
PR builds explicitly skip this check, including callers with a nonzero fallback
version. The next qualifying scheduled/tag build must succeed before a complete product ZIP can be claimed as CI validated.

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
