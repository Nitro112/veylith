# Builds the release files into dist\:
#   Veylith-Setup-<version>.exe   host installer: Inno Setup wizard (tools\installer\veylith.iss), per-user
#   Veylith-Android-<version>.apk Android TV / phone client
#   Veylith-PC-Client-<version>.exe  Windows PC client (single exe, needs the WebView2 runtime)
# Usage (from the repository root):  .\tools\release.ps1
# Builds into target\dist (its own target dir), so a host running from target\release keeps running.
# Needs: Rust (MSVC), CMake, Inno Setup 6 (ISCC.exe), JDK 21 (Android Studio's jbr), Android SDK in
# client\android-tv\local.properties.
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
Write-Host "Veylith $version"

$env:CARGO_TARGET_DIR = Join-Path $root "target\dist"
# libopus (opus-head-sys) is built with CMake: use the one on PATH, or a pip-installed one.
if (-not (Get-Command cmake -ErrorAction SilentlyContinue) -and -not $env:CMAKE) {
    $pipCmake = Get-ChildItem "$env:APPDATA\Python\Python3*\Scripts\cmake.exe" -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($pipCmake) { $env:CMAKE = $pipCmake.FullName } else { throw "CMake not found: install it (or pip install cmake) or set CMAKE" }
}
cargo build --release -p veylith-host -p veylith-test-pattern -p veylith-client
if ($LASTEXITCODE) { throw "host build failed" }
# veylith-setup is only the driver helper inside the wizard (--install-drivers): build it without the embedded payload.
$env:VEYLITH_PAYLOAD_DIR = Join-Path $root "target\dist\no-payload"
cargo build --release -p veylith-setup
if ($LASTEXITCODE) { throw "driver helper build failed" }
Remove-Item Env:VEYLITH_PAYLOAD_DIR
Remove-Item Env:CARGO_TARGET_DIR

# Host installer wizard (Inno Setup 6; per-user install of Inno Setup is fine).
$iscc = @("$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe", "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe", "$env:ProgramFiles\Inno Setup 6\ISCC.exe") |
    Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc) { throw "Inno Setup 6 not found (https://jrsoftware.org/isdl.php)" }
& $iscc /Q "/DAppVersion=$version" "/DSrc=$root\target\dist\release" tools\installer\veylith.iss
if ($LASTEXITCODE) { throw "installer build failed" }

if (-not $env:JAVA_HOME) { $env:JAVA_HOME = "C:\Program Files\Android\Android Studio\jbr" }
Push-Location client\android-tv
.\gradlew.bat assembleRelease -q
$gradle = $LASTEXITCODE
Pop-Location
if ($gradle) { throw "Android build failed" }

New-Item -ItemType Directory -Force dist | Out-Null
Copy-Item client\android-tv\app\build\outputs\apk\release\app-release.apk "dist\Veylith-Android-$version.apk" -Force
Copy-Item target\dist\release\veylith.exe "dist\Veylith-PC-Client-$version.exe" -Force
Get-ChildItem dist -File -Filter "*$version*" | ForEach-Object {
    $hash = (Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLower()
    "{0}  {1}" -f $hash, $_.Name
} | Set-Content dist\SHA256SUMS.txt -Encoding ascii
Get-Content dist\SHA256SUMS.txt
