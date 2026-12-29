# Build the MSI packages with WiX 5:
#   dotnet tool install wix --version 5.0.2
#   wix extension add --global WixToolset.Util.wixext/5.0.2
#   build.ps1 -Version 0.2.0 -Desktop flanager.exe -Agent flanager-agent.exe -Out dist
param(
    [Parameter(Mandatory)][string]$Version,
    [string]$Desktop,
    [string]$Agent,
    [Parameter(Mandatory)][string]$Out,
    [string]$Wix = 'wix'
)
$ErrorActionPreference = 'Stop'
if ($Version -notmatch '^(\d+\.\d+\.\d+)(-[0-9A-Za-z.-]+)?$') { throw "Bad version: $Version" }
$numeric = $Matches[1]
$root = Resolve-Path "$PSScriptRoot\..\.."
$assets = Join-Path $root 'crates\flanager-cli\assets'
New-Item -ItemType Directory -Force $Out | Out-Null
$work = Join-Path ([IO.Path]::GetTempPath()) "flanager-msi-$([guid]::NewGuid())"
New-Item -ItemType Directory $work | Out-Null
try {
    foreach ($p in @(
            @{ Source = 'agent.wxs'; Program = $Agent; Name = 'flanager-agent' },
            @{ Source = 'desktop.wxs'; Program = $Desktop; Name = 'flanager' })) {
        if (-not $p.Program) { continue }
        # How the updater recognizes this installation (flanager-update, installed.rs).
        $marker = Join-Path $work "$($p.Name).package"
        [IO.File]::WriteAllText($marker, "msi $Version`n")
        $msi = Join-Path $Out "$($p.Name)-v$Version-windows-x86_64.msi"
        & $Wix build (Join-Path $PSScriptRoot $p.Source) -arch x64 -ext WixToolset.Util.wixext -pdbtype none -o $msi `
            -d "Version=$Version" -d "NumericVersion=$numeric" -d "Marker=$marker" `
            -d "Program=$(Resolve-Path $p.Program)" -d "Assets=$assets" -d "Root=$root"
        if ($LASTEXITCODE -ne 0) { throw "wix failed for $($p.Name)" }
        $msi
    }
} finally {
    Remove-Item -Recurse -Force $work
}
