param([string]$Package, [string]$Out)
$ErrorActionPreference = "Continue"
New-Item -ItemType Directory -Force $Out | Out-Null
$Out = (Resolve-Path $Out).Path
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Windows.Forms, System.Drawing
Add-Type -Namespace Win -Name Api2 -MemberDefinition @"
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(System.IntPtr c);
[System.Runtime.InteropServices.DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(System.IntPtr w, int a, int[] r, int size);
"@
[void][Win.Api2]::SetProcessDpiAwarenessContext(-4)
$ui = [System.Windows.Automation.AutomationElement]
$fake = "$Out/fake"; New-Item -ItemType Directory -Force $fake | Out-Null
$env:FAKE_TV = $fake
$tv = Start-Process cargo -ArgumentList "test","-p","crabplay-core","--lib","fake_tv","--","--ignored","--nocapture" -PassThru -RedirectStandardError "$Out/fake.txt" -RedirectStandardOutput "$Out/fake-out.txt"
for ($i = 0; $i -lt 600 -and -not (Test-Path "$fake/pin.txt"); $i++) { Start-Sleep 1 }
Start-Sleep 1
$address = Get-Content "$fake/tv.txt"; $pinned = Get-Content "$fake/pin.txt"
"tv $address pin $pinned"
$config = "$Out/config"; New-Item -ItemType Directory -Force $config | Out-Null
$env:CRABPLAY_CONFIG_DIR = $config
$env:CRABPLAY_FFMPEG = ""
$env:CRABPLAY_LOG = "info"
$script:n = 0
function Shot([string]$Name) {
    $script:n++
    $app.Refresh()
    $r = [int[]]::new(4)
    [void][Win.Api2]::DwmGetWindowAttribute($app.MainWindowHandle, 9, $r, 16)
    if ($r[2] -le $r[0]) { "no window for $Name"; return }
    $p = [Drawing.Bitmap]::new($r[2] - $r[0], $r[3] - $r[1])
    $g = [Drawing.Graphics]::FromImage($p)
    $g.CopyFromScreen($r[0], $r[1], 0, 0, $p.Size)
    $p.Save(("$Out/{0:d2}-$Name.png" -f $script:n))
    $g.Dispose(); $p.Dispose()
    "shot $Name; title: $($app.MainWindowTitle); fake: $((Get-Content "$fake/state.txt")[0])"
}
function Start-It([string]$Address) {
    $Address | Set-Content "$config/windows.txt"
    $script:app = Start-Process "$Package/crabplay-windows.exe" -PassThru -RedirectStandardError "$Out/app-$($script:n).txt"
    for ($i = 0; $app.MainWindowHandle -eq 0 -and $i -lt 100; $i++) { Start-Sleep -Milliseconds 100; $app.Refresh() }
    $script:window = $ui::FromHandle($app.MainWindowHandle)
}
function Look([string]$Name, $Pattern, [int]$Seconds = 15) {
    $all = [System.Windows.Automation.Condition]::TrueCondition
    $until = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $until) {
        foreach ($e in $window.FindAll("Descendants", $all)) {
            try {
                if ($e.Current.Name -notlike $Name -or -not $e.Current.IsEnabled) { continue }
                if (-not $Pattern) { return $e }
                $found = $null
                if ($e.TryGetCurrentPattern($Pattern::Pattern, [ref]$found)) { return $found }
            } catch {}
        }
        Start-Sleep -Milliseconds 100
    }
    Write-Host "NOT FOUND: $Name"
}
function Press([string]$Name, [int]$Seconds = 15) {
    $b = Look $Name ([System.Windows.Automation.InvokePattern]) $Seconds
    if ($b) { $b.Invoke() }
}
function Choose-File([string]$File) {
    [void](Look "File name:")
    Start-Sleep 1
    [System.Windows.Forms.SendKeys]::SendWait(($File -replace "[+^%~(){}]", '{$0}'))
    Start-Sleep 1
    [System.Windows.Forms.SendKeys]::SendWait("{ENTER}")
}
"address=$address`nhardware-encoding=false" | Out-Null

