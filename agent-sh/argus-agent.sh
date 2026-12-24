#!/bin/sh
# Argus Agent (sh) — lightweight Linux/FreeBSD client, no resident process.
#
# Run by two cron entries offset by 30 seconds:
#   * * * * * /path/argus-agent.sh >/dev/null 2>&1 # argus-agent
#   * * * * * sleep 30; /path/argus-agent.sh >/dev/null 2>&1 # argus-agent
# Each run collects one point, reports it, and exits.
#
# POSIX sh only (BusyBox ash compatible): no arrays, no bashisms,
# floating point via awk. No Top-process collection (feature removed).
# Network counters: the default-route interface only (no double
# counting of bond/bridge members). Disk I/O: whole disks only.
# Counter decrease (reset/wrap/reboot) -> that rate is null for one
# point, baseline is updated, next point recovers.
#
# Config (KEY=VALUE, mode 600), path from $ARGUS_AGENT_CONFIG or
# /etc/argus-agent/config:
#   centre_url=https://example.top
#   agent_id=agt_xxx
#   token=xxx            (one-time bootstrap first, then persistent)
#   state_dir=/var/lib/argus-agent
#   spool_dir=/var/lib/argus-agent/spool
#   disk_interval_sec=600   (optional; df cache seconds, default 600)
#
# Manual diagnosis: argus-agent.sh --check (or --verbose) prints each
# step (config, dependencies, centre connectivity, collect, report
# with HTTP status) and exits non-zero on failure. Cron runs stay
# silent and only append failures to $STATE_DIR/agent.log.
#
# Auto-update: report response carries sh_agent_version +
# sh_agent_sha256; a newer script is downloaded from $centre/agent.sh,
# SHA-256 verified, syntax-checked, atomically swapped in with a .bak
# kept. If the new script never runs after the swap, the .bak is
# restored. Versions only move up.
ARGUS_AGENT_SH_VERSION="0.2.11"

VERBOSE=0
case "${1:-}" in
    --version) echo "argus-agent-sh $ARGUS_AGENT_SH_VERSION"; exit 0 ;;
    --selftest) exit 0 ;;
    --check|--verbose) VERBOSE=1 ;;
    "") ;;
    *) echo "用法: argus-agent.sh [--check|--verbose|--version]" >&2; exit 2 ;;
esac
say() { [ "$VERBOSE" -eq 1 ] && printf '%s\n' "$*"; return 0; }

CONFIG="${ARGUS_AGENT_CONFIG:-/etc/argus-agent/config}"
if [ ! -f "$CONFIG" ]; then
    say "✗ 配置文件不存在: $CONFIG（未安装或路径不对；可用 ARGUS_AGENT_CONFIG 指定）"
    exit 1
fi
if [ ! -r "$CONFIG" ]; then
    say "✗ 配置文件不可读: $CONFIG（检查权限，应为属主可读 600）"
    exit 1
fi
say "✓ 配置可读: $CONFIG"

CENTRE=""; AGENT_ID=""; TOKEN=""; STATE_DIR=""; SPOOL_DIR=""; DISK_INTERVAL=600
while IFS='=' read -r k v; do
    case "$k" in
        centre_url) CENTRE="$v" ;;
        agent_id) AGENT_ID="$v" ;;
        token) TOKEN="$v" ;;
        state_dir) STATE_DIR="$v" ;;
        spool_dir) SPOOL_DIR="$v" ;;
        disk_interval_sec) DISK_INTERVAL="$v" ;;
    esac
done < "$CONFIG"
if [ -z "$CENTRE" ] || [ -z "$AGENT_ID" ] || [ -z "$TOKEN" ]; then
    say "✗ 配置不完整: centre_url/agent_id/token 有空项（$CONFIG），请重新运行安装命令"
    exit 1
fi
say "✓ 配置完整: centre=$CENTRE agent_id=$AGENT_ID"
CENTRE="${CENTRE%/}"
STATE_DIR="${STATE_DIR:-/var/lib/argus-agent}"
SPOOL_DIR="${SPOOL_DIR:-$STATE_DIR/spool}"
case "$DISK_INTERVAL" in *[!0-9]*|"") DISK_INTERVAL=600 ;; esac
if ! mkdir -p "$STATE_DIR" "$SPOOL_DIR" 2>/dev/null; then
    say "✗ 状态目录建不了: $STATE_DIR（检查权限/磁盘是否满）"
    exit 1
fi

