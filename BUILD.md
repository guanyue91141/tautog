# 从源码构建 Tautog

桌面程序和无线桥固件分别构建。Cargo 构建桌面程序时无需固件源码或固件版本号。使用蓝牙只需要桌面程序。首次构建需联网下载依赖，可以在另一台开发机上完成，再把程序复制到现场电脑。

## 桌面程序

安装支持 Rust 2024 edition 的近期稳定版 Rust 和对应平台的链接工具。Windows 可用 MSVC 构建工具或与 Rust 工具链匹配的 MinGW。Linux 需要 C 编译器及常用开发工具。图形和蓝牙运行环境见[使用说明](交付/使用说明.md)。

```sh
git clone https://github.com/guanyue91141/tautog.git
cd tautog
cargo test --release --locked
cargo build --release --locked
```

Cargo 包名为 `bt-ssh`。Windows 产物为 `target/release/bt-ssh.exe`，Linux 产物为 `target/release/bt-ssh`。直接运行即可打开图形界面。自定义了 `CARGO_TARGET_DIR` 时，产物位于该目录的 `release` 子目录。

### 键盘输入依赖

Cargo 从 `vendor/egui-winit` 构建 0.31.1，来源为 crates.io 同版本（上游提交 `1669e52a7ccfc3489c1b0999b9ed48894a0b3887`），保留 [MIT 许可](vendor/egui-winit/LICENSE-MIT)。该副本的 clipboard_events 统一处理剪贴板快捷键，仅为普通 Ctrl+C、Ctrl+X 同时保留原始按下事件。升级时需验证事件顺序、终端控制字节和普通文本框复制、剪切。

### Windows 与 Linux 双端发布

在 Windows 安装 PowerShell 7.3 及以上版本、WSL Ubuntu，并分别为 Windows 和 Ubuntu 安装 Rust。在仓库根目录执行以下命令。

```powershell
./build.ps1
```

脚本生成 `交付/tautog-windows-amd64.exe` 和 `交付/tautog-linux-amd64`，并打印 SHA-256。只需构建 Linux amd64 时，在原生 x86_64 Linux 或 WSL 中执行 `bash build-linux.sh`。

如果本机已经安装 [MCP 适配器](agent/README.md)，`build.ps1` 会同步客户端和适配脚本，保留原注册配置。请先断开 MCP 终端，构建完成后重新加载 MCP 服务。首次安装使用 `./agent/install.ps1`。

Linux 发布脚本需要 Bash、curl、sha256sum、dpkg-deb 和系统链接器。脚本从 Debian 归档下载并校验 glibc 和 libgcc，解包到用户缓存，按 glibc 2.28 链接并检查动态依赖。直接运行 Cargo 时使用本机系统库，请在目标系统检查动态库依赖。

### 开发检查

```sh
cargo fmt --check
cargo clippy --locked --release --all-targets -- -D warnings
cargo test --release --locked --no-default-features
```

完整测试会使用本机伪终端、管道和回环连接。无界面测试可以检查通信层。真机测试另见[测试矩阵](交付/真机测试方案.md)。

以下命令单独运行每个方向 100 MiB 的代理回环测试。

```sh
cargo test --release --locked large_proxy_transfer -- --ignored --test-threads=1
```

Linux 剪贴板测试会写入测试文字和图片。安装 Xvfb 与 xauth 后，使用独立显示器运行，避免改动工作桌面的剪贴板。

```sh
xvfb-run -a sh -c 'unset WAYLAND_DISPLAY && TAUTOG_ISOLATED_X11="$DISPLAY" cargo test --release --locked isolated_x11_text_png_pause_and_no_echo -- --ignored --test-threads=1'
```

## S2 Mini 固件

安装 PlatformIO Core、Python 3 和主机端 GCC。Windows 建议使用纯英文短路径。进入 [S2-Mini-Bridge](S2-Mini-Bridge/README.md)，已有配对文件时将 TAUTOG_PAIR_HEADER 设为其绝对路径。首次部署按说明生成私有配对文件。执行 `pio run` 同时构建 AP 与 Station，在同一会话中打包。

工程将依赖版本固定在 [platformio.ini](S2-Mini-Bridge/platformio.ini) 与 [dependencies.lock](S2-Mini-Bridge/dependencies.lock)。七个测试脚本和成对打包步骤见[固件构建说明](S2-Mini-Bridge/README.md#从源码用-platformio-构建)。新生成的固件包包含你的配对密码，请保留在本地。
