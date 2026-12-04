# S1 check 1 (part 1): register the temporary Run value, invoke it once,
# record the GUI entry exit, the stub process and the window evidence.
$ErrorActionPreference = 'Stop'
$layout  = Join-Path $PSScriptRoot 'layout'
$gui     = Join-Path $layout 'bt-gui.exe'
$runKey  = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$name    = 'bt-spike-s1'

Add-Type -Namespace S1 -Name Win -MemberDefinition @'
public delegate bool EnumProc(System.IntPtr hwnd, System.IntPtr lp);
[DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, System.IntPtr lp);
[DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(System.IntPtr hwnd, out uint pid);
[DllImport("user32.dll")] public static extern bool IsWindowVisible(System.IntPtr hwnd);
public static System.Collections.Generic.List<string> WindowsOf(uint[] pids) {
    var found = new System.Collections.Generic.List<string>();
    EnumWindows(delegate(System.IntPtr h, System.IntPtr l) {
        uint p; GetWindowThreadProcessId(h, out p);
        if (System.Array.IndexOf(pids, p) >= 0) found.Add("hwnd=" + h + " pid=" + p + " visible=" + IsWindowVisible(h));
        return true;
    }, System.IntPtr.Zero);
    return found;
}
'@

$before = @(Get-CimInstance Win32_Process -Filter "Name='bt-console.exe' OR Name='bt-gui.exe'")
"pre-existing bt-console/bt-gui processes: $($before.Count)"

Set-ItemProperty -Path $runKey -Name $name -Value ('"{0}"' -f $gui)
$registered = (Get-ItemProperty -Path $runKey -Name $name).$name
"Run value '$name' registered. Value length: $($registered.Length) chars; equals quoted layout bt-gui.exe path: $($registered -eq ('"{0}"' -f $gui))"

# Invoke the registered command exactly as stored (stands in for a logon launch).
$sw = [Diagnostics.Stopwatch]::StartNew()
$p = Start-Process -FilePath $registered.Trim('"') -PassThru
$null = $p.Handle
$exited = $p.WaitForExit(5000)
$sw.Stop()
"bt-gui pid=$($p.Id) exited_within_5s=$exited exit_code=$($p.ExitCode) wait_ms=$($sw.ElapsedMilliseconds)"

Start-Sleep -Seconds 2
$stub = @(Get-CimInstance Win32_Process -Filter "Name='bt-console.exe'" |
    Where-Object { $_.ParentProcessId -eq $p.Id -and $before.ProcessId -notcontains $_.ProcessId })
if ($stub.Count -ne 1) { "FAIL: expected exactly one stub child of bt-gui, found $($stub.Count)"; exit 1 }
$stub = $stub[0]
"stub pid=$($stub.ProcessId) ppid=$($stub.ParentProcessId) created=$($stub.CreationDate.ToUniversalTime().ToString('o'))"
"stub exe is in layout: $($stub.ExecutablePath -eq (Join-Path $layout 'bt-console.exe'))"
"stub command line ends with: $($stub.CommandLine.Substring($stub.CommandLine.Length - 22))"
"bt-gui still running: $([bool](Get-Process -Id $p.Id -ErrorAction SilentlyContinue))"

$wins = [S1.Win]::WindowsOf([uint32[]]@($stub.ProcessId, $p.Id))
"top-level windows owned by bt-gui/stub pids: $($wins.Count)"
$wins | ForEach-Object { "  $_" }
"stub MainWindowHandle: $((Get-Process -Id $stub.ProcessId).MainWindowHandle)"
$kids = @(Get-CimInstance Win32_Process -Filter "ParentProcessId=$($stub.ProcessId)")
"child processes of stub (console hosts): $($kids.Count)"
foreach ($k in $kids) {
    $kw = [S1.Win]::WindowsOf([uint32[]]@($k.ProcessId))
    "  $($k.Name) pid=$($k.ProcessId) args='$(($k.CommandLine -split ' ',2)[1])' windows=$($kw.Count) $($kw -join '; ')"
}

@{ guiPid = $p.Id; stubPid = $stub.ProcessId; startedUtc = (Get-Date).ToUniversalTime().ToString('o') } |
    ConvertTo-Json | Set-Content -Path (Join-Path $PSScriptRoot 'check1-state.json') -Encoding ascii
"state saved; stub left running for the 10-minute survival check"
