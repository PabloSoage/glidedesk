# Builds the Windows desktop client (or, with --host, the host) with FFmpeg linked in.
#
# FFmpeg comes from vcpkg (vcpkg.json, triplet x64-windows-static-md): the vcpkg that ships
# with Visual Studio / Build Tools (component "vcpkg package manager"), or any vcpkg on PATH
# or in VCPKG_ROOT. The first run builds FFmpeg (about 15 minutes); later runs reuse it.
#
#   scripts\build-windows.ps1            # release build: target\release\glidedesk.exe
#   scripts\build-windows.ps1 --debug    # (any other arguments go to cargo)
#   scripts\build-windows.ps1 --host     # target\release\glidedesk-host.exe
#   scripts\build-windows.ps1 --vr       # target\release\glidedesk-vr\ (program and SteamVR driver)

$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot
$triplet = 'x64-windows-static-md'

function Find-Vcpkg {
    if ($env:VCPKG_ROOT -and (Test-Path "$env:VCPKG_ROOT\vcpkg.exe")) { return "$env:VCPKG_ROOT\vcpkg.exe" }
    $onPath = Get-Command vcpkg -ErrorAction SilentlyContinue
    if ($onPath) { return $onPath.Source }
    $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    if (Test-Path $vswhere) {
        foreach ($vs in & $vswhere -all -products * -property installationPath) {
            if (Test-Path "$vs\VC\vcpkg\vcpkg.exe") { return "$vs\VC\vcpkg\vcpkg.exe" }
        }
    }
    throw 'vcpkg not found: add the "vcpkg package manager" component to Visual Studio, or set VCPKG_ROOT'
}

$vcpkg = Find-Vcpkg

# libopus (sound for Moonlight and browsers) is built with CMake: the one that comes with
# Visual Studio / Build Tools if there is none on PATH.
if (-not (Get-Command cmake -ErrorAction SilentlyContinue) -and -not $env:CMAKE) {
    $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    foreach ($vs in & $vswhere -all -products * -property installationPath) {
        $cmake = "$vs\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe"
        if (Test-Path $cmake) { $env:CMAKE = $cmake; break }
    }
}
# The host (--host) needs FFmpeg's encoders too: the manifest's "host" feature, installed apart.
$hostBuild = $args -contains '--host'
$vrBuild = $args -contains '--vr'
$rest = $args | Where-Object { $_ -notin '--host', '--vr' }
$installRoot = if ($hostBuild) { "$repo\vcpkg_installed_host" } else { "$repo\vcpkg_installed" }
[string[]]$features = if ($hostBuild) { '--x-feature=host' } else { @() }
$lib = "$installRoot\$triplet\lib\avcodec.lib"
$before = if (Test-Path $lib) { (Get-FileHash $lib).Hash }
& $vcpkg install --triplet $triplet --x-manifest-root=$repo --x-install-root=$installRoot @features
if ($LASTEXITCODE) { exit $LASTEXITCODE }
# Cargo keeps the FFmpeg it linked the first time: without this, a new one would not get in.
if ($before -ne (Get-FileHash $lib).Hash) {
    cargo clean -p ffmpeg-sys-next
    cargo clean --release -p ffmpeg-sys-next
}

$env:FFMPEG_DIR = "$installRoot\$triplet"
$cargoArgs = @(if ($rest -contains '--debug') { $rest | Where-Object { $_ -ne '--debug' } } else { @('--release') + $rest })
if ($hostBuild) {
    # No GNOME on Windows. The web front end's WebRTC (str0m) needs OpenSSL: vcpkg's, linked
    # statically like FFmpeg. libopus is built from source by opusic-sys (CMake).
    $env:OPENSSL_DIR = "$installRoot\$triplet"
    $env:OPENSSL_STATIC = '1'
    cargo build -p glidedesk-host --no-default-features --features web @cargoArgs
} elseif ($vrBuild) {
    cargo build -p glidedesk-vr -p glidedesk-vr-host @cargoArgs
    if ($LASTEXITCODE) { exit $LASTEXITCODE }
    # As it is shipped: the program, and next to it the driver that "host install" copies.
    $profileDir = if ($cargoArgs -contains '--release') { 'release' } else { 'debug' }
    $out = "$repo\target\$profileDir"
    $package = "$out\glidedesk-vr"
    $driver = "$package\driver\glidedesk"
    New-Item -ItemType Directory -Force "$driver\bin\win64" | Out-Null
    Copy-Item "$out\glidedesk-vr.exe" $package
    Copy-Item "$out\driver_glidedesk.dll" "$driver\bin\win64"
    Copy-Item -Recurse -Force "$repo\crates\vr-host\driver\*" $driver
    Write-Host "Packaged in $package"
} else {
    cargo build -p glidedesk-desktop @cargoArgs
}
exit $LASTEXITCODE
