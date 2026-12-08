param([Parameter(Mandatory)] [ValidateSet('old', 'new')] [string] $Build)
# PR #17407 e2e on one Windows runner: the build under test is installed (service + CM) and the
# same installation is the controller, connected over direct IP to 127.0.0.1.
#  1. screenshot: a direct-IP probe asks for display 0 and for display 7 (which does not exist).
#  2. virtual display: the controller opens Display Settings > Virtual display, the CM then turns
#     keyboard/mouse off, and the controller clicks "+" in the menu that is still open. Then the CM
#     turns it back on and the controller clicks "+" in a freshly opened menu (positive control).
$ErrorActionPreference = 'Stop'
$out = "$env:RUNNER_TEMP\e2e-out"
New-Item -ItemType Directory -Force $out, "$out\shots", "$out\uia", "$out\logs" | Out-Null
function Step($n) { Write-Output "`n===== $n  $(Get-Date -Format o)" }
function Result($k, $v) { $line = "RESULT $Build $k = $v"; Write-Output $line; Add-Content "$out\results.txt" $line }

Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Drawing, System.Windows.Forms
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class In {
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint f, int dx, int dy, uint d, UIntPtr e);
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    public static string Rect(IntPtr h) { RECT r; GetWindowRect(h, out r); return r.L + "," + r.T + "," + r.R + "," + r.B; }
    public static void Move(int x, int y) {
        SetCursorPos(x - 3, y); System.Threading.Thread.Sleep(60);
        SetCursorPos(x, y); mouse_event(1, 1, 0, 0, UIntPtr.Zero); mouse_event(1, -1, 0, 0, UIntPtr.Zero);
    }
    public static void Click(int x, int y) {
        Move(x, y); System.Threading.Thread.Sleep(200);
        mouse_event(2, 0, 0, 0, UIntPtr.Zero); System.Threading.Thread.Sleep(80); mouse_event(4, 0, 0, 0, UIntPtr.Zero);
    }
}
'@
[In]::SetProcessDPIAware() | Out-Null

$script:shotN = 0
function Shot($name) {
    $script:shotN++
    try {
        $b = [System.Windows.Forms.SystemInformation]::VirtualScreen
        $bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height
        $g = [System.Drawing.Graphics]::FromImage($bmp)
        $g.CopyFromScreen($b.Left, $b.Top, 0, 0, $bmp.Size)
        $bmp.Save(("$out\shots\{0:D2}-$name.png" -f $script:shotN), [System.Drawing.Imaging.ImageFormat]::Png)
        $g.Dispose(); $bmp.Dispose()
    } catch { Write-Output "screenshot $name failed: $_" }
}

