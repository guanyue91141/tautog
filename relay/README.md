# Tautog 公网中继 0.1.2

配套桌面 0.5.2 和 S2 固件 0.4.3。中继登记服务端名称，转送发现请求与响应。选定一台主机后，中继等服务端确认绑定，再转发会话字节。一个服务端登记对应一次连接，下一次监听会重新登记。请为不同服务端分配不同名称，同名登记会替换前一代。

## 构建和本机测试

在仓库根目录运行以下命令。

```sh
cargo build --release --locked --manifest-path relay/Cargo.toml
cargo test --release --locked --manifest-path relay/Cargo.toml
cargo test --release --locked public::
python3 relay/test_wss.py
```

最后一项需要 Python 3.10+、OpenSSL 和 Cargo，在回环地址启动本版中继与临时 TLS 代理，验证两台主机的发现、绑定、Noise 握手、复用协商、最大长度加密记录及静默期间的双向输入输出。测试进程使用临时 CA，退出后清理。可用 `python3 relay/test_wss.py --no-default-features` 测试无界面客户端。Windows 使用 `python`，如使用 Git for Windows 随附的 OpenSSL，先将其 `usr\bin` 加入当前终端的 PATH。

也可复用单独启动的本地测试中继，验证实际容器。以下命令在安装了 Docker 的 Bash 中运行。测试端口仅绑定在本机，退出时移除临时容器。

```sh
(
    set -eu
    docker build -t tautog-relay:0.1.2 relay
    cid=$(docker run --rm -d -p 127.0.0.1::8080 -e TAUTOG_PATH=/test tautog-relay:0.1.2)
    trap 'docker stop -t 1 "$cid" >/dev/null' EXIT
    port=$(docker port "$cid" 8080/tcp | head -1 | cut -d: -f2)
    python3 relay/test_wss.py --relay-port "$port"
    python3 relay/test_wss.py --relay-port "$port" --no-default-features
)
```

## 部署

中继进程接收明文 WebSocket，入口代理负责 TLS。下面的二进制命令使用 Cargo 默认输出目录。自定义 `CARGO_TARGET_DIR` 时使用该目录中的 `release/tautog-relay`。

```sh
TAUTOG_LISTEN=127.0.0.1:8080 TAUTOG_PATH=/terminal relay/target/release/tautog-relay
```

也可用容器运行同一版本。

```sh
docker build -t tautog-relay:0.1.2 relay
docker run --rm -p 127.0.0.1:8080:8080 -e TAUTOG_PATH=/terminal tautog-relay:0.1.2
```

- `TAUTOG_LISTEN` 缺省为 `0.0.0.0:8080`。直连本机代理时按示例绑定回环地址。
- `TAUTOG_PATH` 缺省值见 [DEFAULT_PATH](src/lib.rs)，与桌面默认地址的路径相同。自建服务建议显式设置，以 `/` 开头，填写不含空格、查询参数和片段的 ASCII 路径。设置格式错误时进程退出，请求路径不符时返回 HTTP 404。
- 从中继接入 TCP 起，WebSocket 升级及首个完整的 `SERVER` 或 `CLIENT` 帧合计限时 15 秒。若板卡在登记前断网，中继会自动释放未登记的连接。登记成功后可以持续监听。
- 入口使用客户端系统和板卡证书包信任的证书，保持原请求路径，转发 WebSocket 升级请求。反向代理空闲超时应大于板卡的 20 秒心跳周期，并支持长连接。
- 将两端 `public.json` 的 `url` 设为同一个 WSS 地址，例如 `wss://relay.example.com/terminal`。私钥放在客户端，额外授权公钥放在服务端。中继无需导入这些密钥。

更新时先结束正在使用的公网会话，再更新中继和两端桌面。按[使用说明](../交付/使用说明.md#公网模式)完成配网授权，按[真机测试方案](../交付/真机测试方案.md#公网模式)核对登记、静默输入、并发发现、断网恢复和配对切回。帧格式见[通信协议](../交付/通信协议V3.md#公网控制与中继)。

## 部署后验证

从公网客户端所在的网络执行下列测试。它核对指定主机、桌面默认地址和中继默认路径，使用系统信任链完成 TLS 及 WebSocket 升级，发送空的 `CLIENT` 并等待 `OK`。测试不读取用户密钥，也不发起主机发现。默认测试集跳过此项。

```powershell
$env:TAUTOG_TEST_RELAY_HOST = 'tautog.guanyue233.cn'
try {
    cargo test --release --locked public::tests::deployed_wss_accepts_client_registration -- --ignored --exact
} finally {
    Remove-Item Env:TAUTOG_TEST_RELAY_HOST
}
```

在 Linux 上可用 `TAUTOG_TEST_RELAY_HOST=tautog.guanyue233.cn cargo test --release --locked public::tests::deployed_wss_accepts_client_registration -- --ignored --exact`。再按[单板加密收发](../交付/真机测试方案.md#单板加密收发)检查板卡自己接入 Wi-Fi、完成 TLS 和登记的结果。服务器回环、外部客户端和板卡三处分别记录。
