#Requires -Version 7.3
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
Push-Location $PSScriptRoot
try {
    $env:CARGO_TARGET_DIR = Join-Path $env:LOCALAPPDATA 'tautog-build'
    cargo build --release --locked
    wsl -d Ubuntu -- bash -lc 'bash build-linux.sh'
    Copy-Item -LiteralPath "$env:CARGO_TARGET_DIR\release\bt-ssh.exe" -Destination '交付\tautog-windows-amd64.exe'
    & "$PSScriptRoot/agent/install.ps1" -SyncOnly
    Get-FileHash '交付\tautog-windows-amd64.exe','交付\tautog-linux-amd64'
} finally {
    Pop-Location
}
