#Requires -Version 7.3
[CmdletBinding()]
param([switch]$SyncOnly)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$dest = Join-Path $env:LOCALAPPDATA 'tautog-mcp'
$python = Join-Path $dest 'venv/Scripts/python.exe'
$adapter = Join-Path $dest 'terminal_mcp.py'
$legacyAdapter = Join-Path $dest 'kali_bt.py'
$installed = Join-Path $dest 'bt-ssh.exe'
$cache = Join-Path $env:LOCALAPPDATA 'tautog-build'
$client = Join-Path $cache 'release/bt-ssh.exe'
if ($SyncOnly) {
    if (!(Test-Path -LiteralPath $adapter)) {
        if (Test-Path -LiteralPath $legacyAdapter) {
            Write-Warning '检测到旧版 MCP，请运行 ./agent/install.ps1 迁移注册。'
        }
        return
    }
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
function Test-TautogRegistration($Entry, [string]$Script) {
    $t = $Entry.transport
    return $t.type -eq 'stdio' -and $t.command -eq $python -and
        $t.args.Count -eq 2 -and $t.args[0] -ceq '-I' -and $t.args[1] -eq $Script
}
if (!$SyncOnly) {
    $entries = codex mcp list --json | ConvertFrom-Json
    $entry = $entries | Where-Object name -eq 'tautog'
    if ($entry -and !(Test-TautogRegistration $entry $adapter)) {
        throw '当前配置中的 tautog 已指向其他程序，保留原注册。'
    }
    # Only the previous default installation belongs to this migration.
    $old = $entries | Where-Object name -eq 'kali-bt'
    $migrate = Test-TautogRegistration $old $legacyAdapter
    if ($migrate -and (!$old.enabled -or $null -ne $old.enabled_tools -or
        $old.disabled_tools -or $old.transport.env -or $old.transport.env_vars -or
        $old.transport.cwd -or $old.startup_timeout_sec -or $old.tool_timeout_sec)) {
        throw '旧版 MCP 已禁用或有自定义配置，请保留相应设置后手动迁移到 tautog。'
    }
}
Test-TautogTerminal $client
# Stage and replace on the same volume. A locked worker must not be truncated.
foreach ($source in @($client, "$PSScriptRoot/terminal_mcp.py")) {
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
    if (!$entry) {
        codex mcp add tautog -- $python -I $adapter
    } elseif (!$entry.enabled) {
        Write-Warning 'tautog 当前已禁用，保留原设置。'
    }
    if ($migrate) {
        $registered = codex mcp get tautog --json | ConvertFrom-Json
        if (!$registered.enabled -or !(Test-TautogRegistration $registered $adapter)) {
            throw '新版服务未启用或注册校验失败，已保留旧版服务。'
        }
        & $python -I "$PSScriptRoot/smoke.py"
        codex mcp remove kali-bt
    }
}
Write-Output "MCP 文件已同步到 $dest。已运行的 MCP 进程需重新加载。"
