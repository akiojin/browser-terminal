# S4 spike helpers shared by replace-entry.ps1 and run-checks.ps1.

function Get-NowMs { [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() }

# Launch <Install>\<Entry>.exe once with a unique --tag and report what
# happened: whether the OS started it (or the OS error), its exit code,
# whether it hung, and the product.log line that carries the tag (which
# proves the product stub ran and shows the launcher version it was given).
# A process is only ever stopped here if this function started it.
function Test-Entry {
    param([string]$Install, [string]$Entry, [int]$TimeoutMs = 8000)
    $exe = Join-Path $Install ($Entry + '.exe')
    $tag = 'tag-' + [guid]::NewGuid().ToString('N').Substring(0, 12)
    $plog = Join-Path $Install 'product.log'
    $r = [ordered]@{
        entry = $Entry; tag = $tag; started = $false; os_error = $null; exit = $null; hung = $false
        stdout = $null; product_line = $null; launcher_version = $null; ok = $false
    }
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $exe
    $psi.Arguments = '--tag ' + $tag
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.WorkingDirectory = $Install
    try {
        $p = [System.Diagnostics.Process]::Start($psi)
    } catch {
        $e = $_.Exception.GetBaseException()
        $r.os_error = if ($e -is [System.ComponentModel.Win32Exception]) { $e.NativeErrorCode } else { $e.GetType().Name }
        return [pscustomobject]$r
    }
    $r.started = $true
    $outTask = $p.StandardOutput.ReadToEndAsync()
    if ($p.WaitForExit($TimeoutMs)) {
        $r.exit = $p.ExitCode
        if ($outTask.Wait(2000)) { $r.stdout = $outTask.Result.Trim() }
    } else {
        $r.hung = $true
        Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
    }
    # The GUI entry returns before the product has logged; give it up to 5 s.
    $deadline = (Get-NowMs) + 5000
    do {
        if (Test-Path $plog) {
            $line = @(Get-Content $plog | Where-Object { $_ -match (' args=.*' + $tag) }) | Select-Object -First 1
            if ($line) {
                $r.product_line = $line
                if ($line -match 'launcher_version=(\S+)') { $r.launcher_version = $Matches[1] }
                break
            }
        }
        Start-Sleep -Milliseconds 50
    } while ((Get-NowMs) -lt $deadline)
    $r.ok = ($r.started -and -not $r.hung -and $r.exit -eq 0 -and $null -ne $r.product_line)
    return [pscustomobject]$r
}

function Get-Sha([string]$path) { (Get-FileHash -Path $path -Algorithm SHA256).Hash }
