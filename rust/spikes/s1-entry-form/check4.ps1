# S1 check 4: Ctrl-C. Starts bt-console with a long-running child in its own
# new console, attaches to that console, sends CTRL_C_EVENT, records both exits.
param([switch]$NoHandler, [switch]$ResetIgnore)
$layout = Join-Path $PSScriptRoot 'layout'
$bt = Join-Path $layout 'bt-console.exe'

Add-Type -Namespace S1 -Name Con -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError=true)] public static extern bool FreeConsole();
[DllImport("kernel32.dll", SetLastError=true)] public static extern bool AttachConsole(uint pid);
[DllImport("kernel32.dll", SetLastError=true)] public static extern bool SetConsoleCtrlHandler(System.IntPtr h, bool add);
[DllImport("kernel32.dll", SetLastError=true)] public static extern bool GenerateConsoleCtrlEvent(uint ev, uint group);
'@

$env:BT_SPIKE_LOG = '1'
if ($NoHandler) { $env:BT_SPIKE_NO_CTRL_HANDLER = '1' } else { Remove-Item Env:BT_SPIKE_NO_CTRL_HANDLER -ErrorAction SilentlyContinue }
"mode: $(if ($NoHandler) { 'bt-console WITHOUT its Ctrl-C handler (BT_SPIKE_NO_CTRL_HANDLER=1)' } else { 'bt-console with its Ctrl-C handler (default)' })"

# A parent that ignores Ctrl-C (SetConsoleCtrlHandler(NULL, TRUE)) passes that
# state to its children. -ResetIgnore clears it here so the target starts like
# a process launched from an ordinary interactive console.
if ($ResetIgnore) { "reset inherited Ctrl-C ignore flag: $([S1.Con]::SetConsoleCtrlHandler([IntPtr]::Zero, $false))" }
$p = Start-Process -FilePath $bt -ArgumentList '--', 'powershell.exe', '-NoProfile', '-Command', 'Start-Sleep -Seconds 300' -PassThru
$null = $p.Handle
Start-Sleep -Seconds 5
$child = @(Get-CimInstance Win32_Process -Filter "ParentProcessId=$($p.Id) AND Name='powershell.exe'")[0]
"bt-console pid=$($p.Id) running=$(-not $p.HasExited); child powershell.exe pid=$($child.ProcessId)"
$cp = [Diagnostics.Process]::GetProcessById([int]$child.ProcessId)
$null = $cp.Handle

# Join the target console, ignore Ctrl-C in this helper, then raise it there.
[void][S1.Con]::FreeConsole()
$att = [S1.Con]::AttachConsole([uint32]$p.Id)
[void][S1.Con]::SetConsoleCtrlHandler([IntPtr]::Zero, $true)
$sw = [Diagnostics.Stopwatch]::StartNew()
$sent = [S1.Con]::GenerateConsoleCtrlEvent(0, 0)
$btExited = $p.WaitForExit(10000)
$btMs = $sw.ElapsedMilliseconds
$chExited = $cp.WaitForExit(10000)
[void][S1.Con]::FreeConsole()
"AttachConsole=$att GenerateConsoleCtrlEvent(CTRL_C_EVENT)=$sent"
if ($btExited) { "bt-console exited within ${btMs} ms, exit code $($p.ExitCode) (0x$('{0:X8}' -f $p.ExitCode))" }
else { "bt-console did NOT exit within 10 s"; Stop-Process -Id $p.Id -Force }
if ($chExited) { "child exited, exit code $($cp.ExitCode) (0x$('{0:X8}' -f $cp.ExitCode))" }
else { "child did NOT exit within 10 s"; Stop-Process -Id $cp.Id -Force }
$utf8 = New-Object System.Text.UTF8Encoding $false
$lines = @([IO.File]::ReadAllLines((Join-Path $layout 'entry.log'), $utf8) | Where-Object { $_ -match " pid=$($p.Id) " })
"entry.log lines written by bt-console pid $($p.Id):"
$lines | ForEach-Object { "  $_" }
