#!/bin/sh
# Argus 百眼中心端一键部署（Debian/Ubuntu，root 运行）
#
#   curl -fsSL https://raw.githubusercontent.com/Tao314/argus/main/install-centre.sh | sh
#
# 可选参数：
#   --domain example.com   域名（写入 ARGUS_PUBLIC_URL，仅作提示与强制指定）
#   --bind 127.0.0.1       监听地址（默认 127.0.0.1，只走反代）
#   --bind 0.0.0.0         无域名时临时用 IP:7000 验证（验完改回并重启）
#   --port 7000            监听端口
#   --dir /opt/argus       安装目录
#   --repo <git-url>       仓库地址（默认 GitHub Tao314/argus）
#   --branch main          分支
#
# 重跑即升级：拉最新代码、重编译、重启服务；数据库与 env 保留不动。
set -eu

REPO="${ARGUS_REPO:-https://github.com/Tao314/argus.git}"
BRANCH="${ARGUS_BRANCH:-main}"
DIR="${ARGUS_DIR:-/opt/argus}"
ENV_FILE="${ARGUS_ENV_FILE:-/etc/argus/argus.env}"
UNIT_FILE="${ARGUS_UNIT_FILE:-/etc/systemd/system/argus.service}"
BIND="127.0.0.1"
PORT="7000"
DOMAIN=""

while [ $# -gt 0 ]; do
  case "$1" in
    --domain) DOMAIN="$2"; shift 2 ;;
    --bind)   BIND="$2";   shift 2 ;;
    --port)   PORT="$2";   shift 2 ;;
    --dir)    DIR="$2";    shift 2 ;;
    --repo)   REPO="$2";   shift 2 ;;
    --branch) BRANCH="$2"; shift 2 ;;
    -h|--help)
      sed -n '2,17p' "$0" 2>/dev/null || echo "usage: install-centre.sh [--domain D] [--bind IP] [--port N] [--dir PATH]"
      exit 0 ;;
    *) echo "未知参数: $1" >&2; exit 2 ;;
  esac
done

say() { printf '\n==> %s\n' "$*"; }
die() { printf '错误: %s\n' "$*" >&2; exit 1; }

[ "$(id -u)" = "0" ] || die "请用 root 运行（sudo -i 后再跑）"
command -v apt-get >/dev/null 2>&1 || die "只支持 Debian/Ubuntu（需要 apt-get）"
command -v systemctl >/dev/null 2>&1 || die "需要 systemd"

say "安装依赖（git/curl/编译工具）"
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq git curl ca-certificates build-essential pkg-config >/dev/null

# Rust 工具链：系统 cargo 太旧（<1.85）或没有时用 rustup 装 stable
need_rustup=1
if command -v cargo >/dev/null 2>&1 && command -v rustc >/dev/null 2>&1; then
  ver=$(rustc --version | sed -n 's/.* \([0-9]*\)\.\([0-9]*\).*/\1\2/p')
  [ -n "$ver" ] && [ "$ver" -ge 185 ] && need_rustup=0
fi
if [ "$need_rustup" = "1" ]; then
  if [ -x "$HOME/.cargo/bin/cargo" ]; then
    PATH="$HOME/.cargo/bin:$PATH"
  else
    say "安装 Rust 工具链（rustup，stable 最小集）"
    curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable >/dev/null
    PATH="$HOME/.cargo/bin:$PATH"
  fi
fi
command -v cargo >/dev/null 2>&1 || die "cargo 不可用，Rust 工具链安装失败"
echo "rustc: $(rustc --version)"

say "拉取代码到 $DIR"
if [ -d "$DIR/.git" ]; then
  git -C "$DIR" fetch --depth 1 origin "$BRANCH"
  git -C "$DIR" checkout -q "$BRANCH" 2>/dev/null || git -C "$DIR" checkout -qb "$BRANCH" FETCH_HEAD
  git -C "$DIR" reset --hard -q FETCH_HEAD
else
  [ -e "$DIR" ] && [ -n "$(ls -A "$DIR" 2>/dev/null)" ] && die "$DIR 已存在且不是 git 仓库，先移走或用 --dir 换目录"
  git clone --depth 1 --branch "$BRANCH" "$REPO" "$DIR"
fi

say "编译中心端（首次约几分钟）"
(cd "$DIR/server-rs" && cargo build --release -q)
[ -x "$DIR/server-rs/target/release/argus-server" ] || die "编译产物不存在"
# 旧二进制备份后原子替换（运行中的服务重启时生效）
[ -f "$DIR/argus-server" ] && cp -f "$DIR/argus-server" "$DIR/argus-server.bak"
cp -f "$DIR/server-rs/target/release/argus-server" "$DIR/argus-server.new"
chmod 755 "$DIR/argus-server.new"
mv -f "$DIR/argus-server.new" "$DIR/argus-server"