SELF="$0"
case "$SELF" in
    /*) ;;
    *) SELF="$(pwd)/$SELF" ;;
esac

log() {
    printf '%s %s\n' "$(date '+%Y-%m-%d %H:%M:%S' 2>/dev/null)" "$*" >> "$STATE_DIR/agent.log" 2>/dev/null
    # keep the log bounded
    sz=$(wc -c < "$STATE_DIR/agent.log" 2>/dev/null || echo 0)
    if [ "$sz" -gt 65536 ] 2>/dev/null; then
        tail -n 100 "$STATE_DIR/agent.log" > "$STATE_DIR/agent.log.tmp" 2>/dev/null \
            && mv "$STATE_DIR/agent.log.tmp" "$STATE_DIR/agent.log" 2>/dev/null
    fi
}

# Early-crash guard: any non-zero exit is recorded with its code
# (and line number where the shell provides one).
LOCK=""
on_exit() {
    rc=$?
    [ -n "$LOCK" ] && rm -rf "$LOCK"
    if [ "$rc" -ne 0 ]; then
        log "exit rc=$rc line=${LINENO:-unknown} verbose=$VERBOSE"
        say "✗ 运行失败（退出码 $rc），详情见 $STATE_DIR/agent.log"
    fi
    exit "$rc"
}
trap on_exit EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

NOW=$(date +%s)
OS_NAME=$(uname -s 2>/dev/null || echo Linux)
case "$OS_NAME" in
    FreeBSD) OS_LC="freebsd" ;;
    *) OS_NAME="Linux"; OS_LC="linux" ;;
esac

# --- auto-update rollback guard -------------------------------------
# update_pending holds the swap epoch. last_ok is written after every
# successful report; update_alive at the start of every run. If a
# swapped-in script never even starts (no alive mark) and nothing has
# reported since the swap, restore the .bak and run it instead.
if [ -f "$STATE_DIR/update_pending" ]; then
    pend=$(cat "$STATE_DIR/update_pending" 2>/dev/null || echo 0)
    last_ok=$(cat "$STATE_DIR/last_ok" 2>/dev/null || echo 0)
    alive=$(cat "$STATE_DIR/update_alive" 2>/dev/null || echo 0)
    case "$pend" in *[!0-9]*|"") pend=0 ;; esac
    case "$last_ok" in *[!0-9]*|"") last_ok=0 ;; esac
    case "$alive" in *[!0-9]*|"") alive=0 ;; esac
    if [ "$last_ok" -gt "$pend" ]; then
        rm -f "$STATE_DIR/update_pending" "$STATE_DIR/update_alive"
    elif [ $((NOW - pend)) -gt 180 ] && [ "$alive" -le "$pend" ] && [ -f "$SELF.bak" ]; then
        log "update $ARGUS_AGENT_SH_VERSION never ran; rolling back"
        cp "$SELF.bak" "$SELF.rollback" 2>/dev/null && chmod +x "$SELF.rollback" 2>/dev/null \
            && mv "$SELF.rollback" "$SELF" 2>/dev/null
        rm -f "$STATE_DIR/update_pending" "$STATE_DIR/update_alive"
        exec sh "$SELF"
    fi
fi
echo "$NOW" > "$STATE_DIR/update_alive" 2>/dev/null

# --- lock (the two cron entries must never overlap) ------------------
LOCK="$STATE_DIR/lock"
if ! mkdir "$LOCK" 2>/dev/null; then
    lock_ts=$(cat "$LOCK/ts" 2>/dev/null || echo 0)
    case "$lock_ts" in *[!0-9]*|"") lock_ts=0 ;; esac
    if [ $((NOW - lock_ts)) -gt 120 ]; then
        rm -rf "$LOCK"
        mkdir "$LOCK" 2>/dev/null || exit 0
    else
        say "提示: 上一轮还在运行（锁未释放），本轮跳过"
        exit 0
    fi
fi
echo "$NOW" > "$LOCK/ts"

# --- HTTP helpers (curl first, wget fallback) ------------------------
# HTTP_CODE / HTTP_RC / HTTP_ERR describe the last request so --check
# and agent.log can say WHY it failed, not just that it failed.
HTTP_CODE=0; HTTP_RC=0; HTTP_ERR=""; LAST_FAIL=""
http_tool() {
    if command -v curl >/dev/null 2>&1; then echo curl
    elif command -v wget >/dev/null 2>&1; then echo wget
    else echo none; fi
}
http_run() { # $1=method $2=url $3=body-file-or-empty $4=out-file
    errf="$STATE_DIR/.http.err.$$"
    HTTP_CODE=0; HTTP_RC=0; HTTP_ERR=""
    if command -v curl >/dev/null 2>&1; then
        if [ "$1" = POST ]; then
            HTTP_CODE=$(curl -sS -m 20 -o "$4" -w '%{http_code}' -X POST \
                -H "Content-Type: application/json" \
                -H "X-Agent-Token: $TOKEN" \
                --data-binary "@$3" "$2" 2>"$errf")
        else
            HTTP_CODE=$(curl -sS -m 20 -o "$4" -w '%{http_code}' "$2" 2>"$errf")
        fi
        HTTP_RC=$?
    elif command -v wget >/dev/null 2>&1; then
        if [ "$1" = POST ]; then
            wget -q -T 20 -O "$4" \
                --header="Content-Type: application/json" \
                --header="X-Agent-Token: $TOKEN" \
                --post-file="$3" "$2" 2>"$errf"
        else
            wget -q -T 20 -O "$4" "$2" 2>"$errf"
        fi
        HTTP_RC=$?
        # BusyBox wget exposes no status code; classify by exit code.
        HTTP_CODE=0
    else
        HTTP_RC=127; HTTP_ERR="no curl or wget"
    fi
    [ -f "$errf" ] && HTTP_ERR=$(head -n 3 "$errf" 2>/dev/null)
    rm -f "$errf"
    case "$HTTP_CODE" in ''|*[!0-9]*) HTTP_CODE=0 ;; esac
    if [ "$HTTP_RC" -eq 0 ] && { [ "$HTTP_CODE" -eq 0 ] || { [ "$HTTP_CODE" -ge 200 ] && [ "$HTTP_CODE" -lt 300 ]; }; }; then
        return 0
    fi
    LAST_FAIL=$(classify_http)
    return 1
}
http_post() { http_run POST "$1" "$2" "$3"; }
http_get() { http_run GET "$1" "" "$2"; }

# Human-readable reason for the last HTTP failure + next step.
classify_http() {
    case "$HTTP_CODE" in
        401) echo "HTTP 401 令牌被拒：一次性码已用过/已失效或长期令牌被吊销，请在中心页面重新生成安装命令再装一次"; return ;;
        403) echo "HTTP 403 被中心拒绝：检查 agent_id 是否属于该中心、机器是否已被删除"; return ;;
        404) echo "HTTP 404 中心无此机器/路径：agent_id 不存在或中心地址不对（当前 $CENTRE）"; return ;;
        5*)  echo "HTTP $HTTP_CODE 中心服务端错误：稍后重试，持续出现查中心日志"; return ;;
        4*)  echo "HTTP $HTTP_CODE 请求被拒：检查配置与中心地址（当前 $CENTRE）"; return ;;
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
        6)  echo "DNS 解析失败（curl 6）：检查本机 DNS 与中心域名拼写"; return ;;
        7)  echo "连接失败（curl 7）：中心未启动、端口不通或防火墙拦截"; return ;;
        28) echo "连接超时（curl 28）：检查网络/防火墙/代理"; return ;;
        35|51|58|59|60|77|83) echo "TLS/证书校验失败（curl $HTTP_RC）：本机 CA 包太旧或系统时间不对，先校时/更新 ca-certificates，不要关校验"; return ;;
        5)  echo "TLS/证书校验失败（wget 5）：本机 CA 包太旧或系统时间不对，先校时/更新 ca-certificates，不要关校验"; return ;;
        4)  echo "网络失败（wget 4）：DNS/连接/超时，检查网络与中心地址"; return ;;
        8)  echo "中心拒绝请求（wget 8，无状态码）：多为 401 令牌失效或 404 机器不存在，请在中心页面重新生成安装命令"; return ;;
        127) echo "缺依赖：没有 curl 也没有 wget，请先安装其一"; return ;;
    esac
    echo "请求失败 rc=$HTTP_RC http=$HTTP_CODE ${HTTP_ERR}"
}

json_str() { # $1=file $2=key -> value or empty
    sed -n "s/.*\"$2\"[ ]*:[ ]*\"\([^\"]*\)\".*/\1/p" "$1" 2>/dev/null | head -n 1
}

sha256_of() { # $1=file
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" 2>/dev/null | awk '{print $1}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$1" 2>/dev/null | awk '{print $NF}'
    fi
}

# version_gt A B: true if A > B (dotted numeric)
version_gt() {
    awk -v a="$1" -v b="$2" 'BEGIN {
        na = split(a, x, "."); nb = split(b, y, ".");
        n = na > nb ? na : nb;
        for (i = 1; i <= n; i++) {
            xi = (i <= na ? x[i] + 0 : 0); yi = (i <= nb ? y[i] + 0 : 0);
            if (xi > yi) exit 0;
            if (xi < yi) exit 1;
        }
        exit 1;
    }'
}

UPDATE_TRIED=0
maybe_update() { # $1=response-file
    [ "$UPDATE_TRIED" -eq 0 ] || return 0
    UPDATE_TRIED=1
    new_ver=$(json_str "$1" sh_agent_version)
    new_sha=$(json_str "$1" sh_agent_sha256)
    [ -n "$new_ver" ] && [ -n "$new_sha" ] || return 0
    version_gt "$new_ver" "$ARGUS_AGENT_SH_VERSION" || return 0
    self_dir=$(dirname "$SELF")
    [ -w "$self_dir" ] || { log "update $new_ver skipped: $self_dir not writable"; return 0; }
    tmp="$self_dir/.argus-agent.sh.new.$$"
    if ! http_get "$CENTRE/agent.sh" "$tmp"; then
        rm -f "$tmp"; log "update $new_ver download failed"; return 0
    fi
    got_sha=$(sha256_of "$tmp")
    if [ "$got_sha" != "$new_sha" ]; then
        rm -f "$tmp"; log "update $new_ver sha256 mismatch"; return 0
    fi
    if ! sh -n "$tmp" 2>/dev/null; then
        rm -f "$tmp"; log "update $new_ver syntax check failed"; return 0
    fi
    if [ "$(sh "$tmp" --version 2>/dev/null)" != "argus-agent-sh $new_ver" ]; then
        rm -f "$tmp"; log "update $new_ver version self-check failed"; return 0
    fi
    chmod +x "$tmp" 2>/dev/null
    cp "$SELF" "$SELF.bak" 2>/dev/null
    if mv "$tmp" "$SELF" 2>/dev/null; then
        date +%s > "$STATE_DIR/update_pending"
        rm -f "$STATE_DIR/update_alive"
        log "updated $ARGUS_AGENT_SH_VERSION -> $new_ver (takes effect next run)"
    else
        rm -f "$tmp"; log "update $new_ver swap failed"
    fi
}

