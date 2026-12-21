# External, read-only sampler called synchronously by the Windows lab driver.
# No config, key, command line, executable path or unfiltered process list leaves here.
param([ValidatePattern('\A(?:base|first|before|after|cold|warm-(?:first|both|empty)|cycle-[12]-(?:first|both|left|empty))\z')][string]$Phase)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$dir = $PWD.Path
$run = ([guid](Split-Path $dir -Leaf)).ToString()
$install = Join-Path (Split-Path (Split-Path $dir)) 'install\holders\'
$identity = Get-Content -LiteralPath "$dir\ready-0.json" -Raw | ConvertFrom-Json
$plan = Get-Content -LiteralPath "$dir\plan.json" -Raw | ConvertFrom-Json
if ($run -ne $plan.run -or !$identity.process.pid) { throw 'Wrong trial' }

. "$PSScriptRoot\seat-handles.ps1"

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
    $entries = [SeatSnapshot]::Read($holder.Handle)
    $sample.unknown = @(Get-UnknownGroups $entries)
    $sample.handles = @($entries | ForEach-Object Number)
    # Keep the parallel type vector local to the observations. No object names.
    $sample.kinds = @($entries | ForEach-Object Kind)
    $sample.processTargets = @($entries | Where-Object Kind -eq 'Process' | ForEach-Object {
        [ordered]@{number=$_.Number; pid=if ($_.Target -gt 0) { $_.Target } else { $null }}
    })
    if (!$sample.handles.Length) { throw 'Empty snapshot' }
} elseif ($Phase -ne 'after' -or !$plan.by_seat) { throw 'Missing holder' }
else { $sample.holderExited = $true }

if ($Phase -notin 'base','first','before','after') {
    $point = Get-Content -LiteralPath "$dir\waiting-$Phase" -Raw | ConvertFrom-Json
    if ($plan.by_seat -or $plan.seats -ne 2 -or $point.run -cne $run -or
        $point.phase -cne $Phase -or $point.holder.pid -ne $target.pid -or
        $point.holder.created -ne $target.created -or
        (Get-Content -Raw -LiteralPath "$dir\handle-control") -cne $run) { throw 'Wrong control' }
    $sample.seats = @(foreach ($seat in $point.seats) {
        $shell = Get-Identity $seat.shell
        $child = Get-Identity $seat.counter
        if (($null -ne $shell) -ne ($null -ne $child) -or $seat.eof -ne ($null -eq $shell)) {
            throw 'Control seat state mismatch'
        }
        [ordered]@{birth=$seat.birth; shell=$seat.shell; counter=$seat.counter
            alive=($null -ne $shell); seq=$seat.seq; gaps=$seat.gaps}
    })
    $sample.keyCount = @($entries | Where-Object Kind -eq 'Key').Count
    $sample.unknownCount = @($entries | Where-Object Kind -eq 'Unknown').Count
    # Controls are counts, never additional candidate sets for the measured run.
    $sample.Remove('handles')
    $sample.Remove('kinds')
    $sample.Remove('processTargets')
    foreach ($group in $sample.unknown) {
        $group.count = $group.numbers.Count
        $group.Remove('numbers')
    }
} elseif ($Phase -ne 'base') {
    $owner = Get-Content -LiteralPath "$dir\seat-owner.json" -Raw | ConvertFrom-Json
    if ($owner.run -cne $run -or $owner.holder.pid -ne $target.pid -or
        $owner.holder.created -ne $target.created) { throw 'Wrong seat owner' }
    $sample.owner = $owner
    if ($holder) {
        $sample.roleReview = Get-SeatHandleReview $owner $Phase $entries
    }
}
if ($Phase -in 'before','after') {
    $first = (Get-Content -LiteralPath "$dir\link-0.json" -Raw | ConvertFrom-Json).seats[0]
    if ($first.birth -cne $owner.birth -or $first.shell.pid -ne $owner.shell.pid -or
        $first.shell.created -ne $owner.shell.created) { throw 'Wrong seat identity' }
    $sample.closedSeat = $first.birth
    $sample.shellAlive = $null -ne (Get-Identity $first.shell)
    $sample.counterAlive = $null -ne (Get-Identity $first.counter)
    $sample.children = @(Get-Children $first.shell.pid)
    $sample.grandchildren = @(Get-Children $first.counter.pid)
    if ($Phase -eq 'after') {
        $sample.receipt = Get-Content -LiteralPath "$dir\closed.json" -Raw | ConvertFrom-Json
        $closed = $sample.receipt.consoleClose
        if ($sample.receipt.birth -cne $owner.birth -or $closed.run -cne $run -or
            $closed.returned -isnot [bool]) { throw 'Wrong receipt' }
        $sample.consoleClosed = $closed.returned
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
