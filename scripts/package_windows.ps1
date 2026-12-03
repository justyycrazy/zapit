param(
    [ValidateSet("debug", "release")]
    [string]$Profile = "release",
    [string]$Destination = "",
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"
$Repo = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$HomeDir = [Environment]::GetFolderPath("UserProfile")
$CargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HomeDir ".cargo" }
$TargetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $Repo "target" }
if (-not [IO.Path]::IsPathRooted($CargoHome)) { $CargoHome = Join-Path $Repo $CargoHome }
if (-not [IO.Path]::IsPathRooted($TargetDir)) { $TargetDir = Join-Path $Repo $TargetDir }
$CargoHome = [IO.Path]::GetFullPath($CargoHome)
$TargetDir = [IO.Path]::GetFullPath($TargetDir)
$ProfileDir = Join-Path $TargetDir $Profile
$ManifestPath = Join-Path $ProfileDir "zapit-runtime-manifest.txt"

function Get-JsonCrateIds([string]$Path) {
    $Text = [IO.File]::ReadAllText($Path)
    $Ids = @()
    $Ids += [regex]::Matches($Text, '"id":"(?:registry|git)\+[^"]*#([^"]+)"') | ForEach-Object {
        $_.Groups[1].Value
    }
    $Ids += [regex]::Matches($Text, '"id":"path\+[^"]*/([^"/]+)#([^"]+)"') | ForEach-Object {
        "$($_.Groups[1].Value)@$($_.Groups[2].Value)"
    }
    return $Ids | Sort-Object -Unique
}

