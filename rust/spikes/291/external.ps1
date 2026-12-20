#requires -Version 7.4
# Launch only from a fresh external pwsh -NoProfile -File. No switches = plan only.
[CmdletBinding()]
param(
    [switch]$Run,
    [switch]$All,
    [ValidatePattern('\A[a-f0-9]{40}\z')][string]$Revision,
    [ValidateNotNullOrEmpty()][string]$Retry,
    [string]$Account = 'BT291A'
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ($All -and $Retry) { throw 'Choose either -All or -Retry' }
$plan = foreach ($layout in 'seat','area') {
    $routes = if ($All -or $Retry) { 'console','job','inside' } else { 'console','job' }
    foreach ($route in $routes) {
        foreach ($end in 'update','kill','tree') {
            [pscustomobject]@{ layout = $layout; route = $route; end = $end }
        }
    }
}
# Four existing tests each cover both layouts. Rebind also covers item 2.
$paired = [ordered]@{
    '2+3' = 'comparison_rebind_and_updates'
    '4b' = 'operator_test::comparison_loss_during_final_save'
    '5-output' = 'comparison_close_one_seat_during_output'
    '5-blocked' = 'comparison_close_one_seat_with_a_blocked_write'
}
if ($All -or $Retry) {
    foreach ($item in $paired.Keys) {
        $plan += [pscustomobject]@{layout='both'; route=$item; end='paired'}
    }
}
if ($Retry) {
    $plan = @($plan | Where-Object { "$($_.layout)-$($_.route)-$($_.end)" -ceq $Retry })
    if ($plan.Count -ne 1) { throw 'Unknown retry cell' }
}

function New-EvidenceDirectory($BasePath, $Sha, $RetryCell) {
    $batch = Join-Path $BasePath "external-$Sha"
    $destination = $batch
    $attemptId = 'batch'
    if ($RetryCell) {
        if (!(Test-Path -LiteralPath $batch -PathType Container)) { throw 'No initial batch' }
        if ($RetryCell -ne 'seat-console-update' -and
            !(Test-Path -LiteralPath "$BasePath\pilot-$Sha.reviewed" -PathType Leaf)) {
            throw 'Review the pilot first'
        }
        $attemptId = [guid]::NewGuid().ToString('N')
        $destination = "$batch-retry-$attemptId"
    }
    $null = New-Item -ItemType Directory -Path $destination -ErrorAction Stop
    return @{path=$destination; attempt=$attemptId}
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

function Read-RouteEvidence($log, $cell) {
    $events = @{}
    foreach ($line in [IO.File]::ReadLines($log)) {
        if ($line -match '\bBT291_(ROUTE_START|ROUTE|AWAY|TRACE|JOB|REQUEST) (\{.*\})$') {
            $key = $Matches[1]
            $record = $Matches[2] | ConvertFrom-Json
            if (!$events.ContainsKey($key)) { $events[$key] = @() }
            $events[$key] += $record
        }
    }
    $job = $cell.route -eq 'job'
    foreach ($key in 'ROUTE_START','AWAY','ROUTE','JOB') {
        $expected = if ($key -eq 'JOB' -and !$job) { 0 } else { 1 }
        $count = if ($events.ContainsKey($key)) { $events[$key].Count } else { 0 }
        if ($count -ne $expected) { throw "Unexpected $key count" }
    }
    $result = $events.ROUTE[0]
    $run = ([guid]$result.run).ToString()
    foreach ($record in @($events.ROUTE_START[0], $result)) {
        if ($record.run -ne $run -or $record.source -ne 'operator' -or
            $record.by_seat -ne ($cell.layout -eq 'seat') -or
            $record.route -ne $cell.route -or $record.end -ne $cell.end) { throw 'Wrong operator cell' }
    }
    $minTraces = if ($cell.layout -eq 'seat') { 4 } else { 2 }
    if ($events.AWAY[0].run -ne $run -or $result.away_samples -ne 2 -or $result.continued -ne 2 -or
        $events.TRACE.Count -lt $minTraces) { throw 'Incomplete observations' }
    foreach ($trace in $events.TRACE) {
        if ($trace.sample.run -ne $run) { throw 'Wrong trace' }
    }
    $initial = if ($job) { 'job-wrapper' } else { 'driver-console' }
    $next = if ($cell.end -eq 'update') { 'updater-relay' } else { 'driver-console' }
    $phase = if ($cell.end -eq 'update') { 'handover' } elseif ($cell.route -eq 'inside') { 'quiescing' } else { 'serving' }
    if ($cell.route -eq 'inside') {
        if (($events.REQUEST.phase -join ',') -ne 'before,away,after' -or
            $events.REQUEST[2].answered -ne $true) { throw 'Incomplete requester evidence' }
        foreach ($req in $events.REQUEST) {
            if ($req.run -ne $run) { throw 'Wrong requester trial' }
        }
    }
    if ($result.initial.via -ne $initial -or $result.successor.via -ne $next -or
        $result.phase -ne $phase) { throw 'Wrong launch context' }
    $ambient = $result.initial.ambient
    if ($ambient.in_job -ne $job -or ($job -and $ambient.limit_flags -ne 8192) -or
        (!$job -and $null -ne $ambient.limit_flags) -or $result.initial.console -ne $true) {
        throw 'Unexpected initial Job or missing console evidence'
    }
    if ($job) {
        if ($events.JOB[0].run -ne $run -or $true -ne $result.initial.test_job -or
            $null -eq $result.successor.test_job -or $false -ne $result.successor.test_job) { throw 'Wrong Job membership' }
    } elseif ($null -ne $result.initial.test_job -or $null -ne $result.successor.test_job) {
        throw 'Unexpected test Job'
    }
    return $run
}

# The existing non-ignored tests loop over seat, then area. Use the run
# carried by each actual sample, never infer an ID from a cargo exit code.
function Read-PairedEvidence($log, $item) {
    $ids = [ordered]@{}
    $expected = switch ($item) {
        '2+3' { 'BT291' }
        '4b' { 'BT291_RESTART,BT291_SAVE' }
        '5-output' { 'base,first,before,after' }
        '5-blocked' { 'base,first,before,after' }
        default { throw 'Unknown paired test' }
    }
    $events = @{seat=@(); area=@()}
    $layout = $null
    foreach ($line in [IO.File]::ReadLines($log)) {
        if ($line -notmatch '\b(BT291(?:_TRACE|_SEAT|_SAVE|_RESTART)?) (\{.*\})$') { continue }
        $key = $Matches[1]
        $row = $Matches[2] | ConvertFrom-Json
        if ($key -eq 'BT291_TRACE') {
            $run = ([guid]$row.sample.run).ToString()
            if (!$layout) {
                $layout = 'seat'
                $ids.seat = $run
            } elseif ($ids[$layout] -ne $run) {
                if ($layout -eq 'area') { throw 'Third or reordered ID' }
                $layout = 'area'
                $ids.area = $run
            }
        } elseif ($key -eq 'BT291_SEAT') {
            # The first two snapshots precede the first TRACE for each layout.
            $which = if ($row.by_seat) { 'seat' } else { 'area' }
            $events[$which] += $row
        } else {
            if (!$layout -or $row.by_seat -ne ($layout -eq 'seat')) { throw 'Wrong completion layout' }
            $events[$layout] += $key
        }
    }
    if (($ids.Keys -join ',') -ne 'seat,area') { throw 'Missing paired observations' }
    foreach ($which in $ids.Keys) {
        $values = $events[$which]
        if ($item -like '5-*') {
            foreach ($row in $values) {
                if ($row.run -ne $ids[$which]) { throw 'Wrong external observation' }
            }
            $values = $values.phase
        }
        if (($values -join ',') -ne $expected) { throw "Incomplete $item evidence" }
    }
    return $ids
}

# Keep the external console and parent chain. A timeout stops scheduling,
# never kills a PID or a process tree. Keep partial logs for the operator.
function New-DriverStartInfo($program, $arguments) {
    $info = [Diagnostics.ProcessStartInfo]::new($program)
    $info.WorkingDirectory = $PWD.Path
    $info.UseShellExecute = $false
    # Per child, including single-cell retries. Never leave opt-ins in the caller.
    $info.Environment['BT291_DISPOSABLE'] = 'yes'
    $info.Environment['BT291_EXTERNAL'] = 'yes'
    $info.RedirectStandardOutput = $info.RedirectStandardError = $true
    foreach ($arg in $arguments) { $info.ArgumentList.Add($arg) }
    return $info
}

function Invoke-TestDriver($log, $arguments) {
    $info = New-DriverStartInfo (Get-Command cargo.exe -CommandType Application).Source $arguments
    $stdout = [IO.File]::OpenWrite($log)
    $stderr = [IO.File]::OpenWrite("$log.err")
    try {
        $proc = [Diagnostics.Process]::Start($info)
        $copy = [Threading.Tasks.Task[]]@(
            $proc.StandardOutput.BaseStream.CopyToAsync($stdout)
            $proc.StandardError.BaseStream.CopyToAsync($stderr)
        )
        if (!$proc.WaitForExit(360000) -or ![Threading.Tasks.Task]::WaitAll($copy, 10000)) {
            throw [TimeoutException]::new('Timeout: check survivors and partial logs before any further trial')
        }
        return $proc.ExitCode
    } finally {
        $stdout.Dispose()
        $stderr.Dispose()
    }
}

if (!$Run) { $plan; return }
if (!$IsWindows -or !$Revision -or $MyInvocation.InvocationName -eq '.') { throw 'Need Windows, -File and an audited revision' }
$me = [Security.Principal.WindowsIdentity]::GetCurrent()
if ($me.Name -ne "$env:COMPUTERNAME\$Account" -or $me.Groups.Value -contains 'S-1-5-32-544') {
    throw 'Use the dedicated local standard account A'
}
$chain = @(Get-ExternalChain)
$base = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'BT291'
$rust = "$base\src\rust"
if ($PSScriptRoot -ne "$rust\spikes\291" -or (Get-ChildItem Env: | Where-Object Name -Match '^BT(_|291_)')) {
    throw 'Need the isolated checkout and a fresh shell'
}
Set-Location -LiteralPath $rust
$head = git.exe rev-parse HEAD
if ($LASTEXITCODE -or $head -ne $Revision) { throw 'Wrong commit' }
$changes = git.exe status --porcelain
if ($LASTEXITCODE -or $changes) { throw 'Need a clean checkout' }
if ((node.exe --version) -notmatch '^v22\.') { throw 'Need Node.js 22' }

# A second invocation must not overwrite observations or silently retry a cell.
$evidence = New-EvidenceDirectory $base $Revision $Retry
$out = $evidence.path
Write-Host "Evidence attempt: $($evidence.attempt)"
$env:TEMP = $env:TMP = (New-Item -ItemType Directory -Path "$base\t-$([guid]::NewGuid().ToString('N').Substring(0,8))").FullName
$env:CARGO_TARGET_DIR = "$base\build"
$env:CARGO_PROFILE_DEV_DEBUG = '0'
$env:BT_BUILD_COMMIT = $Revision
$test = 'comparison::operator_test::routes_test::operator_route'
$common = @('test','--locked','--features','supervisor-lab','--test','update_e2e',$test)
$chain | ConvertTo-Json | Set-Content -LiteralPath "$out\ancestry.json"
cargo.exe @common --no-run *> "$out\build.log"
if ($LASTEXITCODE) { throw 'Build failed' }

$seen = @{}
foreach ($cell in $plan) {
    $argsForTest = $common.Clone()
    if ($cell.layout -eq 'both') {
        $env:BT291_LAYOUT = $env:BT291_ROUTE = $env:BT291_END = $null
        $argsForTest[-1] = 'comparison::' + $paired[$cell.route]
        $argsForTest += @('--','--exact','--nocapture')
    } else {
        $env:BT291_LAYOUT = $cell.layout
        $env:BT291_ROUTE = $cell.route
        $env:BT291_END = $cell.end
        $argsForTest += @('--','--exact','--ignored','--nocapture')
    }
    $name = "$($cell.layout)-$($cell.route)-$($cell.end)"
    $log = "$out\$name.log"
    $entry = [ordered]@{
        cell=$name; attempt=$evidence.attempt; context='external-pwsh'; revision=$Revision; shell=$PID; temp=(Split-Path $env:TEMP -Leaf)
        started=(Get-Date -Format o); finished=$null; exitCode=$null; run=$null; status='started'; failure=$null
    }
    $entry | ConvertTo-Json -Compress | Add-Content -LiteralPath "$out\index.jsonl"
    Write-Host "Starting $name"
    try {
        $entry.failure = 'driver'
        $entry.exitCode = Invoke-TestDriver $log $argsForTest
        if ($entry.exitCode -ne 0) { throw "Driver failed: $name" }
        $entry.failure = 'evidence'
        if ($cell.layout -eq 'both') {
            $entry.run = Read-PairedEvidence $log $cell.route
            $ids = $entry.run.Values
        } else {
            $entry.run = Read-RouteEvidence $log $cell
            $ids = @($entry.run)
        }
        foreach ($id in $ids) {
            if ($seen.ContainsKey($id)) { throw 'Duplicate run' }
            $seen[$id] = $true
        }
        $entry.failure = $null
        $entry.status = 'review'
    } catch [TimeoutException] {
        $entry.failure = 'timeout'
        throw
    } finally {
        if ($entry.status -eq 'started') { $entry.status = 'stopped' }
        $entry.finished = Get-Date -Format o
        $entry | ConvertTo-Json -Compress | Add-Content -LiteralPath "$out\index.jsonl"
    }
    if ($name -eq 'seat-console-update') {
        Write-Host "Pilot run $($entry.run). Verify context, evidence and cleanup."
        if ((Read-Host 'Enter the reviewed pilot run ID to continue, otherwise stop') -cne $entry.run) {
            throw 'Pilot not confirmed'
        }
        $marker = "$base\pilot-$Revision.reviewed"
        if (!(Test-Path -LiteralPath $marker)) {
            $null = New-Item -ItemType File -Path $marker -Value $entry.run
        }
    }
}
Write-Host 'Records ready for review. No verdicts assigned.'
