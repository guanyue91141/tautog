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
    $portable = Join-Path $out 'tautog-windows-amd64.exe'
    $setup = Join-Path $out "tautog-windows-amd64-$version-setup.exe"
    & $iscc /Q "/O$out" "/DAppVersion=$version" "/DClientPath=$client" "/DIconPath=$icon" 'installer\tautog.iss'
    $files = @($portable, $setup)
    if (!$WindowsOnly) {
        wsl -d Ubuntu -- bash -lc 'bash build-linux.sh'
        $files += Join-Path $out 'tautog-linux-amd64'
    }
    $hash = (Get-FileHash -LiteralPath $client).Hash
    if (!(Test-Path -LiteralPath $portable) -or (Get-FileHash -LiteralPath $portable).Hash -ne $hash) {
        Copy-Item -LiteralPath $client -Destination $portable
    }
    & "$PSScriptRoot/agent/install.ps1" -SyncOnly
    if ($Install) { Install-TautogDesktop $setup $version $hash }
    Get-FileHash -LiteralPath $files
} finally {
    Pop-Location
}
