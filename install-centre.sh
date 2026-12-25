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
# 优先下载 GitHub Release 预编译包（amd64/arm64，SHA-256 校验），
# 下不到/校验失败回退拉仓库现场编译（--from-source 强制编译，
# --version vX.Y.Z 指定版本，默认 latest）。
# 重跑即升级：换二进制与前端、重启服务；数据库与 env 保留不动。
set -eu

REPO="${ARGUS_REPO:-https://github.com/Tao314/argus.git}"
BRANCH="${ARGUS_BRANCH:-main}"
DIR="${ARGUS_DIR:-/opt/argus}"
ENV_FILE="${ARGUS_ENV_FILE:-/etc/argus/argus.env}"
UNIT_FILE="${ARGUS_UNIT_FILE:-/etc/systemd/system/argus.service}"
BIND="127.0.0.1"
PORT="7000"
DOMAIN=""
FROM_SOURCE=0
REL_VERSION="${ARGUS_VERSION:-latest}"
GH_REPO="${ARGUS_GH_REPO:-Tao314/argus}"

while [ $# -gt 0 ]; do
  case "$1" in
    --domain) DOMAIN="$2"; shift 2 ;;
    --bind)   BIND="$2";   shift 2 ;;
    --port)   PORT="$2";   shift 2 ;;
    --dir)    DIR="$2";    shift 2 ;;
    --repo)   REPO="$2";   shift 2 ;;
    --branch) BRANCH="$2"; shift 2 ;;
    --from-source) FROM_SOURCE=1; shift ;;
    --version) REL_VERSION="$2"; shift 2 ;;
    -h|--help)
      sed -n '2,17p' "$0" 2>/dev/null || echo "usage: install-centre.sh [--domain D] [--bind IP] [--port N] [--dir PATH]"
      exit 0 ;;
    *) echo "未知参数: $1" >&2; exit 2 ;;
  esac
done

say() { printf '\n==> %s\n' "$*"; }
die() { printf '错误: %s\n' "$*" >&2; exit 1; }


# 参数统一校验（防注入：值会进 env/systemd/URL/命令，逐项白名单）
case "$PORT" in ''|*[!0-9]*) die "--port 必须是数字";; esac
[ "$PORT" -ge 1 ] && [ "$PORT" -le 65535 ] || die "--port 超出 1-65535"
case "$BIND" in
  *[!0-9.]*) die "--bind 必须是 IPv4 地址";; esac
echo "$BIND" | grep -Eq '^([0-9]{1,3}\.){3}[0-9]{1,3}$' || die "--bind 必须是 IPv4 地址"
if [ -n "$DOMAIN" ]; then
  echo "$DOMAIN" | grep -Eq '^[A-Za-z0-9]([A-Za-z0-9-]*[A-Za-z0-9])?(\.[A-Za-z0-9]([A-Za-z0-9-]*[A-Za-z0-9])?)+$' \
    || die "--domain 不是合法域名"
