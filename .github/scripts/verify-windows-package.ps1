# Checks the installation markers, executable versions and platform resources
# in the Windows ZIP and Setup payload produced by bundle-windows.ps1.
#
# Usage: verify-windows-package.ps1 <arch> [version]
# `version` defaults to the version in Cargo.toml, which is what the bundle
# script stamped into the artifact names.
$ErrorActionPreference = 'Stop'

$Arch = $args[0]
if (-not $Arch) { throw "usage: verify-windows-package.ps1 <arch> [version]" }
$Version = $args[1]
if (-not $Version) {
    $Version = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"').Matches[0].Groups[1].Value
}
# The PE fixed-version resource carries only numeric components, so the updater
# compares the release version's numeric core against it. Keep the same split.
$VersionCore = ($Version -split '[-+]', 2)[0]

$Name  = "tty7-$Version-windows-$Arch"
$Zip   = "dist/$Name.zip"
$Setup = "dist/$Name-setup.exe"
$Stage = "dist/$Name"
$ServerTarget = switch ($Arch) {
    'x86_64' { 'x86_64-pc-windows-msvc' }
    'arm64' { 'aarch64-pc-windows-msvc' }
    default { throw "unsupported server architecture: $Arch" }
}
$ConptyArch = @{ 'x86_64' = 'x64'; 'arm64' = 'arm64' }[$Arch]
$BuiltServer = "target/$ServerTarget/release/tty7-server.exe"

$failures = New-Object System.Collections.Generic.List[string]
function Fail([string]$message) { $failures.Add($message) }

function Get-ProductVersion([string]$path) {
    # The same string the updater reads back with VerQueryValueW
    # (\StringFileInfo\<lang><cp>\ProductVersion).
    (Get-Item -LiteralPath $path).VersionInfo.ProductVersion
}

function Assert-BinaryVersion([string]$path, [string]$label) {
    if (-not (Test-Path -LiteralPath $path)) { Fail "$label is missing: $path"; return }
    $actual = Get-ProductVersion $path
    if ($actual -ne $Version) {
        Fail "$label reports ProductVersion '$actual', expected '$Version'"
    }
}

# The server has no PE version resource, and an ARM64 payload cannot be run on
# this x64 builder. Compare it with the matching server built by this job.
function Assert-ServerPayload([string]$directory, [string]$label) {
    $server = Join-Path $directory 'tty7-server.exe'
    if (-not (Test-Path -LiteralPath $server -PathType Leaf)) {
        Fail "$label is missing tty7-server.exe"
        return
    }
    if (-not (Test-Path -LiteralPath $BuiltServer -PathType Leaf)) {
        Fail "the matching server build is missing: $BuiltServer"
        return
    }
    if ((Get-FileHash -LiteralPath $server).Hash -ne (Get-FileHash -LiteralPath $BuiltServer).Hash) {
        Fail "$label does not carry the server from this build"
    }
}

# Microsoft ships conpty.dll and OpenConsole.exe as one supported unit, and the
# app degrades quietly without them: `portable-pty` falls back to the in-box
# conhost, which swallows the OSC 11 background query all over again (#345).
# Neither the missing case nor the mismatched case is visible at runtime, so
# both fail the release here instead.
function Assert-ConptyPair([string]$directory, [string]$label) {
    $versions = @{}
    foreach ($file in 'conpty.dll', 'OpenConsole.exe') {
        $path = Join-Path $directory $file
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            Fail "$label is missing the bundled $file"
            return
        }
        $versions[$file] = (Get-Item -LiteralPath $path).VersionInfo.FileVersion
        if (-not $versions[$file]) {
            Fail "$label carries a $file with no file version"
        }
        $expected = "assets/windows/conpty/$ConptyArch/$file"
        if (-not (Test-Path -LiteralPath $expected -PathType Leaf)) {
            Fail "the expected $ConptyArch ConPTY file is missing: $expected"
            continue
        }
        if ((Get-FileHash -LiteralPath $path).Hash -ne (Get-FileHash -LiteralPath $expected).Hash) {
            Fail "$label carries the wrong $ConptyArch $file"
        }
    }
    if ($versions['conpty.dll'] -ne $versions['OpenConsole.exe']) {
        Fail ("$label carries a mismatched ConPTY pair: conpty.dll is " +
              "$($versions['conpty.dll']), OpenConsole.exe is $($versions['OpenConsole.exe'])")
    }
    if (-not (Test-Path -LiteralPath (Join-Path $directory 'LICENSE-ConPTY.txt') -PathType Leaf)) {
        Fail "$label ships the bundled ConPTY without its MIT notice"
    }
}

# A shipped binary that imports VCRUNTIME140.dll does not start on a Windows
# machine that has never installed the Visual C++ Redistributable: the loader
# fails before `main`, with no log and no window. That is #902, and it is how
# 26.8.2 failed winget's install validation
# (microsoft/winget-pkgs#415841) while running perfectly on every machine that
# had ever seen Visual Studio. `.cargo/config.toml` links the CRT statically;
# checked here, on the payload that actually ships, because neither the build
# nor the tests can observe the difference.
function Assert-NoVcRuntime([string]$directory, [string]$label) {
    try {
        & (Join-Path $PSScriptRoot 'assert-no-vcruntime.ps1') $directory
    } catch {
        Fail "$label would not start without the VC++ Redistributable: $($_.Exception.Message)"
    }
}

