#!/bin/sh
# Argus Agent (sh) one-click install for Linux/FreeBSD.
#
#   curl -fsSL <centre>/install-sh.sh | sh -s -- --centre <centre> <agent-id> <one-time-token>
#
# Downloads the sh agent from the centre itself ($centre/agent.sh),
# verifies its SHA-256 against $centre/api/agent-sh/version, writes
# the config, installs the two offset cron entries (30s granularity),
# then runs the agent's --check self-test and verifies the centre
# received the report. Every step prints its result; on failure it
# prints the specific reason (DNS / TLS cert / HTTP 401 / cron not
# running / missing dependency) and the next step, never just
# "not online". No resident process, no binary, BusyBox ash OK.
#
# Overrides (testing / non-default locations):
#   ARGUS_INSTALL_DIR   agent script dir   (default /usr/local/bin)
#   ARGUS_CONFIG_DIR    config dir         (default /etc/argus-agent)
#   ARGUS_DATA_DIR      state/spool dir    (default /var/lib/argus-agent)
#   ARGUS_SKIP_CRON=1   do not touch crontab (caller manages cron)
#   ARGUS_AGENT_SCRIPT  local agent script file instead of download
#   ARGUS_DISK_INTERVAL_SEC  df cache seconds (default 600 in agent)
set -u

CENTRE="${ARGUS_CENTRE_URL:-}"
AGENT_ID=""
TOKEN=""
while [ $# -gt 0 ]; do
    case "$1" in
        --centre) CENTRE="${2:-}"; shift 2 ;;
        --centre=*) CENTRE="${1#--centre=}"; shift ;;
        --agent-id) AGENT_ID="${2:-}"; shift 2 ;;
        --token) TOKEN="${2:-}"; shift 2 ;;
        --help|-h)
            echo "用法: sh install-sh.sh --centre <中心地址> <agent-id> <一次性token>"
            exit 0 ;;
        *)
            if [ -z "$AGENT_ID" ]; then AGENT_ID="$1";
            elif [ -z "$TOKEN" ]; then TOKEN="$1";
            else echo "✗ 未知参数: $1" >&2; exit 1; fi
            shift ;;
    esac
done

step() { printf '[%s] %s\n' "$1" "$2"; }
ok()   { printf '  ✓ %s\n' "$*"; }
warn() { printf '  ⚠ %s\n' "$*"; }
fail() { printf '  ✗ %s\n' "$*" >&2; }

[ -n "$CENTRE" ] || { fail "缺少中心地址，请用 --centre <中心地址> 提供（不内置默认域名）。"; exit 1; }
[ -n "$AGENT_ID" ] || { fail "缺少 agent-id（中心页面添加机器后生成）。"; exit 1; }
[ -n "$TOKEN" ] || { fail "缺少一次性 token（中心页面添加机器后生成，只能用一次）。"; exit 1; }
CENTRE="${CENTRE%/}"
case "$(uname -s)" in
    Linux|FreeBSD) ;;
    *) fail "只支持 Linux/FreeBSD，本机是 $(uname -s)。"; exit 1 ;;
esac
# Root: system dirs. Non-root (shared hosting): everything under
# $HOME/.argus-agent, user crontab — no sudo needed.
if [ "$(id -u)" -eq 0 ]; then
    DEF_INSTALL=/usr/local/bin; DEF_CONFIG=/etc/argus-agent; DEF_DATA=/var/lib/argus-agent
else
    [ -n "${HOME:-}" ] || { fail "非 root 且没有 HOME，无法确定安装目录。"; exit 1; }
    DEF_INSTALL="$HOME/.argus-agent/bin"; DEF_CONFIG="$HOME/.argus-agent"; DEF_DATA="$HOME/.argus-agent/state"
fi
INSTALL_DIR="${ARGUS_INSTALL_DIR:-$DEF_INSTALL}"
CONFIG_DIR="${ARGUS_CONFIG_DIR:-$DEF_CONFIG}"
DATA_DIR="${ARGUS_DATA_DIR:-$DEF_DATA}"
AGENT="$INSTALL_DIR/argus-agent.sh"
CONFIG="$CONFIG_DIR/config"

TMP="$(mktemp)"
trap 'rm -f "$TMP" "$TMP.ver" "$TMP.err" "$TMP.check"' EXIT

