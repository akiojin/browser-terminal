# Send Ctrl+C to the console a process is attached to (the conformance
# harness's graceful stop on Windows, where a child process cannot be sent
# SIGINT).
#
#   powershell -NoProfile -File ctrl-c.ps1 <pid>
#
# This process lets go of its own console, attaches to the target's, and
# raises CTRL_C_EVENT there. Every process on THAT console gets it — the
# harness starts each server on a console of its own (CREATE_NO_WINDOW),
# so that is the server alone: its session shells live in pseudoconsoles.
# Exit code 0: raised. 2: the target has no console to attach to (it is
# gone, or was started without one). 3: the event could not be raised.
param([Parameter(Mandatory = $true)][int]$TargetPid, [int]$Event = 0)

$ErrorActionPreference = 'Stop'
Add-Type -Namespace BtConformance -Name Console -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool FreeConsole();
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool AttachConsole(uint dwProcessId);
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool SetConsoleCtrlHandler(IntPtr handler, bool add);
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool GenerateConsoleCtrlEvent(uint dwCtrlEvent, uint dwProcessGroupId);
'@

[void][BtConformance.Console]::FreeConsole()
if (-not [BtConformance.Console]::AttachConsole([uint32]$TargetPid)) { exit 2 }
# This process is on that console now: it must not take the event itself.
[void][BtConformance.Console]::SetConsoleCtrlHandler([IntPtr]::Zero, $true)
if (-not [BtConformance.Console]::GenerateConsoleCtrlEvent([uint32]$Event, 0)) { exit 3 }
# Let the event be delivered before this process leaves the console.
Start-Sleep -Milliseconds 300
exit 0
