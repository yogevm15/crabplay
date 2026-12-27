# Uses the packaged app like a user, through UI Automation as a screen reader
# does, and fails if it does not do what it should:
#   try.ps1 <directory of the package> [crabplay-windows-listen.exe] [crabplay-windows-states.exe]
param([string]$Package, [string]$Listen, [string]$States)
$ErrorActionPreference = "Stop"
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Windows.Forms, System.Drawing
Add-Type -Namespace Win -Name Input -MemberDefinition @"
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern bool SetForegroundWindow(System.IntPtr w);
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern System.IntPtr GetForegroundWindow();
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern void mouse_event(uint flags, int x, int y, uint data, System.UIntPtr extra);
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern void keybd_event(byte key, byte scan, uint flags, System.UIntPtr extra);

[System.Runtime.InteropServices.StructLayout(System.Runtime.InteropServices.LayoutKind.Sequential)]
struct Contact {
    public uint Type, Id, Frame, Flags; public System.IntPtr Device, Window;
    public int X, Y, XFine, YFine, XRaw, YRaw, XFineRaw, YFineRaw;
    public uint Time, History; public int Data; public uint Keys; public ulong Counter; public int Change;
    public uint TouchFlags, TouchMask;
    public int Left, Top, Right, Bottom, LeftRaw, TopRaw, RightRaw, BottomRaw;
    public uint Orientation, Pressure;
}
[System.Runtime.InteropServices.DllImport("user32.dll", SetLastError = true)] static extern bool InitializeTouchInjection(uint most, uint mode);
[System.Runtime.InteropServices.DllImport("user32.dll", SetLastError = true)] static extern bool InjectTouchInput(uint count, ref Contact contact);
static void Inject(uint flags, int x, int y) {
    var c = new Contact { Type = 2, Flags = flags, X = x, Y = y };
    if (!InjectTouchInput(1, ref c)) throw new System.ComponentModel.Win32Exception();
}
// A finger goes from one place to the other within a second and stays there for
// as long. Windows takes one that says nothing for one that is gone.
public static void FingerDown(int from, int to, int y) {
    if (!InitializeTouchInjection(1, 3)) throw new System.ComponentModel.Win32Exception();
    Inject(0x10006, from, y);
    for (int i = 1; i <= 80; i++) {
        System.Threading.Thread.Sleep(25);
        Inject(0x20006, from + (to - from) * System.Math.Min(i, 40) / 40, y);
    }
}
public static void FingerUp(int x, int y) { Inject(0x40000, x, y); }
"@
$ui = [System.Windows.Automation.AutomationElement]
trap {
    [Win.Input]::mouse_event(4, 0, 0, 0, 0)
    $_.ScriptStackTrace
    Get-Content "$config/log.txt", "$config/said.txt" -ErrorAction Ignore
    # What was on the screen, beside the pictures that CI keeps.
    New-Item -ItemType Directory -Force shots | Out-Null
    $screen = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
    $picture = [System.Drawing.Bitmap]::new($screen.Width, $screen.Height)
    [System.Drawing.Graphics]::FromImage($picture).CopyFromScreen(0, 0, 0, 0, $picture.Size)
    $picture.Save("$PWD/shots/try-failed.png")
    break
}

# A receiver that takes connections and never answers, and one that is off.
$silent = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
$silent.Start()
$off = "127.0.0.1:9"
$config = "$PSScriptRoot/../../../target/crabplay-try"
Remove-Item -Recurse -Force $config -ErrorAction Ignore
$config = (New-Item -ItemType Directory $config).FullName
$env:CRABPLAY_CONFIG_DIR = $config
# Nothing gets as far as using it.
$env:CRABPLAY_FFMPEG = "C:\Windows\System32\where.exe"

function Start-App([string]$Address) {
    if ($Address) { "address=$Address" | Set-Content "$config/windows.txt" }
    $script:app = Start-Process "$Package/crabplay-windows.exe" -PassThru -RedirectStandardError "$config/log.txt"
    Wait-Window
}

# One state of the UI, without anything behind it.
function Start-State([string]$Name) {
    $script:app = Start-Process $States $Name -PassThru -RedirectStandardOutput "$config/did.txt"
    Wait-Window
    Use-Keyboard
}

# What the app was told to do since the last time.
function Test-Did([string]$Expected) {
    Start-Sleep 1
    $did = @(Get-Content "$config/did.txt" | Select-Object -Skip $script:seen)
    $script:seen += $did.Count
    # A slider that is dragged says so many times.
    $did = ($did | Get-Unique) -join ", "
    if ($did -ne $Expected) { throw "The app was told '$did' and not '$Expected'" }
}

