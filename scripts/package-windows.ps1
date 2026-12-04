# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
#
# Stage the Windows build and build the NSIS installer for Munrel Dictate.
#
# The build is done by CI (`cargo build --release`); this script starts from an
# existing munrel-dictate.exe. It never compiles.
#
#   pwsh -File scripts/package-windows.ps1 -Version 0.1.0
#   pwsh -File scripts/package-windows.ps1 -Version 0.1.0 -DryRun
#
# Signing is conditional: with WINDOWS_CERT_PFX_BASE64 and WINDOWS_CERT_PASSWORD
# set, the installer is signed with signtool; without them it warns and produces
# an unsigned installer (a fork without secrets still builds). CI decides
# whether that build may be published.
#
# No speech model ships: they are all installed from the catalogue at first
# launch. Only the Silero VAD (assets/models/vad-model.json, pinned) is bundled.

[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string] $Version,

    [string] $Binary = "",
    [string] $OutputDir = "",
    [string] $ScribeRuntimeDir = $env:SCRIBE_RUNTIME_DIR,
    [switch] $DryRun,
    [switch] $AllowMissingNotices,
    # Local smoke test only: an installer without Scribe's runtime must not be published.
    [switch] $WithoutScribeRuntime
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$RepoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $RepoRoot

function Write-Step($message) { Write-Host "==> $message" }
function Write-Warn($message) { Write-Warning $message }
function Die($message) { [Console]::Error.WriteLine("error: $message"); exit 1 }