"--- first run without ffmpeg: install it"
Start-It "address=$address"
Start-Sleep 2; Shot "no-ffmpeg"
Press "Install ffmpeg"
Start-Sleep 3; Shot "installing"
$t = Get-Date
[void](Look "Share screen" ([System.Windows.Automation.InvokePattern]) 240)
"installed after $(((Get-Date) - $t).TotalSeconds) s"
Start-Sleep 1; Shot "installed"
"focus: $($ui::FocusedElement.Current.Name)"

$ff = (Get-ChildItem "$env:LOCALAPPDATA\Microsoft\WinGet" -Recurse -Filter ffmpeg.exe | Select-Object -Last 1).FullName
$video = "$Out\Holiday in Rome.mp4"
& $ff -loglevel error -f lavfi -i testsrc2=size=1280x720:rate=30 -f lavfi -i sine -t 90 -pix_fmt yuv420p -preset ultrafast -y $video

"--- play"
Press "Play a video"
Choose-File $video
Start-Sleep -Milliseconds 400; Shot "connecting"
[void](Look "Playing on*")
Start-Sleep 4; Shot "playing"
$d = Look "Details" ([System.Windows.Automation.ExpandCollapsePattern])
if ($d) { $d.Expand() }
Start-Sleep 2; Shot "details"
"" | Set-Content "$fake/slow"
Start-Sleep 9; Shot "slow"
Remove-Item "$fake/slow"
"" | Set-Content "$fake/vanish"
[void](Look "Reconnecting*" $null 30)
Shot "reconnecting"
[void](Look "Playing on*" $null 40)
Start-Sleep 2; Shot "back"
Press "Stop"
[void](Look "Play a video" ([System.Windows.Automation.InvokePattern]))
Start-Sleep 1; Shot "stopped"
Get-Content "$fake/state.txt"

"--- share"
Press "Share screen"
Start-Sleep 4; Shot "share"
$items = $window.FindAll("Descendants", [System.Windows.Automation.Condition]::TrueCondition) | % { "$($_.Current.ControlType.ProgrammaticName) $($_.Current.Name)" }
$items -join "`n"
Press "Share to*"
Start-Sleep 8; Shot "sharing"
Press "Details" 2
Start-Sleep 1; Shot "sharing-details"
Press "Stop" 2
Start-Sleep 2

"--- close while it plays"
Press "Play a video"
Choose-File $video
[void](Look "Playing on*")
Start-Sleep 2
[void]$app.CloseMainWindow()
"ended: $($app.WaitForExit(10000)) code $($app.ExitCode)"
Get-Content "$fake/state.txt"
Get-Content "$config/windows.txt"

"--- PIN"
Start-It "address=$pinned"
Start-Sleep 2
Press "Play a video"
Choose-File $video
[void](Look "PIN shown on*" $null 20)
Start-Sleep 1; Shot "pin"
[System.Windows.Forms.SendKeys]::SendWait("9a999")
Start-Sleep 1; Shot "pin-typed"
[System.Windows.Forms.SendKeys]::SendWait("{ENTER}")
Start-Sleep 1; Shot "pin-sent"
[void](Look "That PIN*" $null 20)
Start-Sleep 1; Shot "pin-again"
"focus: $($ui::FocusedElement.Current.Name)"
[System.Windows.Forms.SendKeys]::SendWait("1234{ENTER}")
Start-Sleep 5; Shot "after-pin"
Get-Content "$fake/state.txt"
[void]$app.CloseMainWindow()
"ended: $($app.WaitForExit(10000)) code $($app.ExitCode)"
"" | Set-Content "$fake/over"
Start-Sleep 1
Remove-Item $video
Get-Content "$Out/app-*.txt" -Tail 60
exit 0
