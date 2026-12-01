#!/usr/bin/env bash
# Argus Agent 一键安装（Linux；有 systemd 走服务，无 systemd 走 nohup + crontab @reboot 兜底）。
# 中心地址不写死、不内置默认域名：必须用 --centre <中心地址> 传进来，
# 或环境变量 ARGUS_CENTRE_URL。每个部署者从自己后台复制的安装命令里
# 就带自己的地址。
#
#   curl -fsSL <中心地址>/install.sh | bash -s -- --centre <中心地址> <agent-id> <token>
# （不加 sudo：脚本内已要求 root，非 root 会明确提示用 root 或 sudo 运行；
#  最小化系统常无 sudo，硬编码 sudo 会让 root 用户第一步就失败。）
#
# 调试/测试可用环境变量：
#   ARGUS_AGENT_BINARY=/path/to/argus-agent   # 用本地二进制，跳过下载
#   ARGUS_AGENT_SHA256=<sha256>               # 本地二进制的校验值（可选）
#   ARGUS_VERSION=0.1.1                       # 覆盖发版版本
#   ARGUS_INSTALL_DIR / ARGUS_CONFIG_DIR / ARGUS_DATA_DIR / ARGUS_SYSTEMD_DIR
#                                             # 覆盖安装/配置/数据/systemd 目录（测试用，默认即生产路径）
set -euo pipefail

VERSION="${ARGUS_VERSION:-0.1.1}"
RELEASE_BASE="https://github.com/Tao314/argus/releases/download"
CENTRE="${ARGUS_CENTRE_URL:-}"
AGENT_ID=""
TOKEN=""

while [ $# -gt 0 ]; do
    case "$1" in
        --centre) CENTRE="$2"; shift 2 ;;
        --centre=*) CENTRE="${1#--centre=}"; shift ;;
        --agent-id) AGENT_ID="$2"; shift 2 ;;
        --token) TOKEN="$2"; shift 2 ;;
        --help|-h)
            echo "用法: bash install.sh --centre <中心地址> <agent-id> <token>"
            echo "  中心地址也可由环境变量 ARGUS_CENTRE_URL 提供。"
            exit 0 ;;
        *)
            if [ -z "$AGENT_ID" ]; then AGENT_ID="$1";
            elif [ -z "$TOKEN" ]; then TOKEN="$1";
            else echo "未知参数: $1" >&2; exit 1; fi
            shift ;;
    esac
done

[ -n "$CENTRE" ] || { echo "错误：缺少中心地址，请用 --centre <中心地址> 或 ARGUS_CENTRE_URL 提供（不内置默认域名）。" >&2; exit 1; }
[ -n "$AGENT_ID" ] || { echo "错误：缺少 agent-id。" >&2; exit 1; }
[ -n "$TOKEN" ] || { echo "错误：缺少一次性 token。" >&2; exit 1; }
CENTRE="${CENTRE%/}"
[ "$(id -u)" -eq 0 ] || { echo "错误：请用 root 或 sudo 运行。" >&2; exit 1; }
command -v curl >/dev/null || { echo "错误：需要 curl。" >&2; exit 1; }
command -v sha256sum >/dev/null || { echo "错误：需要 sha256sum。" >&2; exit 1; }

ARCH="$(uname -m)"
case "$ARCH" in
    x86_64|amd64) ARCH="amd64" ;;
    aarch64|arm64) ARCH="arm64" ;;
    *) echo "错误：不支持的架构 $ARCH（仅 x86_64 / ARM64）。" >&2; exit 1 ;;
esac
[ "$(uname -s)" = "Linux" ] || { echo "错误：install.sh 只支持 Linux。" >&2; exit 1; }

INSTALL_DIR="${ARGUS_INSTALL_DIR:-/usr/local/bin}"
CONFIG_DIR="${ARGUS_CONFIG_DIR:-/etc/argus-agent}"
DATA_DIR="${ARGUS_DATA_DIR:-/var/lib/argus-agent}"
BIN="$INSTALL_DIR/argus-agent"
TMPBIN="$(mktemp)"
trap 'rm -f "$TMPBIN" "$TMPBIN.sha256"' EXIT

if [ -n "${ARGUS_AGENT_BINARY:-}" ]; then
    echo "使用本地二进制 $ARGUS_AGENT_BINARY（测试模式）。"
    cp "$ARGUS_AGENT_BINARY" "$TMPBIN"
    if [ -n "${ARGUS_AGENT_SHA256:-}" ]; then
        echo "$ARGUS_AGENT_SHA256  $TMPBIN" | sha256sum -c - || { echo "错误：本地二进制 SHA-256 校验失败。" >&2; exit 1; }
    fi