# --- HTTP with failure classification ---------------------------------
HTTP_CODE=0; HTTP_RC=0; HTTP_ERR=""
http_get() { # $1=url $2=out
    HTTP_CODE=0; HTTP_RC=0; HTTP_ERR=""
    if command -v curl >/dev/null 2>&1; then
        HTTP_CODE=$(curl -fsSL -m 30 -o "$2" -w '%{http_code}' "$1" 2>"$TMP.err")
        HTTP_RC=$?
    elif command -v wget >/dev/null 2>&1; then
        wget -q -T 30 -O "$2" "$1" 2>"$TMP.err"
        HTTP_RC=$?
    else
        HTTP_RC=127; HTTP_ERR="no curl or wget"
    fi
    [ -f "$TMP.err" ] && HTTP_ERR=$(head -n 3 "$TMP.err" 2>/dev/null)
    case "$HTTP_CODE" in ''|*[!0-9]*) HTTP_CODE=0 ;; esac
    [ "$HTTP_RC" -eq 0 ]
}
why() { # reason for last http_get failure
    case "$HTTP_CODE" in
        401|403) echo "HTTP $HTTP_CODE 中心拒绝：一次性码已用过/失效或地址不对，请在中心页面重新生成安装命令"; return ;;
        404) echo "HTTP 404：中心地址不对或该中心未部署 sh 客户端（当前 $CENTRE）"; return ;;
        5*) echo "HTTP $HTTP_CODE 中心服务端错误：稍后重试，持续出现查中心日志"; return ;;
    esac
    case "$HTTP_ERR" in
        *[Cc]ertificate*|*SSL*|*TLS*|*ssl*|*tls*)
            echo "TLS/证书校验失败（$HTTP_ERR）：本机 CA 包太旧或系统时间不对，先校时/更新 ca-certificates，不要关校验"; return ;;
        *[Rr]esolv*|*"Could not resolve"*|*"Name or service"*)
            echo "DNS 解析失败（$HTTP_ERR）：检查本机 DNS 与中心域名拼写"; return ;;
        *[Tt]imed*out*|*timeout*)
            echo "连接超时（$HTTP_ERR）：检查网络/防火墙/代理，中心是否可达"; return ;;
        *[Rr]efused*|*[Cc]onnect*)
            echo "连接失败（$HTTP_ERR）：中心未启动、端口不通或防火墙拦截"; return ;;
    esac
    case "$HTTP_RC" in
        6) echo "DNS 解析失败（curl 6）：检查本机 DNS 与中心域名拼写" ;;
        7) echo "连接失败（curl 7）：中心未启动、端口不通或防火墙拦截" ;;
        28) echo "连接超时（curl 28）：检查网络/防火墙/代理" ;;
        35|51|58|59|60|77|83) echo "TLS/证书校验失败（curl $HTTP_RC）：本机 CA 包太旧或系统时间不对，先校时/更新 ca-certificates" ;;
        5) echo "TLS/证书校验失败（wget 5）：本机 CA 包太旧或系统时间不对，先校时/更新 ca-certificates" ;;
        4) echo "网络失败（wget 4）：DNS/连接/超时，检查网络与中心地址" ;;
        8) echo "中心拒绝请求（wget 8）：多为一次性码失效或地址不对，请重新生成安装命令" ;;
        127) echo "缺依赖：没有 curl 也没有 wget，请先安装其一" ;;
        *) echo "请求失败 rc=$HTTP_RC http=$HTTP_CODE $HTTP_ERR" ;;
    esac
}
sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$1" | awk '{print $NF}'
    else
        return 1
    fi
}

# --- 1/7 dependencies ---------------------------------------------------
step 1/7 "检查依赖"
DEPS_OK=1
if command -v curl >/dev/null 2>&1; then ok "curl 可用"
elif command -v wget >/dev/null 2>&1; then ok "wget 可用（无 curl）"
else fail "没有 curl 也没有 wget：请先安装其一（如 apt install curl / apk add curl）"; DEPS_OK=0; fi
if command -v sha256sum >/dev/null 2>&1 || command -v openssl >/dev/null 2>&1; then
    ok "sha256sum/openssl 可用（脚本校验）"
else
    fail "没有 sha256sum 也没有 openssl：无法校验下载的脚本，拒绝安装未经校验的脚本"; DEPS_OK=0
fi
command -v awk >/dev/null 2>&1 && ok "awk 可用" || { fail "缺 awk：采集无法工作，请安装 awk 或 busybox"; DEPS_OK=0; }
command -v df >/dev/null 2>&1 && ok "df 可用" || warn "缺 df：磁盘使用率将为空（不阻塞安装）"
[ "$DEPS_OK" -eq 1 ] || exit 1

mkdir -p "$INSTALL_DIR" "$CONFIG_DIR" "$DATA_DIR/spool" || {
    fail "目录建不了（$INSTALL_DIR / $CONFIG_DIR / $DATA_DIR）：检查权限与磁盘空间"; exit 1; }

# --- 2/7 centre connectivity + download --------------------------------
step 2/7 "连接中心并下载客户端（$CENTRE）"
if [ -n "${ARGUS_AGENT_SCRIPT:-}" ]; then
    warn "测试模式：使用本地脚本 $ARGUS_AGENT_SCRIPT，跳过下载与校验"
    cp "$ARGUS_AGENT_SCRIPT" "$TMP" || { fail "本地脚本读不了: $ARGUS_AGENT_SCRIPT"; exit 1; }
