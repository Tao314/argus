# Argus 百眼

VPS 监控器：多用户 SaaS，目标每用户至少 20 台客户机。

- **Agent**：Go 单二进制，10 秒采样（可调 2 秒），2 分钟一批上报（12 个真实点）；原始采样点必传，前端在相邻真实点之间按 1 秒步进插值显示，每秒一跳。
- **中心端**：FastAPI + SQLite（v1.0），v1.1 换 PostgreSQL；多租户数据模型从第一天做（`tenant_id` 全表），v1.0 只做单用户体验，不做计费。
- **安装**：网页添加机器生成 Agent ID + 一次性 Token，一条命令跑完自动注册；兼容 Debian/Ubuntu、CentOS/Rocky、Windows、macOS，x86_64 + ARM64；OpenWrt 路由器可单独编对应架构版。
- **展示**：总览轻卡片（CPU/内存/磁盘/网络/Load，异常优先），详情分区展开；动静结合：上面当前值按 1 秒步进插值动（真实采样 10 秒），下面历史曲线 / Avg / Max / 阈值线 / 事件标记静，全页共享 1h / 24h / 7d。
- **公开页**：可设置登录可见（默认）或公开可见，方便公开展示；公开页只给状态与基础指标。
- **告警**：阈值 + 持续 3 分钟防抖、恢复通知、30 分钟去重；Telegram + Email；防抖、去重间隔、限流均可调。
- **Agent 韧性**：单个采集模块失效不能拖垮整个 Agent；上报目标机配置 + 失效模块，后台修好后自动更新修复；自动升级带灰度与回滚。
- **每台功能启用率**：分母只算该系统适用的模块，分子是正常工作的模块。

完整方案见 `docs/plan.md`，展示方案见 `docs/display.md`。

## 目录

```
server/   中心端 FastAPI + SQLite
agent/    Go Agent（gopsutil）
web/      前端：总览 / 详情 / 检查 / 告警 / 设置
scripts/  安装脚本、发版脚本
docs/     方案与设计文档
```

## 状态

v0.1.2：计数器重置速率尖峰修复（网络/磁盘 I/O 差分下溢）、中心端不合理速率拦截、图表轴标签紧凑化。
v0.1.1：总览每秒一跳（1 秒插值）、详情页历史曲线 + Server Info、采样 10 秒/上报 2 分钟（仅管理员可改）、安装命令域名与 SHA 校验修复。
v0.1.0：初始骨架，v1.0 开发中（约 20–30 个工作日，见 `docs/plan.md`）。

## 安装（v1.0 落地后）

在 Argus 后台添加服务器，复制生成的安装命令到目标机上跑一次即可，Agent 自己从 GitHub Releases 下载、注册、上线。

## 运行

```bash
uvicorn server.app:app --host 127.0.0.1 --port 7000
```

中心端监听 **7000** 端口（`PORT` 环境变量可改），反代到 `127.0.0.1:7000`。

## 部署

```bash
git clone https://github.com/Tao314/argus.git
cd argus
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
与 `ExecStart` 里的 `/opt/argus` 按实际部署路径改）：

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
