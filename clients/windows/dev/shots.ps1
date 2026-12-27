# Takes a picture of every state of the UI:
#   shots.ps1 <crabplay-windows-states.exe> <directory>
param([string]$App, [string]$Out)
$ErrorActionPreference = "Stop"

Add-Type -AssemblyName System.Drawing, UIAutomationClient, UIAutomationTypes
Add-Type -Namespace Win -Name Api -MemberDefinition @"
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(System.IntPtr c);
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern bool SetForegroundWindow(System.IntPtr w);
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern bool SetWindowPos(System.IntPtr w, System.IntPtr after, int x, int y, int cx, int cy, uint flags);
[System.Runtime.InteropServices.StructLayout(System.Runtime.InteropServices.LayoutKind.Sequential, CharSet = System.Runtime.InteropServices.CharSet.Unicode)]
struct HighContrast { public int Size; public int Flags; public string Scheme; }
[System.Runtime.InteropServices.DllImport("user32.dll", CharSet = System.Runtime.InteropServices.CharSet.Unicode)] static extern bool SystemParametersInfoW(int action, int size, ref HighContrast c, int flags);
public static void Contrast(bool on) {
    var c = new HighContrast { Flags = on ? 1 : 0, Scheme = "High Contrast Black" };
    c.Size = System.Runtime.InteropServices.Marshal.SizeOf(c);
    SystemParametersInfoW(0x43, c.Size, ref c, 3);
}
[System.Runtime.InteropServices.DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(System.IntPtr w, int a, int[] r, int size);
"@
[void][Win.Api]::SetProcessDpiAwarenessContext(-4)
New-Item -ItemType Directory -Force $Out | Out-Null

$failed = @()
# $Press: the name of a button to press before.
function Shot([string]$Name, [string[]]$Arguments, [string]$Press) {
    $p = Start-Process $App -ArgumentList $Arguments -PassThru -RedirectStandardError "$Out/$Name.txt"
    for ($i = 0; $i -lt 100 -and $p.MainWindowHandle -eq 0; $i++) { Start-Sleep -Milliseconds 100; $p.Refresh() }
    # Topmost and at the top: the screen is small.
    [void][Win.Api]::SetWindowPos($p.MainWindowHandle, -1, 10, 0, 0, 0, 1)
    [void][Win.Api]::SetForegroundWindow($p.MainWindowHandle)
    Start-Sleep -Milliseconds 2500
    $p.Refresh()
    if ($p.HasExited) { $script:failed += $Name; return }
    if ($Press) {
        $named = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::NameProperty, $Press)
        $window = [System.Windows.Automation.AutomationElement]::FromHandle($p.MainWindowHandle)
        $window.FindFirst("Descendants", $named).GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
        Start-Sleep 1
    }
    $r = [int[]]::new(4)
    [void][Win.Api]::DwmGetWindowAttribute($p.MainWindowHandle, 9, $r, 16)
    $picture = [Drawing.Bitmap]::new($r[2] - $r[0], $r[3] - $r[1])
    $g = [Drawing.Graphics]::FromImage($picture)
    $g.CopyFromScreen($r[0], $r[1], 0, 0, $picture.Size)
    $picture.Save("$Out/$Name.png")
    $g.Dispose(); $picture.Dispose()
    Stop-Process $p
    $p.WaitForExit()
    if ((Get-Item "$Out/$Name.txt").Length -eq 0) { Remove-Item "$Out/$Name.txt" }
}

$themes = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"
$access = "HKCU:\Software\Microsoft\Accessibility"
New-Item -Force $themes, $access | Out-Null
$states = @("searching", "nothing-found", "one", "several", "undecided", "away", "many", "notes", "twins", "speaker",
    "nearby-failed", "no-ffmpeg", "installing", "not-installed", "address", "added", "added-only", "added-away",
    "share", "share-closed", "connecting", "connecting-firewall", "connecting-long", "allow", "allow-long", "pin", "pin-again", "playing",
    "music", "player", "player-paused", "player-loading", "player-music", "player-plain", "player-reconnecting",
    "sharing-details", "sharing-soon", "sharing-behind", "slow", "lowered", "reconnecting", "error",
    "error-details", "refused", "blocked", "taken", "not-playable", "method-failed", "method-blocked",
    "only-music", "ended-by-receiver", "continue", "continue-method", "settings")
$options = "How to connect to Living Room"

foreach ($light in 1, 0) {
    Set-ItemProperty $themes AppsUseLightTheme $light -Type DWord
    Set-ItemProperty $themes SystemUsesLightTheme $light -Type DWord
    $theme = @("dark", "light")[$light]
    foreach ($s in $states) { Shot "$s-$theme" @($s) }
    Shot "methods-$theme" @("methods") $options
    Shot "speaker-methods-$theme" @("speaker") "How to connect to Kitchen speaker"
}
Set-ItemProperty $themes AppsUseLightTheme 1 -Type DWord
Shot "methods-narrow" @("methods", "340", "560") $options
foreach ($s in "notes", "twins", "speaker", "share", "player", "player-plain", "sharing-soon", "sharing-details", "settings",
    "not-installed", "blocked", "not-playable", "method-blocked", "continue", "continue-method", "connecting-long", "error-details") {
    Shot "$s-narrow" @($s, "340", "560")
    Shot "$s-wide" @($s, "980", "700")
}
Set-ItemProperty $access TextScaleFactor 200 -Type DWord
Shot "methods-large-text" @("methods") $options
foreach ($s in "notes", "twins", "speaker", "many", "nothing-found", "no-ffmpeg", "not-installed", "share", "allow-long", "pin", "player", "slow",
    "sharing-soon", "sharing-details", "settings", "not-playable", "method-blocked", "continue", "continue-method", "error-details") {
    Shot "$s-large-text" @($s)
}
Set-ItemProperty $access TextScaleFactor 100 -Type DWord
Shot "methods-rtl" @("methods", "rtl") $options
foreach ($s in "notes", "share", "pin", "player", "slow", "sharing-details", "settings", "error-details") {
    Shot "$s-rtl" @($s, "rtl")
}
[Win.Api]::Contrast($true)
Start-Sleep 2
Shot "methods-contrast" @("methods") $options
foreach ($s in "notes", "no-ffmpeg", "share", "pin", "player", "player-plain", "sharing-details", "slow", "settings", "error-details") { Shot "$s-contrast" @($s) }
[Win.Api]::Contrast($false)
if ($failed) { throw "These did not run: $failed" }
