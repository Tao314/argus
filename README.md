# Argus 百眼

VPS 监控器：对标 ServerStatus + HetrixTools，覆盖两者，目标做多用户 SaaS，每用户至少 20 台客户机。

- **Agent**：Go 单二进制，5 秒采样（可调 2 秒），1 分钟或 2 分钟一批上报；原始采样点必传，前端按采样间隔回放，看着像 5 秒实时。
- **中心端**：FastAPI + SQLite（v1.0），v1.1 换 PostgreSQL；多租户数据模型从第一天做（`tenant_id` 全表），v1.0 只做单用户体验，不做计费。
- **安装**：网页添加机器生成 Agent ID + 一次性 Token，一条命令跑完自动注册；兼容 Debian/Ubuntu、CentOS/Rocky、Windows、macOS，x86_64 + ARM64；OpenWrt 路由器可单独编对应架构版。
- **展示**：总览抄 ServerStatus 轻卡片（CPU/内存/磁盘/网络/Load，异常优先），详情抄 HetrixTools 分区展开；动静结合：上面当前值 5 秒回放动，下面历史曲线 / Avg / Max / 阈值线 / 事件标记静，全页共享 1h / 24h / 7d。
- **公开页**：可设置登录可见（默认）或公开可见，像 ServerStatus 那样公开展示；公开页只给状态与基础指标。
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

v0.1.0：初始骨架，v1.0 开发中（约 20–30 个工作日，见 `docs/plan.md`）。

## 安装（v1.0 落地后）

在 Argus 后台添加服务器，复制生成的安装命令到目标机上跑一次即可，Agent 自己从 GitHub Releases 下载、注册、上线。

## 运行

```bash
uvicorn server.app:app --host 127.0.0.1 --port 7000
```

中心端监听 **7000** 端口（`PORT` 环境变量可改），反代到 `127.0.0.1:7000`。fund 是 8000、vin-rouge 是 9000，别混。
