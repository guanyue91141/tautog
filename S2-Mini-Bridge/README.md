# ESP32-S2-Mini 双向无线桥 · 固件 0.4.4

[返回 Tautog](../README.md) · [桌面程序使用说明](../交付/使用说明.md) · [硬件与链路排查](../交付/硬件与链路排查.md)

## 两种工作方式

本版配套桌面 0.5.3。无线桥使用下表中的一对板卡。公网服务端使用其中任意一块板和一根 USB 数据线，由板卡接入外部 2.4 GHz Wi-Fi。公网客户端通过本机网络连接中继 0.1.2。

公网使用控制布局 2。每次 WSS 连通后，桌面与板卡先交换本次打开的 `P2TX` 和 `P2RX` 标记，跳过上一次未读完的数据，再向中继登记。主动停止时板卡先关闭 WebSocket，再恢复配对。请同时更新桌面程序和板卡工具。

建立 WSS 后，板卡在该连接上启用 `TCP_NODELAY`。ESP-IDF 将 WebSocket 帧头和正文分两次写入 TLS，短回复可以直接发出。该设置只作用于 WebSocket 客户端。

板卡在空闲配对时收到公网请求会关闭板间 TCP，已申请的配对会话会拒绝该请求。扫描、连接、忘记和打开 WSS 共用一个请求槽。停止可取消待处理请求。关闭服务端窗口、停止服务、切换角色或换板时，桌面等待原板恢复 AP 或 Station。外部 Wi-Fi 凭据只在获得地址并写入 NVS 成功后标记为已保存，「忘记」清除该记录。配对凭据随固件构建，两者独立。

## 硬件清单

