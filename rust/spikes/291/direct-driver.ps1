# Shared by the batch and operator paths. Never start the driver through Cargo.
function Get-ShellJob {
    if (![Environment]::Is64BitProcess) { throw 'Use x64 PowerShell' }
    if (!('Bt291.ShellJob' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
namespace Bt291 {
    public static class ShellJob {
        [DllImport("kernel32.dll")] public static extern IntPtr GetConsoleWindow();
        [DllImport("kernel32.dll")] static extern bool IsProcessInJob(IntPtr process, IntPtr job, out int result);
        [DllImport("kernel32.dll")] static extern bool QueryInformationJobObject(IntPtr job, int kind, [Out] byte[] buffer, int size, IntPtr written);
        public static long Read() {
            int member;
            if (!IsProcessInJob(new IntPtr(-1), IntPtr.Zero, out member)) return -2;
            if (member == 0) return -1;
            // JobObjectExtendedLimitInformation on x64, BasicLimitInformation.LimitFlags.
            var info = new byte[144];
            if (!QueryInformationJobObject(IntPtr.Zero, 9, info, info.Length, IntPtr.Zero)) return -3;
            return BitConverter.ToUInt32(info, 16);
        }
    }
}
'@
    }
    $flags = [Bt291.ShellJob]::Read()
    [ordered]@{
        in_job = if ($flags -ne -2) { $flags -ne -1 }
        limit_flags = if ($flags -ge 0) { $flags }
    }
}

function Save-ExternalChain($Directory) {
    $chain = @(Get-ExternalChain)
    $job = Get-ShellJob
    $chain[0] | Add-Member -NotePropertyName ambient -NotePropertyValue $job
    $chain[0] | Add-Member -NotePropertyName console -NotePropertyValue ([Bt291.ShellJob]::GetConsoleWindow() -ne [IntPtr]::Zero)
    ConvertTo-Json -InputObject $chain -Depth 5 | Set-Content -LiteralPath "$Directory\ancestry.json"
    if ($job.in_job -isnot [bool] -or $job.in_job -or $null -ne $job.limit_flags) {
        throw 'PowerShell in Job or membership unknown. Stop.'
    }
}

function Assert-DriverEvidence($Log, $DriverPid) {
    $rows = @(foreach ($line in [IO.File]::ReadLines($Log)) {
        if ($line -match '\bBT291_DRIVER (\{.*\})$') { ConvertFrom-Json -InputObject $Matches[1] }
    })
    if ($rows.Count -ne 1 -or $rows[0].process.pid -ne $DriverPid -or
        $rows[0].process.created -le 0 -or $rows[0].parent -ne $PID -or
        $rows[0].ambient.in_job -isnot [bool] -or $rows[0].ambient.in_job -or
        $null -ne $rows[0].ambient.limit_flags) { throw 'Missing or wrong driver context' }
}

function Resolve-DriverArtifact($Lines, $TargetDir) {
    $paths = @(foreach ($line in $Lines) {
        $row = ConvertFrom-Json -InputObject $line
        if ($row.reason -eq 'compiler-artifact' -and $row.target.name -ceq 'update_e2e' -and
            $row.target.kind -ccontains 'test' -and $row.profile.test -eq $true -and $row.executable) {
            $row.executable
        }
    })
    if ($paths.Count -ne 1) { throw 'Expected one update_e2e test artifact' }
    $file = Get-Item -LiteralPath $paths[0]
    if ($file.DirectoryName -ne (Join-Path $TargetDir 'debug\deps') -or $file.Extension -ne '.exe' -or
        $file.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Wrong driver location' }
    [pscustomobject]@{exe=$file.FullName; sha256=(Get-FileHash -LiteralPath $file.FullName).Hash}
}

function Build-DirectDriver($Directory) {
    $cargo = (Get-Command cargo.exe -CommandType Application).Source
    $rustc = (Get-Command rustc.exe -CommandType Application).Source
    $lines = & $cargo test --locked --features supervisor-lab --test update_e2e --no-run --message-format=json 2> "$Directory\build.log"
    if ($LASTEXITCODE) { throw 'Driver build failed' }
    $artifact = Resolve-DriverArtifact $lines $env:CARGO_TARGET_DIR
    $artifact | Add-Member -NotePropertyMembers @{cargo=$cargo; rustc=$rustc}
    return $artifact
}

function New-DriverStartInfo($artifact, $arguments) {
    if ((Get-FileHash -LiteralPath $artifact.exe).Hash -cne $artifact.sha256) { throw 'Driver changed' }
    $info = [Diagnostics.ProcessStartInfo]::new($artifact.exe)
    $info.WorkingDirectory = $PWD.Path
    $info.UseShellExecute = $false
    $info.Environment['CARGO'] = $artifact.cargo
    $info.Environment['RUSTC'] = $artifact.rustc
    $info.Environment['BT291_PARENT'] = [string]$PID
    $info.Environment['BT291_DISPOSABLE'] = 'yes'
    $info.Environment['BT291_EXTERNAL'] = 'yes'
    foreach ($arg in $arguments) { $info.ArgumentList.Add($arg) }
    return $info
}

# Only accept a live chain of external PowerShells launched from Explorer.
# A missing parent or a recycled PID cannot establish this provenance.
function Get-ExternalChain {
    $id = $PID
    $child = Get-Process -Id $PID
    $latest = [datetime]::MaxValue
    for ($i = 0; $i -lt 8; $i++) {
        $p = Get-CimInstance Win32_Process -Filter "ProcessId=$id"
        if (!$p.CreationDate -or $p.CreationDate -gt $latest -or $p.SessionId -ne $child.SessionId) {
            throw 'Cannot verify external PowerShell ancestry'
        }
        [pscustomobject]@{ name=$p.Name; pid=$id; parent=$p.ParentProcessId; created=$p.CreationDate.ToString('o') }
        if ($p.Name -eq 'explorer.exe' -and $p.ExecutablePath -eq "$env:SystemRoot\explorer.exe") { return }
        if ($p.Name -notin 'pwsh.exe','powershell.exe') { throw 'Use Run (Win+R) from the test desktop' }
        $latest = $p.CreationDate
        $id = $p.ParentProcessId
    }
    throw 'No verified Explorer ancestor'
}
