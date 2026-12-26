#Requires -Version 7.3
[CmdletBinding()]
param([switch]$SyncOnly)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$dest = Join-Path $env:LOCALAPPDATA 'tautog-mcp'
$python = Join-Path $dest 'venv/Scripts/python.exe'
$adapter = Join-Path $dest 'kali_bt.py'
$installed = Join-Path $dest 'bt-ssh.exe'
$cache = Join-Path $env:LOCALAPPDATA 'tautog-build'
$client = Join-Path $cache 'release/bt-ssh.exe'
if ($SyncOnly) {
    if (!(Test-Path -LiteralPath $adapter)) { return }
} else {
    # Use the same incremental build directory as build.ps1, even if a
    # different release remains in the repository's default target folder.
    cargo build --release --locked --target-dir $cache --manifest-path "$PSScriptRoot/../Cargo.toml"
    if (!(Test-Path -LiteralPath $python)) {
        uv venv --python 3.12 "$dest/venv"
    }
    uv pip install --python $python 'mcp==1.30.0'
}
function Test-TautogTerminal([string]$Path) {
    $version = & $Path --terminal-version | Out-String
    if ($version.Trim() -ne 'tautog-terminal-v1') { throw '终端客户端接口版本错误' }
}
Test-TautogTerminal $client
# Stage and replace on the same volume. A locked worker must not be truncated.
foreach ($source in @($client, "$PSScriptRoot/kali_bt.py")) {
    $target = Join-Path $dest (Split-Path $source -Leaf)
    $hash = (Get-FileHash -LiteralPath $source).Hash
    if ((Test-Path -LiteralPath $target) -and (Get-FileHash -LiteralPath $target).Hash -eq $hash) {
        continue
    }
    $temp = "$target.$PID.tmp"
    try {
        Copy-Item -LiteralPath $source -Destination $temp
        if ((Get-FileHash -LiteralPath $temp).Hash -ne $hash) { throw "校验失败 $target" }
        [System.IO.File]::Move($temp, $target, $true)
    } finally {
        if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp }
    }
}
Test-TautogTerminal $installed
if (!$SyncOnly) {
    $entry = (codex mcp list --json | ConvertFrom-Json) | Where-Object name -eq 'kali-bt'
    if (!$entry -or $entry.transport.command -ne $python -or
        $entry.transport.args.Count -ne 2 -or $entry.transport.args[0] -cne '-I' -or
        $entry.transport.args[1] -ne $adapter) {
        codex mcp add kali-bt -- $python -I $adapter
    } elseif (!$entry.enabled) {
        Write-Warning 'kali-bt 当前已禁用，保留原设置。'
    }
}
Write-Output "MCP 文件已同步到 $dest。已运行的 MCP 进程需重新加载。"
