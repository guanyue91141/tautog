# 从源码构建 Tautog

桌面程序和无线桥固件分别构建。Cargo 构建桌面程序时无需固件源码或固件版本号。使用蓝牙只需要桌面程序。公网模式配套桌面 0.5.3、板卡固件 0.4.4 和中继 0.1.2。请保留 `relay/` 源码目录，桌面测试会直接启动中继库。首次构建需联网下载依赖，可以在另一台开发机上完成，再把程序复制到现场电脑。

## 桌面程序

安装近期稳定版 Rust 和对应平台的链接工具。Windows 图形版的系统文件选择器依赖 `windows-pickers`，需要 Rust 1.95 或更新版本，可用 MSVC 构建工具或与 Rust 工具链匹配的 MinGW。Linux 需要 C 编译器及常用开发工具。图形和蓝牙运行环境见[使用说明](交付/使用说明.md)。

```sh
git clone https://github.com/guanyue91141/tautog.git
cd tautog
cargo test --release --locked
cargo build --release --locked
```

Cargo 包名为 `bt-ssh`。Windows 产物为 `target/release/bt-ssh.exe`，Linux 产物为 `target/release/bt-ssh`。直接运行即可打开图形界面。自定义了 `CARGO_TARGET_DIR` 时，产物位于该目录的 `release` 子目录。

### 键盘输入依赖

Cargo 从 `vendor/egui-winit` 构建 0.31.1，来源为 crates.io 同版本（上游提交 `1669e52a7ccfc3489c1b0999b9ed48894a0b3887`），保留 [MIT 许可](vendor/egui-winit/LICENSE-MIT)。该副本的 clipboard_events 统一处理剪贴板快捷键，仅为普通 Ctrl+C、Ctrl+X 同时保留原始按下事件。升级时需验证事件顺序、终端控制字节和普通文本框复制、剪切。

### Windows 安装包与双端发布