save_token() { # $1=new persistent token
    tmp="$CONFIG.tmp.$$"
    awk -v t="$1" 'BEGIN { FS = OFS = "=" }
        $1 == "token" { print "token=" t; done = 1; next }
        { print }
        END { if (!done) print "token=" t }' "$CONFIG" > "$tmp" 2>/dev/null \
        && chmod 600 "$tmp" && mv "$tmp" "$CONFIG" && TOKEN="$1"
}

self_delete() {
    # Centre said action=delete: confirm, drop cron entries, remove self.
    empty="$STATE_DIR/.empty.$$"; : > "$empty"
    http_post "$CENTRE/api/hosts/$AGENT_ID/cleanup-confirm" "$empty" "$STATE_DIR/.resp.$$" >/dev/null 2>&1
    rm -f "$empty" "$STATE_DIR/.resp.$$"
    if command -v crontab >/dev/null 2>&1; then
        crontab -l 2>/dev/null | grep -v '# argus-agent' | crontab - 2>/dev/null
    fi
    log "self-delete on centre request"
    rm -rf "$SPOOL_DIR" "$STATE_DIR"
    rm -f "$CONFIG" "$SELF.bak"
    rm -f "$SELF"
    exit 0
}

# send_payload $1=file: 0 on HTTP success; processes the response
# (bootstrap token exchange, delete action, auto-update).
send_payload() {
    resp="$STATE_DIR/.resp.$$"
    if http_post "$CENTRE/api/hosts/$AGENT_ID/report" "$1" "$resp"; then
        say "✓ 上报成功（HTTP $HTTP_CODE）"
        date +%s > "$STATE_DIR/last_ok"
        issued=$(json_str "$resp" agent_token)
        if [ -n "$issued" ] && [ "$issued" != "$TOKEN" ]; then
            save_token "$issued"
            say "✓ 一次性码已兑换为长期令牌并写回配置"
        fi
        action=$(json_str "$resp" action)
        if [ "$action" = "delete" ]; then
            rm -f "$resp"
            self_delete
        fi
        maybe_update "$resp"
        rm -f "$resp"
        return 0
    fi
    say "✗ 上报失败: $LAST_FAIL"
    log "report failed: $LAST_FAIL"
    rm -f "$resp"
    return 1
}

# --- --check preflight: dependencies + centre connectivity ----------
if [ "$VERBOSE" -eq 1 ]; then
    tool=$(http_tool)
    if [ "$tool" = none ]; then
        say "✗ 依赖缺失: 没有 curl 也没有 wget，请先安装其一"
    else
        say "✓ HTTP 工具: $tool"
    fi
    if command -v sha256sum >/dev/null 2>&1 || command -v openssl >/dev/null 2>&1; then
        say "✓ 校验工具: sha256sum/openssl 可用（自动更新校验）"
    else
        say "⚠ 缺 sha256sum 与 openssl：自动更新将无法校验（上报不受影响）"
    fi
    command -v awk >/dev/null 2>&1 && say "✓ awk 可用" || say "✗ 缺 awk：采集无法工作，请安装 awk/busybox"
    command -v df >/dev/null 2>&1 && say "✓ df 可用" || say "⚠ 缺 df：磁盘使用率将为空"
    if http_get "$CENTRE/health" "$STATE_DIR/.health.$$"; then
        say "✓ 中心连通（DNS/TCP/TLS 正常，HTTP $HTTP_CODE）: $CENTRE"
    else
        say "✗ 中心连通失败: $LAST_FAIL"
    fi
    rm -f "$STATE_DIR/.health.$$"
fi

