# Generate the MSVC import library (mpv.lib) for libmpv-2.dll.
#
# The official mpv dev package only ships a MinGW import library
# (libmpv.dll.a). The MSVC toolchain needs its own, so this script runs
# dumpbin.exe + lib.exe from Visual Studio / Build Tools (located through
# vswhere) and writes the result next to the DLL, where
# crates/hls-player/build.rs expects it (<MPV_DEV_DIR>\msvc-lib).
#
# Usage (from the repository root):
#   powershell -ExecutionPolicy Bypass -File scripts\gen_mpv_import_lib.ps1 -MpvDevDir <mpv-dev root>
# Output:
#   <MPV_DEV_DIR>\msvc-lib\mpv.def   export list (mpv_* names only)
#   <MPV_DEV_DIR>\msvc-lib\mpv.lib   import library
#
# Notes: ASCII only on purpose (Windows PowerShell 5.1 reads BOM-less files in
# the ANSI code page). Requires the "Desktop development with C++" workload
# (MSVC x64 tools).
param(
    [Parameter(Mandatory = $true)][string]$MpvDevDir,
    [string]$Machine = "x64"
)
$ErrorActionPreference = "Stop"

$dll = Join-Path $MpvDevDir "libmpv-2.dll"
if (-not (Test-Path -PathType Leaf $dll)) { throw "libmpv-2.dll not found under: $MpvDevDir" }

# --- locate dumpbin.exe / lib.exe through vswhere (ships with every VS install)
$vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
if (-not (Test-Path -PathType Leaf $vswhere)) { throw "vswhere.exe not found (Visual Studio / Build Tools not installed?): $vswhere" }
$dumpbin = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 `
    -find "VC\Tools\MSVC\**\bin\Hostx64\x64\dumpbin.exe" | Select-Object -First 1
if (-not $dumpbin) { throw "MSVC x64 tools not found (install the 'Desktop development with C++' workload)" }
$libExe = Join-Path (Split-Path $dumpbin) "lib.exe"
Write-Host "dumpbin: $dumpbin"

# --- export table of the DLL -> mpv_* names
# Table rows look like:  "    1    0 03200DB0 mpv_abort_async_command"
# (ordinal hint RVA name). The DLL also exports unrelated JNI helpers
# (Java_*); only the libmpv API is linked, so keep mpv_* only.
$exports = & $dumpbin -nologo -exports $dll
if ($LASTEXITCODE -ne 0) { throw "dumpbin failed with exit code $LASTEXITCODE" }
$names = @($exports | ForEach-Object {
    if ($_ -match '^\s+\d+\s+[0-9A-Fa-f]+\s+[0-9A-Fa-f]+\s+(\S+)\s*$') { $Matches[1] }
} | Where-Object { $_ -like 'mpv_*' } | Sort-Object -Unique)
if ($names.Count -eq 0) { throw "no mpv_* exports found in $dll" }

$outDir = Join-Path $MpvDevDir "msvc-lib"
New-Item -ItemType Directory -Force -Path $outDir | Out-Null
$def = Join-Path $outDir "mpv.def"
[System.IO.File]::WriteAllLines($def, [string[]](@("LIBRARY libmpv-2", "EXPORTS") + $names), [System.Text.Encoding]::ASCII)
Write-Host "mpv.def : $($names.Count) exports -> $def"

# --- import library (run inside the output directory; lib.exe names its
# outputs after the .def file: mpv.lib + mpv.exp)
Push-Location $outDir
try {
    & $libExe -nologo "-machine:$Machine" "-def:mpv.def" "-out:mpv.lib"
    if ($LASTEXITCODE -ne 0) { throw "lib.exe failed with exit code $LASTEXITCODE" }
} finally {
    Pop-Location
}
$libPath = Join-Path $outDir "mpv.lib"
Write-Host "mpv.lib : $libPath ($((Get-Item $libPath).Length) bytes, machine $Machine)"