在 Windows 安装 PowerShell 7.3 及以上版本、Rust 和含简体中文语言文件的 [Inno Setup 6](https://jrsoftware.org/isinfo.php)。脚本查找 PATH 或默认安装目录下的 `ISCC.exe`。MinGW 需要能在 PATH 找到 `windres.exe`，MSVC 需要 Windows SDK。双端发布还要在 WSL Ubuntu 安装 Rust。

首轮在本机安装时，在仓库根目录运行以下命令。

```powershell
./build.ps1 -Install
```

| 命令 | 行为 |
| --- | --- |
| `./build.ps1` | 编译双端，生成 Windows 安装包。当前用户已安装时自动更新 |
| `./build.ps1 -WindowsOnly -Install` | 只编译、打包并安装 Windows 版，无需 WSL |
| `./build.ps1 -Install:$false` | 构建双端并打包，跳过桌面安装 |
| `bash build-linux.sh` | 在原生 x86_64 Linux 或 WSL 中单独构建 Linux 版 |

`交付/` 只保留当前版本的三个程序文件，文件名都带版本号：

- `tautog-windows-amd64-<版本>-setup.exe`
- `tautog-linux-amd64-<版本>`
- `S2-Mini-Bridge-pair-<固件版本>.zip`

不在该目录放置无版本号的便携程序、桌面 ZIP、Linux tar.gz、说明压缩包或旧版本。构建结束时删除这些旧文件。已有当前固件包时，从 `S2-Mini-Bridge/dist/` 同步到 `交付/`。脚本读取 Cargo 返回的程序和图标路径。Windows 程序文件属性和安装包采用 `Cargo.toml` 的版本。程序窗口、安装向导与多尺寸 Windows 图标共用 [PNG 原图](assets/tautog-icon-bridge.png)。

安装前先正常退出无线终端。安装器使用 [AppMutex](https://jrsoftware.org/inno-setup/documentation/topic_setup_appmutex.htm) 检测正在运行的窗口，检测到时保留会话并取消静默安装。安装后脚本核对卸载记录、程序 SHA-256 和终端接口。安装日志保存在 `%LOCALAPPDATA%\tautog-build\windows-install.log`。

如果本机已经安装 [MCP 适配器](agent/README.md)，`build.ps1` 会同步客户端和适配脚本，保留原注册配置。请先断开 MCP 终端，构建完成后重新加载 MCP 服务。首次安装使用 `./agent/install.ps1`。

Linux 发布脚本需要 Bash、curl、sha256sum、dpkg-deb 和系统链接器。脚本从 Debian 归档下载并校验 glibc 和 libgcc，解包到用户缓存，按 glibc 2.28 链接并检查动态依赖。直接运行 Cargo 时使用本机系统库，请在目标系统检查动态库依赖。

### 开发检查

```sh
cargo fmt --check
cargo clippy --locked --release --all-targets -- -D warnings
cargo test --release --locked
cargo test --release --locked --no-default-features
cargo clippy --locked --release --all-targets --no-default-features -- -D warnings
cargo fmt --manifest-path relay/Cargo.toml --check
cargo test --manifest-path relay/Cargo.toml --release --locked
cargo clippy --manifest-path relay/Cargo.toml --release --locked --all-targets -- -D warnings
```

完整测试会使用本机伪终端、管道和回环连接。公网测试在本机随机端口检查 TLS ClientHello、真实中继的主机发现与绑定、并发读写、取消、板卡断网和界面清理。WSS 客户端使用 rustls 的 ring 提供程序和系统根证书。中继独立使用 `relay/Cargo.lock`，构建与反向代理设置见[中继说明](relay/README.md)。用 `python3 relay/test_wss.py` 单独运行临时 CA 和 TLS 代理下的完整 WSS 回环。加 `--no-default-features` 可测试无界面客户端。真机测试另见[测试矩阵](交付/真机测试方案.md)。

以下命令单独运行每个方向 100 MiB 的代理回环测试。

```sh
cargo test --release --locked large_proxy_transfer -- --ignored --test-threads=1
```

系统文件选择框测试需要图形桌面。准备一个只含 `A 1.txt` 和 `中文 #2.txt` 的目录，将环境变量 `TAUTOG_PICKER_TEST_DIR` 设为该目录的绝对路径。在 Windows、UOS Deepin 或带文件选择服务的 Linux 桌面中运行以下命令。

```sh
cargo test --release --locked native_multiselect_cancel_and_disconnect -- --ignored --test-threads=1
```

第一次在系统选择框中选中这两个文件并确认，第二次取消，第三次保持窗口打开。测试会在约 3 秒后模拟断开连接并检查选择框是否关闭。测试只核对路径，不发送文件。

Linux 剪贴板测试会写入测试文字和图片。安装 Xvfb 与 xauth 后，使用独立显示器运行，避免改动工作桌面的剪贴板。

```sh
xvfb-run -a sh -c 'unset WAYLAND_DISPLAY && TAUTOG_ISOLATED_X11="$DISPLAY" cargo test --release --locked isolated_x11_text_png_pause_and_no_echo -- --ignored --test-threads=1'
```

### 公网命令行

先按[使用说明](交付/使用说明.md#公网模式)准备当前用户的 `public.json`。以下示例使用 `交付/` 中的 Linux 程序，把 `<版本>` 换成 `Cargo.toml` 的版本。Windows 安装后的程序位于 `%LOCALAPPDATA%\Programs\Tautog\tautog-windows-amd64.exe`，参数相同。序列号替换为目标板的 12 位十六进制编号。配网命令从环境读取 `TAUTOG_WIFI_SSID` 和 `TAUTOG_WIFI_PSK`。开放网络将后者设置为空串，执行后清除这两个环境变量。

```sh
./tautog-linux-amd64-<版本> --public-join 001122334455
./tautog-linux-amd64-<版本> --public-serve 001122334455 8 15 0 18
./tautog-linux-amd64-<版本> --public-client lab-01 8 15 18
./tautog-linux-amd64-<版本> --public-stop 001122334455
```

服务端和客户端分别运行在两台电脑上。服务端位置参数依次为序列号、发送分块 KiB（1 至 8）、写入超时秒数（3 至 120）、Shell 索引（0 至 2，按界面顺序）、连接等待秒数（5 至 90）。客户端用主机名替代序列号，省略 Shell 索引。服务端可追加 `--allow-proxy`，客户端可追加 `--socks 1080`。独立配网及服务进程核对板卡当前状态后记录序列号，返回时恢复该板。参数校验失败、打开失败或布局不符时跳过恢复。异常中断后可用 `--public-stop` 单独恢复。桌面服务跨自动重试持有板卡，最终停止时恢复。

## S2 Mini 固件

安装 PlatformIO Core、Python 3 和主机端 GCC。Windows 建议使用纯英文短路径。进入 [S2-Mini-Bridge](S2-Mini-Bridge/README.md)，已有配对文件时将 TAUTOG_PAIR_HEADER 设为其绝对路径。首次部署按说明生成私有配对文件。执行 `pio run` 同时构建 AP 与 Station，在同一会话中打包。

工程将依赖版本固定在 [platformio.ini](S2-Mini-Bridge/platformio.ini) 与 [dependencies.lock](S2-Mini-Bridge/dependencies.lock)。八个测试脚本和成对打包步骤见[固件构建说明](S2-Mini-Bridge/README.md#从源码用-platformio-构建)。新生成的固件包包含你的配对密码，请保留在本地。
