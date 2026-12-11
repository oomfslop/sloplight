$ErrorActionPreference = 'Stop'

$Organization = "moonlight-stream"
$PrebuiltRepo = "moonlight-qt-deps"
$TargetDir = Join-Path $PSScriptRoot "libs\windows"
$Assets = @("windows-x64.zip", "windows-ARM64.zip")
$Tag = "v19"

if (Test-Path $TargetDir) {
    Write-Host "Cleaning target directory..." -ForegroundColor Cyan
    Remove-Item -Path "$TargetDir\*" -Recurse -Force
} else {
    New-Item -ItemType Directory -Path $TargetDir | Out-Null
}

foreach ($AssetName in $Assets) {
    $Url = "https://github.com/$Organization/$PrebuiltRepo/releases/download/$Tag/$AssetName"
    $ArchivePath = Join-Path $env:TEMP $AssetName

    Write-Host "Downloading $AssetName..." -ForegroundColor Cyan
    curl.exe -s -L -f -o "$ArchivePath" "$Url"
    if ($LASTEXITCODE -ne 0) {
        exit $LASTEXITCODE
    }

    Write-Host "Extracting $AssetName..." -ForegroundColor Cyan
    Expand-Archive -Path $ArchivePath -DestinationPath $TargetDir -Force
    Remove-Item $ArchivePath
}

# The Rust streaming helper uses SDL3, whose SDL_ttf isn't in the prebuilts
$ArchivePath = Join-Path $env:TEMP "SDL3_ttf.zip"
Write-Host "Downloading SDL3_ttf..." -ForegroundColor Cyan
curl.exe -s -L -f -o "$ArchivePath" "https://github.com/libsdl-org/SDL_ttf/releases/download/release-3.2.2/SDL3_ttf-devel-3.2.2-VC.zip"
if ($LASTEXITCODE -ne 0) {
    exit $LASTEXITCODE
}
$ExtractPath = Join-Path $env:TEMP "SDL3_ttf"
Expand-Archive -Path $ArchivePath -DestinationPath $ExtractPath -Force
foreach ($Arch in @("x64", "arm64")) {
    Copy-Item "$ExtractPath\SDL3_ttf-3.2.2\lib\$Arch\*" "$TargetDir\lib\$Arch"
}
Remove-Item $ArchivePath, $ExtractPath -Recurse

Write-Host "Dependencies successfully deployed" -ForegroundColor Green