# Fails when a Windows build of the product imports a library that
# windows-system-dlls.txt does not name (BT-001 NFR-1).
#
#   windows-imports.ps1 -Product <exe> [-DevBuild]
#
# The release workflow asks about the product itself. CI asks about the
# build that its tests have made anyway (-DevBuild), so that a new library
# is seen in the pull request that brings it. That build is not linked like
# the product: it takes the C runtime from outside, and only that is let
# through for it.
param(
  [Parameter(Mandatory)][string]$Product,
  [switch]$DevBuild
)
$ErrorActionPreference = 'Stop'

$vs = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products * -property installationPath
$dumpbin = Get-ChildItem "$vs\VC\Tools\MSVC\*\bin\Hostx64\x64\dumpbin.exe" | Select-Object -Last 1
$file = Get-Item $Product
$imports = & $dumpbin.FullName /dependents $file.FullName | Where-Object { $_ -match '^\s+\S+\.dll\s*$' } | ForEach-Object { $_.Trim().ToLowerInvariant() }
if (-not $imports) { Write-Output '::error::no import was read from the product'; exit 1 }
# What Windows itself provides. A C runtime that has to be installed
# (vcruntime*, msvcp*, ucrtbase, api-ms-win-crt-*) is not in this list.
$system = Get-Content "$PSScriptRoot\windows-system-dlls.txt" | Where-Object { $_ -and -not $_.StartsWith('#') }
$bad = @($imports | Where-Object { $_ -notin $system })
if ($DevBuild) { $bad = @($bad | Where-Object { $_ -notmatch '^(vcruntime\d+(_\d+)?|api-ms-win-crt-[a-z0-9-]+)\.dll$' }) }
$imports | ForEach-Object { Write-Output "  $_" }
if ($bad.Count) { Write-Output "::error::the product imports $($bad -join ', '), not in .github/windows-system-dlls.txt"; exit 1 }
