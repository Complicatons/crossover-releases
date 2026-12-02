# Build the Crossover Windows installer + portable zip.
#
# Prerequisites (one-time):
#   winget install -e --id JRSoftware.InnoSetup
#   cargo (Rust toolchain)
#
# Produces, by default, in the repository's dist directory (override with -OutDir):
#   Crossover-Setup-<version>.exe      — Inno Setup installer
#   crossover-portable-<version>.zip   — unpack-and-run zip
#
# Run from anywhere (paths are resolved relative to this script):
#   powershell -ExecutionPolicy Bypass -File packaging\windows\build-installer.ps1
#   powershell -ExecutionPolicy Bypass -File packaging\windows\build-installer.ps1 -OutDir D:\some\dir

param(
    # output directory for the artifacts (default: <repo>\dist)
    [string]$OutDir,
    [string]$IsccPath
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path  # packaging\windows
$RepoRoot  = Resolve-Path (Join-Path $ScriptDir "..\..")
if (-not $OutDir) { $OutDir = Join-Path $RepoRoot "dist" }
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

# --- version from Cargo.toml (single source of truth) -------------------
$cargoToml = Get-Content (Join-Path $RepoRoot "Cargo.toml") -Raw
$Version = [regex]::Match($cargoToml, '(?m)^version\s*=\s*"([^"]+)"').Groups[1].Value
if (-not $Version) { throw "could not parse version from Cargo.toml" }
Write-Host "Crossover version: $Version"

# --- release binaries ---------------------------------------------------
# CROSSOVER_COMMIT: the daemon's Hello embeds the short commit (N6).
# shadow-rs picks it up from .git when present; export it explicitly so
# CI-less / tarball builds still stamp the real hash (8 ASCII chars).
$Commit = (git -C $RepoRoot rev-parse --short=8 HEAD).Trim()
if (-not $Commit) { $Commit = "00000000" }
$env:CROSSOVER_COMMIT = $Commit
Write-Host "CROSSOVER_COMMIT: $Commit"

$env:CARGO_INCREMENTAL = "0"
cargo build --manifest-path (Join-Path $RepoRoot "Cargo.toml") --locked --release --no-default-features -p crossover -p crossover-ui
if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed" }

$Daemon = Join-Path $RepoRoot "target\release\crossover.exe"
$Ui     = Join-Path $RepoRoot "target\release\crossover-ui.exe"
foreach ($bin in $Daemon, $Ui) {
    if (-not (Test-Path $bin)) { throw "missing build output: $bin" }
}

# --- Inno Setup compiler ------------------------------------------------
$IsccCandidates = @(
    $IsccPath,
    (Get-Command ISCC.exe -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source -First 1),
    (Join-Path ([Environment]::GetFolderPath("LocalApplicationData")) "Programs\Inno Setup 6\ISCC.exe"),
    (Join-Path $env:LOCALAPPDATA "Programs\Inno Setup 6\ISCC.exe"),
    (Join-Path ${env:ProgramFiles(x86)} "Inno Setup 6\ISCC.exe"),
    (Join-Path $env:ProgramFiles "Inno Setup 6\ISCC.exe")
)
$Iscc = $IsccCandidates | Where-Object { $_ -and (Test-Path -LiteralPath $_ -PathType Leaf) } | Select-Object -First 1
if (-not $Iscc) { throw "ISCC.exe not found - install Inno Setup: winget install -e --id JRSoftware.InnoSetup" }

# --- installer ----------------------------------------------------------
& $Iscc "/DAppVersion=$Version" "/O$OutDir" (Join-Path $ScriptDir "crossover.iss")
if ($LASTEXITCODE -ne 0) { throw "ISCC failed" }
$SetupExe = Join-Path $OutDir "Crossover-Setup-$Version.exe"
if (-not (Test-Path $SetupExe)) { throw "installer not produced: $SetupExe" }

# --- portable zip -------------------------------------------------------
# Layout matches the installed dir: binaries at the root, firewall\ next
# to them (the firewall ps1 resolves the daemon as ..\crossover.exe).
$tempRoot = [System.IO.Path]::GetFullPath([System.IO.Path]::GetTempPath())
$Stage = Join-Path $tempRoot ("crossover-portable-" + [Guid]::NewGuid().ToString("N"))
if (![System.IO.Path]::GetFullPath($Stage).StartsWith($tempRoot, [StringComparison]::OrdinalIgnoreCase)) {
    throw "Portable staging directory escaped the temporary directory"
}
New-Item -ItemType Directory -Path $Stage | Out-Null

try {
    $stageFirewall = New-Item -ItemType Directory -Path (Join-Path $Stage "firewall")
    Copy-Item -LiteralPath $Daemon, $Ui -Destination $Stage
    Copy-Item -LiteralPath (Join-Path $ScriptDir "portable-README.txt") -Destination (Join-Path $Stage "README.txt")
    Copy-Item -LiteralPath (Join-Path $RepoRoot "LICENSE") -Destination (Join-Path $Stage "LICENSE.txt")
    Copy-Item -LiteralPath (Join-Path $RepoRoot "firewall\crossover-firewall.ps1"), (Join-Path $RepoRoot "firewall\crossover.xml") -Destination $stageFirewall.FullName
    $PortableZip = Join-Path $OutDir "crossover-portable-$Version.zip"
    Compress-Archive -Path (Join-Path $Stage "*") -DestinationPath $PortableZip -Force
} finally {
    $resolvedStage = (Resolve-Path -LiteralPath $Stage).ProviderPath
    if ($resolvedStage -eq $Stage) {
        Remove-Item -LiteralPath $resolvedStage -Recurse -Force
    }
}

# --- summary ------------------------------------------------------------
Write-Host ""
Write-Host "Artifacts:"
Get-Item $SetupExe, $PortableZip | ForEach-Object { Write-Host ("  {0}  ({1:N0} bytes)" -f $_.FullName, $_.Length) }