# --- flush spooled payloads first (oldest first, bounded) ------------
spool_count=0
for f in "$SPOOL_DIR"/*.json; do
    [ -e "$f" ] || break
    spool_count=$((spool_count + 1))
done
flushed=0
for f in "$SPOOL_DIR"/*.json; do
    [ -e "$f" ] || break
    [ "$flushed" -lt 3 ] || break
    if send_payload "$f"; then
        rm -f "$f"
        spool_count=$((spool_count - 1))
        flushed=$((flushed + 1))
    else
        break
    fi
done

# --- collect ----------------------------------------------------------
PREV="$STATE_DIR/counters"
[ -f "$PREV" ] || : > "$PREV"

# One awk pass over /proc (Linux) or sysctl/netstat (FreeBSD).
# Output: key=value lines, numbers or "null", plus the raw counters
# to persist for the next run. Same keys, same counter file, both OSes.
if [ "$OS_NAME" = "FreeBSD" ]; then
    fb_cp=$(sysctl -n kern.cp_time 2>/dev/null)
    fb_load=$(sysctl -n vm.loadavg 2>/dev/null)
    fb_physmem=$(sysctl -n hw.physmem 2>/dev/null)
    fb_pagesize=$(sysctl -n hw.pagesize 2>/dev/null)
    fb_pg_total=$(sysctl -n vm.stats.vm.v_page_count 2>/dev/null)
    fb_pg_free=$(sysctl -n vm.stats.vm.v_free_count 2>/dev/null)
    fb_pg_inact=$(sysctl -n vm.stats.vm.v_inactive_count 2>/dev/null)
    fb_pg_cache=$(sysctl -n vm.stats.vm.v_cache_count 2>/dev/null)
    fb_boot=$(sysctl -n kern.boottime 2>/dev/null | sed -n 's/.*{ sec = \([0-9]*\).*/\1/p')
    fb_swap=$(swapinfo -k 2>/dev/null | awk 'NR>1 && $2 ~ /^[0-9]+$/ { t+=$2; u+=$3 } END { print t+0, u+0 }')
    fb_iface=$(route -n get default 2>/dev/null | awk '/interface:/ { print $2; exit }')
    fb_net=$(netstat -ibn 2>/dev/null | awk -v want="$fb_iface" '
        $3 ~ /^<Link/ {
            if (want != "" && $1 == want) { print $8, $11, $1; found=1; exit }
            if ($1 !~ /^lo/) { rx+=$8; tx+=$11; have=1 }
        }
        END { if (!found && have) print rx, tx, "sum-non-lo" }')
    COLLECTED=$(awk -v now="$NOW" -v prevfile="$PREV" \
        -v cp="$fb_cp" -v load="$fb_load" -v physmem="$fb_physmem" \
        -v pagesize="$fb_pagesize" -v pg_total="$fb_pg_total" \
        -v pg_free="$fb_pg_free" -v pg_inact="$fb_pg_inact" -v pg_cache="$fb_pg_cache" \
        -v boot="$fb_boot" -v swap="$fb_swap" -v net="$fb_net" '
    function rate(cur, old, dt, scale) {
        if (cur == "" || old == "" || dt <= 0 || dt > 3600 || cur < old) return "null";
        return sprintf("%.3f", (cur - old) * scale / dt);
    }
    BEGIN {
        while ((getline line < prevfile) > 0) { split(line, kv, "="); prev[kv[1]] = kv[2]; }
        close(prevfile);
        dt = (prev["epoch"] == "" ? 0 : now - prev["epoch"]);
        # kern.cp_time: user nice system interrupt idle (all CPUs summed)
        n = split(cp, c, /[ \t]+/);
        cpu_user = c[1] + c[2]; cpu_sys = c[3] + c[4]; cpu_idle = c[5];
        cpu_total = cpu_user + cpu_sys + cpu_idle;
        cpu_pct = "null"; user_pct = "null"; sys_pct = "null";
        if (n >= 5 && prev["cpu_total"] != "" && dt > 0 && dt <= 3600) {
            dtotal = cpu_total - prev["cpu_total"];
            if (dtotal > 0 && cpu_user >= prev["cpu_user"] && cpu_sys >= prev["cpu_sys"] \
                && cpu_idle >= prev["cpu_idle"]) {
                cpu_pct = sprintf("%.2f", 100 * (1 - (cpu_idle - prev["cpu_idle"]) / dtotal));
                user_pct = sprintf("%.2f", 100 * (cpu_user - prev["cpu_user"]) / dtotal);
                sys_pct = sprintf("%.2f", 100 * (cpu_sys - prev["cpu_sys"]) / dtotal);
            }
        }
        # memory: total from page count (fallback physmem);
        # available = free + inactive + cache pages
        mem_total = (pg_total > 0 && pagesize > 0) ? pg_total * pagesize : physmem + 0;
        mem_avail = (pg_free + pg_inact + pg_cache) * pagesize;
        mem_pct = "null"; mem_used_gb = "null"; mem_total_gb = "null";
        if (mem_total > 0) {
            used = mem_total - mem_avail; if (used < 0) used = 0;
            mem_pct = sprintf("%.2f", 100 * used / mem_total);
            mem_used_gb = sprintf("%.3f", used / 1e9);
            mem_total_gb = sprintf("%.3f", mem_total / 1e9);
        }
        split(swap, sw, /[ \t]+/);
        swap_pct = "null"; swap_total_gb = "null";
        if (sw[1] > 0) {
            swap_pct = sprintf("%.2f", 100 * sw[2] / sw[1]);
            swap_total_gb = sprintf("%.3f", sw[1] * 1024 / 1e9);
        } else if (swap != "") { swap_pct = "0"; swap_total_gb = "0"; }
        gsub(/[{}]/, "", load); sub(/^[ \t]+/, "", load); split(load, l, /[ \t]+/);
        load1 = (l[1] == "" ? "null" : l[1]); load5 = (l[2] == "" ? "null" : l[2]);
        load15 = (l[3] == "" ? "null" : l[3]);
        uptime = (boot > 0 && now > boot) ? now - boot : "null";
        split(net, nt, /[ \t]+/);
        iface = nt[3]; net_rx = nt[1]; net_tx = nt[2];
        if (prev["iface"] != "" && prev["iface"] != iface) {
            net_rx_mbps = "null"; net_tx_mbps = "null";
        } else {
            net_rx_mbps = rate(net_rx, prev["net_rx"], dt, 8 / 1e6);
            net_tx_mbps = rate(net_tx, prev["net_tx"], dt, 8 / 1e6);
        }
        printf "cpu_pct=%s\ncpu_user_pct=%s\ncpu_system_pct=%s\n", cpu_pct, user_pct, sys_pct;
        printf "steal_pct=null\niowait_pct=null\n";
        printf "mem_pct=%s\nmem_used_gb=%s\nmem_total_gb=%s\n", mem_pct, mem_used_gb, mem_total_gb;
        printf "swap_pct=%s\nswap_total_gb=%s\n", swap_pct, swap_total_gb;
        printf "load1=%s\nload5=%s\nload15=%s\nuptime_sec=%s\n", load1, load5, load15, uptime;
        printf "net_rx_mbps=%s\nnet_tx_mbps=%s\n", net_rx_mbps, net_tx_mbps;
        printf "disk_read_mbps=null\ndisk_write_mbps=null\n";
        printf "iface=%s\n", iface;
        printf "epoch=%d\ncpu_total=%s\ncpu_user=%s\ncpu_sys=%s\ncpu_idle=%s\n", \
            now, cpu_total, cpu_user, cpu_sys, cpu_idle;
        printf "cpu_iowait=0\ncpu_steal=0\nnet_rx=%s\nnet_tx=%s\n", net_rx, net_tx;
        printf "disk_r=\ndisk_w=\n";
    }
    ')
else
COLLECTED=$(awk -v now="$NOW" -v prevfile="$PREV" '
    function rate(cur, old, dt, scale) {
        if (old == "" || dt <= 0 || dt > 3600 || cur < old) return "null";
        return sprintf("%.3f", (cur - old) * scale / dt);
    }
    BEGIN {
        while ((getline line < prevfile) > 0) {
            split(line, kv, "=");
            prev[kv[1]] = kv[2];
        }
        close(prevfile);
        dt = (prev["epoch"] == "" ? 0 : now - prev["epoch"]);

        # default-route interface (lowest metric)
        iface = ""; best_metric = -1;
        while ((getline line < "/proc/net/route") > 0) {
            split(line, f, /[ \t]+/);
            if (f[2] == "00000000" && (best_metric < 0 || f[7] + 0 < best_metric)) {
                best_metric = f[7] + 0; iface = f[1];
            }
        }
        close("/proc/net/route");

        # CPU times
        while ((getline line < "/proc/stat") > 0) {
            if (line ~ /^cpu /) {
                split(line, c, /[ \t]+/);
                # c[1]="cpu" user nice system idle iowait irq softirq steal
                cpu_user = c[2] + c[3]; cpu_sys = c[4] + c[7] + c[8];
                cpu_idle = c[5]; cpu_iowait = c[6]; cpu_steal = c[9];
                cpu_total = c[2] + c[3] + c[4] + c[5] + c[6] + c[7] + c[8] + c[9];
                break;
            }
        }
        close("/proc/stat");

        # memory
        while ((getline line < "/proc/meminfo") > 0) {
            split(line, m, /[ \t:]+/);
            if (m[1] == "MemTotal") mem_total_kb = m[2];
            else if (m[1] == "MemAvailable") mem_avail_kb = m[2];
            else if (m[1] == "MemFree") mem_free_kb = m[2];
            else if (m[1] == "Buffers") buffers_kb = m[2];
            else if (m[1] == "Cached") cached_kb = m[2];
            else if (m[1] == "SwapTotal") swap_total_kb = m[2];
            else if (m[1] == "SwapFree") swap_free_kb = m[2];
        }
        close("/proc/meminfo");
        if (mem_avail_kb == "") mem_avail_kb = mem_free_kb + buffers_kb + cached_kb;

        getline line < "/proc/loadavg"; split(line, l, /[ \t]+/);
        load1 = l[1]; load5 = l[2]; load15 = l[3];
        close("/proc/loadavg");

        getline line < "/proc/uptime"; split(line, u, /[ \t]+/);
        uptime = int(u[1]);
        close("/proc/uptime");

        # network counters for the chosen interface (fallback: sum non-lo)
        net_rx = ""; net_tx = ""; sum_rx = 0; sum_tx = 0; have_sum = 0;
        while ((getline line < "/proc/net/dev") > 0) {
            sub(/^[ \t]+/, "", line);
            split(line, n, /[: \t]+/);
            if (n[1] == "Inter" || n[1] == "face" || n[2] == "") continue;
            # n: iface rx_bytes rx_packets ... tx_bytes is field 10
            if (iface != "" && n[1] == iface) { net_rx = n[2]; net_tx = n[10]; }
            if (n[1] != "lo") { sum_rx += n[2]; sum_tx += n[10]; have_sum = 1; }
        }
        close("/proc/net/dev");
        if (net_rx == "" && have_sum) { net_rx = sum_rx; net_tx = sum_tx; iface = "sum-non-lo"; }

        # disk I/O: whole disks only, sectors are 512 bytes
        disk_r = 0; disk_w = 0; have_disk = 0;
        while ((getline line < "/proc/diskstats") > 0) {
            sub(/^[ \t]+/, "", line);
            split(line, d, /[ \t]+/);
            name = d[3];
            if (name ~ /^(sd[a-z]+|vd[a-z]+|xvd[a-z]+|hd[a-z]+|nvme[0-9]+n[0-9]+|mmcblk[0-9]+)$/) {
                disk_r += d[6] * 512; disk_w += d[10] * 512; have_disk = 1;
            }
        }
        close("/proc/diskstats");

        # CPU percentages from deltas
        cpu_pct = "null"; user_pct = "null"; sys_pct = "null";
        steal_pct = "null"; iowait_pct = "null";
        if (prev["cpu_total"] != "" && dt > 0 && dt <= 3600) {
            dtotal = cpu_total - prev["cpu_total"];
            if (dtotal > 0 && cpu_user >= prev["cpu_user"] && cpu_sys >= prev["cpu_sys"] \
                && cpu_idle >= prev["cpu_idle"]) {
                cpu_pct = sprintf("%.2f", 100 * (1 - (cpu_idle - prev["cpu_idle"]) / dtotal));
                user_pct = sprintf("%.2f", 100 * (cpu_user - prev["cpu_user"]) / dtotal);
                sys_pct = sprintf("%.2f", 100 * (cpu_sys - prev["cpu_sys"]) / dtotal);
                iowait_pct = sprintf("%.2f", 100 * (cpu_iowait - prev["cpu_iowait"]) / dtotal);
                steal_pct = sprintf("%.2f", 100 * (cpu_steal - prev["cpu_steal"]) / dtotal);
            }
        }

        mem_pct = "null"; mem_used_gb = "null"; mem_total_gb = "null";
        if (mem_total_kb > 0) {
            mem_pct = sprintf("%.2f", 100 * (mem_total_kb - mem_avail_kb) / mem_total_kb);
            mem_used_gb = sprintf("%.3f", (mem_total_kb - mem_avail_kb) * 1024 / 1e9);
            mem_total_gb = sprintf("%.3f", mem_total_kb * 1024 / 1e9);
        }
        swap_pct = "null"; swap_total_gb = "null";
        if (swap_total_kb > 0) {
            swap_pct = sprintf("%.2f", 100 * (swap_total_kb - swap_free_kb) / swap_total_kb);
            swap_total_gb = sprintf("%.3f", swap_total_kb * 1024 / 1e9);
        } else if (swap_total_kb == 0) {
            swap_pct = "0"; swap_total_gb = "0";
        }

        # Mbps: bytes * 8 / dt / 1e6
        if (prev["iface"] != "" && prev["iface"] != iface) {
            net_rx_mbps = "null"; net_tx_mbps = "null";
        } else {
            net_rx_mbps = rate(net_rx, prev["net_rx"], dt, 8 / 1e6);
            net_tx_mbps = rate(net_tx, prev["net_tx"], dt, 8 / 1e6);
        }
        disk_r_mbps = have_disk ? rate(disk_r, prev["disk_r"], dt, 8 / 1e6) : "null";
        disk_w_mbps = have_disk ? rate(disk_w, prev["disk_w"], dt, 8 / 1e6) : "null";

        printf "cpu_pct=%s\ncpu_user_pct=%s\ncpu_system_pct=%s\n", cpu_pct, user_pct, sys_pct;
        printf "steal_pct=%s\niowait_pct=%s\n", steal_pct, iowait_pct;
        printf "mem_pct=%s\nmem_used_gb=%s\nmem_total_gb=%s\n", mem_pct, mem_used_gb, mem_total_gb;
        printf "swap_pct=%s\nswap_total_gb=%s\n", swap_pct, swap_total_gb;
        printf "load1=%s\nload5=%s\nload15=%s\nuptime_sec=%d\n", load1, load5, load15, uptime;
        printf "net_rx_mbps=%s\nnet_tx_mbps=%s\n", net_rx_mbps, net_tx_mbps;
        printf "disk_read_mbps=%s\ndisk_write_mbps=%s\n", disk_r_mbps, disk_w_mbps;
        printf "iface=%s\n", iface;
        # counters to persist
        printf "epoch=%d\ncpu_total=%s\ncpu_user=%s\ncpu_sys=%s\ncpu_idle=%s\n", \
            now, cpu_total, cpu_user, cpu_sys, cpu_idle;
        printf "cpu_iowait=%s\ncpu_steal=%s\nnet_rx=%s\nnet_tx=%s\n", \
            cpu_iowait, cpu_steal, net_rx, net_tx;
        printf "disk_r=%s\ndisk_w=%s\n", disk_r, disk_w;
    }
')
fi

cpu_pct=null; cpu_user_pct=null; cpu_system_pct=null; steal_pct=null; iowait_pct=null
mem_pct=null; mem_used_gb=null; mem_total_gb=0; swap_pct=null; swap_total_gb=0
load1=null; load5=null; load15=null; uptime_sec=null
net_rx_mbps=null; net_tx_mbps=null; disk_read_mbps=null; disk_write_mbps=null
: > "$PREV.tmp"
printf '%s\n' "$COLLECTED" | while IFS='=' read -r k v; do
    case "$k" in
        epoch|cpu_total|cpu_user|cpu_sys|cpu_idle|cpu_iowait|cpu_steal|net_rx|net_tx|disk_r|disk_w|iface)
            printf '%s=%s\n' "$k" "$v" >> "$PREV.tmp" ;;
    esac
done
mv "$PREV.tmp" "$PREV"
# shellcheck disable=SC2034
eval "$(printf '%s\n' "$COLLECTED" | grep -E '^(cpu_pct|cpu_user_pct|cpu_system_pct|steal_pct|iowait_pct|mem_pct|mem_used_gb|mem_total_gb|swap_pct|swap_total_gb|load1|load5|load15|uptime_sec|net_rx_mbps|net_tx_mbps|disk_read_mbps|disk_write_mbps)=')"
# Cumulative interface bytes (traffic column); raw counters already
# collected for rate diffing, just also report them as-is.
net_rx_bytes=$(printf '%s\n' "$COLLECTED" | sed -n 's/^net_rx=//p' | head -n 1)
net_tx_bytes=$(printf '%s\n' "$COLLECTED" | sed -n 's/^net_tx=//p' | head -n 1)
case "$net_rx_bytes" in ''|*[!0-9]*) net_rx_bytes=null ;; esac
case "$net_tx_bytes" in ''|*[!0-9]*) net_tx_bytes=null ;; esac

