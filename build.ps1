#Requires -Version 7.3
[CmdletBinding()]
param(
    [switch]$WindowsOnly,
    [switch]$Install
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$uninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Tautog.Desktop_is1'
if (!$PSBoundParameters.ContainsKey('Install')) {
    $Install = Test-Path -LiteralPath $uninstallKey
}

function Get-TautogCompiler {
    $compiler = Get-Command ISCC.exe -CommandType Application -ErrorAction SilentlyContinue
    if ($compiler) { return $compiler.Source }
    foreach ($root in @("$env:LOCALAPPDATA\Programs", [Environment]::GetFolderPath('ProgramFilesX86'))) {
        $path = Join-Path $root 'Inno Setup 6\ISCC.exe'
        if (Test-Path -LiteralPath $path -PathType Leaf) { return $path }
    }
    throw '请安装含简体中文语言文件的 Inno Setup 6，或将 ISCC.exe 加入 PATH。'
}

function Get-TautogFirmwareVersion {
    $cmake = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'S2-Mini-Bridge\CMakeLists.txt') -Raw
    if ($cmake -notmatch '(?m)^set\(PROJECT_VER\s+([0-9]+\.[0-9]+\.[0-9]+)\)') {
        throw '无法读取 S2 固件版本。'
    }
    return $Matches[1]
}

function Sync-TautogDelivery([string]$Out, [string]$Version, [string]$FirmwareVersion) {
    $dist = Join-Path $PSScriptRoot "S2-Mini-Bridge\dist\S2-Mini-Bridge-pair-$FirmwareVersion.zip"
    $firmware = Join-Path $Out "S2-Mini-Bridge-pair-$FirmwareVersion.zip"
    if (Test-Path -LiteralPath $dist) {
        Copy-Item -LiteralPath $dist -Destination $firmware -Force
    }
    $keep = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    [void]$keep.Add("tautog-windows-amd64-$Version-setup.exe")
    [void]$keep.Add("tautog-linux-amd64-$Version")
    [void]$keep.Add("S2-Mini-Bridge-pair-$FirmwareVersion.zip")
    Get-ChildItem -LiteralPath $Out -Force | ForEach-Object {
        if ($keep.Contains($_.Name)) { return }
        $drop = if ($_.PSIsContainer) { $_.Name -like 'tautog-*' } else { $_.Name -like 'tautog-*' -or $_.Name -like 'S2-Mini-Bridge-pair-*.zip' }
        if ($drop) { Remove-Item -LiteralPath $_.FullName -Recurse -Force }
    }
}

function Install-TautogDesktop([string]$Setup, [string]$Version, [string]$Hash) {
    $log = Join-Path $env:CARGO_TARGET_DIR 'windows-install.log'
    $options = '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/SP-', "/LOG=""$log"""
    $process = Start-Process -FilePath $Setup -WindowStyle Hidden -ArgumentList $options -Wait -PassThru
    if ($process.ExitCode -ne 0) {
        throw "无线终端安装失败，退出码 $($process.ExitCode)。请检查安装日志 $log"
    }
    $entry = Get-ItemProperty -LiteralPath $uninstallKey
    $installed = Join-Path $entry.InstallLocation 'tautog-windows-amd64.exe'
    if ($entry.DisplayVersion -ne $Version -or (Get-FileHash -LiteralPath $installed).Hash -ne $Hash) {
        throw "已安装版本或程序校验失败，详见 $log"
    }
    $interface = & $installed --terminal-version | Out-String
    if ($interface.Trim() -ne 'tautog-desktop-v3') { throw '已安装程序的终端接口检查失败。' }
    Write-Output "已安装并校验无线终端 $Version  $installed"
}

Push-Location $PSScriptRoot
try {
    $iscc = Get-TautogCompiler
    $env:CARGO_TARGET_DIR = Join-Path $env:LOCALAPPDATA 'tautog-build'
    $package = (cargo metadata --no-deps --locked --format-version 1 | ConvertFrom-Json).packages |
        Where-Object name -eq 'bt-ssh'
    # Cargo reports the exact executable and OUT_DIR even on a cached build.
    $events = cargo build --release --locked --message-format=json-render-diagnostics |
        ConvertFrom-Json | Where-Object package_id -eq $package.id
    $client = ($events | Where-Object executable).executable
    $icon = Join-Path ($events | Where-Object reason -eq 'build-script-executed').out_dir 'tautog.ico'
    $version = $package.version
    if ((Get-Item -LiteralPath $client).VersionInfo.ProductVersion -ne $version) {
        throw 'Windows 程序与 Cargo 版本不一致。'
    }
    $out = Join-Path $PSScriptRoot '交付'
    $setup = Join-Path $out "tautog-windows-amd64-$version-setup.exe"
    & $iscc /Q "/O$out" "/DAppVersion=$version" "/DClientPath=$client" "/DIconPath=$icon" 'installer\tautog.iss'
    if (!$WindowsOnly) {
        wsl -d Ubuntu -- bash -lc 'bash build-linux.sh'
    }
    $firmwareVersion = Get-TautogFirmwareVersion
    Sync-TautogDelivery $out $version $firmwareVersion
    $hash = (Get-FileHash -LiteralPath $client).Hash
    & "$PSScriptRoot/agent/install.ps1" -SyncOnly
    if ($Install) { Install-TautogDesktop $setup $version $hash }
    $files = @(
        $setup,
        (Join-Path $out "tautog-linux-amd64-$version"),
        (Join-Path $out "S2-Mini-Bridge-pair-$firmwareVersion.zip")
    ) | Where-Object { Test-Path -LiteralPath $_ }
    Get-FileHash -LiteralPath $files
} finally {
    Pop-Location
}
