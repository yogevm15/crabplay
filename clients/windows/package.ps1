# Collects what the app needs to run from a release build:
#   package.ps1 <directory>
param([string]$To)
$ErrorActionPreference = "Stop"
$from = Join-Path $PSScriptRoot "../../target/release"

New-Item -ItemType Directory -Force $To | Out-Null
Copy-Item "$from/crabplay-windows.exe" $To
# The Windows App Runtime, which the build put there: libraries, resources,
# and one directory per language.
Copy-Item "$from/*.dll", "$from/*.pri" $To
Get-ChildItem $from -Directory |
    Where-Object { $_.Name -eq "Microsoft.UI.Xaml" -or (Test-Path "$($_.FullName)/*.mui") } |
    Copy-Item -Destination $To -Recurse -Force
