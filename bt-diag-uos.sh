#!/usr/bin/env bash
# UOS / Linux Bluetooth diagnostic script (ordinary user only, no sudo required)
# Target: Diagnose USB Bluetooth dongle (e.g., Realtek 0bda:a729 / RTL8761BU)
#         not scanning or not discoverable on UOS (kernel 4.19 / Debian 10 / Zhaoxin KX-7000).
# Usage:  bash bt-diag-uos.sh [--no-scan]

set -u
export PATH="$PATH:/usr/local/sbin:/usr/sbin:/sbin"

DO_SCAN=1
for arg in "$@"; do
    case "$arg" in
        --no-scan) DO_SCAN=0 ;;
        -h|--help)
            echo "用法: bash $0 [--no-scan]"
            echo "  无需 root/sudo 权限，自动采集蓝牙驱动、固件、USB 拓扑、休眠状态、"
            echo "  BlueZ 服务、rfkill、用户组及可读日志，生成诊断文本文件。"
            echo "  --no-scan  跳过 6 秒 bluetoothctl 实时扫描测试"
            exit 0
            ;;
        *)
            echo "未知参数: $arg (支持 --no-scan, --help)" >&2
            exit 2
            ;;
    esac
done

ORIG_LANG="${LANG:-}"
ORIG_LC_ALL="${LC_ALL:-}"
HOST_NAME="$(hostname 2>/dev/null || echo unknown)"
HOST_SAFE="$(printf '%s' "$HOST_NAME" | tr -cd 'A-Za-z0-9._-')"
[ -n "$HOST_SAFE" ] || HOST_SAFE="host"
STAMP="$(date +%Y%m%d-%H%M%S 2>/dev/null || echo now)"
REPORT_NAME="bt-diag-${HOST_SAFE}-${STAMP}.txt"

if [ -w "." ]; then
    REPORT_PATH="$(pwd)/${REPORT_NAME}"
elif [ -n "${HOME:-}" ] && [ -w "$HOME" ]; then
    REPORT_PATH="${HOME}/${REPORT_NAME}"
else
    REPORT_PATH="/tmp/${REPORT_NAME}"
fi

# Strip ANSI color sequences from command output
strip_ansi() {
    sed -r 's/\x1B\[[0-9;]*[A-Za-z]//g; s/\r$//'
}

# Run a command safely with optional timeout, never failing the script
run_cmd() {
    local secs="$1"
    shift
    local label="$*"
    echo ">>> CMD: $label"
    if ! command -v "$1" >/dev/null 2>&1; then
        echo "[未找到命令: $1]"
        echo ""
        return 0
    fi
    local rc=0
    if command -v timeout >/dev/null 2>&1; then
        LC_ALL=C timeout -k 2 "$secs" "$@" </dev/null 2>&1 | strip_ansi
        rc=${PIPESTATUS[0]}
    else
        LC_ALL=C "$@" </dev/null 2>&1 | strip_ansi
        rc=${PIPESTATUS[0]}
    fi
    if [ "$rc" -eq 124 ] || [ "$rc" -eq 137 ]; then
        echo "[超时退出 rc=$rc (${secs}s)]"
    elif [ "$rc" -ne 0 ]; then
        echo "[返回码 rc=$rc]"
    fi
    echo ""
}

section() {
    echo "================================================================"
    echo "## $1"
    echo "================================================================"
}

read_sys() {
    local f="$1"
    if [ -r "$f" ]; then
        tr '\0\r\n' '   ' <"$f" 2>/dev/null | sed 's/ *$//'
    elif [ -e "$f" ]; then
        echo "<无读取权限>"
    else
        echo "<不存在>"
    fi
}

