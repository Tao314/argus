#!/bin/sh
# Argus Agent (sh) one-click install for Linux.
#
#   curl -fsSL <centre>/install-sh.sh | sh -s -- --centre <centre> <agent-id> <one-time-token>
#
# Downloads the sh agent from the centre itself ($centre/agent.sh),
# verifies its SHA-256 against $centre/api/agent-sh/version, writes
# the config, installs the two offset cron entries (30s granularity),
# runs the agent once and verifies the centre received the report.
# No resident process, no binary, works on BusyBox ash.
#
# Overrides (testing / Unraid persistence):
#   ARGUS_INSTALL_DIR   agent script dir   (default /usr/local/bin)
#   ARGUS_CONFIG_DIR    config dir         (default /etc/argus-agent)
#   ARGUS_DATA_DIR      state/spool dir    (default /var/lib/argus-agent)
#   ARGUS_SKIP_CRON=1   do not touch crontab (caller manages cron)
#   ARGUS_AGENT_SCRIPT  local agent script file instead of download
#   ARGUS_DISK_INTERVAL_SEC  cache df result N seconds (NAS spin-down)
set -eu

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
            echo "用法: sh install-sh.sh --centre <中心地址> <agent-id> <一次性token>"
            exit 0 ;;
        *)
            if [ -z "$AGENT_ID" ]; then AGENT_ID="$1";
            elif [ -z "$TOKEN" ]; then TOKEN="$1";
            else echo "未知参数: $1" >&2; exit 1; fi
            shift ;;
    esac
done

[ -n "$CENTRE" ] || { echo "错误：缺少中心地址，请用 --centre <中心地址> 提供（不内置默认域名）。" >&2; exit 1; }
[ -n "$AGENT_ID" ] || { echo "错误：缺少 agent-id。" >&2; exit 1; }
[ -n "$TOKEN" ] || { echo "错误：缺少一次性 token。" >&2; exit 1; }
CENTRE="${CENTRE%/}"
[ "$(id -u)" -eq 0 ] || { echo "错误：请用 root 或 sudo 运行。" >&2; exit 1; }
[ "$(uname -s)" = "Linux" ] || { echo "错误：只支持 Linux。" >&2; exit 1; }

http_get() { # $1=url $2=out
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL -m 30 -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then
        wget -q -T 30 -O "$2" "$1"
    else
        echo "错误：需要 curl 或 wget。" >&2; return 1
    fi
}

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$1" | awk '{print $NF}'
    else
        echo "错误：需要 sha256sum 或 openssl 做校验。" >&2; return 1
    fi
}

INSTALL_DIR="${ARGUS_INSTALL_DIR:-/usr/local/bin}"
CONFIG_DIR="${ARGUS_CONFIG_DIR:-/etc/argus-agent}"
DATA_DIR="${ARGUS_DATA_DIR:-/var/lib/argus-agent}"
AGENT="$INSTALL_DIR/argus-agent.sh"
CONFIG="$CONFIG_DIR/config"

mkdir -p "$INSTALL_DIR" "$CONFIG_DIR" "$DATA_DIR/spool"

TMP="$(mktemp)"
trap 'rm -f "$TMP" "$TMP.ver"' EXIT
if [ -n "${ARGUS_AGENT_SCRIPT:-}" ]; then
    echo "使用本地脚本 $ARGUS_AGENT_SCRIPT（测试模式）。"
    cp "$ARGUS_AGENT_SCRIPT" "$TMP"
else
    echo "下载 $CENTRE/agent.sh ..."
    http_get "$CENTRE/agent.sh" "$TMP" || { echo "错误：下载 agent.sh 失败。" >&2; exit 1; }
    http_get "$CENTRE/api/agent-sh/version" "$TMP.ver" || { echo "错误：拿不到版本/校验信息，拒绝安装未经校验的脚本。" >&2; exit 1; }
    EXPECTED=$(sed -n 's/.*"sha256"[ ]*:[ ]*"\([0-9a-f]*\)".*/\1/p' "$TMP.ver" | head -n 1)
    [ -n "$EXPECTED" ] || { echo "错误：校验信息格式不对，拒绝安装。" >&2; exit 1; }
    GOT=$(sha256_of "$TMP")
    [ "$GOT" = "$EXPECTED" ] || { echo "错误：SHA-256 校验失败，拒绝安装。" >&2; exit 1; }
    echo "SHA-256 校验通过。"
fi
sh -n "$TMP" || { echo "错误：脚本语法检查失败。" >&2; exit 1; }
chmod +x "$TMP"
cp "$TMP" "$AGENT.tmp.$$" && chmod +x "$AGENT.tmp.$$" && mv "$AGENT.tmp.$$" "$AGENT"

cat > "$CONFIG" <<EOF
centre_url=$CENTRE
agent_id=$AGENT_ID
token=$TOKEN
state_dir=$DATA_DIR
spool_dir=$DATA_DIR/spool
EOF
if [ -n "${ARGUS_DISK_INTERVAL_SEC:-}" ]; then
    echo "disk_interval_sec=$ARGUS_DISK_INTERVAL_SEC" >> "$CONFIG"
fi
chmod 600 "$CONFIG"

# Cron: two entries offset by 30s. The env var pins the config path so
# non-default locations (e.g. Unraid /boot/config/argus) keep working.
CRON_CMD="ARGUS_AGENT_CONFIG=$CONFIG sh $AGENT"
if [ "${ARGUS_SKIP_CRON:-}" = "1" ]; then
    echo "提示：ARGUS_SKIP_CRON=1，未修改 crontab；请自行添加两条错开 30 秒的 cron："
    echo "  * * * * * $CRON_CMD >/dev/null 2>&1 # argus-agent"
    echo "  * * * * * sleep 30; $CRON_CMD >/dev/null 2>&1 # argus-agent"
elif command -v crontab >/dev/null 2>&1; then
    # Replace any previous argus-agent entries, keep everything else.
    (crontab -l 2>/dev/null | grep -v '# argus-agent' || true
     echo "* * * * * $CRON_CMD >/dev/null 2>&1 # argus-agent"
     echo "* * * * * sleep 30; $CRON_CMD >/dev/null 2>&1 # argus-agent"
    ) | crontab -
    echo "已写入双 cron（30 秒粒度）。"
else
    echo "警告：本机没有 crontab，无法自动定时；请手动添加两条错开 30 秒的定时任务运行 $AGENT。" >&2
fi

echo "立即运行一次并验证上报..."
ARGUS_AGENT_CONFIG="$CONFIG" sh "$AGENT" || true
for i in 1 2 3 4 5 6; do
    if http_get "$CENTRE/api/hosts/$AGENT_ID/status" "$TMP.ver" 2>/dev/null \
        && grep -q '"last_report_at": *"[0-9]' "$TMP.ver"; then
        echo "完成：Agent 已上线，中心端已收到上报。"
        exit 0
    fi
    sleep 5
    ARGUS_AGENT_CONFIG="$CONFIG" sh "$AGENT" || true
done
echo "警告：未在中心端看到上报，请检查日志 $DATA_DIR/agent.log 与中心地址 $CENTRE 是否可达。" >&2
exit 1
