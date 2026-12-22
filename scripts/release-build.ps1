# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
#
# Munrel Dictate Windows release build, in stages: the Windows twin of
# scripts/release-build.sh. The release workflow runs each stage in its own
# job; a maintainer's PC runs them all in a row (scripts/release-public.sh
# --runner local). Same script, same steps on both.
#
#   build     bundled VAD and Scribe runtime (pinned, verified), then the app
#             and its update helper (cargo build --release)
#   notices   THIRD_PARTY_LICENSES.txt (cargo-about)
#   package   the NSIS installer (signed when the certificate is set)
#   all       the three, in that order (default)
#
# Usage:
#   pwsh -File scripts/release-build.ps1 -Version 0.2.4
#   pwsh -File scripts/release-build.ps1 -Version 0.2.4 -Stage build -Handoff dist/windows-build.tar
#   pwsh -File scripts/release-build.ps1 -Version 0.2.4 -Stage package -Handoff dist/windows-build.tar
#
# -Handoff FILE: build also packs what package needs into FILE; package
# unpacks it first (the release workflow runs them on different machines).
#
# Output: dist/Munrel-Dictate-<version>-setup.exe (installer and self-update).
#
# Needs: Visual Studio (C++ workload), the Vulkan SDK (VULKAN_SDK), Git for
# Windows (its bash runs the fetch and notices scripts), NSIS for package.
# Outside a Visual Studio shell, the MSVC environment is entered here.
#
# Environment:
#   MUNREL_DICTATE_UPDATE_PUBKEY  compiled in; default packaging/update-pubkey.b64
#   MUNREL_DICTATE_POSTHOG_KEY    compiled in when set (opt-in telemetry)
#   WINDOWS_CERT_PFX_BASE64, WINDOWS_CERT_PASSWORD   package (signing, optional)
#   CARGO_TARGET_DIR              honoured (default: target\)

[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string] $Version,
    [ValidateSet("build", "notices", "package", "all")]
    [string] $Stage = "all",
    [string] $Handoff = ""
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$RepoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $RepoRoot

function Write-Step([string] $Message) { Write-Host "==> $Message" }
function Stop-Release([string] $Message) { Write-Host "error: $Message" -ForegroundColor Red; exit 1 }
function Assert-Exit([string] $What) { if ($LASTEXITCODE -ne 0) { Stop-Release "$What failed (exit $LASTEXITCODE)" } }

if ($Version -notmatch '^\d+\.\d+\.\d+$') { Stop-Release "-Version X.Y.Z required" }
$cargoVersion = (Select-String -LiteralPath "Cargo.toml" -Pattern '^version\s*=\s*"([^"]+)"' |
    Select-Object -First 1).Matches[0].Groups[1].Value
if ($cargoVersion -ne $Version) { Stop-Release "version $Version does not match Cargo.toml ($cargoVersion)" }

# The update channel's public key (see release-build.sh).
if (-not $env:MUNREL_DICTATE_UPDATE_PUBKEY) {
    $env:MUNREL_DICTATE_UPDATE_PUBKEY = (Get-Content -LiteralPath "packaging\update-pubkey.b64" -Raw).Trim()
}
if (-not $env:MUNREL_DICTATE_UPDATE_PUBKEY) { Stop-Release "empty update public key: this release could not update itself" }

$TargetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { "target" }
$BinDir = Join-Path $TargetDir "release"
$RuntimeDir = "build\scribe-runtime-windows-x64"
# Windows' own bsdtar: Git's GNU tar reads "C:" as a remote host.
$Tar = Join-Path $env:SystemRoot "System32\tar.exe"

# Git Bash, by its full path. Its usr\bin holds a coreutils link.exe that
# must never shadow MSVC's on PATH (v0.2.2): bash.exe sets that folder up
# for its own scripts only. Never `bash` from PATH: it may be WSL's.
function Find-GitBash {
    $candidates = @()
    $git = Get-Command git.exe -ErrorAction SilentlyContinue
    if ($git) {
        $gitRoot = Split-Path -Parent (Split-Path -Parent $git.Source)
        $candidates += Join-Path $gitRoot "bin\bash.exe"
    }
    $candidates += Join-Path $env:ProgramFiles "Git\bin\bash.exe"
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate) { return $candidate }
    }
    Stop-Release "Git Bash not found (Git for Windows): the fetch and notices scripts need it"
}

function Invoke-Bash([string] $Script, [string[]] $Arguments) {
    & $script:Bash $Script @Arguments
    Assert-Exit $Script
}

# No Git usr\bin on PATH while cargo links (see Find-GitBash).
function Remove-GitUsrBin {
    $env:PATH = (($env:PATH -split ';') | Where-Object { $_ -and $_ -notmatch '\\Git\\usr\\bin\\?$' }) -join ';'
}

