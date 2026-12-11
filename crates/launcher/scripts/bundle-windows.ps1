# Builds the launcher and the streaming helper, and packs them with their DLLs into
# target\Sloplight-windows-<arch>.zip. Run client\setup-deps.ps1 first.
param([ValidateSet("x64", "arm64")][string]$Arch = "x64")
$ErrorActionPreference = "Stop"

$Root = Resolve-Path "$PSScriptRoot\..\..\.."
$Libs = "$Root\client\libs\windows"
$Target = @{ x64 = "x86_64-pc-windows-msvc"; arm64 = "aarch64-pc-windows-msvc" }[$Arch]
$Out = "$Root\target\Sloplight-windows-$Arch"

# ffmpeg-sys-next wants include and lib next to each other
$Ffmpeg = "$Root\target\ffmpeg-$Arch"
New-Item -ItemType Directory -Force $Ffmpeg | Out-Null
if (!(Test-Path "$Ffmpeg\include")) { New-Item -ItemType Junction -Path "$Ffmpeg\include" -Target "$Libs\include\$Arch" | Out-Null }
if (!(Test-Path "$Ffmpeg\lib")) { New-Item -ItemType Junction -Path "$Ffmpeg\lib" -Target "$Libs\lib\$Arch" | Out-Null }
$env:FFMPEG_DIR = $Ffmpeg
$env:LIB = "$Libs\lib\$Arch;$env:LIB"
$env:INCLUDE = "$Libs\include\$Arch;$env:INCLUDE"

cargo build --release --target $Target -p sloplight -p stream-helper --manifest-path "$Root\Cargo.toml"
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

if (Test-Path $Out) { Remove-Item $Out -Recurse }
New-Item -ItemType Directory $Out | Out-Null
Copy-Item "$Root\target\$Target\release\sloplight.exe", "$Root\target\$Target\release\sloplight-stream.exe" $Out
foreach ($Dll in "avcodec-*", "avutil-*", "swscale-*", "dav1d", "opus", "SDL3", "SDL3_ttf") {
    Copy-Item (Get-Item "$Libs\lib\$Arch\$Dll.dll") $Out
}
$VsWhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$Crt = & $VsWhere -latest -products * -find "VC\Redist\MSVC\*\$Arch\Microsoft.VC*.CRT\vcruntime140*.dll" | Sort-Object
if (!$Crt) { throw "The Visual C++ runtime for $Arch isn't installed" }
Copy-Item $Crt $Out

Compress-Archive "$Out\*" "$Out.zip" -Force
Write-Host "Built $Out.zip"
