# S3 check 4 helper: hold a file open with an exclusive (no-share) handle for
# a fixed time. Writes "<pid> <unix ms>" to -Ready once the handle is held.
param(
    [Parameter(Mandatory = $true)][string]$Path,
    [Parameter(Mandatory = $true)][int]$Milliseconds,
    [Parameter(Mandatory = $true)][string]$Ready
)
$ErrorActionPreference = 'Stop'
$fs = [System.IO.File]::Open($Path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::None)
try {
    Set-Content -Path $Ready -Encoding ascii -Value ('' + $PID + ' ' + [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds())
    Start-Sleep -Milliseconds $Milliseconds
} finally {
    $fs.Close()
}