print_usb_node() {
    local dev="$1"
    local base
    base="$(basename "$dev")"
    local vid pid bcd mfg prod spd ver drv pctrl pstat auto_s auto_d
    vid="$(read_sys "$dev/idVendor")"
    pid="$(read_sys "$dev/idProduct")"
    bcd="$(read_sys "$dev/bcdDevice")"
    mfg="$(read_sys "$dev/manufacturer")"
    prod="$(read_sys "$dev/product")"
    spd="$(read_sys "$dev/speed")"
    ver="$(read_sys "$dev/version")"
    pctrl="$(read_sys "$dev/power/control")"
    pstat="$(read_sys "$dev/power/runtime_status")"
    auto_s="$(read_sys "$dev/power/autosuspend")"
    auto_d="$(read_sys "$dev/power/autosuspend_delay_ms")"
    drv="$(readlink "$dev/driver" 2>/dev/null || echo '<未绑定>')"
    drv="$(basename "$drv")"
    printf '  - %s  %s:%s (bcdDevice=%s)  USB=%s speed=%sM  driver=%s\n' \
        "$base" "$vid" "$pid" "$bcd" "$ver" "$spd" "$drv"
    printf '    manufacturer="%s" product="%s"\n' "$mfg" "$prod"
    printf '    power/control=%s  runtime_status=%s  autosuspend=%s  delay_ms=%s\n' \
        "$pctrl" "$pstat" "$auto_s" "$auto_d"
    # List bound interfaces (driver is usually attached here)
    local intf ibase icls isub ipro idrv
    for intf in "$dev":*; do
        [ -d "$intf" ] || continue
        ibase="$(basename "$intf")"
        icls="$(read_sys "$intf/bInterfaceClass")"
        isub="$(read_sys "$intf/bInterfaceSubClass")"
        ipro="$(read_sys "$intf/bInterfaceProtocol")"
        idrv="$(readlink "$intf/driver" 2>/dev/null || echo '<未绑定>')"
        idrv="$(basename "$idrv")"
        printf '    iface %s  class=%s/%s/%s  driver=%s\n' \
            "$ibase" "$icls" "$isub" "$ipro" "$idrv"
    done
}

# Build summary findings in memory while collecting
SUMMARY_LINES=()
add_summary() {
    SUMMARY_LINES+=("$1")
}

echo "正在采集蓝牙诊断信息（普通用户模式，无需 sudo）..."
echo "输出文件: $REPORT_PATH"

