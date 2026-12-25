# Argus 百眼

VPS 监控器：多用户 SaaS，目标每用户至少 20 台客户机。

- **Agent**：纯 POSIX sh 脚本（BusyBox ash 兼容），无常驻进程、无二进制；
  双 cron 错开 30 秒各跑一次，每次采一个点上报后退出。原始采样点必传，
  前端在相邻真实点之间按 1 秒步进插值显示，每秒一跳。
- **中心端**：Rust（`server-rs/`，axum + SQLite）为现行实现；Python/FastAPI
  版（`server/`）为等效兼容实现原地保留，可回滚，同一 `argus.db`、同一
  7000 端口。多租户数据模型从第一天做（`tenant_id` 全表）。
- **安装**：网页添加机器生成 Agent ID + 一次性 Token，一条命令跑完自动
  注册并装好双 cron；支持 Linux（含 OpenWrt 等 BusyBox 环境）与 FreeBSD；容器内按 cgroup 限额口径显示，
  架构无关。安装带七步自检，失败明确报原因与下一步。
- **展示**：总览轻卡片（CPU/内存/磁盘/网络/Load，异常优先），详情分区展开；动静结合：上面当前值按 1 秒步进插值动（真实采样 30 秒），下面历史曲线 / Avg / Max / 阈值线 / 事件标记静，全页共享 1h / 24h / 7d。
- **公开页**：可设置登录可见（默认）或公开可见，方便公开展示；公开页只给状态与基础指标。
- **告警**：阈值 + 持续 3 分钟防抖、恢复通知、30 分钟去重；Telegram + Email；防抖、去重间隔、限流均可调。
- **Agent 韧性**：单个采集模块失效不能拖垮整次上报；上报失败落 spool
  补报；脚本自动更新带 SHA-256 校验、语法检查、原子替换与 `.bak` 回滚，
  版本只升不降。
- **每台功能启用率**：分母只算该系统适用的模块，分子是正常工作的模块。

完整方案见 `docs/plan.md`，展示方案见 `docs/display.md`（均为历史设计
记录，现状以本文件与各目录 README 为准）。

## 目录

```
server-rs/  中心端 Rust 实现（现行）
server/     中心端 Python/FastAPI 兼容实现（回滚用）
agent-sh/   sh Agent（argus-agent.sh）
web/        前端：总览 / 详情 / 检查 / 告警 / 设置
scripts/    安装脚本（install-sh.sh）、nginx 样例、systemd 单元
tests/      Python 端 pytest
docs/       历史方案与 Rust 改版记录
VERSION     中心版本源（当前 0.2.0）
```

## 状态

v0.2.0：中心端 Rust 版 + sh 客户端定版（表格总览、发行版/位置列、统计四类）；一键部署优先下载预编译包（amd64/arm64），无预编译包时回退现场编译，升级保数据库与 env。
v0.1.2：计数器重置速率尖峰修复（网络/磁盘 I/O 差分下溢）、中心端不合理速率拦截、图表轴标签紧凑化。
v0.1.1：总览每秒一跳（1 秒插值）、详情页历史曲线 + Server Info、采样 10 秒/上报 2 分钟（仅管理员可改）、安装命令域名与 SHA 校验修复。
v0.1.0：初始骨架，v1.0 开发中（约 20–30 个工作日，见 `docs/plan.md`）。

曾用 Go 版 Agent，已于 2026-12-24 彻底移除，现客户端只有 sh 版。

## 安装 Agent

在 Argus 后台添加服务器，复制生成的一条命令到目标机上跑一次即可：

```bash
curl -fsSL https://你的域名/install-sh.sh | sh -s -- --centre https://你的域名 <agent-id> <token>
```

脚本从中心下载 `agent.sh`、校验、写配置、装双 cron 并首跑自检；
之后每次上报中心下发最新脚本版本与 SHA，Agent 自动更新。

## 运行

Rust 中心（现行）：

```bash
cd server-rs && cargo build --release && cd ..
./server-rs/target/release/argus-server
```

Python 兼容实现（回滚）：

```bash
.venv/bin/uvicorn server.app:app --host 127.0.0.1 --port 7000
```

中心端监听 **7000** 端口（`PORT` 环境变量可改），反代到 `127.0.0.1:7000`。

## 部署

新 VPS（Debian/Ubuntu，root）一条命令装好中心端：优先从 GitHub
Release 下载预编译包（amd64/arm64，含二进制与前端，SHA-256 校验），
下不到再回退拉仓库现场编译；装到 `/opt/argus`、生成
`/etc/argus/argus.env`、systemd 自启、监听 `127.0.0.1:7000` 并做
健康自检。重跑同一条命令即升级，数据库与 env 保留。
强制现场编译加 `--from-source`，指定版本加 `--version v0.2.0`。

```bash
curl -fsSL https://raw.githubusercontent.com/Tao314/argus/main/install-centre.sh | sh
```

有域名可带上（写入 `ARGUS_PUBLIC_URL`）：

```bash
curl -fsSL https://raw.githubusercontent.com/Tao314/argus/main/install-centre.sh | sh -s -- --domain argus.example.com
```

无域名先临时验证：加 `--bind 0.0.0.0` 后用 `http://服务器IP:7000`
打开；验完重跑不带 `--bind` 改回只监听本机，再配域名反代
（宝塔反向代理或 nginx，目标 `http://127.0.0.1:7000`，开 HTTPS；
不要把 7000 直接暴露公网）。脚本结束会打印这几步。

手动部署：

```bash
git clone https://github.com/Tao314/argus.git
cd argus
# Rust 中心：cargo build --release（见 server-rs/README.md）
# Python 兼容实现才需要：
python3 -m venv .venv
.venv/bin/pip install -r requirements.txt
```

配环境变量（写进环境文件 `/etc/argus/argus.env`，权限 0600，不进仓库）：

```bash
SMTP_HOST=smtp.example.com
SMTP_PORT=465
SMTP_USER=...
SMTP_PASS=...
SMTP_FROM=...
SMTP_SSL=1
EMAIL_AUTH=1
```

中心地址不用配：安装命令里的中心地址运行时自动从访问的域名取，不用手填；只有想强制指定时才加一行 `ARGUS_PUBLIC_URL=https://你的域名`。

`EMAIL_AUTH=1` 且配了 SMTP 才真发注册验证码，否则只写日志（log mode）。

systemd 启动（单元文件见 `scripts/systemd/argus.service`，`WorkingDirectory`
与 `ExecStart` 里的 `/opt/argus` 按实际部署路径改；现行部署 ExecStart
指向 Rust 二进制）：

```bash
sudo cp scripts/systemd/argus.service /etc/systemd/system/argus.service
sudo systemctl daemon-reload
sudo systemctl enable --now argus.service
```

nginx 反代 7000（样例见 `scripts/nginx-argus.conf.sample`，`server_name`
填自己的域名、证书路径按需改；中心端本身只监听 `127.0.0.1:7000`，
不要把 7000 直接暴露到公网）：

```bash
sudo cp scripts/nginx-argus.conf.sample /etc/nginx/sites-available/argus
sudo ln -s /etc/nginx/sites-available/argus /etc/nginx/sites-enabled/argus
sudo nginx -t && sudo systemctl reload nginx
```

然后打开域名，注册首位管理员：系统启用后第一个注册的用户默认就是
管理员；已有用户后自注册关闭，新用户只能由管理员在后台创建。
注册要邮箱验证码（6 位、10 分钟有效），按上面配好 SMTP 才能收到。