# MSVC, Vulkan SDK and CMake settings, as .github/actions/windows-build-env
# sets them in CI; whatever is already set is kept.
function Initialize-BuildEnvironment {
    if (-not $env:VCINSTALLDIR) {
        $vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
        if (-not (Test-Path -LiteralPath $vswhere)) { Stop-Release "Visual Studio not found (no vswhere.exe)" }
        $vs = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
        if (-not $vs) { Stop-Release "Visual Studio has no C++ x64 tools" }
        Import-Module (Join-Path $vs "Common7\Tools\Microsoft.VisualStudio.DevShell.dll")
        Enter-VsDevShell -VsInstallPath $vs -SkipAutomaticLocation -DevCmdArguments "-arch=x64 -host_arch=x64" | Out-Null
        Set-Location $RepoRoot
        Write-Step "MSVC environment: $vs"
    }
    if (-not $env:VULKAN_SDK) { Stop-Release "VULKAN_SDK is not set: install the Vulkan SDK (the speech engine's GPU backend)" }
    if (-not $env:CMAKE_GENERATOR) {
        $ninja = Get-Command ninja.exe -ErrorAction SilentlyContinue
        if (-not $ninja) { Stop-Release "ninja.exe is not on PATH (it comes with the MSVC environment)" }
        $env:CMAKE_GENERATOR = "Ninja"
        $env:CMAKE_MAKE_PROGRAM = $ninja.Source
    }
    if (-not $env:CMAKE_TOOLCHAIN_FILE) {
        $env:CMAKE_TOOLCHAIN_FILE = Join-Path $RepoRoot "packaging\windows\cmake-toolchain.cmake"
    }
    Remove-GitUsrBin
}

# Stage the pinned Scribe runtime, unless the very same pin is already staged.
function Get-ScribeRuntime {
    $plan = & $script:Bash ./scripts/fetch-scribe-runtime.sh --platform windows-x64 --dry-run | Out-String | ConvertFrom-Json
    Assert-Exit "fetch-scribe-runtime.sh --dry-run"
    $staged = Join-Path $RuntimeDir ".runtime.json"
    if ((Test-Path -LiteralPath $staged) -and ((Get-Content -LiteralPath $staged -Raw | ConvertFrom-Json).sha256 -eq $plan.sha256)) {
        Write-Step "Scribe runtime already staged ($($plan.sha256.Substring(0, 12))...)"
        return
    }
    Invoke-Bash ./scripts/fetch-scribe-runtime.sh @("--platform", "windows-x64", "--stage-dir", ($RuntimeDir -replace '\\', '/'))
}

function Invoke-BuildStage {
    Write-Step "build: VAD, Scribe runtime, app and update helper"
    Invoke-Bash ./scripts/fetch-default-model.sh @("--manifest", "assets/models/vad-model.json")
    Get-ScribeRuntime
    Initialize-BuildEnvironment
    cargo build --release --locked
    Assert-Exit "cargo build"
    cargo build --release --locked -p munrel-update-helper
    Assert-Exit "cargo build -p munrel-update-helper"
    if ($Handoff) {
        $vad = (Get-Content -LiteralPath "assets\models\vad-model.json" -Raw | ConvertFrom-Json).file
        $paths = @(
            (Join-Path $BinDir "munrel-dictate.exe"),
            (Join-Path $BinDir "munrel-update-helper.exe"),
            $RuntimeDir,
            "assets\models\$vad"
        )
        $paths += @(Get-ChildItem -LiteralPath $BinDir -Filter *.dll -File | ForEach-Object { Join-Path $BinDir $_.Name })
        $libs = Join-Path $BinDir "transcribe-libs"
        if (Test-Path -LiteralPath $libs) { $paths += $libs }
        foreach ($path in $paths) {
            if ([System.IO.Path]::IsPathRooted($path)) { Stop-Release "-Handoff needs the target folder inside the repository" }
        }
        New-Item -ItemType Directory -Force -Path (Split-Path -Parent $Handoff) | Out-Null
        # -h: archive what links point to. ort links its DLLs (DirectML.dll,
        # onnxruntime.dll) into target\release from its download cache; packed
        # as links, they dangle on the package runner (0.2.4: « Could not find
        # a part of the path …\DirectML.dll »).
        & $Tar -chf $Handoff @paths
        Assert-Exit "tar (handoff)"
        Write-Step "handoff: $Handoff"
    }
}

function Invoke-NoticesStage {
    Write-Step "notices: THIRD_PARTY_LICENSES.txt"
    cargo about --version *> $null
    if ($LASTEXITCODE -ne 0) {
        $savedPath = $env:PATH
        Remove-GitUsrBin
        cargo install cargo-about --locked --features cli
        $code = $LASTEXITCODE
        $env:PATH = $savedPath
        if ($code -ne 0) { Stop-Release "cargo install cargo-about failed (exit $code)" }
    }
    Invoke-Bash ./scripts/third-party-licenses.sh @()
}

function Invoke-PackageStage {
    if ($Handoff) {
        if (-not (Test-Path -LiteralPath $Handoff)) { Stop-Release "handoff missing: $Handoff" }
        & $Tar -xf $Handoff
        Assert-Exit "tar (handoff)"
    }
    Write-Step "package: installer"
    if (-not (Get-Command makensis -ErrorAction SilentlyContinue)) {
        $nsis = Join-Path ${env:ProgramFiles(x86)} "NSIS"
        if (-not (Test-Path -LiteralPath (Join-Path $nsis "makensis.exe"))) {
            Stop-Release "NSIS is not installed (winget install NSIS.NSIS)"
        }
        $env:PATH = "$nsis;$env:PATH"
    }
    & (Join-Path $PSScriptRoot "package-windows.ps1") -Version $Version `
        -Binary (Join-Path (Resolve-Path -LiteralPath $BinDir) "munrel-dictate.exe") -ScribeRuntimeDir $RuntimeDir
    Assert-Exit "package-windows.ps1"
    Write-Step "dist\Munrel-Dictate-$Version-setup.exe"
}

if ($Stage -in "build", "notices", "all") { $script:Bash = Find-GitBash }
switch ($Stage) {
    "build" { Invoke-BuildStage }
    "notices" { Invoke-NoticesStage }
    "package" { Invoke-PackageStage }
    "all" { Invoke-BuildStage; Invoke-NoticesStage; Invoke-PackageStage }
}