$AE = [System.Windows.Automation.AutomationElement]
$TW = [System.Windows.Automation.TreeWalker]::RawViewWalker
function Get-Tree($root, $maxDepth = 40) {
    $acc = New-Object System.Collections.Generic.List[object]
    $stack = New-Object System.Collections.Stack
    $stack.Push(@($root, 0))
    while ($stack.Count -gt 0) {
        $item = $stack.Pop(); $el = $item[0]; $d = $item[1]
        $acc.Add(@($el, $d))
        if ($d -ge $maxDepth) { continue }
        $kids = New-Object System.Collections.Generic.List[object]
        try { $c = $TW.GetFirstChild($el) } catch { $c = $null }
        while ($null -ne $c) { $kids.Add($c); try { $c = $TW.GetNextSibling($c) } catch { $c = $null } }
        for ($i = $kids.Count - 1; $i -ge 0; $i--) { $stack.Push(@($kids[$i], ($d + 1))) }
    }
    return , $acc
}
function Desc($el, $d = 0) {
    try {
        $c = $el.Current; $r = $c.BoundingRectangle
        ('  ' * $d) + ('{0} name="{1}" help="{2}" class="{3}" rect=({4},{5},{6},{7}) enabled={8} pid={9}' -f `
            $c.ControlType.ProgrammaticName, $c.Name, $c.HelpText, $c.ClassName, [int]$r.X, [int]$r.Y, `
            [int]$r.Width, [int]$r.Height, $c.IsEnabled, $c.ProcessId)
    } catch { ('  ' * $d) + "<gone: $_>" }
}
function Dump($root, $file) {
    if ($null -eq $root) { "<no element>" | Set-Content "$out\uia\$file.txt"; return }
    $lines = foreach ($p in (Get-Tree $root)) { Desc $p[0] $p[1] }
    $lines | Set-Content "$out\uia\$file.txt"
}
function Top-Windows { $AE::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children, [System.Windows.Automation.Condition]::TrueCondition) }
function Dump-Top($file) { (Top-Windows | ForEach-Object { Desc $_ }) | Set-Content "$out\uia\$file.txt" }
function Find-El($root, [scriptblock] $pred, $timeoutSec = 10) {
    $deadline = (Get-Date).AddSeconds($timeoutSec)
    do {
        if ($null -ne $root) {
            foreach ($p in (Get-Tree $root)) {
                try { if (& $pred $p[0].Current) { return $p[0] } } catch {}
            }
        }
        Start-Sleep -Milliseconds 700
    } while ((Get-Date) -lt $deadline)
    return $null
}
function Center($el) { $r = $el.Current.BoundingRectangle; return @([int]($r.X + $r.Width / 2), [int]($r.Y + $r.Height / 2)) }
function Click-El($el) { $xy = Center $el; [In]::Click($xy[0], $xy[1]) }
function Hover-El($el) { $xy = Center $el; [In]::Move($xy[0], $xy[1]) }
function Invoke-El($el) {
    try {
        $el.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
        return 'uia-invoke'
    } catch {
        Click-El $el
        return 'mouse-click'
    }
}
function Rd-Procs {
    Get-CimInstance Win32_Process -Filter "Name='rustdesk.exe'" | ForEach-Object {
        "pid=$($_.ProcessId) ppid=$($_.ParentProcessId) session=$($_.SessionId) cmd=$($_.CommandLine)"
    }
}
function Cm-Pids { @(Get-CimInstance Win32_Process -Filter "Name='rustdesk.exe'" | Where-Object { $_.CommandLine -match '--cm' } | ForEach-Object { [int]$_.ProcessId }) }
function Find-Top([scriptblock] $pred, $timeoutSec = 30) {
    $deadline = (Get-Date).AddSeconds($timeoutSec)
    do {
        foreach ($w in (Top-Windows)) { try { if (& $pred $w) { return $w } } catch {} }
        Start-Sleep 1
    } while ((Get-Date) -lt $deadline)
    return $null
}
$peerDir = "$env:APPDATA\RustDesk\config\peers"
function Vd-Option {
    $f = Get-ChildItem -LiteralPath $peerDir -Filter '127.0.0.1*.toml' -Force -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($null -eq $f) { return '<no peer file>' }
    $m = Select-String -LiteralPath $f.FullName -Pattern "^\s*virtual-display\s*=\s*['""]([^'""]*)['""]"
    if ($null -eq $m) { return '<unset>' }
    return "'" + $m.Matches[0].Groups[1].Value + "'"
}

Step "configure ($Build) before install"
Write-Output "session: $((Get-Process -Id $PID).SessionId) user: $(whoami)"
try { query user 2>&1 | Out-String | Write-Output } catch { Write-Output "query user: $_" }
$pw = 'Rd' + [guid]::NewGuid().ToString('N').Substring(0, 12)
Write-Output "::add-mask::$pw"
$utf8 = New-Object System.Text.UTF8Encoding($false)
$opts = @"
[options]
direct-server = 'Y'
custom-rendezvous-server = '127.0.0.1'
verification-method = 'use-permanent-password'
approve-mode = 'password'
"@
$sysRoot = 'C:\Windows\ServiceProfiles\LocalService\AppData\Roaming\RustDesk'
foreach ($cfg in "$sysRoot\config", "$env:APPDATA\RustDesk\config") {
    New-Item -ItemType Directory -Force $cfg | Out-Null
    [IO.File]::WriteAllText("$cfg\RustDesk.toml", "password = '$pw'`n", $utf8)
    [IO.File]::WriteAllText("$cfg\RustDesk2.toml", $opts, $utf8)
}