{
    echo "UOS / Linux Bluetooth 诊断报告"
    echo "生成时间: $(date '+%Y-%m-%d %H:%M:%S %z' 2>/dev/null || date)"
    echo "主机名:   $HOST_NAME"
    echo "当前用户: $(id 2>/dev/null || whoami)"
    echo "原始环境: LANG=${ORIG_LANG} LC_ALL=${ORIG_LC_ALL}"
    echo ""

    # 1. System & Hardware
    section "1. 系统、内核与 CPU 信息"
    run_cmd 5 uname -a
    for rel in /etc/os-release /etc/uos-release /etc/deepin-version /etc/debian_version; do
        if [ -r "$rel" ]; then
            echo "--- $rel ---"
            cat "$rel"
            echo ""
        fi
    done
    run_cmd 5 uptime
    run_cmd 5 lscpu
    echo "--- /proc/cmdline ---"
    read_sys /proc/cmdline
    echo ""
    echo ""
    run_cmd 5 ldd --version
    echo "--- /proc/sys/kernel/dmesg_restrict ---"
    echo "dmesg_restrict=$(read_sys /proc/sys/kernel/dmesg_restrict)"
    echo ""

    # 2. User permissions & groups
    section "2. 用户权限与关键设备/命令"
    run_cmd 5 id
    run_cmd 5 groups
    echo "--- 工具路径 ---"
    for tool in lsusb lspci lsmod modinfo hciconfig hcitool bluetoothctl btmgmt rfkill dbus-send journalctl systemctl; do
        printf '  %-14s %s\n' "$tool" "$(command -v "$tool" 2>/dev/null || echo '<未安装/不在PATH>')"
    done
    echo ""
    echo "--- /dev/rfkill 与 /sys/class/bluetooth ---"
    run_cmd 5 ls -la /dev/rfkill
    run_cmd 5 ls -la /sys/class/bluetooth

    # 3. Kernel modules & btusb / btrtl matching
    section "3. 内核模块与 btusb/btrtl 对 0bda:a729 的支持"
    echo ">>> CMD: lsmod (filtered: bt|blue|usb|rtl|xhci|ehci|ohci|rfkill)"
    if command -v lsmod >/dev/null 2>&1; then
        lsmod 2>&1 | grep -iE 'Module|bt|blue|usb|rtl|xhci|ehci|ohci|rfkill' || true
    else
        grep -iE 'bt|blue|usb|rtl|xhci|ehci|ohci|rfkill' /proc/modules 2>&1 || true
    fi
    echo ""

    for mod in btusb btrtl bluetooth rfkill xhci_hcd xhci_pci; do
        echo ">>> CMD: modinfo $mod (summary + 0bda/a729/e0 aliases)"
        if command -v modinfo >/dev/null 2>&1; then
            mod_out="$(LC_ALL=C timeout 5 modinfo "$mod" 2>&1)"
            mod_rc=$?
            if [ "$mod_rc" -eq 0 ]; then
                printf '%s\n' "$mod_out" | grep -iE '^(filename|version|description|srcversion|vermagic|depends|firmware|parm):' || true
                printf '%s\n' "$mod_out" | grep -iE '^alias:.*(0BDA|A729|dcE0|icE0|8761)' || true
                if [ "$mod" = "btusb" ]; then
                    if printf '%s\n' "$mod_out" | grep -qi 'v0BDApA729'; then
                        add_summary "btusb 模块 alias 已明确包含 v0BDApA729"
                    else
                        add_summary "警告：btusb 模块 alias 未明确包含 v0BDApA729（可能依赖通用 dcE0 匹配或内核过旧）"
                    fi
                fi
            else
                echo "$mod_out"
            fi
        else
            echo "[未找到 modinfo]"
        fi
        echo ""
    done

    echo "--- /sys/module/btusb/parameters ---"
    for p in /sys/module/btusb/parameters/*; do
        [ -e "$p" ] || continue
        printf '  %s = %s\n' "$(basename "$p")" "$(read_sys "$p")"
    done
    echo ""
    echo "--- /sys/module/bluetooth/parameters ---"
    for p in /sys/module/bluetooth/parameters/*; do
        [ -e "$p" ] || continue
        printf '  %s = %s\n' "$(basename "$p")" "$(read_sys "$p")"
    done
    echo ""
    echo "--- /sys/module/usbcore/parameters (autosuspend) ---"
    for p in /sys/module/usbcore/parameters/autosuspend* /sys/module/usbcore/parameters/old_scheme_first; do
        [ -e "$p" ] || continue
        printf '  %s = %s\n' "$(basename "$p")" "$(read_sys "$p")"
    done
    echo ""
    echo "--- /sys/module/firmware_class/parameters/path ---"
    echo "  path = $(read_sys /sys/module/firmware_class/parameters/path)"
    echo ""
    echo "--- /etc/modprobe.d/* (蓝牙/Realtek/USB 相关) ---"
    if [ -d /etc/modprobe.d ]; then
        grep -rnHiE 'btusb|btrtl|bluetooth|rtl|8761|usbcore|rfkill|0bda|a729' /etc/modprobe.d/ 2>/dev/null || echo "  (无匹配项或无权限)"
    fi
    echo ""
    echo "--- /sys/bus/usb/drivers/btusb 绑定接口 ---"
    run_cmd 5 ls -la /sys/bus/usb/drivers/btusb

    # 4. Firmware files
    section "4. Realtek 蓝牙固件检查 (/lib/firmware/rtl_bt)"
    run_cmd 5 ls -la /lib/firmware/rtl_bt
    if [ -d /lib/firmware/rtl_bt ]; then
        echo "--- rtl8761* 校验值 ---"
        found_8761=0
        for fw in /lib/firmware/rtl_bt/rtl8761*; do
            [ -e "$fw" ] || continue
            found_8761=1
            if command -v sha256sum >/dev/null 2>&1; then
                sha256sum "$fw" 2>&1 || true
            elif command -v md5sum >/dev/null 2>&1; then
                md5sum "$fw" 2>&1 || true
            fi
        done
        if [ "$found_8761" -eq 0 ]; then
            echo "(未发现 /lib/firmware/rtl_bt/rtl8761* 文件)"
            add_summary "缺少 /lib/firmware/rtl_bt/rtl8761* 固件文件！"
        else
            add_summary "发现 rtl8761* 固件文件（请与正常 UOS 虚拟机比对文件名及 sha256）"
        fi
    else
        add_summary "目录 /lib/firmware/rtl_bt 不存在！"
    fi
    echo ""
    # Check custom firmware path if set
    fw_extra="$(read_sys /sys/module/firmware_class/parameters/path)"
    if [ -n "$fw_extra" ] && [ "$fw_extra" != "<不存在>" ] && [ "$fw_extra" != "<无读取权限>" ] && [ -d "$fw_extra" ]; then
        echo "--- 自定义固件目录 $fw_extra/rtl_bt ---"
        run_cmd 5 ls -la "$fw_extra/rtl_bt"
    fi

    # 5. USB & PCI topology + autosuspend
    section "5. USB 控制器、拓扑与休眠状态"
    if command -v lspci >/dev/null 2>&1; then
        echo ">>> CMD: lspci -nn (USB / Bluetooth / Network 控制器)"
        LC_ALL=C timeout 5 lspci -nn 2>&1 | grep -iE 'usb|xhci|ehci|ohci|bluetooth|wireless|realtek' || true
        echo ""
    fi
    run_cmd 8 lsusb
    run_cmd 8 lsusb -t

    echo "--- sysfs USB 设备详情（所有 Hub、Realtek 0bda:* 及 Bluetooth 设备） ---"
    found_a729=0
    suspended_chain=0
    for dev in /sys/bus/usb/devices/*; do
        [ -d "$dev" ] || continue
        [ -f "$dev/idVendor" ] || continue
        vid="$(read_sys "$dev/idVendor")"
        pid="$(read_sys "$dev/idProduct")"
        prod="$(read_sys "$dev/product")"
        cls="$(read_sys "$dev/bDeviceClass")"
        is_interesting=0
        case "${vid}:${pid}" in
            0bda:a729) found_a729=1; is_interesting=1 ;;
            0bda:*) is_interesting=1 ;;
        esac
        if [ "$cls" = "e0" ] || [ "$cls" = "09" ]; then
            is_interesting=1
        fi
        case "$prod" in
            *[Bb]lue*|*BT*|*[Ww]ireless*|*[Rr]adio*) is_interesting=1 ;;
        esac
        if [ "$is_interesting" -eq 1 ]; then
            print_usb_node "$dev"
            if [ "${vid}:${pid}" = "0bda:a729" ]; then
                echo "    [0bda:a729 父级 USB 链路检查]:"
                real_dev="$(readlink -f "$dev" 2>/dev/null || echo "$dev")"
                cur="$real_dev"
                while [ "$cur" != "/" ] && [ -d "$cur" ]; do
                    if [ -f "$cur/power/control" ] && [ -f "$cur/idVendor" ]; then
                        p_vid="$(read_sys "$cur/idVendor")"
                        p_pid="$(read_sys "$cur/idProduct")"
                        p_ctrl="$(read_sys "$cur/power/control")"
                        p_stat="$(read_sys "$cur/power/runtime_status")"
                        printf '      <- %s (%s:%s) control=%s runtime_status=%s\n' \
                            "$(basename "$cur")" "$p_vid" "$p_pid" "$p_ctrl" "$p_stat"
                        if [ "$p_stat" = "suspended" ]; then
                            suspended_chain=1
                        fi
                    fi
                    cur="$(dirname "$cur")"
                done
            fi
        fi
    done
    echo ""
    if [ "$found_a729" -eq 1 ]; then
        add_summary "USB 已枚举到 0bda:a729（RTL8761BU）"
    else
        add_summary "USB 未枚举到 0bda:a729（请检查是否插好或上级 Hub 是否挂起）"
    fi
    if [ "$suspended_chain" -eq 1 ]; then
        add_summary "警告：0bda:a729 或其上级 USB Hub 当前处于 runtime_status=suspended"
    fi

    if command -v lsusb >/dev/null 2>&1 && [ "$found_a729" -eq 1 ]; then
        echo ">>> CMD: lsusb -v -d 0bda:a729 (前 120 行)"
        LC_ALL=C timeout 8 lsusb -v -d 0bda:a729 2>&1 | strip_ansi | head -n 120
        echo ""
    fi

    # 6. Bluetooth sysfs & rfkill
    section "6. 蓝牙控制器 sysfs 与 rfkill 状态"
    if command -v rfkill >/dev/null 2>&1; then
        run_cmd 5 rfkill list all
    fi
    echo "--- /sys/class/rfkill ---"
    rfkill_blocked=0
    for rk in /sys/class/rfkill/rfkill*; do
        [ -d "$rk" ] || continue
        rk_type="$(read_sys "$rk/type")"
        rk_name="$(read_sys "$rk/name")"
        rk_state="$(read_sys "$rk/state")"
        rk_soft="$(read_sys "$rk/soft")"
        rk_hard="$(read_sys "$rk/hard")"
        printf '  %s  type=%s name=%s state=%s soft=%s hard=%s\n' \
            "$(basename "$rk")" "$rk_type" "$rk_name" "$rk_state" "$rk_soft" "$rk_hard"
        if [ "$rk_type" = "bluetooth" ] && { [ "$rk_soft" = "1" ] || [ "$rk_hard" = "1" ]; }; then
            rfkill_blocked=1
        fi
    done
    [ "$rfkill_blocked" -eq 1 ] && add_summary "警告：rfkill 检测到 bluetooth 被阻塞（soft/hard block）"
    echo ""

    hci_count=0
    for hci in /sys/class/bluetooth/hci*; do
        [ -e "$hci" ] || continue
        hci_count=$((hci_count + 1))
        hname="$(basename "$hci")"
        hreal="$(readlink -f "$hci" 2>/dev/null || echo '?')"
        hdev="$(readlink -f "$hci/device" 2>/dev/null || echo '?')"
        echo "--- $hname ---"
        echo "  sysfs:  $hreal"
        echo "  device: $hdev"
        echo "  uevent: $(read_sys "$hci/uevent")"
        echo "  power/control=$(read_sys "$hci/power/control") runtime_status=$(read_sys "$hci/power/runtime_status")"
        if [ -f "$hdev/../idVendor" ]; then
            echo "  parent USB: $(read_sys "$hdev/../idVendor"):$(read_sys "$hdev/../idProduct") bcd=$(read_sys "$hdev/../bcdDevice") control=$(read_sys "$hdev/../power/control") runtime_status=$(read_sys "$hdev/../power/runtime_status")"
        fi
        # Check rfkill children under hci
        for hrk in "$hci"/rfkill*; do
            [ -d "$hrk" ] || continue
            echo "  child $(basename "$hrk"): state=$(read_sys "$hrk/state") soft=$(read_sys "$hrk/soft") hard=$(read_sys "$hrk/hard")"
        done
    done
    echo ""
    if [ "$hci_count" -eq 0 ]; then
        add_summary "未检测到 /sys/class/bluetooth/hci* 控制器！"
    else
        add_summary "检测到 ${hci_count} 个蓝牙控制器（/sys/class/bluetooth/hci*）"
    fi

    # 7. BlueZ service, packages & config
    section "7. BlueZ 服务、软件包、进程与配置"
    run_cmd 6 systemctl status bluetooth --no-pager -l
    run_cmd 5 bluetoothctl --version
    if [ -x /usr/lib/bluetooth/bluetoothd ]; then
        run_cmd 5 /usr/lib/bluetooth/bluetoothd --version
    fi
    echo ">>> CMD: dpkg -l (bluez / realtek / firmware / kernel / dde-control-center)"
    if command -v dpkg >/dev/null 2>&1; then
        LC_ALL=C timeout 6 dpkg -l 2>&1 | grep -iE 'bluez|bluetooth|firmware-realtek|firmware-misc|realtek|linux-image-4|linux-image-5|linux-headers|dde-control-center|blueman' || true
    fi
    echo ""
    echo ">>> CMD: ps -ef (bluetooth / dbus / dde-dock / dde-control / obex / tautog)"
    ps -ef 2>&1 | grep -iE 'bluetooth|bluez|obex|blueman|dde-dock|dde-control|tautog|bt-ssh' | grep -v grep || true
    echo ""
    for cfg in /etc/bluetooth/main.conf /etc/bluetooth/input.conf /etc/dbus-1/system.d/bluetooth.conf; do
        echo "--- $cfg ---"
        if [ -r "$cfg" ]; then
            grep -vE '^\s*(#|$)' "$cfg" 2>/dev/null || echo "(仅注释或空)"
        elif [ -e "$cfg" ]; then
            echo "<无读取权限>"
        else
            echo "<不存在>"
        fi
        echo ""
    done

    # 8. Live adapter status (hciconfig, bluetoothctl, D-Bus)
    section "8. 实时蓝牙状态（hciconfig / bluetoothctl / D-Bus）"
    run_cmd 6 hciconfig -a
    run_cmd 6 bluetoothctl list
    bt_show=""
    if command -v bluetoothctl >/dev/null 2>&1; then
        echo ">>> CMD: bluetoothctl show"
        bt_show="$(LC_ALL=C timeout 6 bluetoothctl show </dev/null 2>&1 | strip_ansi)"
        echo "$bt_show"
        echo ""
        if printf '%s' "$bt_show" | grep -q 'Powered: yes'; then
            add_summary "bluetoothctl 显示 Powered: yes"
        elif printf '%s' "$bt_show" | grep -q 'Powered: no'; then
            add_summary "bluetoothctl 显示 Powered: no"
        fi
        if printf '%s' "$bt_show" | grep -q 'Discovering: yes'; then
            add_summary "bluetoothctl 显示 Discovering: yes（可能正在持续扫描）"
        fi
        if printf '%s' "$bt_show" | grep -q 'Discoverable: no'; then
            add_summary "bluetoothctl 显示 Discoverable: no（当前不可被其他设备搜到）"
        fi
    else
        echo "[未找到 bluetoothctl]"
        echo ""
    fi
    run_cmd 6 bluetoothctl devices
    run_cmd 6 bluetoothctl paired-devices

    if command -v dbus-send >/dev/null 2>&1; then
        echo ">>> CMD: dbus-send org.bluez GetManagedObjects (精简显示)"
        LC_ALL=C timeout 6 dbus-send --system --print-reply --dest=org.bluez / org.freedesktop.DBus.ObjectManager.GetManagedObjects 2>&1 | head -n 200
        echo ""
    fi

    # Optional short scan probe
    section "9. 实时扫描测试（bluetoothctl）"
    if [ "$DO_SCAN" -eq 0 ]; then
        echo "[已通过 --no-scan 跳过]"
        echo ""
    elif command -v bluetoothctl >/dev/null 2>&1; then
        echo ">>> CMD: bluetoothctl --timeout 6 scan on"
        scan_out="$(LC_ALL=C timeout 12 bluetoothctl --timeout 6 scan on </dev/null 2>&1 | strip_ansi)"
        scan_rc=$?
        echo "$scan_out"
        echo "[返回码 rc=$scan_rc]"
        echo ""
        if printf '%s' "$scan_out" | grep -qiE 'invalid option|unrecognized option'; then
            echo ">>> 回退尝试: 交互式 scan on (6s)"
            scan_out2="$(printf 'scan on\n' | LC_ALL=C timeout 7 bluetoothctl 2>&1 | strip_ansi)"
            echo "$scan_out2"
            echo ""
        fi
        echo ">>> 扫描后 bluetoothctl devices"
        run_cmd 6 bluetoothctl devices
        echo ">>> 扫描后 hciconfig -a"
        run_cmd 6 hciconfig -a
    else
        echo "[未找到 bluetoothctl，跳过扫描]"
        echo ""
    fi

    # 10. Logs readable by ordinary user
    section "10. 可读日志检查（dmesg / journalctl / /var/log）"
    echo ">>> CMD: dmesg (filtered: btusb|btrtl|rtl|hci|blue|firmware|0bda|a729|rfkill|usb)"
    if command -v dmesg >/dev/null 2>&1; then
        dmesg_raw="$(LC_ALL=C timeout 6 dmesg 2>&1)"
        dmesg_rc=$?
        if [ "$dmesg_rc" -eq 0 ]; then
            printf '%s\n' "$dmesg_raw" | grep -iE 'btusb|btrtl|rtl|hci[0-9]|blue|firmware|0bda|a729|rfkill|usb [0-9]|xhci' | tail -n 120 || true
            add_summary "dmesg 可直接读取（已收集相关内核日志）"
        else
            echo "[无法读取 dmesg (rc=$dmesg_rc): $(printf '%s' "$dmesg_raw" | head -n 3)]"
            add_summary "普通用户无权读取 dmesg（dmesg_restrict=$(read_sys /proc/sys/kernel/dmesg_restrict)）"
        fi
    else
        echo "[未找到 dmesg]"
    fi
    echo ""

    echo ">>> CMD: journalctl -b --no-pager (filtered, last 120 lines)"
    if command -v journalctl >/dev/null 2>&1; then
        j_out="$(LC_ALL=C timeout 10 journalctl -b --no-pager 2>&1)"
        j_rc=$?
        if [ "$j_rc" -eq 0 ]; then
            printf '%s\n' "$j_out" | grep -iE 'btusb|btrtl|rtl|hci[0-9]|bluetooth|bluez|firmware|0bda|a729|rfkill|xhci|usb [0-9]' | tail -n 120 || true
            echo "[journalctl 读取完成]"
        else
            echo "[journalctl rc=$j_rc: $(printf '%s' "$j_out" | head -n 3)]"
        fi
    else
        echo "[未找到 journalctl]"
    fi
    echo ""

    for lf in /var/log/dmesg /var/log/kern.log /var/log/syslog /var/log/messages; do
        echo "--- $lf ---"
        if [ -r "$lf" ]; then
            lf_out="$(grep -iE 'btusb|btrtl|rtl|hci[0-9]|bluetooth|bluez|firmware|0bda|a729|rfkill|xhci' "$lf" 2>/dev/null | tail -n 80)"
            if [ -n "$lf_out" ]; then
                printf '%s\n' "$lf_out"
            else
                echo "(无匹配行)"
            fi
        elif [ -e "$lf" ]; then
            echo "<存在但无读取权限>"
        else
            echo "<不存在>"
        fi
        echo ""
    done

    # User-level desktop logs (no sensitive config files)
    if [ -r "${HOME:-}/.xsession-errors" ]; then
        echo "--- ~/.xsession-errors (蓝牙相关, last 40 lines) ---"
        xs_out="$(grep -iE 'bluetooth|bluez|btusb|hci0|rfkill|dde-.*bt' "$HOME/.xsession-errors" 2>/dev/null | tail -n 40)"
        if [ -n "$xs_out" ]; then
            printf '%s\n' "$xs_out"
        else
            echo "(无匹配行)"
        fi
        echo ""
    fi

    # Also check if tautog binary exists in current directory or ~/.local/bin
    echo "--- tautog 兼容性快照（不读取 settings.json） ---"
    for cand in ./tautog-linux-amd64 ./tautog-linux-amd64-* "$HOME/.local/bin/tautog"; do
        if [ -e "$cand" ]; then
            ls -la "$cand" 2>&1 || true
            if command -v ldd >/dev/null 2>&1; then
                LC_ALL=C timeout 5 ldd "$cand" 2>&1 | grep -iE 'not found|libc\.so|libGL|libX11|libfontconfig|libdbus' || true
            fi
        fi
    done
    echo ""

    # 11. Summary
    section "11. 自动摘要"
    for line in "${SUMMARY_LINES[@]}"; do
        echo "  * $line"
    done
    echo ""
    echo "================================================================"
    echo "报告结束"
    echo "================================================================"
} >"$REPORT_PATH" 2>&1

echo ""
echo "=== 采集完成 ==="
echo "自动摘要："
for line in "${SUMMARY_LINES[@]}"; do
    echo "  * $line"
done
echo ""
if [ -f "$REPORT_PATH" ]; then
    size_bytes="$(wc -c <"$REPORT_PATH" 2>/dev/null || echo '?')"
    echo "诊断文件已保存: $REPORT_PATH (${size_bytes} 字节)"
    echo "请将该文件拷贝出来发给我分析（如有本机 UOS 虚拟机，也可顺便跑一份对比）。"
else
    echo "警告：未找到输出文件 $REPORT_PATH" >&2
    exit 1
fi
