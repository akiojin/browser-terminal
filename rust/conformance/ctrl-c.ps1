# Send Ctrl+C to the console a process is attached to (the conformance
# harness's graceful stop on Windows, where a child process cannot be sent
# SIGINT).
#
#   powershell -NoProfile -File ctrl-c.ps1 <pid> [event]
#   powershell -NoProfile -File ctrl-c.ps1 0 <event> <trigger file> [count] [gap ms]
#
# This process lets go of its own console, attaches to the target's, and
# raises CTRL_C_EVENT there. Every process on THAT console gets it — the
# harness starts each server on a console of its own (CREATE_NO_WINDOW),
# so that is the server alone: its session shells live in pseudoconsoles.
#
# With a trigger file the helper is ARMED ahead of time: starting
# PowerShell and compiling the declarations below takes about a second,
# far longer than the moment a check wants to hit. It prints `ARMED`, waits
# for the file to appear, reads the target's pid from it and raises the
# event at once — `count` times, `gap ms` apart. For each one it prints
#
#   RAISED <unix time in ms> alive=<True|False>
#
# where `alive` says whether the target process still existed just before.
#
# Exit code 0: raised. 2: the target has no console to attach to (it is
# gone, or was started without one). 3: the event could not be raised.
# 4: the trigger never came.
param([int]$TargetPid = 0, [int]$Event = 0, [string]$TriggerFile = '', [int]$Count = 1, [int]$GapMs = 0)

$ErrorActionPreference = 'Stop'
Add-Type -Namespace BtConformance -Name Console -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool FreeConsole();
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool AttachConsole(uint dwProcessId);
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool SetConsoleCtrlHandler(IntPtr handler, bool add);
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool GenerateConsoleCtrlEvent(uint dwCtrlEvent, uint dwProcessGroupId);
'@

$out = [Console]::Out
function Test-Alive([int]$id) {
  try { return -not [Diagnostics.Process]::GetProcessById($id).HasExited } catch { return $false }
}
# Warm up what the hot path calls, so that nothing is compiled there.
[void](Test-Alive $PID)
[void][DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()

if ($TriggerFile -ne '') {
  $out.WriteLine('ARMED'); $out.Flush()
  $deadline = [DateTime]::UtcNow.AddSeconds(120)
  $text = ''
  while ($text -eq '') {
    if ([DateTime]::UtcNow -gt $deadline) { exit 4 }
    if ([IO.File]::Exists($TriggerFile)) {
      try { $text = [IO.File]::ReadAllText($TriggerFile).Trim() } catch { $text = '' }
    }
    if ($text -eq '') { [Threading.Thread]::Sleep(2) }
  }
  $TargetPid = [int]$text
}
if ($TargetPid -le 0) { exit 2 }

# A handle on the target, taken once: asking it whether the process has
# ended is then cheap enough to do between two events.
try { $target = [Diagnostics.Process]::GetProcessById($TargetPid) } catch { exit 2 }
[void]$target.HasExited

[void][BtConformance.Console]::FreeConsole()
if (-not [BtConformance.Console]::AttachConsole([uint32]$TargetPid)) { exit 2 }
# This process is on that console now: it must not take the event itself.
[void][BtConformance.Console]::SetConsoleCtrlHandler([IntPtr]::Zero, $true)
# Nothing is printed inside the loop: the events are as close together as asked.
$raised = New-Object 'System.Collections.Generic.List[string]'
$watch = New-Object Diagnostics.Stopwatch
for ($i = 0; $i -lt $Count; $i++) {
  if ($i -gt 0 -and $GapMs -gt 0) {
    # Spun, not slept: a sleep is a whole timer tick (15 ms) at least.
    $watch.Restart()
    while ($watch.ElapsedMilliseconds -lt $GapMs) { }
  }
  $alive = -not $target.HasExited
  if (-not [BtConformance.Console]::GenerateConsoleCtrlEvent([uint32]$Event, 0)) { exit 3 }
  $raised.Add(('RAISED {0} alive={1}' -f [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds(), $alive))
}
foreach ($line in $raised) { $out.WriteLine($line) }
$out.Flush()
# Let the event be delivered before this process leaves the console.
Start-Sleep -Milliseconds 300
exit 0
