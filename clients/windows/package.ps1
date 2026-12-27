# Collects what the app needs to run from a release build:
#   package.ps1 <directory>
param([string]$To)
$ErrorActionPreference = "Stop"
$from = Join-Path $PSScriptRoot "../../target/release"

New-Item -ItemType Directory -Force $To | Out-Null
Copy-Item "$from/crabplay-windows.exe" $To
# The Windows App Runtime, which the build put there. Its texts only in the
# language of the app.
Copy-Item "$from/*.dll", "$from/*.pri" $To
Copy-Item "$from/en-us", "$from/Microsoft.UI.Xaml" $To -Recurse -Force

# The licences of that, which the build leaves out of what it downloads.
New-Item -ItemType Directory -Force "$To/licenses" | Out-Null
foreach ($package in Get-ChildItem -Directory "$env:LOCALAPPDATA/windows-reactor-setup/temp/v1/*[0-9]") {
    $name, $version = $package.Name -split "-"
    Invoke-WebRequest "https://api.nuget.org/v3-flatcontainer/$($name.ToLower())/$version/license" -OutFile "$To/licenses/$name.txt"
}