else
    # Releases 上还没有二进制时这里会 404：先报错、不装未经校验的文件。
    URL="$RELEASE_BASE/v$VERSION/argus-agent-linux-$ARCH"
    echo "下载 $URL ..."
    curl -fsSL -o "$TMPBIN" "$URL" || { echo "错误：下载失败（v$VERSION 的二进制可能尚未发布到 GitHub Releases）。" >&2; exit 1; }
    echo "校验 SHA-256 ..."
    if ! curl -fsSL -o "$TMPBIN.sha256" "$URL.sha256"; then
        echo "错误：拿不到校验文件 $URL.sha256，拒绝安装未经校验的二进制。" >&2; exit 1
    fi
    # .sha256 文件里是裸文件名（release-agent.sh 生成的 "哈希  文件名"），
    # 与 mktemp 的临时文件名对不上，不能直接 sha256sum -c 该文件；
    # 只取第一列哈希值，与临时文件比对。
    EXPECTED="$(awk '{print $1}' "$TMPBIN.sha256")"
    if ! printf '%s' "$EXPECTED" | grep -Eq '^[0-9a-f]{64}$'; then
        echo "错误：校验文件格式不对，拒绝安装未经校验的二进制。" >&2; exit 1
    fi
    echo "$EXPECTED  $TMPBIN" | sha256sum -c - || { echo "错误：SHA-256 校验失败。" >&2; exit 1; }
fi

chmod +x "$TMPBIN"
mkdir -p "$CONFIG_DIR" "$DATA_DIR/spool"
install -m 0755 "$TMPBIN" "$BIN"
cat > "$CONFIG_DIR/config.json" <<EOF
{
  "centre_url": "$CENTRE",
  "agent_id": "$AGENT_ID",
  "token": "$TOKEN",
  "sample_interval_sec": 10,
  "report_interval_sec": 120,
  "spool_dir": "$DATA_DIR/spool",
  "state_file": "$DATA_DIR/state.json"
}
EOF
chmod 0600 "$CONFIG_DIR/config.json"

SYSTEMD_DIR="${ARGUS_SYSTEMD_DIR:-/etc/systemd/system}"
HAS_SYSTEMD=0
if command -v systemctl >/dev/null 2>&1 && [ -d "$SYSTEMD_DIR" ]; then
    HAS_SYSTEMD=1
fi

if [ "$HAS_SYSTEMD" -eq 1 ]; then
    cat > "$SYSTEMD_DIR/argus-agent.service" <<EOF
[Unit]
Description=Argus Agent
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=$BIN -config $CONFIG_DIR/config.json
# Restart=always (not on-failure): an auto-upgrade exits with code 0 on
# purpose, and systemd must still bring the new version up.
Restart=always
RestartSec=5
User=root

[Install]
WantedBy=multi-user.target
EOF

    systemctl daemon-reload
    # enable --now 只在服务未运行时才启动；重装时服务已在跑，
    # 旧进程会继续拿内存里的旧配置（旧凭证）上报，磁盘上的新
    # 配置永远不生效——a-ph2 的旧进程就是这么 401 了一整天。
    # 所以先 enable（保证开机自启），已在跑就 restart 换新进程，
    # 没在跑才 start。
    systemctl enable argus-agent.service
    if systemctl is-active --quiet argus-agent.service; then
        systemctl restart argus-agent.service
    else
        systemctl start argus-agent.service
    fi
else
    # 无 systemd（Alpine 容器、OpenWrt 等最小化系统）兜底：
    # 不写 $SYSTEMD_DIR、不调 systemctl；二进制与配置照常装，
    # 用 nohup 后台启动，并尽量用 crontab @reboot 实现重启自启。
    echo "提示：未检测到 systemd，走无 systemd 兜底安装。"
    START_SCRIPT="$INSTALL_DIR/argus-agent-start.sh"
    LOG_FILE="$DATA_DIR/argus-agent.log"
    PID_FILE="$DATA_DIR/agent.pid"
    cat > "$START_SCRIPT" <<EOF