function Get-TreeCrateIds {
    $Lines = & cargo tree --workspace --target x86_64-pc-windows-msvc `
        -e normal,build --prefix none --format "{p}" --offline --locked
    if ($LASTEXITCODE -ne 0) {
        throw "cargo tree failed while checking Rust license freshness."
    }
    return $Lines | ForEach-Object {
        if ($_ -match '^(\S+) v(\S+?)(?: .*)?$') {
            "$($Matches[1])@$($Matches[2])"
        }
    } | Sort-Object -Unique
}

$RemapFlags = @(
    "--remap-path-prefix=$HomeDir=<user-home>",
    "--remap-path-prefix=$CargoHome=<cargo-home>",
    "--remap-path-prefix=$Repo=<workspace>",
    "--remap-path-prefix=$TargetDir=<target>"
)
if (-not $SkipBuild) {
    $ConfigFiles = @()
    $ConfigDir = $Repo
    while ($ConfigDir) {
        $ConfigFiles += (Join-Path $ConfigDir ".cargo/config")
        $ConfigFiles += (Join-Path $ConfigDir ".cargo/config.toml")
        $ParentDir = Split-Path $ConfigDir -Parent
        if (-not $ParentDir -or $ParentDir -eq $ConfigDir) { break }
        $ConfigDir = $ParentDir
    }
    $ConfigFiles += (Join-Path $CargoHome "config")
    $ConfigFiles += (Join-Path $CargoHome "config.toml")
    $ConfigFiles = $ConfigFiles | Sort-Object -Unique
    foreach ($ConfigFile in $ConfigFiles) {
        if (Test-Path $ConfigFile -PathType Leaf) {
            $ConfigText = (Get-Content $ConfigFile | Where-Object { $_ -notmatch '^\s*#' }) -join "`n"
            if ($ConfigText -match 'rustflags\s*=') {
                throw "Cargo config rustflags is not merged by this script. Move required flags to CARGO_ENCODED_RUSTFLAGS: $ConfigFile"
            }
        }
    }
    $Separator = [char]0x1f
    $HadEncodedFlags = Test-Path Env:CARGO_ENCODED_RUSTFLAGS
    $PreviousEncodedFlags = $env:CARGO_ENCODED_RUSTFLAGS
    try {
        $FlagParts = @()
        if ($HadEncodedFlags) {
            $FlagParts += $PreviousEncodedFlags
        }
        elseif ($env:RUSTFLAGS) {
            $FlagParts += ($env:RUSTFLAGS -split '\s+')
        }
        $FlagParts += $RemapFlags
        $env:CARGO_ENCODED_RUSTFLAGS = ($FlagParts | Where-Object { $_ }) -join $Separator
        $CargoArgs = @("build", "--workspace")
        if ($Profile -eq "release") { $CargoArgs += "--release" }
        Push-Location $Repo
        try {
            & cargo @CargoArgs
            if ($LASTEXITCODE -ne 0) { throw "cargo build failed with exit code $LASTEXITCODE" }
        }
        finally {
            Pop-Location
        }
    }
    finally {
        if ($HadEncodedFlags) {
            $env:CARGO_ENCODED_RUSTFLAGS = $PreviousEncodedFlags
        }
        else {
            Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
        }
    }
}
if (-not $SkipBuild) {
    $RustLicensePath = Join-Path $Repo "licenses/RUST-THIRD-PARTY-LICENSES.json"
    Push-Location $Repo
    try {
        & cargo about generate --format json --workspace --frozen --fail -o $RustLicensePath
        if ($LASTEXITCODE -ne 0) {
            throw "cargo-about failed; install with: cargo install cargo-about --locked --version 0.9.3 --features cli"
        }
    }
    finally {
        Pop-Location
    }
    $Json = [IO.File]::ReadAllText($RustLicensePath)
    foreach ($Mapping in @(
        @($TargetDir, '<target>'),
        @($CargoHome, '<cargo-home>'),
        @($Repo, '<workspace>'),
        @($HomeDir, '<user-home>')
    )) {
        foreach ($Prefix in @($Mapping[0], $Mapping[0].Replace('\', '\\'), $Mapping[0].Replace('\', '/'))) {
            $Json = $Json.Replace($Prefix, $Mapping[1])
        }
    }
    $Json = [Text.RegularExpressions.Regex]::Replace(
        $Json,
        'registry(?:\\\\|/)src(?:\\\\|/)[^"]+?(?:\\\\|/)',
        'registry\\src\\<registry>\\'
    )
    [IO.File]::WriteAllText($RustLicensePath, $Json, [Text.UTF8Encoding]::new($false))
}
$RustLicensePath = Join-Path $Repo "licenses/RUST-THIRD-PARTY-LICENSES.json"
Push-Location $Repo
try {
    $ExpectedCrates = @(Get-TreeCrateIds)
}
finally {
    Pop-Location
}
$DeclaredCrates = @(Get-JsonCrateIds $RustLicensePath)
$CrateDifference = @(Compare-Object $ExpectedCrates $DeclaredCrates)
if ($CrateDifference.Count -gt 0) {
    $Details = ($CrateDifference | Select-Object -First 8 | Out-String)
    throw "Rust license declaration is stale or inconsistent with cargo tree: $Details"
}
if (-not (Test-Path $ManifestPath -PathType Leaf)) {
    throw "Missing runtime manifest. Run this script without -SkipBuild first."
}
if (-not $Destination) {
    $Destination = Join-Path $Repo "target/dist/windows-$Profile"
}
$Destination = [IO.Path]::GetFullPath($Destination)
$Marker = Join-Path $Destination ".zapit-staging"
if ((Test-Path $Destination) -and -not (Test-Path $Marker -PathType Leaf)) {
    throw "Refusing to overwrite a directory not managed by this script: $Destination"
}

$BinFiles = @()
$PluginFiles = @()
$Section = ""
foreach ($RawLine in Get-Content $ManifestPath) {
    $Line = $RawLine.Trim()
    if (-not $Line) { continue }
    if ($Line -eq "[bin]") { $Section = "bin"; continue }
    if ($Line -eq "[plugins]") { $Section = "plugins"; continue }
    if ($Line.StartsWith("[")) { throw "Unknown manifest section: $Line" }
    if ($Section -eq "bin") { $BinFiles += $Line }
    elseif ($Section -eq "plugins") { $PluginFiles += $Line }
    else { throw "Manifest section header is missing: $Line" }
}
if ($BinFiles.Count -eq 0 -or $PluginFiles.Count -eq 0) {
    throw "Incomplete runtime manifest: $ManifestPath"
}

$TestPlugins = @(
    "gstx264.dll",
    "gstopenh264.dll",
    "gstvideotestsrc.dll",
    "gstaudiotestsrc.dll",
    "gstvideoconvertscale.dll"
)
$Forbidden = @($PluginFiles | Where-Object { $TestPlugins -contains $_ })
$Forbidden += @($BinFiles | Where-Object { $_.StartsWith("x264") })
if ($Forbidden.Count -gt 0) {
    throw "Test-only components are forbidden in the package: $($Forbidden -join ', ')"
}
$RequiredLicenseFiles = @(
    "Apache-2.0.txt",
    "LGPL-2.1.txt",
    "zlib-LICENSE.txt",
    "libffi-LICENSE.txt",
    "bzip2-COPYING.txt",
    "PCRE2-LICENCE.txt",
    "ORC-COPYING.txt",
    "LGPL-2.0-or-later.txt",
    "RUST-THIRD-PARTY-LICENSES.json"
)
foreach ($Name in $RequiredLicenseFiles) {
    if (-not (Test-Path (Join-Path $Repo "licenses/$Name") -PathType Leaf)) {
        throw "Required license text is missing: licenses/$Name"
    }
}

$ParentDir = Split-Path $Destination -Parent
if (-not (Test-Path $ParentDir)) {
    New-Item -ItemType Directory -Path $ParentDir -Force | Out-Null
}
$LeafName = Split-Path $Destination -Leaf
$StaleBefore = (Get-Date).AddHours(-24)
Get-ChildItem -LiteralPath $ParentDir -Directory | Where-Object {
    ($_.Name.StartsWith("$LeafName.tmp-") -or $_.Name.StartsWith("$LeafName.backup-")) -and
    $_.LastWriteTime -lt $StaleBefore
} | Remove-Item -Recurse -Force

$Suffix = [Guid]::NewGuid().ToString("N").Substring(0, 8)
$TempDir = "$Destination.tmp-$Suffix"
$BackupDir = "$Destination.backup-$Suffix"
New-Item -ItemType Directory -Path $TempDir | Out-Null
$Swapped = $false
try {
    foreach ($Name in @("zapit.exe", "libmpv-2.dll")) {
        $Source = Join-Path $ProfileDir $Name
        if (-not (Test-Path $Source -PathType Leaf)) {
            throw "Required package file is missing: $Source"
        }
        Copy-Item $Source (Join-Path $TempDir $Name)
    }
    foreach ($Name in $BinFiles) {
        $Source = Join-Path $ProfileDir $Name
        if (-not (Test-Path $Source -PathType Leaf)) {
            throw "Manifest runtime library is missing: $Source"
        }
        Copy-Item $Source (Join-Path $TempDir $Name)
    }
    $PluginDestination = Join-Path $TempDir "gstreamer-plugins"
    New-Item -ItemType Directory -Path $PluginDestination | Out-Null
    foreach ($Name in $PluginFiles) {
        $Source = Join-Path (Join-Path $ProfileDir "gstreamer-plugins") $Name
        if (-not (Test-Path $Source -PathType Leaf)) {
            throw "Manifest plugin is missing: $Source"
        }
        Copy-Item $Source (Join-Path $PluginDestination $Name)
    }
    $LicenseDestination = Join-Path $TempDir "licenses"
    New-Item -ItemType Directory -Path $LicenseDestination | Out-Null
    Copy-Item (Join-Path $Repo "LICENSE") (Join-Path $LicenseDestination "zapit-MIT.txt")
    Copy-Item (Join-Path $Repo "docs/THIRD-PARTY-LICENSES.md") (Join-Path $LicenseDestination "THIRD-PARTY-LICENSES.md")
    Get-ChildItem -LiteralPath (Join-Path $Repo "licenses") -File -ErrorAction SilentlyContinue | ForEach-Object {
        Copy-Item $_.FullName (Join-Path $LicenseDestination $_.Name)
    }

    $PathPrefixes = @($TargetDir, $CargoHome, $Repo, $HomeDir) | Where-Object { $_ }
    $BinaryFiles = Get-ChildItem -LiteralPath $TempDir -Recurse -File | Where-Object {
        @(".exe", ".dll") -contains $_.Extension.ToLowerInvariant()
    }
    foreach ($File in $BinaryFiles) {
        $Bytes = [IO.File]::ReadAllBytes($File.FullName)
        $AsciiText = [Text.Encoding]::ASCII.GetString($Bytes)
        $UnicodeText = [Text.Encoding]::Unicode.GetString($Bytes)
        $UnicodeTextOdd = if ($Bytes.Length -gt 1) {
            [Text.Encoding]::Unicode.GetString($Bytes, 1, $Bytes.Length - 1)
        } else {
            ""
        }
        foreach ($Prefix in $PathPrefixes) {
            $Candidates = @($Prefix, $Prefix.Replace('\', '/'))
            foreach ($Candidate in $Candidates) {
                if ($AsciiText.IndexOf($Candidate, [StringComparison]::OrdinalIgnoreCase) -ge 0 -or
                    $UnicodeText.IndexOf($Candidate, [StringComparison]::OrdinalIgnoreCase) -ge 0 -or
                    $UnicodeTextOdd.IndexOf($Candidate, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
                    throw "Build-machine path found in $($File.Name); rebuild with path remapping."
                }
            }
        }
    }

    $TextFiles = Get-ChildItem -LiteralPath $TempDir -Recurse -File | Where-Object {
        @(".exe", ".dll") -notcontains $_.Extension.ToLowerInvariant()
    }
    foreach ($File in $TextFiles) {
        $Text = [IO.File]::ReadAllText($File.FullName)
        foreach ($Prefix in $PathPrefixes) {
            $Candidates = @($Prefix, $Prefix.Replace('\', '/'), $Prefix.Replace('\', '\\'))
            foreach ($Candidate in $Candidates) {
                if ($Text.IndexOf($Candidate, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
                    throw "Build-machine path found in text file $($File.Name)."
                }
            }
        }
    }

    $ExeBytes = [IO.File]::ReadAllBytes((Join-Path $TempDir "zapit.exe"))
    $ExeText = [Text.Encoding]::ASCII.GetString($ExeBytes)
    $PlaceholderLeaks = @()
    foreach ($RootPath in @($Repo, $CargoHome)) {
        if ($RootPath.StartsWith($HomeDir, [StringComparison]::OrdinalIgnoreCase)) {
            $RelativePath = $RootPath.Substring($HomeDir.Length).TrimStart([char]'\', [char]'/')
            if ($RelativePath) {
                $PlaceholderLeaks += "<user-home>\$RelativePath"
                $PlaceholderLeaks += "<user-home>/$RelativePath"
            }
        }
    }
    foreach ($Leak in $PlaceholderLeaks) {
        if ($ExeText.IndexOf($Leak, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
            throw "Over-broad user-home remapping remains in zapit.exe: $Leak"
        }
    }
    Set-Content -Path (Join-Path $TempDir ".zapit-staging") -Value "Generated by scripts/package_windows.ps1" -Encoding Ascii

    if (Test-Path $Destination) {
        Move-Item $Destination $BackupDir
    }
    Move-Item $TempDir $Destination
    $Swapped = $true
    if (Test-Path $BackupDir) {
        Remove-Item $BackupDir -Recurse -Force
    }
}
finally {
    if (Test-Path $TempDir) {
        Remove-Item $TempDir -Recurse -Force
    }
    if (-not $Swapped -and (Test-Path $BackupDir) -and -not (Test-Path $Destination)) {
        Move-Item $BackupDir $Destination
    }
}

Write-Host "Package staging created: $Destination"
Write-Host "Runtime libraries: $($BinFiles.Count); production plugins: $($PluginFiles.Count); test plugins excluded."
Write-Host "Build-machine path guard passed for $($BinaryFiles.Count) PE files."
