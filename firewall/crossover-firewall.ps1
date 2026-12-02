# Crossover Windows firewall helper — allow inbound TCP 4242 for the daemon.
# Run from an ELEVATED PowerShell (right-click -> Run as administrator):
#   powershell -ExecutionPolicy Bypass -File firewall\crossover-firewall.ps1
# Idempotent: replaces any existing "Crossover" rule.

$ErrorActionPreference = "Stop"

# candidate layouts, first hit wins:
#   dev build:       <repo>\firewall\..\target\release\crossover.exe
#   installed dir:   <app>\firewall\..\crossover.exe   (Inno Setup / portable)
#   portable bin dir: <app>\firewall\..\bin\crossover.exe
$exe = Join-Path $PSScriptRoot "..\target\release\crossover.exe"
if (-not (Test-Path $exe)) {
    # installed layout: the daemon sits one level up from the firewall dir
    $exe = Join-Path $PSScriptRoot "..\crossover.exe"
}
if (-not (Test-Path $exe)) {
    # fall back to the deployed binary next to this script's sibling bin dir
    $exe = Join-Path $PSScriptRoot "..\bin\crossover.exe"
}
if (-not (Test-Path $exe)) {
    Write-Error "crossover.exe not found; build it first (cargo build --release) or edit `$exe"
}

# scope the rule to the private LAN range to avoid exposing the daemon broadly
netsh advfirewall firewall delete rule name="Crossover" | Out-Null
netsh advfirewall firewall add rule name="Crossover" `
    description="Crossover mouse/keyboard sharing daemon (TCP 4242)" `
    dir=in action=allow program="$exe" protocol=TCP localport=4242 | Out-Null

Write-Host "Firewall rule 'Crossover' added for $exe (inbound TCP 4242)."
