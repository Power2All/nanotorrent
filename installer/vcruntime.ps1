# Copy the Visual C++ runtime next to the release binaries (issue #54).
#
# Skia is C++, so nanotorrent-gui.exe imports MSVCP140.dll and VCRUNTIME140.dll
# (and msvcp140.dll in turn needs VCRUNTIME140_1.dll). A clean Windows 10 has
# none of them, and the program would not start: "msvcp140.dll was not found".
# Linking the runtime statically is not an option - rust-skia publishes no
# static-CRT build of Skia - so the DLLs ship beside the exe instead, which is
# Microsoft's supported "app-local" deployment (see redist.txt in the Visual
# Studio install). Windows looks in the exe's folder first.
#
# Called by build-installer.bat and build-msix.ps1, after `cargo build --release`.
$ErrorActionPreference = 'Stop'
$release = Join-Path $PSScriptRoot "..\target\release"

# Set inside a Visual Studio developer prompt; otherwise ask vswhere.
$redist = $env:VCToolsRedistDir
if (-not $redist) {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
    $vs = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if (-not $vs) { throw "Visual Studio with the C++ tools was not found" }
    $redist = Get-ChildItem (Join-Path $vs "VC\Redist\MSVC") -Directory |
        Where-Object Name -match '^\d+(\.\d+)+$' |
        Sort-Object { [version]$_.Name } |
        Select-Object -Last 1 -ExpandProperty FullName
}
$crt = Get-ChildItem (Join-Path $redist "x64") -Directory -Filter "Microsoft.VC*.CRT" |
    Select-Object -Last 1 -ExpandProperty FullName
if (-not $crt) { throw "No Microsoft.VC*.CRT folder under $redist\x64" }

foreach ($dll in "msvcp140.dll", "vcruntime140.dll", "vcruntime140_1.dll") {
    Copy-Item (Join-Path $crt $dll) $release -Force
    Write-Host "  $dll from $crt"
}
