# Fails when a Windows build of the product imports a library that
# windows-system-dlls.txt does not name (BT-001 NFR-1).
#
#   windows-imports.ps1 -Product <exe> [-DevBuild]
#
# The release workflow asks about the product itself. CI asks about the
# build that the holder's tests have made anyway (-DevBuild), so that a new
# library is seen in the pull request that brings it, wherever those tests
# run (ci-scope.sh; what they leave out is seen by the release only). That
# build takes the C runtime from outside, and only that is let through for
# it. It also has the code of `supervisor-lab`, which the product has not:
# that code keeps to the same list.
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
$what = 'the product'
if ($DevBuild) {
  $what = 'the test build'
  $bad = @($bad | Where-Object { $_ -notmatch '^(vcruntime\d+(_\d+)?|api-ms-win-crt-[a-z0-9-]+)\.dll$' })
}
$imports | ForEach-Object { Write-Output "  $_" }
if ($bad.Count) { Write-Output "::error::$what imports $($bad -join ', '), not in .github/windows-system-dlls.txt"; exit 1 }
