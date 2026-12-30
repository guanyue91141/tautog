# 用 MCP 调用 Tautog 终端

Windows 主机通过本地 stdio 服务连接远端 Bash。服务名为 `tautog`，同一组工具适用于蓝牙和 S2 无线桥。调用者不需要传输方式、地址、通道或板卡序列号。

## 安装与更新

准备 PowerShell 7.3+、Rust、uv 和 Codex CLI。在仓库根目录执行以下命令。

```powershell
./agent/install.ps1
```

安装程序使用与 `build.ps1` 相同的 Cargo 缓存，校验终端接口版本，安装到 `%LOCALAPPDATA%\tautog-mcp` 并注册 `tautog`。同时把项目 `.agents/skills/tautog/SKILL.md` 同步到用户级 `%USERPROFILE%\.agents\skills\tautog`，供 Codex 加载。用 `codex mcp get tautog` 检查注册。后续执行 `./build.ps1` 会同步已安装的客户端、适配器和 skill，保留服务启用状态。更新前先断开 MCP 终端，更新后重新加载该服务或新开宿主会话，让已启动的 Python 进程读取新脚本。

## 共用桌面 Bash

1. 两端桌面 0.5.1，远端 Linux 选择 Bash 并监听。Windows 桌面选择客户端模式和设备，连接后也可加入。公网客户端先导入私钥、刷新主机并选中名称。公网授权框显示所选主机名，客户端无需 USB 板卡。切换主机、连接方式或会话后需重新授权。更新程序前先正常退出无线终端。
2. `terminal_connect()` 请求共享，必要时启动桌面。每个 Agent 首次加入时点「允许本会话共享」。在原终端内退出后再次加入，桌面自动同意，仍需等 Bash 空闲且人工已交还输入权。蓝牙尚未记住固定码时可传六位字符串 pin，仅用于此次建连。加入已有会话、使用无线或公网时请省略 pin，传入非空码将被拒绝。授权和连接共等待最多 360 秒，宿主需允许足够的调用时间。
3. `terminal_status()` 查看本 MCP 是否加入。`terminal_run(command="pwd", timeout=20)` 发一条非交互 Bash 命令，返回 output 和 exit_code。单行最多 4000 字节，超时 1 至 45 秒，包含 MCP 本地排队和桌面排队。尚未获得本地执行权就超时，只取消此请求。直接在终端输入后由人工持有输入权，回到 Bash 提示符点「清行并交还」再继续调度。与人工共用目录、环境、输出和进程，后台输出可能出现在返回文本中。请保留提示符，避免执行 exit、替换 Shell 和交互程序。
4. `terminal_disconnect()` 等待桌面确认当前连接退出，保留本会话授权、桌面终端及 SOCKS5。若 5 秒内没有收到确认，执行请求与并发退出请求都会提示撤销未确认。检查桌面状态后可重新申请。已分发的请求取消、超时、输出超过 64 KiB 或发生续行时，Agent 离开，人工可接手前台任务。点「撤销授权」会移除当前 Agent 并清空本会话授权，换设备或结束终端也会清空。用户可通过桌面暂停记录或导出历史。

## 宿主如何区分 Agent

每个 Agent 应独占一个长驻 stdio 适配器。默认身份只保留在适配器内存中，多次连接和退出无需重新批准。桌面使用同一条 Bash 通道，一次接入一个 Agent。

若宿主每次调用都新建适配器，应在每个逻辑 Agent 启动时用 `secrets.token_hex(32)` 生成独立随机值，保留在宿主内存中。每次启动该 Agent 的子进程时通过环境变量 `TAUTOG_AGENT_TOKEN` 传入同一值。不同 Agent 不共用适配器或随机值。不要将该值写入全局环境、工具参数、日志或项目文件。未提供该值的新进程按新 Agent 处理。任何身份在换设备、断开终端或撤销授权后都需要重新确认。

## 接口与验证

桌面 `--terminal-version` 输出 `tautog-desktop-v3`。文件收发和双向剪贴板由桌面窗口控制，MCP 沿用四个终端工具，均拒绝未知参数。适配器不直接打开蓝牙或 USB。

```powershell
$python = "$env:LOCALAPPDATA\tautog-mcp\venv\Scripts\python.exe"
& $python -B agent/test_terminal.py
& $python -B agent/smoke.py
```

第一项使用临时本机端点验证共享协议和取消，第二项验证已安装服务的 stdio 接口。接入蓝牙、S2 无线桥或公网主机后运行 `& $python -B agent/smoke.py --live`，仅新建蓝牙连接时按需追加 `--ask-pin`，在窗口同意本次共享。检查中文和退出码 7，退出共享后人工终端应继续工作。