# --- disks (usage per mount) ------------------------------------------
# df -P -k: filesystem 1024-blocks used available capacity mount.
# Exclude pseudo filesystems, snap mounts, read-only/squashfs mounts
# and small mounts (<2GiB, root exempt); dedupe by device (bind
# mounts), keep the shortest mount path per device. One generic
# rule, every Linux.
# df result is cached disk_interval_sec (default 600) in state_dir:
# usage changes slowly and df can wake spun-down disks, so it is
# refreshed at most once per interval and reused between runs.
DISKS_JSON=""
if [ "$DISK_INTERVAL" -gt 0 ] && [ -f "$STATE_DIR/disks.cache" ] && [ -f "$STATE_DIR/disks.ts" ]; then
    disk_ts=$(cat "$STATE_DIR/disks.ts" 2>/dev/null || echo 0)
    case "$disk_ts" in *[!0-9]*|"") disk_ts=0 ;; esac
    if [ $((NOW - disk_ts)) -lt "$DISK_INTERVAL" ]; then
        DISKS_JSON=$(cat "$STATE_DIR/disks.cache" 2>/dev/null)
    fi
fi
if [ -z "$DISKS_JSON" ]; then
if [ "$OS_NAME" = "FreeBSD" ]; then
# Shared hosts: the full mount list is the host pool, not this
# account. Report only the mount holding $HOME (quota lives there).
DISKS_JSON=$(df -P -k "${HOME:-/}" 2>/dev/null | tail -n +2 | awk '
    NR == 1 {
        total_kb = $2; used_kb = $3; avail_kb = $4; mount = $6;
        for (i = 7; i <= NF; i++) mount = mount " " $i;
        if (total_kb + 0 <= 0) { print "[]"; exit }
        pct = (used_kb + avail_kb > 0) ? 100 * used_kb / (used_kb + avail_kb) : 0;
        gsub(/\\/, "\\\\", mount); gsub(/"/, "\\\"", mount);
        printf "[{\"mount\":\"%s\",\"pct\":%.2f,\"used_gb\":%.3f,\"total_gb\":%.3f}]", \
            mount, pct, used_kb * 1024 / 1e9, total_kb * 1024 / 1e9;
    }
    END { if (NR == 0) print "[]" }
')
else
DISKS_JSON=$(df -P -k 2>/dev/null | tail -n +2 | while read -r dev total used avail cap mount; do
    [ -d "$mount" ] && printf '%s %s %s %s %s %s\n' "$dev" "$total" "$used" "$avail" "$cap" "$mount"
done | awk '
    BEGIN {
        # Read-only / squashfs mounts (e.g. OpenWrt /rom) are not
        # writable disks; root is exempt so a ro-root system still
        # reports its only disk.
        while ((getline line < "/proc/mounts") > 0) {
            split(line, f, " ");
            if (f[3] == "squashfs" || f[4] ~ /(^|,)ro(,|$)/) ro[f[2]] = 1;
        }
        close("/proc/mounts");
    }
    {
        dev = $1; total_kb = $2; used_kb = $3; avail_kb = $4;
        mount = $6;
        for (i = 7; i <= NF; i++) mount = mount " " $i;
        if (mount ~ /^\/(proc|sys|dev|run|snap)(\/|$)/) next;
        if (mount in ro && mount != "/") next;
        if (dev ~ /^(tmpfs|devtmpfs|proc|sysfs|cgroup|overlay|shm|none|udev|rootfs)$/) next;
        if (total_kb + 0 <= 0) next;
        if (total_kb + 0 < 2097152 && mount != "/") next;
        if (dev in seen && length(seen[dev]) <= length(mount)) next;
        seen[dev] = mount;
        pct[dev] = (used_kb + avail_kb > 0) ? 100 * used_kb / (used_kb + avail_kb) : 0;
        used[dev] = used_kb * 1024 / 1e9;
        total[dev] = total_kb * 1024 / 1e9;
    }
    END {
        out = ""; n = 0;
        for (dev in seen) {
            m = seen[dev];
            gsub(/\\/, "\\\\", m); gsub(/"/, "\\\"", m);
            out = out sprintf("%s{\"mount\":\"%s\",\"pct\":%.2f,\"used_gb\":%.3f,\"total_gb\":%.3f}",
                              (n ? "," : ""), m, pct[dev], used[dev], total[dev]);
            n++;
        }
        printf "[%s]", out;
    }
')
fi
[ -n "$DISKS_JSON" ] || DISKS_JSON="[]"
if [ "$DISK_INTERVAL" -gt 0 ]; then
    printf '%s' "$DISKS_JSON" > "$STATE_DIR/disks.cache" 2>/dev/null
    echo "$NOW" > "$STATE_DIR/disks.ts" 2>/dev/null
fi
fi

# --- host info ---------------------------------------------------------
HOSTNAME=$(hostname 2>/dev/null || cat /proc/sys/kernel/hostname 2>/dev/null || echo "")
if [ "$OS_NAME" = "FreeBSD" ]; then
CPU_MODEL=$(sysctl -n hw.model 2>/dev/null)
CPU_CORES=$(sysctl -n hw.ncpu 2>/dev/null); CPU_THREADS="$CPU_CORES"
CPU_MHZ=$(sysctl -n dev.cpu.0.freq 2>/dev/null)
if [ -z "$CPU_MHZ" ]; then
    tsc=$(sysctl -n machdep.tsc_freq 2>/dev/null)
    case "$tsc" in ''|*[!0-9]*) CPU_MHZ=0 ;; *) CPU_MHZ=$((tsc / 1000000)) ;; esac
