# External, read-only sampler called synchronously by the Windows lab driver.
# No config, key, command line, executable path or unfiltered process list leaves here.
param([ValidateSet('base','first','before','after')][string]$Phase)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$dir = $PWD.Path
$run = ([guid](Split-Path $dir -Leaf)).ToString()
$install = Join-Path (Split-Path (Split-Path $dir)) 'install\holders\'
$identity = Get-Content -LiteralPath "$dir\ready-0.json" -Raw | ConvertFrom-Json
$plan = Get-Content -LiteralPath "$dir\plan.json" -Raw | ConvertFrom-Json
if ($run -ne $plan.run -or !$identity.process.pid) { throw 'Wrong trial' }

# PSS_CAPTURE_HANDLES only. Walk the handle values without copying handles,
# querying object names, suspending the holder or capturing any memory.
Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Runtime.InteropServices;
public static class SeatSnapshot {
    [DllImport("kernel32.dll")] static extern int PssCaptureSnapshot(IntPtr p, uint flags, uint context, out IntPtr snapshot);
    [DllImport("kernel32.dll")] static extern int PssWalkMarkerCreate(IntPtr allocator, out IntPtr marker);
    [DllImport("kernel32.dll")] static extern int PssWalkSnapshot(IntPtr snapshot, int kind, IntPtr marker, IntPtr entry, uint size);
    [DllImport("kernel32.dll")] static extern int PssWalkMarkerFree(IntPtr marker);
    [DllImport("kernel32.dll")] static extern int PssFreeSnapshot(IntPtr process, IntPtr snapshot);
    static void Check(int code) { if (code != 0) throw new Win32Exception(code); }
    public static long[] Read(IntPtr process) {
        var values = new List<long>();
        IntPtr snap, marker;
        Check(PssCaptureSnapshot(process, 4, 0, out snap));
        try {
            Check(PssWalkMarkerCreate(IntPtr.Zero, out marker));
            try {
                // PSS_HANDLE_ENTRY starts with HANDLE and is 136 bytes on x64.
                if (IntPtr.Size != 8) throw new PlatformNotSupportedException();
                IntPtr buf = Marshal.AllocHGlobal(136);
                try {
                    while (true) {
                        int code = PssWalkSnapshot(snap, 2, marker, buf, 136);
                        if (code == 259) break; // ERROR_NO_MORE_ITEMS
                        Check(code);
                        values.Add(Marshal.ReadIntPtr(buf).ToInt64());
                    }
                } finally { Marshal.FreeHGlobal(buf); }
            } finally { Check(PssWalkMarkerFree(marker)); }
        } finally { Check(PssFreeSnapshot(new IntPtr(-1), snap)); }
        return values.ToArray();
    }
}
'@

function Get-Identity($Expected) {
    try { $p = [Diagnostics.Process]::GetProcessById($Expected.pid) }
    catch [ArgumentException] { return $null }
    if ($p.StartTime.ToFileTimeUtc() -ne $Expected.created) { throw 'Recycled PID' }
    return $p
}

function Get-Children($Parent) {
    foreach ($c in Get-CimInstance Win32_Process -Filter "ParentProcessId=$Parent") {
        [ordered]@{pid=$c.ProcessId; parent=$Parent; created=$c.CreationDate.ToString('o')}
        Get-Children $c.ProcessId
    }
}

$target = $identity.process
$sample = [ordered]@{run=$run; phase=$Phase; by_seat=$plan.by_seat; holder=$target}
$holder = Get-Identity $target
if ($holder) {
    if (!$holder.Path.StartsWith($install,[StringComparison]::OrdinalIgnoreCase)) { throw 'Wrong holder' }
    $sample.handles = [SeatSnapshot]::Read($holder.Handle)
    if (!$sample.handles.Length) { throw 'Empty snapshot' }
} elseif ($Phase -ne 'after' -or !$plan.by_seat) { throw 'Missing holder' }
else { $sample.holderExited = $true }

if ($Phase -in 'before','after') {
    $first = (Get-Content -LiteralPath "$dir\link-0.json" -Raw | ConvertFrom-Json).seats[0]
    $sample.closedSeat = $first.birth
    $sample.shellAlive = $null -ne (Get-Identity $first.shell)
    $sample.counterAlive = $null -ne (Get-Identity $first.counter)
    $sample.children = @(Get-Children $first.shell.pid)
    $sample.grandchildren = @(Get-Children $first.counter.pid)
    if ($Phase -eq 'after') {
        $sample.receipt = Get-Content -LiteralPath "$dir\closed.json" -Raw | ConvertFrom-Json
    }
    $index = [int]$plan.by_seat
    $sample.other = @(foreach ($n in 1..3) {
        if ($n -gt 1) { Start-Sleep -Milliseconds 200 }
        $link = Get-Content -LiteralPath "$dir\link-$index.json" -Raw | ConvertFrom-Json
        $other = $link.seats[1-$index]
        if ($link.run -ne $run) { throw 'Wrong link' }
        [ordered]@{
            at=(Get-Date -Format o); birth=$other.birth; seq=$other.seq; gaps=$other.gaps
            shell=$other.shell; counter=$other.counter; holder=$link.holder
            alive=($null -ne (Get-Identity $other.shell) -and $null -ne (Get-Identity $other.counter) -and
                   $null -ne (Get-Identity $link.holder))
        }
    })
}
$sample.at = Get-Date -Format o
$sample | ConvertTo-Json -Compress -Depth 12 -WarningAction Stop
