# S2 spike harness, run r3: the harness itself creates a Job Object with
# JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE (0x2000), creates pred.exe suspended,
# assigns it to that Job, then resumes it. So the "in a kill-on-close Job"
# context is deterministic instead of depending on the surrounding session.
# Deaths: jobclose (the harness closes the only Job handle) and treekill.
# Every cell appends one JSON line to run\results.jsonl. Processes are only
# killed by exact recorded pid (plus the scoped taskkill /T and the Job this
# script created itself).
param(
    [string]$RunId = 'r3',
    [string[]]$Methods = @('direct', 'relay', 'breakaway'),
    [string[]]$Deaths = @('jobclose', 'treekill')
)
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$run = Join-Path $root 'run'
$stateDir = Join-Path $run 'state'
$predExe = Join-Path $run 'pred.exe'
$succExe = Join-Path $run 'successor.exe'
$port = 17937
New-Item -ItemType Directory -Force -Path $stateDir | Out-Null

Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;

public static class S2Job {
    [StructLayout(LayoutKind.Sequential)]
    struct BasicLimit {
        public long PerProcessUserTimeLimit; public long PerJobUserTimeLimit;
        public uint LimitFlags; public UIntPtr MinWs; public UIntPtr MaxWs;
        public uint ActiveProcessLimit; public UIntPtr Affinity;
        public uint PriorityClass; public uint SchedulingClass;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct IoCounters { public ulong a, b, c, d, e, f; }
    [StructLayout(LayoutKind.Sequential)]
    struct ExtLimit {
        public BasicLimit Basic; public IoCounters Io;
        public UIntPtr ProcessMemoryLimit, JobMemoryLimit, PeakProcess, PeakJob;
    }
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct StartupInfo {
        public int cb; public string lpReserved, lpDesktop, lpTitle;
        public int dwX, dwY, dwXSize, dwYSize, dwXCountChars, dwYCountChars, dwFillAttribute, dwFlags;
        public short wShowWindow, cbReserved2;
        public IntPtr lpReserved2, hStdInput, hStdOutput, hStdError;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct ProcInfo { public IntPtr hProcess, hThread; public int pid, tid; }

    [DllImport("kernel32", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern IntPtr CreateJobObjectW(IntPtr sa, string name);
    [DllImport("kernel32", SetLastError = true)]
    static extern bool SetInformationJobObject(IntPtr job, int cls, ref ExtLimit info, int len);
    [DllImport("kernel32", SetLastError = true)]
    static extern bool QueryInformationJobObject(IntPtr job, int cls, ref ExtLimit info, int len, IntPtr ret);
    [DllImport("kernel32", SetLastError = true)]
    static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);
    [DllImport("kernel32", SetLastError = true)]
    static extern bool IsProcessInJob(IntPtr process, IntPtr job, out bool result);
    [DllImport("kernel32", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool CreateProcessW(string app, System.Text.StringBuilder cmd, IntPtr pa, IntPtr ta,
        bool inherit, uint flags, IntPtr env, string cwd, ref StartupInfo si, out ProcInfo pi);
    [DllImport("kernel32", SetLastError = true)]
    static extern uint ResumeThread(IntPtr thread);
    [DllImport("kernel32", SetLastError = true)]
    static extern bool TerminateProcess(IntPtr process, uint code);
    [DllImport("kernel32", SetLastError = true)]
    public static extern bool CloseHandle(IntPtr h);

    static void Check(bool ok, string what) {
        if (!ok) throw new Win32Exception(Marshal.GetLastWin32Error(), what);
    }

    // Unnamed Job with exactly the given limit flags; the handle is not inheritable.
    public static IntPtr CreateJob(uint limitFlags) {
        IntPtr job = CreateJobObjectW(IntPtr.Zero, null);
        Check(job != IntPtr.Zero, "CreateJobObject");
        ExtLimit info = new ExtLimit();
        info.Basic.LimitFlags = limitFlags;
        Check(SetInformationJobObject(job, 9, ref info, Marshal.SizeOf(typeof(ExtLimit))), "SetInformationJobObject");
        return job;
    }

    public static uint QueryFlags(IntPtr job) {
        ExtLimit info = new ExtLimit();
        Check(QueryInformationJobObject(job, 9, ref info, Marshal.SizeOf(typeof(ExtLimit)), IntPtr.Zero), "QueryInformationJobObject");
        return info.Basic.LimitFlags;
    }

    // CreateProcess(CREATE_SUSPENDED, no handle inheritance) -> AssignProcessToJobObject
    // -> IsProcessInJob -> ResumeThread. Returns { pid, inJob(0/1) }.
    public static int[] StartInJob(IntPtr job, string exe, string cmdLine, string cwd) {
        StartupInfo si = new StartupInfo();
        si.cb = Marshal.SizeOf(typeof(StartupInfo));
        ProcInfo pi;
        Check(CreateProcessW(exe, new System.Text.StringBuilder(cmdLine), IntPtr.Zero, IntPtr.Zero,
            false, 0x4, IntPtr.Zero, cwd, ref si, out pi), "CreateProcess");
        try {
            if (!AssignProcessToJobObject(job, pi.hProcess)) {
                int err = Marshal.GetLastWin32Error();
                TerminateProcess(pi.hProcess, 1);
                throw new Win32Exception(err, "AssignProcessToJobObject");
            }
            bool inJob;
            Check(IsProcessInJob(pi.hProcess, job, out inJob), "IsProcessInJob");
            Check(ResumeThread(pi.hThread) != 0xFFFFFFFF, "ResumeThread");
            return new int[] { pi.pid, inJob ? 1 : 0 };
        } finally {
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
        }
    }
}
'@

function Get-NowMs { [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() }

function Write-Log([string]$msg) {
    $line = 't=' + (Get-NowMs) + ' ' + $msg
    Add-Content -Path (Join-Path $run 'harness.log') -Value $line -Encoding ascii
    Write-Host $line
}

function Get-CellLines([string]$file, [string]$cell) {
    $p = Join-Path $run $file
    if (-not (Test-Path $p)) { return @() }
    $pat = '(^| )cell=' + [regex]::Escape($cell) + '( |$)'
    return @(Get-Content -Path $p | Where-Object { $_ -match $pat })
}

function Get-Field([string]$line, [string]$key) {
    if ($line -match ('(^| )' + $key + '=(\S+)')) { return $Matches[2] }
    return $null
}

function Test-Ours($id, [string]$exe) {
    if (-not $id) { return $false }
    try {
        $p = Get-Process -Id $id -ErrorAction SilentlyContinue
        return ($null -ne $p -and -not $p.HasExited -and $p.Path -eq $exe)
    } catch { return $false }
}

function Wait-Gone($id, [string]$exe, [int]$timeoutMs) {
    $deadline = (Get-NowMs) + $timeoutMs
    while ((Test-Ours $id $exe) -and (Get-NowMs) -lt $deadline) { Start-Sleep -Milliseconds 100 }
    return (-not (Test-Ours $id $exe))
}

function Invoke-Probe {
    $c = New-Object System.Net.Sockets.TcpClient
    try {
        $ar = $c.BeginConnect('127.0.0.1', $port, $null, $null)
        if (-not $ar.AsyncWaitHandle.WaitOne(700)) { return 'connect-timeout' }
        $c.EndConnect($ar)
        $s = $c.GetStream()
        $s.ReadTimeout = 700
        $r = New-Object System.IO.StreamReader($s)
        $line = $r.ReadLine()
        if ($null -eq $line) { return 'empty' }
        return $line
    } catch {
        return 'error:' + $_.Exception.GetBaseException().GetType().Name
    } finally {
        $c.Close()
    }
}

# "in_job=.. job_limit_flags=.." of the first matching line, or 'no-record'.
function Get-JobNote([string[]]$lines) {
    if ($lines.Count -eq 0) { return 'no-record' }
    return 'in_job=' + (Get-Field $lines[0] 'in_job') + ' job_limit_flags=' + (Get-Field $lines[0] 'job_limit_flags')
}

function Invoke-Cell([string]$method, [string]$death) {
    $cell = $RunId + '.ownjob-' + $method + '-' + $death
    $stateFile = Join-Path $stateDir ($cell + '.json')
    Write-Log ('cell=' + $cell + ' phase=begin')

    $pre = Invoke-Probe
    if ($pre -like 'ok*') { throw ('port ' + $port + ' already answers before ' + $cell + ': ' + $pre) }

    # --- Job + predecessor ---------------------------------------------------
    $job = [S2Job]::CreateJob(0x2000)
    $jobOpen = $true
    $jobFlags = '0x{0:x}' -f [S2Job]::QueryFlags($job)
    $cmd = '"' + $predExe + '" ' + $method + ' wait ' + $cell
    $started = [S2Job]::StartInJob($job, $predExe, $cmd, $run)
    $predPid = [int]$started[0]
    $harnessSeesInJob = ($started[1] -eq 1)
    [ordered]@{
        cell = $cell; context = 'ownjob'
        launcher = 'CreateProcess(CREATE_SUSPENDED) + AssignProcessToJobObject + ResumeThread'
        job_limit_flags_set = $jobFlags; harness_isprocessinjob = $harnessSeesInJob
        pred_pid = $predPid; started_ms = (Get-NowMs)
    } | ConvertTo-Json | Set-Content -Path $stateFile -Encoding ascii
    Write-Log ('cell=' + $cell + ' phase=pred-started pred_pid=' + $predPid + ' job_flags=' + $jobFlags + ' harness_isprocessinjob=' + $harnessSeesInJob)

    # --- precondition: pred's own record must say in_job=true flags=0x2000 ----
    $plan = @()
    $deadline = (Get-NowMs) + 5000
    while ((Get-NowMs) -lt $deadline) {
        $plan = @(Get-CellLines 'pred.log' $cell | Where-Object { $_ -match ' phase=plan ' })
        if ($plan.Count -gt 0) { break }
        Start-Sleep -Milliseconds 100
    }
    $predJob = Get-JobNote $plan
    $valid = ($predJob -eq 'in_job=true job_limit_flags=0x2000')
    Write-Log ('cell=' + $cell + ' phase=precondition valid=' + $valid + ' pred_self="' + $predJob + '"')

    $succPid = $null; $firstHb = $null; $children = ''; $deathNote = 'not applied (invalid cell)'
    $answered = 0; $replies = @(); $tDeath = 0; $tEnd = 0
    if ($valid) {
        # --- wait for the successor's first heartbeat (up to 10 s) -----------
        $deadline = (Get-NowMs) + 10000
        while ((Get-NowMs) -lt $deadline) {
            $hb = @(Get-CellLines 'successor-heartbeat.log' $cell)
            if ($hb.Count -gt 0) {
                $firstHb = [int64](Get-Field $hb[0] 't')
                $succPid = [int](Get-Field $hb[0] 'pid')
                break
            }
            Start-Sleep -Milliseconds 200
        }
        Write-Log ('cell=' + $cell + ' phase=first-heartbeat successor_pid=' + $succPid + ' first_hb=' + $firstHb)

        try {
            $kids = @(Get-CimInstance -ClassName Win32_Process -Filter ('ParentProcessId=' + $predPid))
            $children = (@($kids | ForEach-Object { $_.Name + ':' + $_.ProcessId }) -join ',')
        } catch { $children = 'query-failed' }

        # --- death, ~5 s after the first heartbeat ---------------------------
        if ($firstHb) {
            $w = ($firstHb + 5000) - (Get-NowMs)
            if ($w -gt 0) { Start-Sleep -Milliseconds ([int]$w) }
        }
        $predAliveBefore = Test-Ours $predPid $predExe
        if ($death -eq 'jobclose') {
            $closed = [S2Job]::CloseHandle($job)
            $jobOpen = $false
            $deathNote = 'CloseHandle(job)=' + $closed + ' pred_alive_before=' + $predAliveBefore
        } else {
            $ErrorActionPreference = 'Continue'
            $out = & taskkill.exe /PID $predPid /T /F 2>&1
            $code = $LASTEXITCODE
            $ErrorActionPreference = 'Stop'
            $out | Out-File -FilePath (Join-Path $stateDir ($cell + '.taskkill.txt')) -Encoding utf8
            $deathNote = 'taskkill /T /F exit=' + $code + ' pred_alive_before=' + $predAliveBefore + ' (job handle kept open)'
        }
        $tDeath = Get-NowMs
        Write-Log ('cell=' + $cell + ' phase=death note="' + $deathNote + '"')

        # --- 15 probes, one per second ---------------------------------------
        for ($i = 1; $i -le 15; $i++) {
            $w = ($tDeath + 1000 * $i) - (Get-NowMs)
            if ($w -gt 0) { Start-Sleep -Milliseconds ([int]$w) }
            $reply = Invoke-Probe
            $ok = ($null -ne $succPid -and $reply -eq ('ok pid=' + $succPid))
            if ($ok) { $answered++ }
            $replies += $reply
            Add-Content -Path (Join-Path $run 'probe.log') -Encoding ascii -Value ('t=' + (Get-NowMs) + ' cell=' + $cell + ' n=' + $i + ' ok=' + $ok + ' reply="' + $reply + '"')
        }
        $tEnd = Get-NowMs
    }

    # --- heartbeat analysis --------------------------------------------------
    $hbT = @(Get-CellLines 'successor-heartbeat.log' $cell | ForEach-Object { [int64](Get-Field $_ 't') })
    $maxGap = 0
    for ($i = 1; $i -lt $hbT.Count; $i++) {
        $g = $hbT[$i] - $hbT[$i - 1]
        if ($g -gt $maxGap) { $maxGap = $g }
    }
    $hbAfter = @($hbT | Where-Object { $_ -gt $tDeath }).Count
    $tail = if ($hbT.Count -gt 0) { $tEnd - $hbT[$hbT.Count - 1] } else { -1 }
    $hbOk = ($hbT.Count -gt 0 -and $maxGap -le 4000 -and $tail -le 4000)
    $verdict = if (-not $valid) { 'INVALID' } elseif ($answered -eq 15 -and $hbOk) { 'PASS' } else { 'FAIL' }

    # --- cleanup: exact pids first, then the Job this cell created -----------
    $succAliveAtEnd = Test-Ours $succPid $succExe
    $predAliveAtEnd = Test-Ours $predPid $predExe
    if ($succAliveAtEnd) { Stop-Process -Id $succPid -Force }
    $succGone = Wait-Gone $succPid $succExe 5000
    if (Test-Ours $predPid $predExe) { Stop-Process -Id $predPid -Force }
    $predGone = Wait-Gone $predPid $predExe 5000
    if ($jobOpen) { [S2Job]::CloseHandle($job) | Out-Null }

    $predResult = @(Get-CellLines 'pred.log' $cell | Where-Object { $_ -match ' phase=result ' })
    $predStatus = if ($predResult.Count -gt 0) { ($predResult[0] -replace '^.* phase=result ', '') } else { 'no-result-line' }

    $res = [ordered]@{
        cell = $cell; context = 'ownjob'; method = $method; death = $death; verdict = $verdict
        answered = $answered; pred_pid = $predPid; successor_pid = $succPid
        job_limit_flags_set = $jobFlags; harness_isprocessinjob = $harnessSeesInJob
        pred_self_job = $predJob
        relay_self_job = (Get-JobNote (Get-CellLines 'relay.log' $cell))
        successor_self_job = (Get-JobNote (Get-CellLines 'successor-self.log' $cell))
        pred_spawn = $predStatus; pred_children_before_death = $children; death_note = $deathNote
        t_first_hb = $firstHb; t_death = $tDeath; t_probe_end = $tEnd
        hb_count = $hbT.Count; hb_after_death = $hbAfter; hb_max_gap_ms = $maxGap; hb_tail_ms = $tail
        successor_alive_at_probe_end = $succAliveAtEnd; successor_gone_after_cleanup = $succGone
        pred_alive_at_probe_end = $predAliveAtEnd; pred_gone_after_cleanup = $predGone
        replies = ($replies -join '|')
    }
    Add-Content -Path (Join-Path $run 'results.jsonl') -Encoding ascii -Value ($res | ConvertTo-Json -Compress)
    Write-Log ('cell=' + $cell + ' phase=end verdict=' + $verdict + ' answered=' + $answered + '/15 hb_after_death=' + $hbAfter + ' hb_max_gap_ms=' + $maxGap + ' hb_tail_ms=' + $tail)
    if (-not $succGone -or -not $predGone) { throw ('cleanup failed for ' + $cell + '; stopping the run') }
}

Write-Log ('run=' + $RunId + ' phase=run-begin harness_pid=' + $PID + ' ps=' + $PSVersionTable.PSVersion)
foreach ($method in $Methods) {
    foreach ($death in $Deaths) {
        Invoke-Cell $method $death
    }
}
Write-Log ('run=' + $RunId + ' phase=run-end')
