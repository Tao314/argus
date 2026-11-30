#!/usr/bin/env bash
# Argus Agent 一键安装（Linux，systemd）。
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
#   ARGUS_VERSION=0.1.0                       # 覆盖发版版本
set -euo pipefail

VERSION="${ARGUS_VERSION:-0.1.0}"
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

INSTALL_DIR="/usr/local/bin"
CONFIG_DIR="/etc/argus-agent"
DATA_DIR="/var/lib/argus-agent"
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

cat > /etc/systemd/system/argus-agent.service <<EOF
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
systemctl enable --now argus-agent.service

echo "验证一次上报成功（最多等 120 秒）..."
for _ in $(seq 1 24); do
    sleep 5
    if curl -fsSL "$CENTRE/api/hosts" 2>/dev/null | grep -q "\"agent_id\": *\"$AGENT_ID\""; then
        if curl -fsSL "$CENTRE/api/hosts" 2>/dev/null | grep -A2 "\"agent_id\": *\"$AGENT_ID\"" | grep -q "last_report_at\": *\"[0-9]"; then
            echo "完成：Agent 已上线，中心端已收到上报。"
            exit 0
        fi
    fi
    if ! systemctl is-active --quiet argus-agent.service; then
        echo "错误：argus-agent 服务未运行，查看日志：journalctl -u argus-agent -n 50" >&2; exit 1
    fi
done
echo "警告：120 秒内未在中心端看到上报，请检查：journalctl -u argus-agent -n 50；中心地址 $CENTRE 是否可达。" >&2
exit 1