fi
case "$DIR" in /*) ;; *) die "--dir 必须是绝对路径";; esac
case "$DIR" in *[[:space:]\'\"\\\;\|\&\$\`\<\>]*) die "--dir 含非法字符";; esac
case "$REPO" in https://*|git@*) ;; *) die "--repo 只接受 https:// 或 git@ 地址";; esac
case "$REPO" in *[[:space:]\'\"\\\;\|\&\$\`\<\>]*) die "--repo 含非法字符";; esac
echo "$BRANCH" | grep -Eq '^[A-Za-z0-9][A-Za-z0-9._/-]*$' || die "--branch 含非法字符"
case "$BRANCH" in *..*) die "--branch 含非法字符";; esac
if [ "$REL_VERSION" != "latest" ]; then
  echo "$REL_VERSION" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+$' || die "--version 形如 v0.2.0"
fi
echo "$GH_REPO" | grep -Eq '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$' || die "ARGUS_GH_REPO 形如 owner/repo"

[ "$(id -u)" = "0" ] || die "请用 root 运行（sudo -i 后再跑）"
command -v apt-get >/dev/null 2>&1 || die "只支持 Debian/Ubuntu（需要 apt-get）"
command -v systemctl >/dev/null 2>&1 || die "需要 systemd"


say "安装基础依赖（curl/tar）"
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq curl ca-certificates tar >/dev/null


# 升级前备份：DB 副本（留最近 3 份）+ 现有二进制/前端回滚包
TS=$(date +%Y%m%d%H%M%S)
if [ -f "$DIR/argus.db" ]; then
  cp -f "$DIR/argus.db" "$DIR/argus.db.bak-$TS" && echo "数据库已备份 argus.db.bak-$TS"
  ls -t "$DIR"/argus.db.bak-* 2>/dev/null | tail -n +4 | while read -r f; do rm -f "$f"; done
fi
if [ -f "$DIR/argus-server" ]; then
  tar -czf "$DIR/.rollback-$TS.tgz" -C "$DIR" argus-server VERSION web scripts agent-sh 2>/dev/null \
    && echo "回滚包 .rollback-$TS.tgz" || true
  ls -t "$DIR"/.rollback-*.tgz 2>/dev/null | tail -n +4 | while read -r f; do rm -f "$f"; done
fi

# 预编译包：Release 资产 argus-centre-linux-<arch>.tar.gz + .sha256
try_prebuilt() {
  case "$(uname -m)" in
    x86_64|amd64) arch=amd64 ;;
    aarch64|arm64) arch=arm64 ;;
    *) echo "架构 $(uname -m) 无预编译包"; return 1 ;;
  esac
  asset="argus-centre-linux-$arch.tar.gz"
  if [ "$REL_VERSION" = "latest" ]; then
    base="https://github.com/$GH_REPO/releases/latest/download"
  else
    base="https://github.com/$GH_REPO/releases/download/$REL_VERSION"
  fi
  tmp=$(mktemp -d) || return 1
  say "下载预编译包 $asset（$REL_VERSION）"
  if ! curl -fsSL -m 300 -o "$tmp/$asset" "$base/$asset"; then
    echo "预编译包下载失败"; rm -rf "$tmp"; return 1
  fi
  if curl -fsSL -m 60 -o "$tmp/$asset.sha256" "$base/$asset.sha256" 2>/dev/null; then
    (cd "$tmp" && sha256sum -c "$asset.sha256" >/dev/null) || {
      echo "SHA-256 校验失败"; rm -rf "$tmp"; return 1; }
    echo "SHA-256 校验通过"
  else
    echo "警告: 无 .sha256 资产，跳过校验"
  fi
  mkdir -p "$DIR"
  # 解压覆盖二进制与前端；argus.db 不在包内、env 在 /etc，均保留
  [ -f "$DIR/argus-server" ] && cp -f "$DIR/argus-server" "$DIR/argus-server.bak"
  tar --no-same-owner -xzf "$tmp/$asset" -C "$DIR" || { rm -rf "$tmp"; return 1; }
  rm -rf "$tmp"
  [ -x "$DIR/argus-server" ] || { echo "包内无 argus-server"; return 1; }
  chmod 755 "$DIR/argus-server"
  echo "预编译包已装到 $DIR（版本 $(cat "$DIR/VERSION" 2>/dev/null || echo 未知)）"
  return 0
}

installed=0
if [ "$FROM_SOURCE" != "1" ]; then
  if try_prebuilt; then installed=1; else echo "回退现场编译"; fi
fi

if [ "$installed" != "1" ]; then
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
  if [ -n "$(git -C "$DIR" status --porcelain --untracked-files=no 2>/dev/null)" ]; then
    git -C "$DIR" diff > "/root/argus-local-changes-$TS.patch" || true
    echo "警告: $DIR 有本地改动，已存 /root/argus-local-changes-$TS.patch，随后覆盖为远端版"
  fi
  git -C "$DIR" reset --hard -q FETCH_HEAD
else
  if [ -e "$DIR" ] && [ -n "$(ls -A "$DIR" 2>/dev/null)" ]; then
    # 预编译装过的目录（无 .git）：源码克隆到旁目录编译，产物拷回，DB 不动
    SRC="$DIR.src"
    if [ -d "$SRC/.git" ]; then
      git -C "$SRC" fetch --depth 1 origin "$BRANCH" && git -C "$SRC" reset --hard -q FETCH_HEAD
    else
      rm -rf "$SRC"; git clone --depth 1 --branch "$BRANCH" "$REPO" "$SRC"
    fi
    (cd "$SRC/server-rs" && cargo build --release -q)
    [ -f "$DIR/argus-server" ] && cp -f "$DIR/argus-server" "$DIR/argus-server.bak"
    cp -f "$SRC/server-rs/target/release/argus-server" "$DIR/argus-server.new"
    chmod 755 "$DIR/argus-server.new"; mv -f "$DIR/argus-server.new" "$DIR/argus-server"
    cp -rf "$SRC/web" "$SRC/scripts" "$SRC/agent-sh" "$DIR/"
    cp -f "$SRC/VERSION" "$DIR/VERSION"
    installed=1
  else
    git clone --depth 1 --branch "$BRANCH" "$REPO" "$DIR"
  fi
fi

if [ "$installed" != "1" ]; then
say "编译中心端（首次约几分钟）"
(cd "$DIR/server-rs" && cargo build --release -q)
[ -x "$DIR/server-rs/target/release/argus-server" ] || die "编译产物不存在"
# 旧二进制备份后原子替换（运行中的服务重启时生效）
[ -f "$DIR/argus-server" ] && cp -f "$DIR/argus-server" "$DIR/argus-server.bak"
cp -f "$DIR/server-rs/target/release/argus-server" "$DIR/argus-server.new"
chmod 755 "$DIR/argus-server.new"
mv -f "$DIR/argus-server.new" "$DIR/argus-server"
fi
fi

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
    echo "ARGUS_SETUP_TOKEN=$(head -c 24 /dev/urandom | base64 | tr -d '=+/\n' | head -c 32)"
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

SETUP_TOKEN=$(sed -n 's/^ARGUS_SETUP_TOKEN=//p' "$ENV_FILE" | head -1)

say "写 systemd 单元并启动"
if [ -f "$UNIT_FILE" ] && ! grep -q "argus-install-centre" "$UNIT_FILE"; then
  cp -f "$UNIT_FILE" "$UNIT_FILE.bak-$TS"
  echo "已有自定义 systemd 单元，备份为 $UNIT_FILE.bak-$TS 后写入标准单元"
fi
cat > "$UNIT_FILE" <<EOF
# argus-install-centre 管理，重跑脚本会重写；自定义请改后去掉本行并自行维护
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

HEALTH_HOST="$BIND"; [ "$BIND" = "0.0.0.0" ] && HEALTH_HOST="127.0.0.1"
say "健康自检 http://$HEALTH_HOST:$PORT/health（监听 $BIND:$PORT）"
health_ok() {
  systemctl is-active --quiet argus.service || return 1
  body=$(curl -fsS -m 2 "http://$HEALTH_HOST:$PORT/health" 2>/dev/null) || return 1
  case "$body" in *'"ok":true'*|*'"ok": true'*) ;; *) return 1;; esac
  ver=$(curl -fsS -m 2 "http://$HEALTH_HOST:$PORT/api/version" 2>/dev/null) || return 1
  case "$ver" in *'"version"'*) ;; *) return 1;; esac
  echo "health=$body version=$ver"
}
ok=0; i=0
while [ $i -lt 30 ]; do
  if health_ok; then ok=1; break; fi
  i=$((i+1)); sleep 1
done
if [ "$ok" != "1" ]; then
  systemctl --no-pager -l status argus.service || true
  # 升级失败回滚：恢复回滚包（旧二进制+前端）再启一次
  RB=$(ls -t "$DIR"/.rollback-*.tgz 2>/dev/null | head -1)
  if [ -n "$RB" ]; then
    echo "新版未就绪，回滚到 $RB ..."
    tar --no-same-owner -xzf "$RB" -C "$DIR" && systemctl restart argus.service
    i=0
    while [ $i -lt 30 ]; do
      if health_ok; then echo "已回滚到旧版并恢复服务；数据库备份在 $DIR/argus.db.bak-*"; exit 1; fi
      i=$((i+1)); sleep 1
    done
  fi
  die "服务未在 30 秒内就绪，看上面状态与 journalctl -u argus -n 50"
fi
echo "健康检查通过"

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

首次使用: 打开域名注册，第一个注册用户即管理员。注册页需填安装令牌（防抢注）:
  ARGUS_SETUP_TOKEN=$SETUP_TOKEN
  （令牌也在 $ENV_FILE；首个用户注册后注册关闭、令牌失效。不想经公网注册也可 SSH 隧道:
   ssh -L $PORT:127.0.0.1:$PORT root@本机IP 后打开 http://127.0.0.1:$PORT 注册，同样填令牌）
注册验证码邮件: 编辑 $ENV_FILE 配 SMTP_* 并 EMAIL_AUTH=1，然后 systemctl restart argus。
升级: 重跑同一条一键命令（数据库与 env 保留）。
============================================================
EOF