Step "install"
$p = Start-Process -FilePath (Resolve-Path build\rustdesk.exe) -ArgumentList '--silent-install' -PassThru
if (-not $p.WaitForExit(240000)) { Write-Output 'silent install still running after 240 s' }
$deadline = (Get-Date).AddSeconds(180)
while (-not (Get-NetTCPConnection -LocalPort 21118 -State Listen -ErrorAction SilentlyContinue)) {
    if ((Get-Date) -gt $deadline) { Write-Output 'no listener on 21118'; break }
    Start-Sleep 2
}
Get-Service RustDesk -ErrorAction SilentlyContinue | Format-List Name, Status | Out-String | Write-Output
Rd-Procs
Start-Sleep 5
Shot 'installed'

Step "1. screenshot probe"
$env:RD_PW = $pw
$probe = python e2e\shot_probe.py $out
$probe | Set-Content "$out\probe.json"
Write-Output $probe
try {
    $j = $probe | ConvertFrom-Json
    Result 'probe_login' $j.login
    Result 'probe_video' $j.video
    foreach ($d in '0', '7') {
        $r = $j.screenshot.$d
        if ($null -eq $r) { Result "screenshot_display_$d" 'no reply within 20 s' }
        else { Result "screenshot_display_$d" ("sid={0} png_bytes={1} msg='{2}' after={3}s" -f $r.sid, $r.png_bytes, $r.msg, $r.after_s) }
    }
} catch { Result 'probe' "unparsable: $_" }
Start-Sleep 5

Step "2. explore: connect the controller"
$exe = "$env:ProgramFiles\RustDesk\rustdesk.exe"
Start-Process -FilePath $exe -ArgumentList '--connect', '127.0.0.1', '--password', $pw
try {
    $ctl = Find-Top { param($w) $w.Current.Name -like '*127.0.0.1*' -and (Cm-Pids) -notcontains $w.Current.ProcessId } 60
    $cm = Find-Top { param($w) (Cm-Pids) -contains $w.Current.ProcessId } 60
    Start-Sleep 15
    $cmH = [IntPtr]$cm.Current.NativeWindowHandle
    $ctlH = [IntPtr]$ctl.Current.NativeWindowHandle
    Write-Output "ctl hwnd=$ctlH rect=$([In]::Rect($ctlH)); cm hwnd=$cmH rect=$([In]::Rect($cmH))"
    Shot 'connected'
    [In]::ShowWindow($cmH, 4) | Out-Null
    [In]::SetWindowPos($cmH, [IntPtr](-1), 730, 100, 0, 0, 0x11) | Out-Null
    Start-Sleep 2
    Write-Output "cm rect after restore: $([In]::Rect($cmH))"
    Shot 'cm-restored'
    [In]::Click(476, 66)
    Start-Sleep 2
    Shot 'menu-open'
    for ($y = 96; $y -le 600; $y += 24) {
        [In]::Move(560, $y)
        Start-Sleep -Milliseconds 700
        Shot "sweep-y$y"
    }
} catch {
    Write-Output "UI flow stopped: $_"
    Write-Output $_.ScriptStackTrace
    Shot 'error'
}

Step "collect"
foreach ($pair in @(@("$sysRoot\log", 'service-log'), @("$env:APPDATA\RustDesk\log", 'user-log'), @($peerDir, 'peers'))) {
    if (Test-Path -LiteralPath $pair[0]) { Copy-Item -LiteralPath $pair[0] -Destination "$out\logs\$($pair[1])" -Recurse -Force }
}
Get-ChildItem -LiteralPath "$out\logs" -Recurse -File -Force | ForEach-Object {
    Select-String -LiteralPath $_.FullName -Pattern 'virtual display|toggle_virtual|ToggleVirtualDisplay|plug|screenshot|permission' -ErrorAction SilentlyContinue |
        Select-Object -First 40 | ForEach-Object { "$($_.Filename):$($_.LineNumber): $($_.Line)" }
}
Step "results"
Get-Content "$out\results.txt"