else
    if ! http_get "$CENTRE/agent.sh" "$TMP"; then
        fail "下载 agent.sh 失败：$(why)"; exit 1
    fi
    ok "中心连通（DNS/TCP/TLS 正常），agent.sh 已下载"
    if ! http_get "$CENTRE/api/agent-sh/version" "$TMP.ver"; then
        fail "拿不到版本/校验信息（$(why)），拒绝安装未经校验的脚本"; exit 1
    fi
    EXPECTED=$(sed -n 's/.*"sha256"[ ]*:[ ]*"\([0-9a-f]*\)".*/\1/p' "$TMP.ver" | head -n 1)
    [ -n "$EXPECTED" ] || { fail "校验信息格式不对，拒绝安装（中心版本可能太旧）"; exit 1; }
    GOT=$(sha256_of "$TMP")
    [ "$GOT" = "$EXPECTED" ] || { fail "SHA-256 校验失败（期望 $EXPECTED，实际 $GOT），拒绝安装"; exit 1; }
    ok "SHA-256 校验通过"
fi
sh -n "$TMP" || { fail "脚本语法检查失败，拒绝安装"; exit 1; }
chmod +x "$TMP"
cp "$TMP" "$AGENT.tmp.$$" && chmod +x "$AGENT.tmp.$$" && mv "$AGENT.tmp.$$" "$AGENT" \
    || { fail "脚本写不进 $AGENT：检查目录权限/磁盘空间"; exit 1; }
ok "客户端已安装: $AGENT（$(sh "$AGENT" --version 2>/dev/null || echo 版本未知)）"

# --- 3/7 config ----------------------------------------------------------
step 3/7 "写配置"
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
if [ -r "$CONFIG" ]; then ok "配置已写入且可读: $CONFIG（600）"
else fail "配置写完读不回来: $CONFIG"; exit 1; fi

# --- 4/7 cron ------------------------------------------------------------
step 4/7 "定时任务（双 cron 错开 30 秒）"
CRON_CMD="ARGUS_AGENT_CONFIG=$CONFIG sh $AGENT"
if [ "${ARGUS_SKIP_CRON:-}" = "1" ]; then
    warn "ARGUS_SKIP_CRON=1，未修改 crontab；请自行添加："
    echo "    * * * * * $CRON_CMD >/dev/null 2>&1 # argus-agent"
    echo "    * * * * * sleep 30; $CRON_CMD >/dev/null 2>&1 # argus-agent"
elif command -v crontab >/dev/null 2>&1; then
    if (crontab -l 2>/dev/null | grep -v '# argus-agent' || true
        echo "* * * * * $CRON_CMD >/dev/null 2>&1 # argus-agent"
        echo "* * * * * sleep 30; $CRON_CMD >/dev/null 2>&1 # argus-agent"
       ) | crontab -; then
        ok "双 cron 已写入 crontab"
    else
        fail "crontab 写入失败：检查 cron 服务与权限"; exit 1
    fi
    # Is a cron daemon actually running? Entries alone do nothing.
    CROND_RUNNING=0
    for p in crond cron; do
        if command -v pidof >/dev/null 2>&1 && pidof "$p" >/dev/null 2>&1; then CROND_RUNNING=1; fi
    done
    if [ "$CROND_RUNNING" -eq 0 ] && command -v ps >/dev/null 2>&1; then
        ps aux 2>/dev/null | grep -E '[c]rond|[c]ron' >/dev/null 2>&1 && CROND_RUNNING=1
    fi
    if [ "$CROND_RUNNING" -eq 1 ]; then
        ok "cron 守护进程在运行"
    else
        warn "没检测到 cron 守护进程在运行：条目写了也不会执行。请启动它（如 systemctl enable --now cron，或 service cron start / /etc/init.d/cron start），容器里需自行拉起 crond"
    fi
else
    warn "本机没有 crontab 命令，无法自动定时；请手动添加两条错开 30 秒的定时任务运行: $CRON_CMD"
fi

# --- 5/7 first run self-check -------------------------------------------
step 5/7 "首跑自检（采集 + 一次性码兑换 + 首报）"
if ARGUS_AGENT_CONFIG="$CONFIG" sh "$AGENT" --check >"$TMP.check" 2>&1; then
    sed 's/^/  /' "$TMP.check"
    ok "首跑自检通过"
else
    sed 's/^/  /' "$TMP.check" >&2
    fail "首跑自检未通过，原因见上。日志: $DATA_DIR/agent.log；修好后手动验: ARGUS_AGENT_CONFIG=$CONFIG sh $AGENT --check"
    exit 1
fi

# --- 6/7 centre received it ---------------------------------------------
step 6/7 "确认中心已收到上报"
for i in 1 2 3 4 5 6; do
    if http_get "$CENTRE/api/hosts/$AGENT_ID/status" "$TMP.ver" 2>/dev/null \
        && grep -q '"last_report_at": *"[0-9]' "$TMP.ver"; then
        ok "中心已收到上报，Agent 已上线"
        step 7/7 "完成"
        echo "  ✓ 安装完成：每 30 秒上报一次，自动更新已开启。手动自检: ARGUS_AGENT_CONFIG=$CONFIG sh $AGENT --check"
        exit 0
    fi
    sleep 5
done
fail "首报看似成功但中心状态接口 30 秒内没看到上报（$(why)）。检查中心地址是否指向同一台中心、agent_id 是否对得上；日志: $DATA_DIR/agent.log"
exit 1