function Wait-Window {
    for ($i = 0; $app.MainWindowHandle -eq 0; $i++) {
        if ($app.HasExited -or $i -gt 100) { throw "The app does not start" }
        Start-Sleep -Milliseconds 100
        $app.Refresh()
    }
    $script:window = $ui::FromHandle($app.MainWindowHandle)
}

# The control called $Name that can be used, with what $Pattern does.
function Find([string]$Name, $Pattern) {
    $all = [System.Windows.Automation.Condition]::TrueCondition
    for ($i = 0; $i -lt 150; $i++) {
        $names = [Collections.Generic.List[string]]::new()
        foreach ($e in $window.FindAll("Descendants", $all)) {
            $names.Add($e.Current.Name)
            $found = $null
            if ($e.Current.Name -ne $Name -or -not $e.Current.IsEnabled) { continue }
            if (-not $Pattern) { return $e }
            if ($e.TryGetCurrentPattern($Pattern::Pattern, [ref]$found)) { return $found }
        }
        Start-Sleep -Milliseconds 100
    }
    throw "There is no '$Name', but: $($names -join ' | ')"
}

# Where the slider is, once a new window has put everything in its place.
function Get-Slider {
    for ($i = 0; $i -lt 50; $i++) {
        $place = (Find "Position").Current.BoundingRectangle
        $still = if ($place -eq $last) { $still + 1 } else { 0 }
        if ($still -ge 5) { return $place }
        $last = $place
        Start-Sleep -Milliseconds 200
    }
    throw "The slider does not stand still"
}

function Press([string]$Name) {
    (Find $Name ([System.Windows.Automation.InvokePattern])).Invoke()
}

# Lets the window have what is typed.
function Use-Keyboard {
    for ($i = 0; [Win.Input]::GetForegroundWindow() -ne $app.MainWindowHandle; $i++) {
        if ($i -gt 30) { throw "The window does not come to the front" }
        Start-Sleep -Milliseconds 200
        # It mostly comes by itself. The Alt key would open its menu then.
        if ($i -lt 10) { continue }
        # Windows lets only a program do this that was just used.
        [System.Windows.Forms.SendKeys]::SendWait("%")
        [void][Win.Input]::SetForegroundWindow($app.MainWindowHandle)
    }
}

# What has the keyboard.
function Test-Focus([string]$Name) {
    for ($i = 0; $i -lt 50; $i++) {
        $focused = $ui::FocusedElement.Current
        if ($focused.Name -eq $Name) { return }
        Start-Sleep -Milliseconds 100
    }
    throw "The keyboard is at '$($focused.Name)' ($($focused.ClassName)) and not at '$Name'"
}

# Whether the Tab key gets there.
function Test-Tab([string]$Name) {
    $passed = foreach ($i in 1..12) {
        [System.Windows.Forms.SendKeys]::SendWait("{TAB}")
        Start-Sleep -Milliseconds 200
        $focused = $ui::FocusedElement.Current.Name
        if ($focused -eq $Name) { return }
        $focused
    }
    throw "The Tab key does not get to '$Name', but: $($passed -join ' | ')"
}

function Stop-App {
    [void]$app.CloseMainWindow()
    if (-not $app.WaitForExit(10000)) { throw "The app does not end" }
    if ($app.ExitCode -ne 0) { throw "The app ended with $($app.ExitCode)" }
}

Start-App $off
if ($Listen) {
    $listener = Start-Process $Listen $app.MainWindowHandle -PassThru -RedirectStandardOutput "$config/said.txt"
    for ($i = 0; -not (Select-String -Quiet "Listening" "$config/said.txt"); $i++) {
        if ($i -gt 100) { throw "It does not listen" }
        Start-Sleep -Milliseconds 100
    }
}
# It uses its own Windows App Runtime and no installed one.
$app.Modules | Where-Object ModuleName -in "Microsoft.ui.xaml.dll", "Microsoft.WindowsAppRuntime.dll" | ForEach-Object {
    $_.FileName
    if (-not $_.FileName.StartsWith((Resolve-Path $Package))) { throw "That is not the app's own" }
}
# The keyboard is at the first thing to do from the start.
Use-Keyboard
[System.Windows.Forms.SendKeys]::SendWait("{ENTER}")
Press "Share to $off"
[void](Find "Try again")
Test-Focus "Try again"
if ($Listen) {
    Start-Sleep 1
    Stop-Process $listener
    $said = Get-Content -Raw "$config/said.txt"
    foreach ($text in "Listening", "Connecting to $off", "isn't responding. Make sure") {
        if (-not $said.Contains($text)) { throw "Screen readers were not told '$text', but: $said" }
    }
}
Press "Details"
Press "Copy"
Start-Sleep 1
if ((Get-Clipboard -Raw) -notmatch $off) { throw "It copied: $(Get-Clipboard -Raw)" }
# A window can be closed with a dialog in it.
Press "Connect by address"
[void](Find "IP address")
Stop-App
Start-App
# What belongs to one in the list, and the end of the page.
Use-Keyboard
Test-Tab "Remove $off"
Test-Tab "Look for Miracast devices nearby. For TVs not on your network. Opens casting in Windows."
Press "Settings"
(Find "Send the sound of videos" ([System.Windows.Automation.TogglePattern])).Toggle()
Stop-App
if (-not (Select-String -Quiet "sound=false" "$config/windows.txt")) { throw "It forgot a setting" }