fi
OS_ID="freebsd"; OS_VER=$(uname -r 2>/dev/null | cut -d- -f1); OS_DISTRO="FreeBSD $OS_VER"
else
CPU_MODEL=$(awk -F': ' '/^model name/ { print $2; exit }' /proc/cpuinfo 2>/dev/null)
[ -n "$CPU_MODEL" ] || CPU_MODEL=$(awk -F': ' '/^(Model|Hardware)/ { print $2; exit }' /proc/cpuinfo 2>/dev/null)
CPU_THREADS=$(grep -c '^processor' /proc/cpuinfo 2>/dev/null || echo 0)
CPU_CORES=$(awk '/^core id/ { print $NF }' /proc/cpuinfo 2>/dev/null | sort -u | wc -l)
CPU_CORES=$(printf '%s' "$CPU_CORES" | tr -d ' ')
[ "$CPU_CORES" -gt 0 ] 2>/dev/null || CPU_CORES="$CPU_THREADS"
# Hotplug CPUs (TV boxes) vanish from cpuinfo when offline, making
# the core count flap 2/3/4. /sys/.../cpu/possible lists every CPU
# the kernel can bring online ("0-3") — stable physical count.
# Generic rule, every Linux; cpuinfo stays the fallback.
POSSIBLE=$(awk -F, '{ n=0; for (i=1;i<=NF;i++) { if ($i ~ /-/) { split($i,a,"-"); n+=a[2]-a[1]+1 } else if ($i != "") n++ } print n }' \
    /sys/devices/system/cpu/possible 2>/dev/null)
case "$POSSIBLE" in ''|*[!0-9]*) POSSIBLE=0 ;; esac
if [ "$POSSIBLE" -gt 0 ]; then
    CPU_CORES="$POSSIBLE"
    [ "$CPU_THREADS" -ge "$POSSIBLE" ] 2>/dev/null || CPU_THREADS="$POSSIBLE"
fi
CPU_MHZ=$(awk -F': ' '/^cpu MHz/ { printf "%.0f", $2; exit }' /proc/cpuinfo 2>/dev/null)
if [ -z "$CPU_MHZ" ] && [ -f /sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq ]; then
    khz=$(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq 2>/dev/null || echo 0)
    CPU_MHZ=$((khz / 1000))
fi
[ -n "$CPU_MHZ" ] || CPU_MHZ=0
OS_ID=""; OS_VER=""; OS_DISTRO=""
if [ -f /etc/os-release ]; then
    OS_ID=$(sed -n 's/^ID=//p' /etc/os-release | head -n 1 | tr -d '"')
    OS_VER=$(sed -n 's/^VERSION_ID=//p' /etc/os-release | head -n 1 | tr -d '"')
    OS_DISTRO=$(sed -n 's/^NAME=//p' /etc/os-release | head -n 1 | tr -d '"')
    OS_DISTRO=${OS_DISTRO% GNU/Linux}; OS_DISTRO=${OS_DISTRO% Linux}; OS_DISTRO=${OS_DISTRO% OS}
    case "$OS_VER" in [0-9]*) ;; *) OS_VER="" ;; esac
elif command -v getprop >/dev/null 2>&1; then
    OS_ID="android"; OS_VER=$(getprop ro.build.version.release 2>/dev/null); OS_DISTRO="Android"
