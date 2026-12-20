# Builds the release exe and wraps it in an installer:
#   desktop\target\installer\Tide-Setup-<version>.exe
# Needs NSIS (https://nsis.sourceforge.io, or `winget install NSIS.NSIS`).
# To hand out an installer that already knows your server's address, set it
# first:  $env:TIDE_SERVER = "https://tide.example.com"

$ErrorActionPreference = "Stop"
$desktop = Split-Path -Parent $PSScriptRoot

# From the crate's folder, so cargo reads its .cargo\config.toml (static CRT).
Push-Location $desktop
try { cargo build --release --locked } finally { Pop-Location }
if ($LASTEXITCODE -ne 0) { throw "cargo build failed (close a running Tide first: its exe is locked)" }

$version = (Select-String -Path "$desktop\Cargo.toml" -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
$makensis = (Get-Command makensis -ErrorAction SilentlyContinue).Source
if (-not $makensis) { $makensis = "${env:ProgramFiles(x86)}\NSIS\makensis.exe" }
if (-not (Test-Path $makensis)) { throw "makensis not found: install NSIS" }

$out = "$desktop\target\installer"
New-Item -ItemType Directory -Force $out | Out-Null
& $makensis /V2 /INPUTCHARSET UTF8 "/DVERSION=$version" "/DSOURCE=$desktop\target\release\tide-desktop.exe" "/DOUTFILE=$out\Tide-Setup-$version.exe" "$PSScriptRoot\tide.nsi"
if ($LASTEXITCODE -ne 0) { throw "makensis failed" }
Write-Host "Installer: $out\Tide-Setup-$version.exe"