# ---- Portable ZIP --------------------------------------------------------
# The ZIP contains only the files managed by the portable installation.
if (-not (Test-Path -LiteralPath $Zip)) {
    Fail "the portable archive is missing: $Zip"
} else {
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $archive = [System.IO.Compression.ZipFile]::OpenRead((Resolve-Path $Zip).Path)
    try {
        $entries = @($archive.Entries | ForEach-Object { $_.FullName })
    } finally {
        $archive.Dispose()
    }

    # ZIP entry names use '/' as the separator.
    $backslashed = @($entries | Where-Object { $_.Contains('\') })
    if ($backslashed.Count -gt 0) {
        Fail ("the portable archive uses backslash separators the updater rejects: " +
              ($backslashed -join ', '))
    }

    # These are the portable installation payload files.
    $managed = @(
        'tty7-app.exe', 'tty7-server.exe', 'tty7.exe', '.tty7-portable',
        'LICENSE.txt', 'README.md',
        'conpty.dll', 'OpenConsole.exe', 'LICENSE-ConPTY.txt'
    )
    $roots = @($entries |
        ForEach-Object { ($_ -split '[\\/]', 2)[0] } |
        Sort-Object -Unique)
    foreach ($root in $roots) {
        if ($managed -notcontains $root) {
            Fail "the portable archive has a top-level entry the updater rejects: $root"
        }
    }

    # The Inno marker and the portable marker are mutually exclusive: whichever
    # one is present decides how the updater replaces this installation.
    if ($entries -contains '.tty7-inno-install') {
        Fail "the portable archive carries the Inno install marker"
    }

    $unzipped = Join-Path ([System.IO.Path]::GetTempPath()) "tty7-verify-portable-$([guid]::NewGuid())"
    New-Item -ItemType Directory -Force -Path $unzipped | Out-Null
    try {
        [System.IO.Compression.ZipFile]::ExtractToDirectory(
            (Resolve-Path $Zip).Path, $unzipped)

        # Check required members, the marker and GUI
        # versions; the server's build hash replaces its runtime version probe.
        foreach ($required in @('tty7-app.exe', 'tty7-server.exe', 'tty7.exe',
                                '.tty7-portable', 'LICENSE.txt', 'README.md')) {
            if (-not (Test-Path -LiteralPath (Join-Path $unzipped $required) -PathType Leaf)) {
                Fail "the portable archive is missing the required file $required"
            }
        }

        $markerPath = Join-Path $unzipped '.tty7-portable'
        if (Test-Path -LiteralPath $markerPath) {
            $marker = [System.IO.File]::ReadAllBytes($markerPath)
            $expected = [System.Text.Encoding]::ASCII.GetBytes('portable-v1')
            if (@(Compare-Object $marker $expected -SyncWindow 0).Count -ne 0) {
                Fail "the portable marker does not contain exactly 'portable-v1'"
            }
        }

        Assert-BinaryVersion (Join-Path $unzipped 'tty7-app.exe') 'the portable tty7-app.exe'
        Assert-ServerPayload $unzipped 'the portable archive'
        Assert-ConptyPair $unzipped 'the portable archive'
        Assert-NoVcRuntime $unzipped 'the portable archive'
    } finally {
        Remove-Item -Recurse -Force $unzipped -ErrorAction SilentlyContinue
    }
}

# ---- Inno payload --------------------------------------------------------
# ISCC compiled the installer from this staging directory, so what it holds is
# what lands in {app}. Reading the compiled setup.exe back would need
# innoextract, which the runners do not carry.
if (-not (Test-Path -LiteralPath $Stage -PathType Container)) {
    Fail "the Inno staging directory is missing: $Stage"
} else {
    if (-not (Test-Path -LiteralPath (Join-Path $Stage '.tty7-inno-install') -PathType Leaf)) {
        Fail "the Inno payload is missing the .tty7-inno-install marker; installed copies would never be offered an in-app update"
    }
    if (Test-Path -LiteralPath (Join-Path $Stage '.tty7-portable')) {
        Fail "the Inno payload carries the portable marker, which would misroute the updater"
    }
    if (-not (Test-Path -LiteralPath (Join-Path $Stage 'tty7-server.exe') -PathType Leaf)) {
        Fail "the Inno payload is missing tty7-server.exe"
    }
    Assert-BinaryVersion (Join-Path $Stage 'tty7-app.exe') 'the installed tty7-app.exe'
    Assert-ServerPayload $Stage 'the Inno payload'
    Assert-ConptyPair $Stage 'the Inno payload'
    Assert-NoVcRuntime $Stage 'the Inno payload'
}

# ---- Setup executable ----------------------------------------------------
# The GUI checks this numeric version before launching Setup.
if (-not (Test-Path -LiteralPath $Setup -PathType Leaf)) {
    Fail "the Windows installer is missing: $Setup"
} else {
    $info = (Get-Item -LiteralPath $Setup).VersionInfo
    $actual = "$($info.FileMajorPart).$($info.FileMinorPart).$($info.FileBuildPart)"
    if ($actual -ne $VersionCore) {
        Fail "$Setup reports file version '$actual', expected '$VersionCore'"
    }
}

if ($failures.Count -gt 0) {
    foreach ($failure in $failures) { Write-Output "::error::$failure" }
    throw "the Windows release package would not be updatable in place ($($failures.Count) problem(s))"
}

Write-Output "Windows package verified: markers, payload and versions match $Version"
