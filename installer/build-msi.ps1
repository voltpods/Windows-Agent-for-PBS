<#
.SYNOPSIS
    Build the PBS Agent MSI installer, from source to dist\PBS-Agent-<version>-x64.msi.

.DESCRIPTION
    Safe to run as often as you like. Every run:
      1. checks the toolchain (cargo, dotnet) and restores the pinned WiX version
         (.config\dotnet-tools.json) and its extensions
      2. reads the version from Cargo.toml ([workspace.package] version)
      3. runs the tests and builds the release executables
      4. generates the icon and the license page
      5. optionally code-signs the executables and the MSI
      6. builds and validates the MSI, then writes a SHA-256 checksum next to it

    The MSI upgrades in place even at the same version, so after any code change
    just run this again and install the new MSI over the old one.

.PARAMETER SkipTests
    Don't run `cargo test` first.

.PARAMETER Version
    Override the version (default: Cargo.toml). Format: major.minor.patch.

.PARAMETER CertThumbprint
    SHA-1 thumbprint of a code-signing certificate in the certificate store.
    If given, the executables and the MSI are signed and timestamped.

.PARAMETER TimestampUrl
    RFC 3161 timestamp server used when signing.

.EXAMPLE
    .\installer\build-msi.ps1

.EXAMPLE
    .\installer\build-msi.ps1 -SkipTests -CertThumbprint 0123456789ABCDEF0123456789ABCDEF01234567
#>
[CmdletBinding()]
param(
    [switch]$SkipTests,
    [string]$Version,
    [string]$CertThumbprint,
    [string]$TimestampUrl = 'http://timestamp.digicert.com'
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Root       = Split-Path -Parent $PSScriptRoot
$Wxs        = Join-Path $PSScriptRoot 'Product.wxs'
$BinDir     = Join-Path $Root 'target\release'
$WorkDir    = Join-Path $Root 'target\installer'
$DistDir    = Join-Path $Root 'dist'
$WixVersion = '5.0.2'   # keep in sync with .config\dotnet-tools.json

function Step($msg) { Write-Host "`n==> $msg" -ForegroundColor Cyan }

function Invoke-Checked {
    param([string]$Exe, [string[]]$Arguments)
    # Judge native tools by their exit code only. Windows PowerShell 5.1 turns
    # stderr lines (cargo's "Compiling ...") into error records when output is
    # redirected, which would abort the script under ErrorActionPreference=Stop.
    $saved = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & $Exe @Arguments 2>&1 | ForEach-Object { "$_" }
    } finally {
        $ErrorActionPreference = $saved
    }
    if ($LASTEXITCODE -ne 0) { throw "'$Exe $($Arguments -join ' ')' failed with exit code $LASTEXITCODE" }
}