try {
    if ($Version -notmatch '^\d+\.\d+\.\d+$') {
        Die "Version must be X.Y.Z, got '$Version'."
    }
    if ($env:OS -ne "Windows_NT") {
        Write-Warn "this script targets Windows; continuing anyway (paths may be wrong)"
    }

    if ([string]::IsNullOrEmpty($OutputDir)) { $OutputDir = Join-Path $RepoRoot "dist" }
    if ([string]::IsNullOrEmpty($Binary)) {
        $Binary = Join-Path $RepoRoot "target\release\munrel-dictate.exe"
    }

    # --- binary -----------------------------------------------------------
    if (-not (Test-Path -LiteralPath $Binary -PathType Leaf)) {
        Die "binary not found: $Binary (build it first: cargo build --release)"
    }
    Write-Step "binary:  $Binary"

    # --- no speech model in the installer ----------------------------------
    # Every speech model is installed from the catalogue at first launch (the
    # onboarding's model step); only the small Silero VAD below ships.

    # --- bundled voice-activity detector (Silero), same pin rules ----------
    $VadManifestPath = Join-Path $RepoRoot "assets\models\vad-model.json"
    if (-not (Test-Path -LiteralPath $VadManifestPath -PathType Leaf)) { Die "missing $VadManifestPath" }
    $VadManifest = Get-Content -LiteralPath $VadManifestPath -Raw | ConvertFrom-Json
    $VadFile = [string] $VadManifest.file
    if ([string]::IsNullOrWhiteSpace($VadFile) -or $VadFile -match '[\\/]') { Die "vad-model.json 'file' must be a plain file name." }
    $VadPath = Join-Path $RepoRoot "assets\models\$VadFile"
    if (-not (Test-Path -LiteralPath $VadPath -PathType Leaf)) {
        Die "bundled VAD missing: $VadPath`n       Fetch it with scripts/fetch-default-model.sh --manifest assets/models/vad-model.json."
    }
    if ((Get-Item -LiteralPath $VadPath).Length -ne [int64] $VadManifest.size_bytes) { Die "VAD size mismatch." }
    $VadSha = (Get-FileHash -LiteralPath $VadPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($VadSha -ne ([string] $VadManifest.sha256).ToLowerInvariant()) { Die "VAD sha256 mismatch: got $VadSha." }
    Write-Step "VAD verified ($VadFile)"

    # --- notices ----------------------------------------------------------
    $Notices = Join-Path $RepoRoot "THIRD_PARTY_LICENSES.txt"
    if (-not (Test-Path -LiteralPath $Notices -PathType Leaf) -or (Get-Item $Notices).Length -eq 0) {
        if ($AllowMissingNotices) {
            Write-Warn "THIRD_PARTY_LICENSES.txt missing; producing an incomplete installer (do not publish)"
        } else {
            Die "THIRD_PARTY_LICENSES.txt is missing. Generate it with scripts/third-party-licenses.sh (or pass -AllowMissingNotices for a smoke test)."
        }
    }

    # --- stage ------------------------------------------------------------
    $Stage = Join-Path $OutputDir "stage"
    Write-Step "staging into $Stage"
    if (Test-Path -LiteralPath $Stage) { Remove-Item -LiteralPath $Stage -Recurse -Force }
    New-Item -ItemType Directory -Path $Stage | Out-Null
    New-Item -ItemType Directory -Path (Join-Path $Stage "models") | Out-Null
    New-Item -ItemType Directory -Path (Join-Path $Stage "licenses") | Out-Null

    Copy-Item -LiteralPath $Binary -Destination (Join-Path $Stage "munrel-dictate.exe") -Force
    # The update helper, built beside the app (cargo build --release -p munrel-update-helper).
    $Helper = Join-Path (Split-Path -Parent $Binary) "munrel-update-helper.exe"
    if (-not (Test-Path -LiteralPath $Helper)) { throw "update helper not found: $Helper" }
    Copy-Item -LiteralPath $Helper -Destination (Join-Path $Stage "munrel-update-helper.exe") -Force

    # Native runtime DLLs (ONNX Runtime for the Silero gate; ggml/transcribe if a
    # shared build ever ships on Windows). They must sit next to the exe.
    $binaryDir = Split-Path -Parent (Resolve-Path -LiteralPath $Binary)
    $runtimeDlls = @(Get-ChildItem -Path $binaryDir -Filter *.dll -File -ErrorAction SilentlyContinue)
    $libDir = Join-Path $binaryDir "transcribe-libs"
    if (Test-Path -LiteralPath $libDir) {
        $runtimeDlls += @(Get-ChildItem -Path $libDir -Filter *.dll -File -ErrorAction SilentlyContinue)
    }
    if ($runtimeDlls.Count -eq 0) {
        Write-Warning "no runtime DLL next to $Binary; the app will fail to start if ONNX Runtime is required"
    } else {
        Write-Step "runtime DLLs: $($runtimeDlls.Count)"
        foreach ($dll in $runtimeDlls) {
            Copy-Item -LiteralPath $dll.FullName -Destination (Join-Path $Stage $dll.Name) -Force
        }
    }
    Copy-Item -LiteralPath $VadPath -Destination (Join-Path $Stage "models\$VadFile") -Force

    # NOTICE carries the "Powered by Munrel" attribution (AGPL-3.0 section 7(b))
    # and the upstream model attributions; About -> "Licences tierces" opens licenses\.
    foreach ($doc in @("LICENSE", "NOTICE", "LICENSE-MODELS.md", "COMMERCIAL.md")) {
        $src = Join-Path $RepoRoot $doc
        if (-not (Test-Path -LiteralPath $src)) { Die "missing licence document: $doc" }
        Copy-Item -LiteralPath $src -Destination (Join-Path $Stage "licenses\$doc") -Force
    }
    if (Test-Path -LiteralPath $Notices -PathType Leaf) {
        Copy-Item -LiteralPath $Notices -Destination (Join-Path $Stage "licenses\THIRD_PARTY_LICENSES.txt") -Force
        Copy-Item -LiteralPath $Notices -Destination (Join-Path $Stage "THIRD_PARTY_LICENSES.txt") -Force
    }

    # Scribe runtime (llama-server.exe + its DLLs, staged by
    # scripts/fetch-scribe-runtime.sh --platform windows-x64): required for a
    # release. The app looks for scribe-runtime\llama-server.exe next to its exe.
    if ([string]::IsNullOrWhiteSpace($ScribeRuntimeDir)) {
        if (-not $WithoutScribeRuntime) {
            Die "-ScribeRuntimeDir is required (stage it with scripts/fetch-scribe-runtime.sh --platform windows-x64), or pass -WithoutScribeRuntime for a smoke test only."
        }
        Write-Warn "no Scribe runtime (-WithoutScribeRuntime): Scribe cleanup unavailable; do not publish this installer"
    } else {
        if (-not (Test-Path -LiteralPath (Join-Path $ScribeRuntimeDir "llama-server.exe") -PathType Leaf)) {
            Die "no llama-server.exe in $ScribeRuntimeDir"
        }
        $runtimeLicense = Join-Path $ScribeRuntimeDir "LICENSE-llama.cpp.txt"
        if (-not (Test-Path -LiteralPath $runtimeLicense -PathType Leaf)) {
            Die "no LICENSE-llama.cpp.txt in $ScribeRuntimeDir (llama.cpp's MIT notice must ship)"
        }
        Write-Step "runtime: staging llama-server.exe from $ScribeRuntimeDir"
        New-Item -ItemType Directory -Path (Join-Path $Stage "scribe-runtime") | Out-Null
        Copy-Item -Path (Join-Path $ScribeRuntimeDir "*") -Destination (Join-Path $Stage "scribe-runtime") -Recurse -Force
        Copy-Item -LiteralPath $runtimeLicense -Destination (Join-Path $Stage "licenses\LICENSE-llama.cpp.txt") -Force
    }

    # --- installer --------------------------------------------------------
    $OutFile = Join-Path $OutputDir "Munrel-Dictate-$Version-setup.exe"
    $Nsi = Join-Path $RepoRoot "packaging\windows\dictate.nsi"
    $Icon = Join-Path $RepoRoot "packaging\windows\installer.ico"

    if ($DryRun) {
        Write-Step "[dry-run] staging complete; the installer was NOT built"
        Write-Host ""
        Write-Host "Would run:"
        Write-Host "  makensis /V2 /DVERSION=$Version /DSTAGE_DIR=`"$Stage`" /DOUTFILE=`"$OutFile`" $Nsi"
        if (Test-Path -LiteralPath $Icon) { Write-Host "           /DICON_FILE=`"$Icon`"" }
        Write-Host ""
        Write-Host "Staged files:"
        Get-ChildItem -LiteralPath $Stage -Recurse -File |
            ForEach-Object { Write-Host ("  {0,10:N0}  {1}" -f $_.Length, $_.FullName.Substring($Stage.Length + 1)) }
        exit 0
    }

    $Makensis = Get-Command makensis -ErrorAction SilentlyContinue
    if (-not $Makensis) {
        Die "makensis not found. Install NSIS (choco install nsis) or add it to PATH."
    }

    Write-Step "building installer"
    $nsiArgs = @("/V2", "/DVERSION=$Version", "/DSTAGE_DIR=$Stage", "/DOUTFILE=$OutFile")
    if (Test-Path -LiteralPath $Icon) { $nsiArgs += "/DICON_FILE=$Icon" }
    $nsiArgs += $Nsi

    & $Makensis.Source @nsiArgs
    if ($LASTEXITCODE -ne 0) { Die "makensis failed with exit code $LASTEXITCODE" }
    if (-not (Test-Path -LiteralPath $OutFile)) { Die "installer was not produced: $OutFile" }

    # --- signing ----------------------------------------------------------
    $PfxBase64 = $env:WINDOWS_CERT_PFX_BASE64
    $PfxPassword = $env:WINDOWS_CERT_PASSWORD
    if ([string]::IsNullOrWhiteSpace($PfxBase64) -or [string]::IsNullOrWhiteSpace($PfxPassword)) {
        Write-Warn "WINDOWS_CERT_PFX_BASE64 / WINDOWS_CERT_PASSWORD are not set: the installer is UNSIGNED."
        Write-Warn "A fork without secrets still builds; a published release must be signed."
    } else {
        # signtool is in the Windows SDK, not on PATH on a stock runner.
        $SigntoolPath = ""
        $signtoolCmd = Get-Command signtool -ErrorAction SilentlyContinue
        if ($signtoolCmd) {
            $SigntoolPath = $signtoolCmd.Source
        } else {
            $kitsRoot = Join-Path ${env:ProgramFiles(x86)} "Windows Kits\10\bin"
            if (Test-Path -LiteralPath $kitsRoot) {
                $candidates = Get-ChildItem -LiteralPath $kitsRoot -Directory |
                    Sort-Object Name -Descending
                foreach ($kit in $candidates) {
                    $candidate = Join-Path $kit.FullName "x64\signtool.exe"
                    if (Test-Path -LiteralPath $candidate) { $SigntoolPath = $candidate; break }
                }
            }
        }
        if ([string]::IsNullOrEmpty($SigntoolPath)) {
            Die "signtool not found but signing secrets are set; install the Windows SDK."
        }

        $timestampUrl = $env:WINDOWS_TIMESTAMP_URL
        if ([string]::IsNullOrWhiteSpace($timestampUrl)) { $timestampUrl = "http://timestamp.digicert.com" }

        $tmpPfx = Join-Path ([System.IO.Path]::GetTempPath()) ("munrel-sign-" + [guid]::NewGuid().ToString("n") + ".pfx")
        try {
            [System.IO.File]::WriteAllBytes($tmpPfx, [Convert]::FromBase64String($PfxBase64))
            Write-Step "signing $OutFile"
            & $SigntoolPath sign /fd sha256 /td sha256 /tr $timestampUrl `
                /f $tmpPfx /p $PfxPassword $OutFile
            if ($LASTEXITCODE -ne 0) { Die "signtool sign failed with exit code $LASTEXITCODE" }
            Write-Step "verifying signature"
            & $SigntoolPath verify /pa /v $OutFile
            if ($LASTEXITCODE -ne 0) { Die "signtool verify failed with exit code $LASTEXITCODE" }
        } finally {
            if (Test-Path -LiteralPath $tmpPfx) { Remove-Item -LiteralPath $tmpPfx -Force }
        }
    }

    # --- report -----------------------------------------------------------
    $InstallerHash = (Get-FileHash -LiteralPath $OutFile -Algorithm SHA256).Hash.ToLowerInvariant()
    $InstallerSize = (Get-Item -LiteralPath $OutFile).Length
    Write-Step "installer: $OutFile"
    Write-Step "size:      $InstallerSize bytes"
    Write-Step "sha256:    $InstallerHash"
    Write-Step "done"
}
finally {
    Pop-Location
}
