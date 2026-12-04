# S4 spike build: entries at version L1 (plus the product stub) into v1\,
# then entries rebuilt at version L2 into v2\.
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
Push-Location $root
try {
    foreach ($v in @('L1', 'L2')) {
        $env:LAUNCHER_VERSION = $v
        & cargo build --release
        if ($LASTEXITCODE -ne 0) { throw ('cargo build failed for ' + $v) }
        $out = Join-Path $root ('v' + $v.Substring(1))
        New-Item -ItemType Directory -Force -Path $out | Out-Null
        Copy-Item (Join-Path $root 'target\release\bt.exe'), (Join-Path $root 'target\release\btw.exe') $out -Force
        if ($v -eq 'L1') { Copy-Item (Join-Path $root 'target\release\product-stub.exe') $out -Force }
    }
} finally {
    $env:LAUNCHER_VERSION = $null
    Pop-Location
}
foreach ($e in @('bt.exe', 'btw.exe')) {
    $h1 = (Get-FileHash (Join-Path $root ('v1\' + $e))).Hash
    $h2 = (Get-FileHash (Join-Path $root ('v2\' + $e))).Hash
    if ($h1 -eq $h2) { throw ($e + ': L1 and L2 builds are identical') }
    Write-Host ($e + ' L1=' + $h1.Substring(0, 12) + ' L2=' + $h2.Substring(0, 12))
}