fi
# Display version: major.minor at most (Debian 13, Alpine 3.20, OpenWrt 24.10).
OS_VER_SHORT=$(printf '%s' "$OS_VER" | awk -F. 'NF>2{print $1"."$2; next} {print}')
[ -n "$OS_DISTRO" ] && [ -n "$OS_VER_SHORT" ] && OS_DISTRO="$OS_DISTRO $OS_VER_SHORT"
fi
json_escape() {
    printf '%s' "$1" | tr -d '\000-\037' | sed 's/\\/\\\\/g; s/"/\\"/g'
}

# --- cgroup quota overlay (Linux containers) ---------------------------
# In a container /proc shows the host. When a cgroup memory/CPU limit
# is set, report against the quota instead: memory total/used from
# memory.max/current, core count from cpu.max/cpuset, CPU% from the
# cpu.stat usage counter of the cgroup carrying the binding limit
# (delta / elapsed / quota cores) — never host /proc/stat rescaled,
# that pins at 100% whenever the host is busy. Load is host-wide and
# has no per-container source, so under a CPU quota it reports null
# rather than a fabricated share. No limit -> host numbers unchanged.
# One generic rule. ARGUS_CGROUP_ROOT/ARGUS_PROC_CGROUP exist so the
# local rig can point at a fake tree; production uses the defaults.
CG_ROOT="${ARGUS_CGROUP_ROOT:-/sys/fs/cgroup}"
CG_PROC="${ARGUS_PROC_CGROUP:-/proc/self/cgroup}"
if [ "$OS_NAME" = "Linux" ] && [ -r "$CG_PROC" ]; then
    CG_MEM_MAX=""; CG_MEM_CUR=""; CG_CPU_CORES=""; CG_CPU_DIR=""
    cg_v2=$(awk -F: '$1 == "0" { print $3; exit }' "$CG_PROC" 2>/dev/null)
    if [ -n "$cg_v2" ]; then
        cg_dir="$CG_ROOT${cg_v2%/}"
        while :; do
            if [ -z "$CG_MEM_MAX" ] && [ -r "$cg_dir/memory.max" ]; then
                v=$(cat "$cg_dir/memory.max" 2>/dev/null)
                case "$v" in ''|max|*[!0-9]*) ;; *)
                    CG_MEM_MAX="$v"; CG_MEM_CUR=$(cat "$cg_dir/memory.current" 2>/dev/null) ;;
                esac
            fi
            if [ -r "$cg_dir/cpu.max" ]; then
                set -- $(cat "$cg_dir/cpu.max" 2>/dev/null)
                if [ "${1:-}" != "max" ] && [ -n "${1:-}" ] && [ -n "${2:-}" ]; then
                    q=$(awk -v a="$1" -v b="$2" 'BEGIN { if (b > 0) printf "%.4f", a / b }')
                    if [ -n "$q" ]; then
                        if [ -z "$CG_CPU_CORES" ] || awk -v a="$q" -v b="$CG_CPU_CORES" 'BEGIN { exit !(a < b) }'; then
                            CG_CPU_CORES="$q"; CG_CPU_DIR="$cg_dir"
                        fi
                    fi
                fi
            fi
            if [ -r "$cg_dir/cpuset.cpus.effective" ]; then
                q=$(awk -F, '{ n=0; for (i=1;i<=NF;i++) { if ($i ~ /-/) { split($i,a,"-"); n+=a[2]-a[1]+1 } else if ($i != "") n++ } print n }' "$cg_dir/cpuset.cpus.effective" 2>/dev/null)
                case "$q" in ''|*[!0-9]*) ;; *)
                    if [ "$q" -gt 0 ] && { [ -z "$CG_CPU_CORES" ] || awk -v a="$q" -v b="$CG_CPU_CORES" 'BEGIN { exit !(a < b) }'; }; then
                        CG_CPU_CORES="$q"; CG_CPU_DIR="$cg_dir"
                    fi ;;
                esac
            fi
            [ "$cg_dir" = "$CG_ROOT" ] && break
            cg_parent=$(dirname "$cg_dir")
            [ "$cg_parent" = "$cg_dir" ] && break
            cg_dir="$cg_parent"
        done
    else
        cg_mem=$(awk -F: '$2 ~ /(^|,)memory(,|$)/ { print $3; exit }' "$CG_PROC" 2>/dev/null)
        cg_cpu=$(awk -F: '$2 ~ /(^|,)cpu(,|$)/ { print $3; exit }' "$CG_PROC" 2>/dev/null)
        cg_acct=$(awk -F: '$2 ~ /(^|,)cpuacct(,|$)/ { print $3; exit }' "$CG_PROC" 2>/dev/null)
        if [ -n "$cg_mem" ] && [ -r "$CG_ROOT/memory$cg_mem/memory.limit_in_bytes" ]; then
            v=$(cat "$CG_ROOT/memory$cg_mem/memory.limit_in_bytes" 2>/dev/null)
            case "$v" in ''|*[!0-9]*) ;; *)
                if [ "$v" -lt 4611686018427387904 ] 2>/dev/null; then
                    CG_MEM_MAX="$v"
                    CG_MEM_CUR=$(cat "$CG_ROOT/memory$cg_mem/memory.usage_in_bytes" 2>/dev/null)
                fi ;;
            esac
        fi
        if [ -n "$cg_cpu" ] && [ -r "$CG_ROOT/cpu$cg_cpu/cpu.cfs_quota_us" ]; then
            quota=$(cat "$CG_ROOT/cpu$cg_cpu/cpu.cfs_quota_us" 2>/dev/null)
            period=$(cat "$CG_ROOT/cpu$cg_cpu/cpu.cfs_period_us" 2>/dev/null)
            case "$quota" in ''|*[!0-9-]*) quota=-1 ;; esac
            case "$period" in ''|*[!0-9]*) period=0 ;; esac
            if [ "$quota" -gt 0 ] 2>/dev/null && [ "$period" -gt 0 ] 2>/dev/null; then
                CG_CPU_CORES=$(awk -v a="$quota" -v b="$period" 'BEGIN { printf "%.4f", a / b }')
                CG_CPU_DIR="$CG_ROOT/cpuacct${cg_acct:-$cg_cpu}"
            fi
        fi
    fi
    # memory: only when the limit is below host total
    if [ -n "$CG_MEM_MAX" ]; then
        cg_out=$(awk -v max="$CG_MEM_MAX" -v cur="${CG_MEM_CUR:-0}" -v host_gb="$mem_total_gb" 'BEGIN {
            if (host_gb == "null" || max / 1e9 < host_gb * 0.99) {
                used = cur; if (used > max) used = max; if (used < 0) used = 0;
                printf "%.2f %.3f %.3f", 100 * used / max, used / 1e9, max / 1e9;
            }
        }')
        if [ -n "$cg_out" ]; then
            set -- $cg_out; mem_pct="$1"; mem_used_gb="$2"; mem_total_gb="$3"
        fi
    fi
    # CPU: quota below visible cores -> cores = quota, CPU% from the
    # binding cgroup's own usage counter delta (container itself),
    # not host busy% rescaled. First run / counter reset -> null for
    # one point, baseline stored, next point recovers.
    if [ -n "$CG_CPU_CORES" ] && [ -n "$CG_CPU_DIR" ]; then
        cg_usage=""; cg_user=""; cg_system=""
        if [ -r "$CG_CPU_DIR/cpu.stat" ]; then
            cg_usage=$(awk '$1 == "usage_usec" { print $2; exit }' "$CG_CPU_DIR/cpu.stat" 2>/dev/null)
            cg_user=$(awk '$1 == "user_usec" { print $2; exit }' "$CG_CPU_DIR/cpu.stat" 2>/dev/null)
            cg_system=$(awk '$1 == "system_usec" { print $2; exit }' "$CG_CPU_DIR/cpu.stat" 2>/dev/null)
        elif [ -r "$CG_CPU_DIR/cpuacct.usage" ]; then
            # v1: usage in ns; cpuacct.stat user/system in USER_HZ
            # ticks (100 on Linux) -> both to usec.
            cg_ns=$(cat "$CG_CPU_DIR/cpuacct.usage" 2>/dev/null)
            case "$cg_ns" in ''|*[!0-9]*) ;; *) cg_usage=$((cg_ns / 1000)) ;; esac
            cg_user=$(awk '$1 == "user" { print $2 * 10000; exit }' "$CG_CPU_DIR/cpuacct.stat" 2>/dev/null)
            cg_system=$(awk '$1 == "system" { print $2 * 10000; exit }' "$CG_CPU_DIR/cpuacct.stat" 2>/dev/null)
        fi
        cg_prev_epoch=""; cg_prev_usage=""; cg_prev_user=""; cg_prev_system=""
        if [ -f "$STATE_DIR/counters.cg" ]; then
            while IFS='=' read -r _k _v; do
                case "$_k" in
                    epoch) cg_prev_epoch="$_v" ;;
                    usage_usec) cg_prev_usage="$_v" ;;
                    user_usec) cg_prev_user="$_v" ;;
                    system_usec) cg_prev_system="$_v" ;;
                esac
            done < "$STATE_DIR/counters.cg"
        fi
        case "$cg_usage" in ''|*[!0-9]*) cg_usage="" ;; esac
        if [ -n "$cg_usage" ]; then
            printf 'epoch=%s\nusage_usec=%s\nuser_usec=%s\nsystem_usec=%s\n' \
                "$NOW" "$cg_usage" "${cg_user:-}" "${cg_system:-}" \
                > "$STATE_DIR/counters.cg" 2>/dev/null
        fi
        cg_out=$(awk -v q="$CG_CPU_CORES" -v host="$CPU_CORES" \
            -v now="$NOW" -v pe="$cg_prev_epoch" \
            -v usage="$cg_usage" -v pu="$cg_prev_usage" \
            -v user="$cg_user" -v puser="$cg_prev_user" \
            -v sys="$cg_system" -v psys="$cg_prev_system" 'BEGIN {
            if (q > 0 && host > 0 && q < host) {
                dt = (pe == "" ? 0 : now - pe);
                pct = "null"; up = "null"; sp = "null";
                if (usage != "" && pu != "" && dt > 0 && dt <= 3600 && usage >= pu) {
                    pct = 100 * (usage - pu) / 1e6 / dt / q;
                    if (pct > 100) pct = 100;
                    pct = sprintf("%.2f", pct);
                    if (user != "" && puser != "" && user >= puser) {
                        up = 100 * (user - puser) / 1e6 / dt / q;
                        if (up > 100) up = 100;
                        up = sprintf("%.2f", up);
                    }
                    if (sys != "" && psys != "" && sys >= psys) {
                        sp = 100 * (sys - psys) / 1e6 / dt / q;
                        if (sp > 100) sp = 100;
                        sp = sprintf("%.2f", sp);
                    }
                }
                printf "%s %s %s %s", q, pct, up, sp;
            }
        }')
        if [ -n "$cg_out" ]; then
            set -- $cg_out
            CPU_CORES=$(printf '%s' "$1" | sed 's/\.\{0,1\}0*$//')
            CPU_THREADS="$CPU_CORES"
            cpu_pct="$2"; cpu_user_pct="$3"; cpu_system_pct="$4"
            # Host-wide under a quota: not this container's numbers.
            steal_pct=null; iowait_pct=null
            load1=null; load5=null; load15=null
        fi
    fi
