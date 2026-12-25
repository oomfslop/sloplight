# Installs an older MSI, upgrades to a new one and uninstalls it. Only for disposable machines.
param(
    [Parameter(Mandatory = $true)][string]$OldMsi,
    [Parameter(Mandatory = $true)][string]$NewMsi,
    [Parameter(Mandatory = $true)][string]$NewVersion
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$root = Join-Path $env:ProgramFiles 'Sunshine'
$config = Join-Path $root 'config'
$logs = Join-Path ([IO.Path]::GetTempPath()) "msi-upgrade-$PID"
$failures = [Collections.Generic.List[string]]::new()
New-Item -ItemType Directory $logs | Out-Null

function Assert-That([bool]$Condition, [string]$Name, $Details) {
    if ($Condition) { Write-Host "PASS  $Name"; return }
    Write-Host "FAIL  $Name"
    $Details | Select-Object -First 30 | ForEach-Object { Write-Host "      $_" }
    $failures.Add($Name)
}

function Invoke-Msi([string]$Name, [string[]]$Arguments) {
    $log = Join-Path $logs "$Name.log"
    Write-Host "`n== $Name"
    $process = Start-Process msiexec.exe -Wait -PassThru -ArgumentList ($Arguments + '/qn', '/norestart', '/l*v', "`"$log`"")
    # 3010 asks for a restart
    if ($process.ExitCode -in 0, 3010) { Write-Host "PASS  msiexec exit code $($process.ExitCode)"; return }
    Select-String -LiteralPath $log -Pattern 'Return value 3' -Context 25, 0 | Select-Object -First 2 | Out-Host
    Get-Content -LiteralPath $log -Tail 40 | Out-Host
    throw "$Name failed: msiexec exit code $($process.ExitCode)"
}

function Get-InstalledPrograms {
    Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*',
        'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*' |
        Where-Object { $_.PSObject.Properties['DisplayName'] -and $_.DisplayName -match '^(Vibeshine|Sunshine)' }
}

function Get-FileHashes([string]$Directory) {
    $hashes = @{}
    # The running server has its log open
    Get-ChildItem -LiteralPath $Directory -Recurse -File | Where-Object FullName -NotLike "$Directory\config\*" | ForEach-Object {
        $hashes[[IO.Path]::GetRelativePath($Directory, $_.FullName)] = (Get-FileHash -LiteralPath $_.FullName).Hash
    }
    $hashes
}

function Test-Installation([string]$Msi, [string]$Name) {
    $programs = @(Get-InstalledPrograms)
    $visible = @($programs | Where-Object { -not $_.PSObject.Properties['SystemComponent'] })
    $products = @($programs | Where-Object { $_.PSObject.Properties['SystemComponent'] })
    $found = $programs | ForEach-Object { "$($_.PSChildName) $($_.DisplayName) $($_.DisplayVersion)" }
    Assert-That ($visible.Count -eq 1) 'one entry in the installed programs' $found
    Assert-That ($products.Count -eq 1) 'one Windows Installer product' $found
    Write-Host "      $($visible.DisplayVersion -join ', ') $($products.PSChildName -join ', ')"

    $unpacked = Join-Path $logs "$Name-files"
    Invoke-Msi "unpack-$Name" '/a', "`"$Msi`"", "TARGETDIR=`"$unpacked`""
    $package = (Get-ChildItem -LiteralPath $unpacked -Recurse -Filter sunshine.exe | Select-Object -First 1).DirectoryName
    $expected = Get-FileHashes $package
    $actual = Get-FileHashes $root
    $wrong = @($expected.Keys | Sort-Object | Where-Object { $actual[$_] -ne $expected[$_] } | ForEach-Object {
        $state = if ($actual.ContainsKey($_)) { 'is another version' } else { 'is missing' }
        "$_ $state, packaged version $((Get-Item -LiteralPath (Join-Path $package $_)).VersionInfo.FileVersion)"
    })
    Assert-That ($wrong.Count -eq 0) "all $($expected.Count) files are those of the package" $wrong
    $extra = @($actual.Keys | Where-Object { -not $expected.ContainsKey($_) })
    Assert-That ($extra.Count -eq 0) 'no other files outside of config' $extra
    Write-Host "      sunshine.exe $((Get-Item (Join-Path $root 'sunshine.exe') -ErrorAction Ignore).VersionInfo.FileVersion)"

    $service = Get-CimInstance Win32_Service -Filter "Name='SunshineService'"
    Assert-That ($service.StartMode -eq 'Auto' -and $service.State -eq 'Running') 'the service is running' ($service | Out-String)
    Assert-That ($service.PathName -like "*$root\tools\sunshinesvc.exe*") 'the service program is the installed one' $service.PathName
    $products.PSChildName
}

if (@(Get-InstalledPrograms).Count -or (Test-Path -LiteralPath $root)) { throw 'The server is already installed here' }
$OldMsi = (Resolve-Path -LiteralPath $OldMsi).ProviderPath
$NewMsi = (Resolve-Path -LiteralPath $NewMsi).ProviderPath

Invoke-Msi 'install-old' '/i', "`"$OldMsi`"", 'INSTALL_DISPLAY_DRIVERS=0', 'INSTALL_VIRTUAL_GAMEPAD_DRIVER=0'
$oldProduct = Test-Installation $OldMsi 'old'

Stop-Service SunshineService
Set-Content -LiteralPath (Join-Path $config 'sunshine.conf') 'sunshine_name = upgrade-test'
New-Item -ItemType Directory (Join-Path $config 'covers') -Force | Out-Null
Set-Content -LiteralPath (Join-Path $config 'covers\upgrade-test.txt') 'kept'
$configFiles = @(Get-ChildItem -LiteralPath $config -Recurse -File | ForEach-Object FullName)
Start-Service SunshineService

Invoke-Msi 'upgrade' '/i', "`"$NewMsi`""
$newProduct = Test-Installation $NewMsi 'new'
Assert-That ($newProduct -ne $oldProduct) 'the product is the new one' "$oldProduct, $newProduct"
$entry = Get-InstalledPrograms | Where-Object PSChildName -eq 'Vibeshine'
Assert-That ($entry.DisplayVersion -eq $NewVersion) "the version is $NewVersion" $entry.DisplayVersion
$name = Select-String -LiteralPath (Join-Path $config 'sunshine.conf') -SimpleMatch 'sunshine_name = upgrade-test' -Quiet
Assert-That $name 'sunshine.conf is kept' (Get-Content (Join-Path $config 'sunshine.conf') -ErrorAction Ignore)
$lost = @($configFiles | Where-Object { -not (Test-Path -LiteralPath $_) })
Assert-That ($lost.Count -eq 0) "the $($configFiles.Count) files of config are kept" $lost
$choices = Get-ItemProperty 'HKLM:\SOFTWARE\Nonary\Vibeshine\Installer\DriverSelections'
Assert-That ($choices.DisplayEnabled -eq '0' -and $choices.GamepadEnabled -eq '0') 'the driver choices are kept' ($choices | Out-String)

Write-Host "`n== uninstall with $($entry.QuietUninstallString)"
$uninstaller = Start-Process (Join-Path $root 'uninstall.exe') '/quiet' -Wait -PassThru
Assert-That ($uninstaller.ExitCode -in 0, 3010) "uninstall.exe exit code $($uninstaller.ExitCode)"
$programs = @(Get-InstalledPrograms)
Assert-That ($programs.Count -eq 0) 'no entries in the installed programs' ($programs | ForEach-Object PSChildName)
Assert-That (-not (Get-Service SunshineService -ErrorAction Ignore)) 'no service'
$left = @(Get-ChildItem -LiteralPath $root -Recurse -File -ErrorAction Ignore | ForEach-Object FullName |
    Where-Object { -not $_.StartsWith("$config\") })
Assert-That ($left.Count -eq 0) 'no files outside of config' $left
Assert-That (Test-Path -LiteralPath (Join-Path $config 'sunshine.conf')) 'config is kept'
$path = [Environment]::GetEnvironmentVariable('PATH', 'Machine') -split ';'
Assert-That (-not ($path -like "$root*")) 'not in PATH' $path
$rules = @(Get-NetFirewallRule -DisplayName 'Vibeshine*' -ErrorAction Ignore)
Assert-That ($rules.Count -eq 0) 'no firewall rules' $rules.DisplayName
$shortcuts = Join-Path $env:ProgramData 'Microsoft\Windows\Start Menu\Programs\Vibeshine'
Assert-That (-not (Test-Path -LiteralPath $shortcuts)) 'no Start menu shortcuts'

if ($failures.Count) {
    $upgradeLog = Join-Path $logs 'upgrade.log'
    Write-Host "`n== files that Windows Installer left out"
    Select-String -LiteralPath $upgradeLog -Pattern 'Disallowing installation|Won''t Overwrite|Error \d{4}' |
        Select-Object -First 40 | ForEach-Object { Write-Host $_.Line }
    throw "$($failures.Count) checks failed: $($failures -join '; ')"
}
Write-Host "`nAll checks passed"
