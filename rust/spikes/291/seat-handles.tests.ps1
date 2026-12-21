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

# A changed type never exempts a non-role number. Role changes are separate.
. "$PSScriptRoot\seat-evidence.ps1"
$points = @(foreach ($phase in 'base','first','before','after') {
    $values = switch ($phase) {
        'base' { 20 }
        'after' { 16,20,24,28,36 }
        'first' { 4,8,12,16,20,24,28,32,36 }
        'before' { 4,8,12,16,20,24,28,32 }
    }
    $kinds = @(foreach ($n in $values) {
        if ($n -eq 24 -and $phase -eq 'after') { 'Event' }
        elseif ($n -eq 28) { 'Unknown' }
        elseif ($n -eq 16) { if ($phase -eq 'after') { 'IRTimer' } else { 'Job' } }
        else { 'Key' }
    })
    @{phase=$phase; run='test'; by_seat=$false; holder=@{pid=2; created=3}; owner=$owner
        handles=@($values); kinds=$kinds
        unknown=@(@{numbers=@(28); flags=0; typeBytes=$null; reason='no-type-flag'})}
})
$points = ConvertFrom-Json -InputObject (ConvertTo-Json -InputObject $points -Depth 10)
$summary = Measure-SeatCandidates $points
if ($summary.candidates -ne 3 -or $summary.remaining -ne 2 -or !$summary.unmeasuredByNumber -or
    !$summary.types[0].changed -or $summary.types[1].diagnostics.Count -ne 3 -or
    $summary.roleChanges.Count -ne 1 -or $summary.roleChanges[0].role -ne 'job') { throw 'Wrong overlap' }
$points[3].handles = @(20,24)
$points[3].kinds = @('Key','Event')
if (!(Measure-SeatCandidates $points).unmeasuredByNumber) { throw 'One different-type survivor' }
$points[3].handles = @(20)
$points[3].kinds = @('Key')
if ((Measure-SeatCandidates $points).unmeasuredByNumber) { throw 'No non-role survivors' }

if (!$IsWindows) { return }
$buf = [Runtime.InteropServices.Marshal]::AllocHGlobal(136)
try {
    [Runtime.InteropServices.Marshal]::WriteIntPtr($buf,0,[IntPtr]4)
    [Runtime.InteropServices.Marshal]::WriteInt32($buf,8,0)
    $missing = [SeatSnapshot]::Describe($buf)
    if ($missing.Failure -ne 'no-type-flag' -or $null -ne $missing.TypeBytes) { throw 'Missing flag' }
    [Runtime.InteropServices.Marshal]::WriteInt32($buf,8,1)
    [Runtime.InteropServices.Marshal]::WriteInt16($buf,56,3)
    [Runtime.InteropServices.Marshal]::WriteIntPtr($buf,64,$buf)
    $odd = [SeatSnapshot]::Describe($buf)
    if ($odd.TypeBytes -ne 3 -or $odd.Failure -ne 'odd-length') { throw 'Bad type length' }
    $groups = @(Get-UnknownGroups @($missing,$odd))
    if ($groups.Count -ne 2) { throw 'Unknown reasons merged' }
} finally { [Runtime.InteropServices.Marshal]::FreeHGlobal($buf) }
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