fi

# --- numeric guards: payload JSON must always be valid -----------------
is_num() { awk -v v="$1" 'BEGIN { exit !(v ~ /^-?[0-9]+(\.[0-9]+)?$/) }'; }
for _v in cpu_pct cpu_user_pct cpu_system_pct steal_pct iowait_pct mem_pct \
          mem_used_gb swap_pct load1 load5 load15 net_rx_mbps net_tx_mbps \
          disk_read_mbps disk_write_mbps uptime_sec; do
    eval "_val=\$$_v"
    is_num "$_val" || eval "$_v=null"
done
is_num "$mem_total_gb" || mem_total_gb=0
is_num "$swap_total_gb" || swap_total_gb=0
is_num "$CPU_CORES" || CPU_CORES=0
is_num "$CPU_THREADS" || CPU_THREADS=0
is_num "$CPU_MHZ" || CPU_MHZ=0

TS=$(date -u '+%Y-%m-%dT%H:%M:%SZ')
BATCH_ID="sh-$NOW-$$"
PAYLOAD="$STATE_DIR/.payload.$$"
cat > "$PAYLOAD" <<EOF
{"batch_id":"$BATCH_ID","agent_version":"$ARGUS_AGENT_SH_VERSION","restart_count":0,"spool_backlog":$spool_count,"host_info":{"hostname":"$(json_escape "$HOSTNAME")","os":"$OS_NAME","os_distro":"$(json_escape "$OS_DISTRO")","platform":"$(json_escape "$OS_ID")","platform_version":"$(json_escape "$OS_VER")","cpu_model":"$(json_escape "$CPU_MODEL")","cpu_cores":$CPU_CORES,"cpu_threads":$CPU_THREADS,"cpu_mhz":$CPU_MHZ,"mem_total_gb":$mem_total_gb,"swap_total_gb":$swap_total_gb},"points":[{"ts":"$TS","cpu_pct":$cpu_pct,"cpu_user_pct":$cpu_user_pct,"cpu_system_pct":$cpu_system_pct,"mem_pct":$mem_pct,"mem_used_gb":$mem_used_gb,"swap_pct":$swap_pct,"load1":$load1,"load5":$load5,"load15":$load15,"steal_pct":$steal_pct,"iowait_pct":$iowait_pct,"net_rx_mbps":$net_rx_mbps,"net_tx_mbps":$net_tx_mbps,"disk_read_mbps":$disk_read_mbps,"disk_write_mbps":$disk_write_mbps,"uptime_sec":$uptime_sec,"net_rx_bytes":$net_rx_bytes,"net_tx_bytes":$net_tx_bytes,"disks":$DISKS_JSON}]}
EOF

say "✓ 采集完成: CPU ${cpu_pct}% 内存 ${mem_pct}% Load $load1/$load5/$load15 网络 ↓${net_rx_mbps} ↑${net_tx_mbps} Mbps"
if send_payload "$PAYLOAD"; then
    rm -f "$PAYLOAD"
    say "自检通过：配置、采集、上报均正常。"
else
    # spool for retry, bounded to ~2h of points (240 at 30s)
    mv "$PAYLOAD" "$SPOOL_DIR/$NOW-$$.json" 2>/dev/null || rm -f "$PAYLOAD"
    count=0
    for f in "$SPOOL_DIR"/*.json; do
        [ -e "$f" ] || break
        count=$((count + 1))
    done
    while [ "$count" -gt 240 ]; do
        for f in "$SPOOL_DIR"/*.json; do
            [ -e "$f" ] && rm -f "$f"
            break
        done
        count=$((count - 1))
    done
    log "report failed, spooled (backlog $count): $LAST_FAIL"
    say "✗ 本轮未上报成功，数据已存 spool 待补报（积压 $count）。原因: $LAST_FAIL"
    [ "$VERBOSE" -eq 1 ] && exit 1
fi
exit 0
