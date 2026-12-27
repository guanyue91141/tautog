# 用 MCP 调用 Tautog 终端

Windows 主机通过本地 stdio 服务连接远端 Bash。服务名为 `tautog`，同一组工具适用于蓝牙和 S2 无线桥。调用者不需要传输方式、地址、通道或板卡序列号。

## 安装与更新

准备 PowerShell 7.3+、Rust、uv 和 Codex CLI。在仓库根目录执行以下命令。

```powershell
./agent/install.ps1
```

安装程序使用与 `build.ps1` 相同的 Cargo 缓存，校验终端接口版本，安装到 `%LOCALAPPDATA%\tautog-mcp` 并注册 `tautog`。用 `codex mcp get tautog` 检查注册。后续执行 `./build.ps1` 会同步已安装的客户端和适配器，保留服务启用状态。更新前先断开 MCP 终端，更新后重新加载该服务或新开宿主会话，让已启动的 Python 进程读取新脚本。

## 使用

1. 被维护电脑在 Tautog 选择服务端和 Bash，开始监听。请使用已授权的普通账户。
2. 在 Windows 上位机选择连接方式和设备。手动选择和唯一设备自动选中都会保存。蓝牙如需免输固定码，先在客户端输入固定码并勾选「记住配对码」，再连接一次。成功进入终端后才会保存。使用 MCP 前断开图形界面的终端，让出设备。可保留空闲窗口，连接时会短暂等待 USB 扫描释放设备。
3. 调用 `terminal_connect()`。蓝牙未记住固定码时调用 `terminal_connect(pin="012345")`，示例码需替换，保留前导零。无线模式使用板卡绑定。工具调用参数可能进入宿主记录，推荐使用上位机记住的码。
4. 用 `terminal_status()` 查看当前 MCP 会话，用 `terminal_run(command="pwd")` 执行单行命令。每次在独立 Bash 子进程执行，等本次命令及其子进程关闭输出后，返回合并输出 `output` 及退出码 `exit_code`。默认超时 20 秒，参数必须是 1 至 45 的整数。超时或输出超过 64 KiB 会断开。
5. 用 `terminal_disconnect()` 关闭会话。并发断开会取消正在建连或执行的请求，作废排队中的命令，等待本地进程回收。下次连接重新读取设置。更换设备后请显式断开再连接。完成维护后在远端停止服务。

命令应使用标准输出与标准错误。交互式应用和自行向 `/dev/tty` 写入的后台程序请在图形终端运行，直接写终端设备的内容可能混入其他命令的输出。

MCP 启动专用客户端会话，图形界面的服务端选项、服务端固定码和 SOCKS5 代理均不继承。已选设备缺失时保留目标。无线模式尚未选板时，只允许完整扫描且仅发现一块板时连接。不会跨设备重试，也不会接管已打开的 GUI 终端。

## 接口与验证

四个工具都拒绝未知参数。连接、认证、等待终端就绪分别使用上位机设置的 5 至 90 秒时限。适配器给客户端启动和建连留出最多 300 秒，收到 Active 后另计 45 秒初始化 Bash。单次命令的超时独立计算。

桌面版 `--terminal-version` 输出 `tautog-terminal-v1`。`--terminal` 读取用户的上位机设置，`--pin-stdin` 可选，指定时先从标准输入读 6 字节固定码。随后标准输入输出承载终端字节，标准错误输出 `[SESSION3]` 事件。事件须包含 `id`、`phase`、`end`、`proxy` 和 `message` 五个字段。设置文件不符合当前格式时，先在图形界面处理设置错误，再重新连接。收到 `Active` 后才发送终端输入，关闭输入管道会结束会话。

```powershell
$python = "$env:LOCALAPPDATA\tautog-mcp\venv\Scripts\python.exe"
& $python -B agent/smoke.py
& $python -B agent/test_terminal.py
```

第一项以临时配置检查已安装的 stdio 服务和真实客户端，不连接设备。第二项通过 WSL Ubuntu 的本机 Bash 伪终端检查读写、输出边界和关闭行为。接板或准备好蓝牙后，在两种模式下分别执行 `& $python -B agent/smoke.py --live`，需要输入固定码时追加 `--ask-pin`。实测会执行一次中文输出命令并检查退出码 7。