Push-Location $Root
try {
    # ------------------------------------------------------------ toolchain
    Step 'Checking toolchain'
    $cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
    if ((Test-Path $cargoBin) -and ($env:Path -notlike "*$cargoBin*")) { $env:Path = "$cargoBin;$env:Path" }
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        throw 'cargo not found. Install Rust: winget install Rustlang.Rustup'
    }
    if (-not (Get-Command dotnet -ErrorAction SilentlyContinue)) {
        throw 'dotnet not found. Install the .NET SDK: winget install Microsoft.DotNet.SDK.8'
    }
    $sdks = & dotnet --list-sdks
    if (-not $sdks) { throw 'No .NET SDK installed (only the runtime). Install: winget install Microsoft.DotNet.SDK.8' }

    Invoke-Checked dotnet @('tool', 'restore')
    $wixActual = (& dotnet tool run wix -- --version).Trim()
    Write-Host "WiX $wixActual"
    if ($wixActual -notlike "$WixVersion*") { throw "Expected WiX $WixVersion but found $wixActual - check .config\dotnet-tools.json" }
    # Extensions are cached in .wix\ (git-ignored). Adding them again is a no-op.
    Invoke-Checked dotnet @('tool', 'run', 'wix', '--', 'extension', 'add',
        "WixToolset.Util.wixext/$WixVersion", "WixToolset.UI.wixext/$WixVersion")

    # ------------------------------------------------------------ version
    if (-not $Version) {
        # stdout only: cargo may print warnings on stderr.
        $meta = & cargo metadata --no-deps --format-version 1 2>$null | ConvertFrom-Json
        $Version = ($meta.packages | Where-Object { $_.name -eq 'pbs-agent-service' }).version
    }
    $Version = ($Version -split '[-+]')[0]   # MSI versions are numeric only
    if ($Version -notmatch '^\d{1,3}\.\d{1,3}\.\d{1,5}$') { throw "Invalid MSI version '$Version' (expected major.minor.patch)" }
    Write-Host "Version $Version"

    # ------------------------------------------------------------ build
    if (-not $SkipTests) {
        Step 'Running tests'
        Invoke-Checked cargo @('test', '--workspace', '--quiet')
    }
    Step 'Building release executables'
    Invoke-Checked cargo @('build', '--release', '--workspace')
    foreach ($exe in 'pbs-agent-service.exe', 'pbs-agent-tray.exe') {
        if (-not (Test-Path (Join-Path $BinDir $exe))) { throw "$exe was not built" }
    }

    # ------------------------------------------------------------ generated inputs
    Step 'Generating icon and license page'
    New-Item -ItemType Directory -Force -Path $WorkDir, $DistDir | Out-Null
    $IconFile = Join-Path $WorkDir 'pbs-agent.ico'
    Invoke-Checked (Join-Path $BinDir 'pbs-agent-service.exe') @('write-icon', $IconFile)

    # Plain-text LICENSE -> minimal RTF for the license dialog.
    $LicenseRtf = Join-Path $WorkDir 'license.rtf'
    $text = Get-Content -Raw -Path (Join-Path $Root 'LICENSE')
    $escaped = $text.Replace('\', '\\').Replace('{', '\{').Replace('}', '\}')
    $escaped = [regex]::Replace($escaped, '[^\x00-\x7F]', { param($m) '\u{0}?' -f [int][char]$m.Value })
    $escaped = $escaped -replace "`r?`n", "\par`r`n"
    $rtf = "{\rtf1\ansi\deff0{\fonttbl{\f0\fmodern Consolas;}}\f0\fs16`r`n" +
           "PBS Agent is free software licensed under the GNU AGPL v3 or later. It includes code from Proxmox Backup Server and pxar (Proxmox Server Solutions GmbH, AGPL-3.0).\par\par`r`n" +
           $escaped + '}'
    [IO.File]::WriteAllText($LicenseRtf, $rtf, [Text.Encoding]::ASCII)

    # ------------------------------------------------------------ signing helper
    $signtool = $null
    if ($CertThumbprint) {
        $signtool = Get-Command signtool -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source
        if (-not $signtool) {
            $signtool = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\signtool.exe" -ErrorAction SilentlyContinue |
                Sort-Object FullName -Descending | Select-Object -First 1 -ExpandProperty FullName
        }
        if (-not $signtool) { throw 'signtool.exe not found (install the Windows SDK)' }
    }
    function Sign-File($path) {
        if (-not $signtool) { return }
        Write-Host "Signing $(Split-Path -Leaf $path)"
        Invoke-Checked $signtool @('sign', '/sha1', $CertThumbprint, '/fd', 'SHA256', '/tr', $TimestampUrl, '/td', 'SHA256', '/d', 'PBS Agent', $path)
    }

    if ($signtool) {
        Step 'Signing executables'
        Sign-File (Join-Path $BinDir 'pbs-agent-service.exe')
        Sign-File (Join-Path $BinDir 'pbs-agent-tray.exe')
    }

    # ------------------------------------------------------------ MSI
    Step 'Building MSI'
    $Msi = Join-Path $DistDir "PBS-Agent-$Version-x64.msi"
    if (Test-Path $Msi) { Remove-Item -Force $Msi }
    Invoke-Checked dotnet @('tool', 'run', 'wix', '--', 'build', $Wxs,
        '-arch', 'x64',
        '-ext', 'WixToolset.Util.wixext',
        '-ext', 'WixToolset.UI.wixext',
        '-d', "Version=$Version",
        '-d', "BinDir=$BinDir",
        '-d', "IconFile=$IconFile",
        '-d', "LicenseRtf=$LicenseRtf",
        '-d', "DocsDir=$Root",
        '-intermediatefolder', (Join-Path $WorkDir 'obj'),
        '-o', $Msi)
    # The .wixpdb debug file is not needed for distribution.
    Remove-Item -Force -ErrorAction SilentlyContinue ([IO.Path]::ChangeExtension($Msi, '.wixpdb'))

    Step 'Validating MSI (ICE checks)'
    # Suppressed (expected for this design):
    #   ICE61 - same-version upgrades are allowed on purpose (MajorUpgrade AllowSameVersionUpgrades)
    #   ICE69 - Start menu shortcut targets a file in another component of the same feature
    try {
        Invoke-Checked dotnet @('tool', 'run', 'wix', '--', 'msi', 'validate', '-sice', 'ICE61', '-sice', 'ICE69', $Msi)
    } catch {
        Remove-Item -Force $Msi
        throw 'ICE validation failed (see above)'
    }

    if ($signtool) { Step 'Signing MSI'; Sign-File $Msi }

    $hash = (Get-FileHash -Algorithm SHA256 $Msi).Hash.ToLower()
    "$hash  $(Split-Path -Leaf $Msi)" | Set-Content -Encoding ascii "$Msi.sha256"

    Step 'Done'
    $size = [math]::Round((Get-Item $Msi).Length / 1MB, 1)
    Write-Host "MSI:     $Msi ($size MB)" -ForegroundColor Green
    Write-Host "SHA-256: $hash"
    Write-Host ''
    Write-Host 'Install (interactive):  double-click the MSI'
    Write-Host "Install (silent):       msiexec /i `"$Msi`" /qn /l*v install.log"
    Write-Host 'Uninstall:              Settings > Apps > PBS Agent   (configuration in C:\ProgramData\PBSAgent is kept)'
}
finally {
    Pop-Location
}