# A file. Closing the window ends the session, which is still connecting.
$file = "$config\video.mp4"
"Not a video" | Set-Content $file
$address = "$($silent.LocalEndpoint)"
Start-App $address
Press "Play a video"
# The dialog of Windows, with the keyboard in the file's name.
[void](Find "File name:")
Start-Sleep 1
[System.Windows.Forms.SendKeys]::SendWait(($file -replace "[+^%~(){}]", '{$0}'))
Start-Sleep 1
[System.Windows.Forms.SendKeys]::SendWait("{ENTER}")
[void](Find "Connecting to $address")
Stop-App

if ($States) {
    # A file that the receiver plays.
    $script:seen = 0
    Start-State "player"
    Test-Focus "Pause"
    [System.Windows.Forms.SendKeys]::SendWait(" ")
    Test-Did "play or pause"
    [System.Windows.Forms.SendKeys]::SendWait("{RIGHT}{LEFT}")
    Test-Did "skip true, release, skip false, release"
    Press "Back 10 seconds"
    Press "Forward 10 seconds"
    Test-Did "skip false, skip true"
    # A key that is held down only moves the slider until it is released.
    $rightKey = 0x27
    foreach ($i in 1..4) { [Win.Input]::keybd_event($rightKey, 0, 1, 0); Start-Sleep -Milliseconds 50 }
    Test-Did "skip true, skip true held"
    [Win.Input]::keybd_event($rightKey, 0, 3, 0)
    Test-Did "release"
    # As Narrator and voice access do it.
    (Find "Position" ([System.Windows.Automation.RangeValuePattern])).SetValue(3000)
    Test-Did "drag"
    $slider = Get-Slider
    $y = [int]($slider.Y + $slider.Height / 2)
    $down, $up = 2, 4
    foreach ($x in 0.6, 0.7, 0.8) {
        [System.Windows.Forms.Cursor]::Position = [System.Drawing.Point]::new([int]($slider.X + $x * $slider.Width), $y)
        if ($x -eq 0.6) { [Win.Input]::mouse_event($down, 0, 0, 0, 0) }
        Start-Sleep -Milliseconds 300
    }
    Test-Did "drag with the mouse"
    [Win.Input]::mouse_event($up, 0, 0, 0, 0)
    Test-Did "release"
    # The slider has the keyboard now.
    [System.Windows.Forms.SendKeys]::SendWait(" ")
    Test-Did "play or pause"
    [System.Windows.Forms.SendKeys]::SendWait("{LEFT}")
    Test-Did "skip false, release"
    Stop-Process $app
    $app.WaitForExit()

    # The slider again, with a finger.
    $script:seen = 0
    Start-State "player"
    $slider = Get-Slider
    $y = [int]($slider.Y + $slider.Height / 2)
    $from, $to = [int]($slider.X + 0.5 * $slider.Width), [int]($slider.X + 0.8 * $slider.Width)
    [Win.Input]::FingerDown($from, $to, $y)
    [Win.Input]::FingerUp($to, $y)
    Test-Did "drag with a finger, release"
    (Find "Position" ([System.Windows.Automation.RangeValuePattern])).SetValue(3000)
    Test-Did "drag"
    Stop-Process $app
    $app.WaitForExit()

    # A lost connection must not move the keyboard to what ends the film.
    $script:seen = 0
    Start-State "player-loss"
    Test-Focus "Pause"
    [void](Find "Reconnecting to Living Room")
    Test-Focus "Pause"
    [System.Windows.Forms.SendKeys]::SendWait(" ")
    Test-Did "play or pause"
    [void](Find "Playing on Living Room")
    Test-Focus "Pause"
    Stop-Process $app
    $app.WaitForExit()

    # How to reach a receiver.
    $script:seen = 0
    Start-State "methods"
    Test-Tab "How to connect to Living Room"
    [System.Windows.Forms.SendKeys]::SendWait(" ")
    Test-Focus "Automatic (recommended). Uses what works best."
    [System.Windows.Forms.SendKeys]::SendWait("{DOWN}")
    Test-Focus "Google Cast. No PIN. The TV plays files by itself."
    [System.Windows.Forms.SendKeys]::SendWait(" ")
    Test-Did "choose Some(Cast)"
    Stop-Process $app
}
"It works."