#!/bin/sh
# Argus Agent 启动脚本（无 systemd 的系统用；systemd 系统请用服务）。
echo \$\$ > "$PID_FILE"
exec $BIN -config $CONFIG_DIR/config.json
EOF
    chmod +x "$START_SCRIPT"
    # 重装：先停掉旧进程。nohup 起的旧进程不会自己退出；不杀它，
    # 旧进程继续拿旧配置（旧凭证）上报，和新进程抢，旧的那边还
    # 会一直 401 写 spool——和 systemd 分支是同一类 bug。凭
    # /proc/<pid>/cmdline 确认真是本 Agent 再杀，防止 pidfile 陈旧
    # （比如容器重启后 PID 被别的进程占了）误杀。
    if [ -f "$PID_FILE" ]; then
        OLD_PID="$(cat "$PID_FILE" 2>/dev/null || true)"
        if [ -n "$OLD_PID" ] && kill -0 "$OLD_PID" 2>/dev/null && \
           grep -q "argus-agent" "/proc/$OLD_PID/cmdline" 2>/dev/null; then
            echo "停止旧 Agent 进程（PID $OLD_PID）..."
            kill "$OLD_PID" 2>/dev/null || true
            for _ in 1 2 3 4 5 6 7 8 9 10; do
                kill -0 "$OLD_PID" 2>/dev/null || break
                sleep 1
            done
            kill -9 "$OLD_PID" 2>/dev/null || true
        fi
    fi
    nohup "$START_SCRIPT" >>"$LOG_FILE" 2>&1 &
    AGENT_PID=$!
    echo "Agent 已后台启动（PID $AGENT_PID），日志：$LOG_FILE。"
    echo "提示：本机无 systemd，无法通过 systemd 开机自启；下面尝试用 crontab @reboot 实现重启自启。"
    if command -v crontab >/dev/null 2>&1; then
        if crontab -l 2>/dev/null | grep -Fq "$START_SCRIPT"; then
            echo "crontab 中已有 @reboot 启动项，不重复添加；重启后将自动启动 Agent。"
        else
            (crontab -l 2>/dev/null; echo "@reboot $START_SCRIPT") | crontab -
            echo "已添加 crontab @reboot：重启后将自动启动 Agent。"
        fi
        # @reboot 只在 crond 运行时才生效；容器里 crond 默认不运行，
        # 未运行就直接拉起来。检测用 BusyBox ps 能认的写法（ps -p 不可用）。
        if ps 2>/dev/null | grep -q "[c]rond"; then
            : # crond 在运行，@reboot 会生效
        elif command -v crond >/dev/null 2>&1; then
            if crond 2>/dev/null; then
                echo "提示：crond 未在运行，已自动启动 crond（@reboot 依赖它）。"
            else
                echo "警告：自动启动 crond 失败，@reboot 可能不会生效，请手动启动 crond。" >&2
            fi
            echo "注意：重启后 crond 也要跟着起来，否则 @reboot 不会执行；容器里请把 crond 加到容器启动入口里。"
        else
            echo "提示：本机没有 crond，@reboot 不会生效；重启后请手动运行 $START_SCRIPT（或将其加入 rc.local）。"
        fi
    else
        echo "提示：本机没有 crontab，无法设置开机自启；重启后请手动运行 $START_SCRIPT（或将其加入 rc.local）。"
    fi
fi

echo "验证一次上报成功（最多等 120 秒）..."
# 只认本台机器的公开状态端点：/api/hosts/{id}/status 只返回本台的
# last_report_at。旧写法无鉴权拉全量 /api/hosts 再 grep，返回是单行
# JSON，grep -A2 会匹配到别的机器的 last_report_at 而误报成功。
for _ in $(seq 1 24); do
    sleep 5
    if curl -fsSL "$CENTRE/api/hosts/$AGENT_ID/status" 2>/dev/null | grep -q "\"last_report_at\": *\"[0-9]"; then
        echo "完成：Agent 已上线，中心端已收到上报。"
        exit 0
    fi
    if [ "$HAS_SYSTEMD" -eq 1 ]; then
        if ! systemctl is-active --quiet argus-agent.service; then
            echo "错误：argus-agent 服务未运行，查看日志：journalctl -u argus-agent -n 50" >&2; exit 1
        fi
    else
        if ! kill -0 "$AGENT_PID" 2>/dev/null; then
            echo "错误：argus-agent 进程已退出，查看日志：$LOG_FILE" >&2; exit 1
        fi
    fi
done
if [ "$HAS_SYSTEMD" -eq 1 ]; then
    echo "警告：120 秒内未在中心端看到上报，请检查：journalctl -u argus-agent -n 50；中心地址 $CENTRE 是否可达。" >&2
else
    echo "警告：120 秒内未在中心端看到上报，请检查日志 $LOG_FILE；中心地址 $CENTRE 是否可达。" >&2
fi
exit 1
