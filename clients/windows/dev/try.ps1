# Uses the packaged app like a user, through UI Automation as a screen reader
# does, and fails if it does not do what it should:
#   try.ps1 <directory of the package>
param([string]$Package)
$ErrorActionPreference = "Stop"
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
$ui = [System.Windows.Automation.AutomationElement]
trap { Get-Content "$config/log.txt" -ErrorAction Ignore; break }

# A receiver that takes connections and never answers, and one that is off.
$silent = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
$silent.Start()
$off = "127.0.0.1:9"
$config = Join-Path ([IO.Path]::GetTempPath()) "crabplay-try"
Remove-Item -Recurse -Force $config -ErrorAction Ignore
New-Item -ItemType Directory $config | Out-Null
$env:CRABPLAY_CONFIG_DIR = $config
# Nothing gets as far as using it.
$env:CRABPLAY_FFMPEG = "C:\Windows\System32\where.exe"

function Start-App([string]$Address) {
    if ($Address) { "address=$Address" | Set-Content "$config/windows.txt" }
    $script:app = Start-Process "$Package/crabplay-windows.exe" -PassThru -RedirectStandardError "$config/log.txt"
    for ($i = 0; $app.MainWindowHandle -eq 0; $i++) {
        if ($app.HasExited -or $i -gt 100) { throw "The app does not start" }
        Start-Sleep -Milliseconds 100
        $app.Refresh()
    }
    $script:window = $ui::FromHandle($app.MainWindowHandle)
}

function Find([string]$Name) {
    $all = [System.Windows.Automation.Condition]::TrueCondition
    for ($i = 0; $i -lt 150; $i++) {
        foreach ($e in $window.FindAll("Descendants", $all)) {
            if ($e.Current.Name -eq $Name -and $e.Current.IsEnabled) { return $e }
        }
        Start-Sleep -Milliseconds 100
    }
    $names = $window.FindAll("Descendants", $all) | ForEach-Object { $_.Current.Name }
    throw "There is no '$Name', but: $($names -join ' | ')"
}

function Press([string]$Name) {
    # The button, not its text.
    $e = Find $Name
    $pattern = $null
    while (-not $e.TryGetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern, [ref]$pattern)) {
        $e = [System.Windows.Automation.TreeWalker]::ControlViewWalker.GetParent($e)
    }
    $pattern.Invoke()
}

function Stop-App {
    [void]$app.CloseMainWindow()
    if (-not $app.WaitForExit(10000)) { throw "The app does not end" }
    if ($app.ExitCode -ne 0) { throw "The app ended with $($app.ExitCode)" }
}

Start-App $off
# It uses its own Windows App Runtime and no installed one.
$app.Modules | Where-Object ModuleName -in "Microsoft.ui.xaml.dll", "Microsoft.WindowsAppRuntime.dll" | ForEach-Object {
    $_.FileName
    if (-not $_.FileName.StartsWith((Resolve-Path $Package))) { throw "That is not the app's own" }
}
Press "Share screen"
Press "Share to $off"
[void](Find "Try again")
Press "Details"
[void](Find "Copy")
Press "Settings"
$switch = Find "Send the sound of videos"
$switch.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern).Toggle()
Stop-App
if (-not (Select-String -Quiet "sound=false" "$config/windows.txt")) { throw "It forgot a setting" }

# Closing the window ends a session that is still connecting.
$address = "$($silent.LocalEndpoint)"
Start-App $address
Press "Share screen"
Press "Share to $address"
[void](Find "Connecting to $address")
Stop-App
"It works."