| 物品 | 数量 | 要求 |
| --- | ---: | --- |
| ESP32-S2-Mini 开发板 | 2 | [LOLIN S2 Mini](https://www.wemos.cc/en/latest/s2/s2_mini.html) 板型，2 MB 扩展 RAM、4 MB ROM，USB 接口直连芯片原生 USB |
| USB-C 数据线 | 2 | 支持数据传输，分别接入两台电脑，不能只充电 |

<p align="center">
  <img src="../docs/images/esp32-s2-mini.jpg" width="460" alt="ESP32-S2-Mini 的 USB-C 接口、RST 键、0 键和板载天线">
</p>

图示为带 PSRAM 的 ESP32-S2-Mini。USB-C 接口上方是 **RST** 复位键，下方是 **0** 下载键，板右侧是天线。图示板面约 34 × 25 mm。固件要求 2 MB 扩展 RAM，无需焊接排针。开发板图片保留原水印，权利归原作者。

A 板烧录 `ap`，B 板烧录 `station`。各用 USB 接入一台电脑，A 板建立 WPA2 热点，B 板加入，板间使用 TCP 37211。电脑无需加入热点，AP 和 Station 均可接在运维端或被维护端。

**USB 识别**　下载模式会出现临时串口。运行时使用单个 07/00/00 接口，Windows 绑定 WinUSB。当前工程的 USB 描述符使用 `03F0:52B1`、厂商字符串 `HP` 和产品名 `Printer`。设备实际用途为无线数据桥，与 HP 无关联。请根据插拔变化和序列号确认设备。部署自有硬件时请使用有权使用的 USB 标识，同步调整固件、桌面程序、工具和权限规则。

Windows 硬件 ID 应含 `REV_0201`。运行 `python tools/bridge.py list` 可查看 WinUSB 接口。单板运行 `python tools/bridge.py diag` 应显示角色、序列号和固件版本，尚未连接另一块板时 `TCP: False` 属于正常状态。

## 生成独立凭据

> [!WARNING]
> 默认 [src/pair.h](src/pair.h) 中的 SSID 和密码已公开，其他人可以复制同一配对。实际运维请先生成独立凭据。此前烧录过公开凭据的两块板也需要一起更新。

1. 在 S2-Mini-Bridge 目录构建。已有私有配对文件时，在当前 PowerShell 会话中设置 `$env:TAUTOG_PAIR_HEADER = "C:\private\pair.h"`，路径换成原文件的绝对路径。构建和打包均读取该文件。指定文件缺失时停止构建。
2. 首次部署可在仓库外新建私有文件。用下列命令在当前用户目录生成一次，已存在同名文件时会停止。请将配对文件和固件包妥善保存。

```powershell
$env:TAUTOG_PAIR_HEADER = Join-Path $env:USERPROFILE "tautog-pair.h"
@'
import os, secrets
with open(os.environ["TAUTOG_PAIR_HEADER"], "x", encoding="ascii") as f:
    f.write('#define LINK_SSID "S2Link-' + secrets.token_hex(4) + '"\n')
    f.write('#define LINK_KEY "' + secrets.token_hex(16) + '"\n')
'@ | python -
```

3. 在同一会话中构建和打包 AP 与 Station。换配对密码时同时更新两块板。未指定此变量时使用工程自带的公开配对文件。

## 从源码用 PlatformIO 构建

安装 PlatformIO Core、Python 3 和主机端 GCC。工程使用 ESP-IDF、TinyUSB 和 `lolin_s2_mini` 板型。首次构建需要联网获取依赖。Windows 建议使用纯英文路径。

```powershell
pio run
python tools/test_bridge.py
python tools/test_session.py
python tools/test_fault.py
python tools/test_performance.py
python tools/test_station.py
python tools/test_public.py
python tools/test_transfer.py
python tools/test_usb_batch.py
python tools/package_pair.py
```

上面的 `pio run` 仅编译。八个测试脚本在主机模拟 USB、时钟、无线事件和传输。`test_station.py` 用虚拟时钟检查断电重连、缺失回调、无效关联、地址和网关缺失、TCP 不通、驱动启停失败、USB 挂起及公网接管。`test_transfer.py` 验证只有通过板间握手才结束本次建链等待。`test_public.py` 编译公网状态机和两种角色的无线切换代码，覆盖请求互斥、认证失败、NVS 失败、跨包同步、旧标记、缓冲区满、TCP 选项、断线、关闭和恢复。`test_bridge.py` 的维护输出来自模拟设备。

打包脚本生成 `dist/S2-Mini-Bridge-pair-0.4.4.zip`，其中含 AP、Station 两套镜像、校验清单、测试工具与本说明。压缩包可离线烧录，文档中的板卡图和源码链接请从[仓库](https://github.com/guanyue91141/tautog)查看。复制到 `交付/` 时只保留这一份最新固件包。桌面构建会同步该文件，并删除 `交付/` 中的旧版本固件包。

## 通过本机 USB 维护

停止会话后，在桌面「无线 → 本机无线板卡 → 维护」中点击「重启板卡」或「进入下载模式」，确认角色和序列号。板间 TCP 离线也可操作。进入下载模式会断开无线链路，直到烧录完成或按 RST 重启。固件在本机 USB 应答完成后再断开设备。切换到下载模式时先关闭 USB 中断，复位 USB 控制器并开启时钟，再交给 ROM 枚举下载串口。命令不经无线数据通道或代理发送。

命令行操作前先退出桌面程序。运行 python tools/bridge.py list，再执行 python tools/bridge.py --index 0 status 查看角色和序列号。每次重新枚举后重新检查索引。以下示例需替换序列号，每次选择一条执行。

~~~powershell
python tools/bridge.py --index 0 reboot 001122334455
python tools/bridge.py --index 0 bootloader 001122334455
~~~

### 同机自动成对烧录

解压配对包，在解压目录执行以下命令。两块板都接在本机，关闭其他访问板卡的软件，按实际角色指定两个序列号。串口模式可通过 esptool 的 read_mac 查询序列号，去掉冒号。脚本会覆盖引导、分区表和应用，保留 NVS。

~~~powershell
python -m pip install esptool==4.11.0
python tools/flash_pair.py --ap 001122334455 --station 001122334466
~~~

工具先校验六个镜像，确认包内 AP 和 Station 的应用版本一致。升级前只要求两板支持 V3 下载命令、角色和序列号匹配且空闲，板上的版本可以与升级包不同。直接从正常运行状态执行命令即可，无需提前按键或在桌面点击「进入下载模式」。脚本请求两板切换为 303A:0002 下载串口，核对两块芯片的型号、USB-OTG 和 MAC 后按角色写入。串口号可能变化。

每块板写入并校验后，工具通过当前 USB 连接清除临时强制下载标志，回读确认后发出芯片系统复位命令。最后检查两块板的角色、序列号、空闲状态和板间 TCP 代次，并核对实际启动的版本与本次写入的镜像一致。看到 Verified both boards 才表示启动和重连均完成。

两板都已在下载模式时，在命令末尾加 --in-rom。中途失败时检查两板状态，再将两板都切到下载模式。若只有单板接入或两板分处两台电脑，使用下节单板烧录流程。

## 烧录两块板

解压刚生成的固件包。A 板使用 `ap` 目录，B 板使用 `station` 目录，每块板都要烧录其目录中的 3 个文件。上位机通过 USB 控制协议 V3 操作板卡。沿用该协议时，两板可独立于桌面程序成对升级。

烧录将覆盖板上原引导程序、分区表与应用，包括原厂 MicroPython。若已有需要保留的程序和数据，先备份整片 Flash。使用独立的 4 MB ROM、2 MB 扩展 RAM 的开发板，避免覆盖正在使用的设备。

1. 一次只接一块板。按住 0，按下并松开 RST，再松开 0。用设备管理器查看新出现的 COM 号。
2. 在解压目录打开 PowerShell。可用 Python 3.9–3.12 和 esptool 4.11。下面以 COM7 为例，请改为实际端口。

```powershell
python -m pip install esptool==4.11.0
$port = "COM7"
$role = "ap"
python -m esptool --chip esp32s2 --port $port flash_id
```

确认芯片和容量后执行下面一条命令。写入完成后按一下 RST。如需重新进入下载模式，重复步骤 1。

```powershell
python -m esptool --chip esp32s2 --port $port --baud 460800 write_flash 0x1000 "$role/bootloader.bin" 0x8000 "$role/partitions.bin" 0x10000 "$role/firmware.bin"
```

3. 第二块板重新确认 COM 号，设置 `$role = "station"`，再执行写入命令。正常运行时不必寻找 COM 口。两块开发板均须接入 USB 主机并完成枚举，才会建立板间 TCP 连接。

本地工具支持 Windows 10/11 和 Debian 10.10，Python 3.7 及以上，无需第三方包。Windows 用系统 WinUSB。Debian 10 打开 `/dev/bus/usb/BBB/DDD`，该节点通常只有 root 可读写。USB VID/PID 为 03F0:52B1。VID 0x03F0（十进制 1008）对应厂商名称 HP, Inc，USB 厂商字符串为 HP。

也可以在手动进入下载模式后由 PIO 写入，以下两条分别在对应板子接入时运行。若 USB 自动复位无法识别，使用上面的 esptool 方式。

```powershell
pio run -e ap -t upload --upload-port COM7
pio run -e station -t upload --upload-port COM8
```

## 连接终端

两台电脑打开 Tautog，右上角均选择「无线」。被维护端选定本机板卡和 Shell，点击「开始监听」。运维端选定另一块板卡，点击「连接终端」。使用结束后点击「停止服务」。命令行测试工具与桌面程序独占板卡，切换前先关闭占用它的程序。

## 验证顺序

Windows 使用 `python`，Debian 10.10 使用 `sudo python3`。正常时分别显示 AP 或 Station，且 TCP 为 True。每台电脑只接一块板。换板时先拔下原板，再插入另一块。

```powershell
python tools/bridge.py list
python tools/bridge.py status
```

```bash
sudo python3 tools/bridge.py list
sudo python3 tools/bridge.py status
```

先在两端执行 `python tools/bridge.py status` 确认 TCP 在线且未占用。测试前停止终端会话及监听。先在 B 执行 `python tools/bridge.py recv`，5 秒内在 A 执行 `python tools/bridge.py send "你好 B"`。交换 A、B 再测一次。

测速时 B 执行 `python tools/bridge.py echo`，5 秒内 A 执行 `python tools/bridge.py bench 1048576`。echo 每次只响应一帧。两端须使用同版工具。发起端验证响应并发出带随机数的 ACK，收到匹配的 DONE 才算成功，随后关闭连接。响应端发送 DONE 后最多等待 3 秒观察对端关闭。测速只计算数据往返和校验耗时，不计收尾确认。传输中断后本次消息需要重发，若帧失步请重连两板。

传输工具会在每个 USB 数据块之间检查续期结果。遇到 `USB KEEP failed` 时，本次传输中止，保留首次续期错误。已经提交的 USB 请求可能需要等到返回或超时。回显端在发送最终 DONE 前停止续期，随后等待对端正常释放。

## AP 断电与 Station 恢复

AP 拔出或换 USB 接口时，保持 Station 接在原电脑上。AP 重新上电会重新选信道。Station 收到断线通知后尝试重连，失败时依次等待 1、2、3 秒，之后每次等待 3 秒。两端都需要接入已唤醒的 USB 主机。

Station 从尝试建立新链路开始计时。连续 15 秒未完成板间握手，桥接任务在下一次轮询时调用 [ESP-IDF 的 Wi-Fi 停止和启动接口](https://docs.espressif.com/projects/esp-idf/en/v5.5.3/esp32s2/api-reference/network/esp_wifi.html)，重新加入配套热点。单次关联请求无回调、热点信息失效、IPv4 地址或网关缺失、TCP 或握手反复失败都受该时限约束。驱动停止或启动失败后间隔 3 秒重试，已经停止时仅重试启动。

恢复过程保留 USB 枚举、配对信息和已保存的公网配置。板间握手成功即停止计时，在线空闲和正在传输的连接都可以持续运行。USB 挂起、未挂载或公网模式占用无线时暂停配对，恢复后重新计时。15 秒是触发恢复的门槛，实际连接还需等待 AP 就绪、重新关联、取址和握手。

已断开的终端需要重新打开。服务端会等待原板恢复监听，客户端看到「无线已连接」后点「连接终端」。

## 读取诊断

关闭占用 USB 的工作进程后，在工程目录执行 `python tools/bridge.py net`。该命令只读，显示状态、已保存标志、热点数、错误码、流式传输标志、请求忙标志和公网占用标志。恢复成功后应为 `state=idle`、`busy=0`、`holding=0`。配套板卡重新建链还需要时间，可用 `python tools/bridge.py status` 查看。公网状态与错误码见[通信协议](../交付/通信协议V3.md#公网控制与中继)。

停止占用板卡的程序后运行 `python tools/bridge.py diag`。也可以在无线终端空闲时点「刷新」。读取诊断无需申请会话。桌面程序和测试工具显示板卡实际报告的版本号，连接及维护无需核对固件版本。升级时请保留原配对文件，两板使用同一套配对包。

| 字段 | 本次上电统计与最近一次采样 |
| --- | --- |
| links | 板间 TCP 建立且完成板间握手，包含首次和正常重建 |
| expired | 本地占用连续 5 秒未续期，到期只计一次 |
| usb_full | TCP 收到数据后，本机 USB IN 发送 FIFO 无空间的连续区间 |
| tcp_wait | 本地 USB 数据发往 TCP 时遇到暂时不可写，直到下一次成功写入的区间 |
| peak、in_done | USB IN FIFO 估算峰值字节数、发送完成次数（含零长度包） |
| tx、rx | 转发阶段 TCP 发送、接收字节数 |
| wifi_lost、rssi | Station 断联事件数、最近一次准备 TCP 连接时的 RSSI（dBm），AP 端填 0 |
| reason、sessions | 最近一次结束原因、进入 ACTIVE 次数 |

每段连续等待只计一次。比较相同负载前后的增量，同时记录测试耗时。计数会在重新上电时清零，达到 32 位上限后回绕。

当 USB IN 有数据待送且无法写入时，固件每 100 ms 检查 TCP 错误和对端关闭。USB IN 和 TCP 发送分开计时，有数据待送且连续 15 秒没有写入进展时结束本代，reason 分别记录为 9 和 10。

排查断线时同时记录两板的阶段、代次和 reason。原因 5 表示读到 TCP 对端正常关闭，11 表示检测到套接字错误，包括连接重置和无法继续的收发错误。若关闭时排空超时，原因是 8。同一代保留最先发生的结束原因，重连后仍可查到。

### 跨复位的故障快照

释放 USB 后执行 `python tools/bridge.py fault`。同一台电脑接了两块板时，分别执行 `python tools/bridge.py --index 0 fault` 和 `python tools/bridge.py --index 1 fault`。也可以在上位机无线页面手动刷新。

- 心跳过期、关闭排空超时、USB IN 写入停滞、TCP 写入停滞、转发期间的 TCP 套接字错误或连续堵塞 4 秒后被主机中止时，保存最近一次故障。记录上电时长、原因、最近的控制请求及应答编号、距最后应答的时间、计数器、两侧待发量、片内 RAM 低水位和 USB 重新枚举请求。记录不含业务数据、会话令牌和配对信息。
- 传输故障在会话释放后写入 ROM 中的 NVS，同一次上电每 60 秒最多尝试一次。saved 表示已写入 ROM。throttled 和 write_error 分别表示限频和写入失败，此时最新快照只在 RAM 中，重启后读取上次写入成功的记录。正常退出不会覆盖故障。维护重启引起的空闲 TCP 断开可在 diag 中看到，未开始转发时的套接字错误不会写入故障快照。
- 当本地租约满 5 秒未续期、至少 4 秒没有控制应答且 USB 仍挂载并处于唤醒状态时，固件请求一次 USB 重新枚举。电脑上可能看到设备短暂消失。重新识别后再建立会话，未传完的文件需要重新校验和传输。
- diag 和 perf 的实时计数仍会在复位时清空。看门狗监测转发任务、TinyUSB 事件处理和空闲任务，超时配置为 12 秒。空闲连接无需业务数据。若发生看门狗复位、程序异常或欠压复位，在下次启动时另存异常原因，原会话计数留空。普通重启不覆盖快照。USB 控制请求完全无响应时，若等待后仍未恢复，请按 RST。

## 0.4.4 性能参数

升级构建前清理旧的生成文件 sdkconfig.ap、sdkconfig.station，保留 sdkconfig.defaults。CPU 240 MHz，编译优化 -O2，ROM 使用 80 MHz，二级引导请求 QIO。启动时初始化并自检 80 MHz 的扩展 RAM，容量至少 2 MB。从扩展 RAM 一次分配两个 256 KiB 环形缓冲区，合计 512 KiB，重连只重置队列位置。USB 端点暂存区和收发 FIFO 留在片内 RAM。

AP 启动时先用 Station 模式被动扫描一次，从 1、6、11 选取主、副信道邻近信号加权得分最低的信道，全平或扫描失败时采用 6，驱动初始化失效则按系统错误处理。启动会多花约 1 至 2 秒，连接期间保持信道。

TCP 发送缓冲区 32 KiB，接收窗口 64 KiB。两块板均启用 TCP 窗口缩放，接收窗口缩放位数为 1。按每段最多 1440 B 计算，接收队列为 46 个数据段另留 2 项，共 48 项。Wi-Fi 静态收发缓冲各 10 个，动态接收按需分配，最多 48 个，发送缓存上限 16 个。单条 TCP 连接的乱序队列最多占用 12 个 pbuf。Wi-Fi 收包采用零拷贝，限制乱序队列可为重传包和确认包留出接收空间。Wi-Fi 与 lwIP 允许使用扩展 RAM。

USB IN 和 TCP 待发数据独立计时。任一方向连续 15 秒无进展将结束当前会话，分别记录原因 9 和 10。无待发数据时不计时。正常关闭时先排空应用缓冲，再给 lwIP 最多 2 秒等待未确认数据。异常会话关闭时直接清理未确认的发送队列。

单机双板测试可在关闭 GUI 后运行以下命令。每轮都校验两个方向的独立随机数据，并等待双方以新代次重连。

```powershell
python tools/duplex.py --pause-ms 1500
python tools/duplex.py --bytes 4194311
python tools/duplex.py --bytes 52428800 --batch 16384
```

完成一轮回显或终端传输并释放设备后运行 `python tools/bridge.py perf`。首次会话之前显示 No session sample yet。每秒及转发结束时发布快照，空闲重连保留上一轮结果。若首次转发循环前已收到关闭请求，仍排空已接收的 OUT 数据，保留上次快照。

- active、elapsed_ms、idle、cpu_mhz 表示当前是否在转发、累计时长、会话平均 CPU 空闲率和采样时的主频。
- internal_free、internal_min、largest_dma、psram 为内部堆剩余量、上电后内部堆低水位、最大连续 DMA 可用块、外部堆总量，单位 B。
- channel、rssi 是采样时的信道和对端信号强度（dBm，0 表示无读数）。末次采样如果对端已断开，信号可能为 0。
- mean_in 是本次转发期间提交并成功完成的非空 USB IN 传输的平均字节数，completions 是对应次数。同步、在途、失败和零长度包均排除。无有效样本时两项均为 0。时长、完成次数和等待时间显示低 32 位，平均长度按全会话累计值计算。tcp_wait_ms 是 TCP 发送受阻累计毫秒数，fifo、batch 为 USB IN 队列与批量上限（B）。

## 0.4.4 的批量传输

USB Full Speed 单包最大 64 字节。ESP32-S2 的 USB 包计数器为 7 位，单次传输最多 127 个包。TinyUSB 的 8192 字节 FIFO 满载时有 128 个包。固件从队首取出最多 2048 字节（32 个包），复制到专用的片内 RAM 后交给 0x81 端点。当前批次完成后再提交下一批。若端点拒绝已出队的数据，固件以原因 7 结束会话。新会话清空 FIFO 时，已提交的数据仍可发送完，主机通过本次令牌确认同步。数据不足时直接发送，队列在整包边界排空时由驱动追加零长度包。电脑发往板卡时，按 FIFO 剩余整包空间一次预留最多 512 字节（8 个包）。USB 中断每收到一包就写入 FIFO，转发任务最多间隔一个节拍检查空闲队列，单独发送 64 字节也能及时转发。收发 FIFO 各 8192 B，双向桥接缓冲各 256 KiB。每次转发最多 8192 B，小包立即转发。一个方向暂时写不动时继续缓存到该方向队列满，另一个方向仍可传输。收到 TCP 正常关闭通知后先送完已接收的数据。USB 控制和批量收发统一走 DWC2 Slave/IRQ 模式。转发无进展时最多等待一个 1 ms 节拍，再尝试非阻塞 TCP 收发。有 USB 数据或空间可用时，TinyUSB 任务可通过专用任务通知提前唤醒转发任务。

Windows 和 Linux 无线终端各预提交两次 4096 字节读取，按提交顺序消费实际收到的字节。短包可提前完成读取，零长度包不会关闭终端。两端应用的发送分块参数保持独立。

`test_usb_batch.py` 在 PlatformIO 安装好依赖后运行。它使用本地 TinyUSB 的发送逻辑和模拟端点，检查短包、整包结束和连续传输。硬件测速请使用上文的回显流程，并另测终端操作。

## 接口约定

- 唯一接口的 `bInterfaceClass/bInterfaceSubClass/bInterfaceProtocol` 为 07/00/00。Bulk OUT `0x01`，Bulk IN `0x81`，最大包长 64 B。USB 产品字符串和接口字符串都是 Printer。固件只传递字节，应用自行分帧。测试工具采用 S2B1、4 字节小端长度、32 字节 SHA-256 和负载，单条消息最大 64 MiB。校验用于发现传输错误。
- 控制端点使用接口 0。IN 0xC1 读取状态（0x30，26 字节）、授权（0x36，64 字节）、会话状态（0x37，34 字节）与诊断（0x34，64 字节）。0x39 返回性能快照（64 字节）。0x34 诊断以 16 字节版本字符串开头，后接表中顺序的 12 个小端 32 位字段。
- 每次 TCP 建连，两板各生成 16 字节随机数，结合烧录时的共同凭据派生本代临时密钥。主机用 16 字节代次和本机 16 字节随机数组成令牌，经 OUT 0x41 提交占用（0x31）、续期（0x32）、就绪（0x35）、释放（0x33）或中止（0x38）。
- 无线桥模式下，只有本地 USB 完成 S3TX/S3RX 同步、两端角色匹配后才转发。应用每 750 ms 续期。ACTIVE 阶段正常释放会进入 DRAINING（阶段 7），最多用 2 秒排空 USB OUT 和待发 TCP 数据，超时记录为原因 8。中止、复位或 5 秒未续期直接关闭并重建 TCP。旧终端随连接结束。
- 终端使用 Noise NNpsk0 验证并加密。两端上位机须使用相同的应用协议，终端正常结束时先交换加密结束帧和确认帧，再释放板卡。工具的 S2B1 回显单独进行，测试请使用随机数据。桥接不提供离线排队、断点续传或多对一。
