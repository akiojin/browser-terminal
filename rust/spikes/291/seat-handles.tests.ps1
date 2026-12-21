#requires -Version 7.4
# A disposable fixture only. No bt, test accounts or installed state.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. "$PSScriptRoot\seat-handles.ps1"
$owner = @{shell=@{pid=91}; roles=@{input=4; output=8; shell=12; job=16}}
$records = @(
    @{Number=4; Kind='File'; Target=0}
    @{Number=8; Kind='File'; Target=0}
    @{Number=12; Kind='Process'; Target=91}
    @{Number=16; Kind='Job'; Target=0}
) | ForEach-Object { [pscustomobject]$_ }
$null = Get-SeatHandleReview $owner first $records
$records[0].Kind = 'Unknown'
$records[2].Target = 92
$records[3].Kind = 'Event'
$review = Get-SeatHandleReview $owner after $records
if ($review.input -ne 'unknown' -or $review.output -ne 'same-number-and-type' -or
    $review.shell -ne 'different-process' -or $review.job -ne 'different-type') { throw 'Reuse' }
$failed = $false
try { $null = Get-SeatHandleReview $owner before $records } catch { $failed = $true }
if (!$failed) { throw 'Unverified before' }
if ((Get-SeatHandleReview $owner after @()).job -ne 'missing') { throw 'Disappearance' }

if (!$IsWindows) { return }
$fixture = @'
$ErrorActionPreference = 'Stop'
Add-Type -Namespace Lab -Name Fixture -MemberDefinition '[DllImport("kernel32.dll")] public static extern IntPtr CreateJobObjectW(IntPtr a, IntPtr n); [DllImport("kernel32.dll")] public static extern bool CloseHandle(IntPtr h);'
$job = [Lab.Fixture]::CreateJobObjectW(0,0)
$pipe = [IO.Pipes.AnonymousPipeServerStream]::new()
$self = [Diagnostics.Process]::GetCurrentProcess()
try {
    $roles = @{input=$pipe.SafePipeHandle.DangerousGetHandle().ToInt64()
        output=$pipe.ClientSafePipeHandle.DangerousGetHandle().ToInt64()
        shell=$self.Handle.ToInt64(); job=$job.ToInt64()}
    [Console]::WriteLine((@{roles=$roles; shell=@{pid=$PID}} | ConvertTo-Json -Compress))
    $null = [Console]::ReadLine()
} finally {
    $pipe.Dispose()
    $self.Dispose()
    $null = [Lab.Fixture]::CloseHandle($job)
}
'@
$info = [Diagnostics.ProcessStartInfo]::new("$PSHOME\pwsh.exe")
$info.UseShellExecute = $false
$info.RedirectStandardOutput = $info.RedirectStandardInput = $true
foreach ($arg in '-NoProfile','-NonInteractive','-Command',$fixture) { $info.ArgumentList.Add($arg) }
$p = [Diagnostics.Process]::Start($info)
try {
    $read = $p.StandardOutput.ReadLineAsync()
    if (!$read.Wait(20000)) { throw 'Fixture timeout' }
    $owner = $read.Result | ConvertFrom-Json
    if ($owner.shell.pid -ne $p.Id) { throw 'Fixture identity' }
    $snapshot = [SeatSnapshot]::Read($p.Handle)
    $null = Get-SeatHandleReview $owner before $snapshot
} finally {
    $p.StandardInput.Close()
    $finished = $p.WaitForExit(10000)
    $p.Dispose()
}
if (!$finished) { throw 'Fixture exit' }
'Seat handle observations passed'
