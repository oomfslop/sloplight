$ErrorActionPreference = 'Stop'

$repositoryRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../../../..'))
$installScript = Join-Path $repositoryRoot 'src_assets/windows/drivers/vhf-gamepad/install.ps1'
$expectedSignPathFoundationSignerSubject = 'CN=SignPath Foundation, O=SignPath Foundation, L=Lewes, S=Delaware, C=US'
$tokens = $null
$parseErrors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile(
    $installScript,
    [ref] $tokens,
    [ref] $parseErrors)
if ($parseErrors.Count -ne 0) {
    throw "install.ps1 has parse errors: $($parseErrors.Message -join '; ')"
}

$installFileText = Get-Content -LiteralPath $installScript -Raw
$expectedSubjectAssignment = "`$expectedSignPathFoundationSignerSubject = '$expectedSignPathFoundationSignerSubject'"
if ($installFileText.IndexOf($expectedSubjectAssignment, [System.StringComparison]::Ordinal) -lt 0) {
    throw 'install.ps1 does not pin the expected SignPath Foundation signer subject.'
}

$wanted = @(
    'Get-Thumbprint',
    'Get-ValidatedSharedPublisherCertificate',
    'Ensure-ProductionPublisherTrusted'
)
$definitions = @($ast.FindAll({
    param($node)
    $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and
        $wanted -contains $node.Name
}, $true))
if ($definitions.Count -ne $wanted.Count) {
    throw "Expected $($wanted.Count) testable trust functions, found $($definitions.Count)."
}
foreach ($definition in $definitions) {
    . ([scriptblock]::Create($definition.Extent.Text))
}

function New-TestSignature {
    param(
        [Parameter(Mandatory = $true)][string] $Thumbprint,
        [string] $Subject = $expectedSignPathFoundationSignerSubject,
        [System.Management.Automation.SignatureStatus] $Status = [System.Management.Automation.SignatureStatus]::Valid
    )
    return [PSCustomObject]@{
        Status = $Status
        SignerCertificate = [PSCustomObject]@{
            Thumbprint = $Thumbprint
            Subject = $Subject
        }
    }
}

$expected = New-TestSignature -Thumbprint '00112233445566778899AABBCCDDEEFF00112233'
$matching = New-TestSignature -Thumbprint '00 11 22 33 44 55 66 77 88 99 aa bb cc dd ee ff 00 11 22 33'
$selected = Get-ValidatedSharedPublisherCertificate `
    -CatalogSignature $expected `
    -ToolSignature $matching `
    -ExpectedSubject $expectedSignPathFoundationSignerSubject
if ((Get-Thumbprint -Certificate $selected) -ne '00112233445566778899AABBCCDDEEFF00112233') {
    throw 'Shared signer selection did not return the exact validated catalog signer.'
}

$mismatchRejected = $false
try {
    Get-ValidatedSharedPublisherCertificate `
        -CatalogSignature $expected `
        -ToolSignature (New-TestSignature -Thumbprint 'FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF') `
        -ExpectedSubject $expectedSignPathFoundationSignerSubject | Out-Null
} catch {
    $mismatchRejected = $true
}
if (-not $mismatchRejected) {
    throw 'Different catalog/setup signers were accepted.'
}

$unexpectedSubjectRejected = $false
try {
    Get-ValidatedSharedPublisherCertificate `
        -CatalogSignature $expected `
        -ToolSignature (New-TestSignature `
            -Thumbprint $expected.SignerCertificate.Thumbprint `
            -Subject 'CN=Unexpected Publisher, O=Unexpected Publisher, C=US') `
        -ExpectedSubject $expectedSignPathFoundationSignerSubject | Out-Null
} catch {
    $unexpectedSubjectRejected = $true
}
if (-not $unexpectedSubjectRejected) {
    throw 'An unexpected setup signer identity was accepted for publisher trust.'
}

$invalidRejected = $false
try {
    Get-ValidatedSharedPublisherCertificate `
        -CatalogSignature $expected `
        -ToolSignature (New-TestSignature -Thumbprint $expected.SignerCertificate.Thumbprint -Status HashMismatch) `
        -ExpectedSubject $expectedSignPathFoundationSignerSubject | Out-Null
} catch {
    $invalidRejected = $true
}
if (-not $invalidRejected) {
    throw 'A non-valid setup signature was accepted for publisher trust.'
}

# Exercise the store-mutating boundary with an unexpected identity. It must
# reject before constructing or opening LocalMachine\TrustedPublisher.
$unexpectedStoreSignerRejected = $false
try {
    Ensure-ProductionPublisherTrusted `
        -PublisherCertificate ([PSCustomObject]@{
            Thumbprint = $expected.SignerCertificate.Thumbprint
            Subject = 'CN=Unexpected Publisher, O=Unexpected Publisher, C=US'
        }) `
        -ExpectedSubject $expectedSignPathFoundationSignerSubject
} catch {
    $unexpectedStoreSignerRejected = $true
}
if (-not $unexpectedStoreSignerRejected) {
    throw 'The publisher store boundary accepted an unexpected signer identity.'
}

$trustFunction = @($definitions | Where-Object Name -eq 'Ensure-ProductionPublisherTrusted')
if ($trustFunction.Count -ne 1) {
    throw 'Ensure-ProductionPublisherTrusted was not found exactly once.'
}
$trustText = $trustFunction[0].Extent.Text
foreach ($requiredTrustOperation in @(
    "X509Store]::new('TrustedPublisher', 'LocalMachine')",
    '$store.Add($PublisherCertificate)',
    '[System.Security.Cryptography.X509Certificates.OpenFlags]::ReadOnly',
    'Failed to establish publisher trust'
)) {
    if ($trustText.IndexOf($requiredTrustOperation, [System.StringComparison]::Ordinal) -lt 0) {
        throw "Publisher trust function lacks required operation: $requiredTrustOperation"
    }
}
$subjectGuardOffset = $trustText.IndexOf('[string]::Equals', [System.StringComparison]::Ordinal)
$storeConstructionOffset = $trustText.IndexOf("X509Store]::new('TrustedPublisher', 'LocalMachine')", [System.StringComparison]::Ordinal)
if ($subjectGuardOffset -lt 0 -or $storeConstructionOffset -lt 0 -or $subjectGuardOffset -ge $storeConstructionOffset) {
    throw 'Unexpected publisher identity is not rejected before the machine certificate store is accessed.'
}

$installFunction = @($ast.FindAll({
    param($node)
    $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and
        $node.Name -eq 'Install-DriverPackage'
}, $true))
if ($installFunction.Count -ne 1) {
    throw 'Install-DriverPackage was not found exactly once.'
}
$installText = $installFunction[0].Extent.Text
$trustOffset = $installText.IndexOf('Ensure-ProductionPublisherTrusted', [System.StringComparison]::Ordinal)
$pnpOffset = $installText.IndexOf("Invoke-PnpUtil -Arguments @('/add-driver'", [System.StringComparison]::Ordinal)
if ($trustOffset -lt 0 -or $pnpOffset -lt 0 -or $trustOffset -ge $pnpOffset) {
    throw 'Production publisher trust is not established before PnPUtil driver staging.'
}

if (Test-Path -LiteralPath (Join-Path $repositoryRoot 'src_assets/windows/drivers/vhf-gamepad/tests/test_publisher_trust.ps1')) {
    throw 'The publisher trust policy test remains under the volatile installed payload root.'
}

Write-Host 'VHF publisher trust policy checks passed.'