say "生成环境文件 $ENV_FILE"
mkdir -p "$(dirname "$ENV_FILE")"
if [ ! -f "$ENV_FILE" ]; then
  {
    echo "HOST=$BIND"
    echo "PORT=$PORT"
    echo "ARGUS_ROOT=$DIR"
    echo "ARGUS_DB_URL=sqlite:///$DIR/argus.db"
    [ -n "$DOMAIN" ] && echo "ARGUS_PUBLIC_URL=https://$DOMAIN"
    echo "# 注册验证码邮件：配好下面四项并把 EMAIL_AUTH 改 1 后重启服务"
    echo "# SMTP_HOST=smtp.example.com"
    echo "# SMTP_PORT=465"
    echo "# SMTP_USER="
    echo "# SMTP_PASS="
    echo "# SMTP_FROM="
    echo "# SMTP_SSL=1"
    echo "EMAIL_AUTH=0"
  } > "$ENV_FILE"
  chmod 600 "$ENV_FILE"
  echo "已生成（权限 600）"
else
  # 已有 env 只同步监听口径，不动 SMTP 等用户配置
  for kv in "HOST=$BIND" "PORT=$PORT" "ARGUS_ROOT=$DIR"; do
    k=${kv%%=*}
    if grep -q "^$k=" "$ENV_FILE"; then
      sed -i "s|^$k=.*|$kv|" "$ENV_FILE"
    else
      echo "$kv" >> "$ENV_FILE"
    fi
  done
  if [ -n "$DOMAIN" ]; then
    if grep -q "^ARGUS_PUBLIC_URL=" "$ENV_FILE"; then
      sed -i "s|^ARGUS_PUBLIC_URL=.*|ARGUS_PUBLIC_URL=https://$DOMAIN|" "$ENV_FILE"
    else
      echo "ARGUS_PUBLIC_URL=https://$DOMAIN" >> "$ENV_FILE"
    fi
  fi
  chmod 600 "$ENV_FILE"
  echo "已有 env，保留用户配置，仅同步 HOST/PORT/ARGUS_ROOT"
fi

say "写 systemd 单元并启动"
cat > "$UNIT_FILE" <<EOF
[Unit]
Description=Argus centre (Rust)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory=$DIR
EnvironmentFile=-$ENV_FILE
ExecStart=$DIR/argus-server
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
EOF
systemctl daemon-reload
systemctl enable argus.service >/dev/null 2>&1 || true
systemctl restart argus.service

say "健康自检 http://127.0.0.1:$PORT/health"
ok=0
i=0
while [ $i -lt 30 ]; do
  if curl -fsS -m 2 "http://127.0.0.1:$PORT/health" >/dev/null 2>&1; then ok=1; break; fi
  i=$((i+1)); sleep 1
done
if [ "$ok" != "1" ]; then
  systemctl --no-pager -l status argus.service || true
  die "服务未在 30 秒内就绪，看上面状态与 journalctl -u argus -n 50"
fi
echo "健康检查通过：$(curl -fsS -m 2 "http://127.0.0.1:$PORT/health")"

IP=$(hostname -I 2>/dev/null | awk '{print $1}')
cat <<EOF

============================================================
Argus 中心端已装好并自启（systemd: argus.service）
  目录: $DIR    数据库: $DIR/argus.db    env: $ENV_FILE
  监听: $BIND:$PORT
EOF
if [ "$BIND" = "0.0.0.0" ]; then
  cat <<EOF
  临时验证: http://${IP:-本机IP}:$PORT  （7000 已对公网开放，验完务必改回）
  改回只走反代: 重跑本脚本不带 --bind，或改 $ENV_FILE 里 HOST=127.0.0.1 后 systemctl restart argus
EOF
else
  cat <<EOF
  本机验证: curl http://127.0.0.1:$PORT/health
  无域名临时看页面: 重跑本脚本加 --bind 0.0.0.0，用 http://${IP:-本机IP}:$PORT 打开，验完改回
EOF
fi
cat <<EOF

下一步（域名 + 反代，二选一）:
  1) 宝塔: 网站 -> 添加站点（填域名）-> 设置 -> 反向代理 -> 目标 http://127.0.0.1:$PORT，开启 HTTPS
  2) nginx: 参考 $DIR/scripts/nginx-argus.conf.sample，server_name 填域名，反代 127.0.0.1:$PORT
  注意: 不要把 $PORT 直接暴露公网，正式访问只走域名 HTTPS。

首次使用: 打开域名注册，第一个注册用户即管理员。
注册验证码邮件: 编辑 $ENV_FILE 配 SMTP_* 并 EMAIL_AUTH=1，然后 systemctl restart argus。
升级: 重跑同一条一键命令（数据库与 env 保留）。
============================================================
EOF
