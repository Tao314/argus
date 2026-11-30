# Argus 百眼 — ChatGPT 方案汇总（2026-11-26）

对话：https://chatgpt.com/c/6b07bea6-d134-83e9-8af1-76601e14dc37
标题“自研监控方案”，账号 Allen-muse（免费版），同一对话 5 轮，全部完成。
注意：对话里 argus.example.com、示例 Agent ID、示例版本号均为示意，非真实地址/凭证。

## 已定参数（Tristan 定）
- 名字：Argus 百眼，仓库建议 argus
- 目标：多用户 SaaS，每用户至少 20 台客户机，总量几百到几千台
- 采样：默认 5 秒，可调 2 秒（按机器/按用户，不是全局）
- 上报：1 分钟或 2 分钟一批；批大小 = 上报间隔 / 采样间隔（60/5=12、120/5=24、60/2=30、120/2=60）
- 前端回放：回放步长 = 采样间隔，5 秒一跳（2 秒采样就 2 秒一跳），一批播完下一批正好到；延迟超一批直接跳最新，断线 <2 分钟补播、>2 分钟跳最新
- 安装：HetrixTools 式 ID 模式，网页添加机器生成 Agent ID + 一次性 Bootstrap Token，一条命令跑完自动注册
- 兼容：Debian/Ubuntu、CentOS/Rocky、Windows、macOS，x86_64 + ARM64
- Agent 自动升级、故障自报（后台远程处理）、首次安装就能启用（硬指标 ≥95%，主 Linux ≥98%，≤2 分钟，首次上报 ≤90 秒，手动调整 0 次）
- 现有 VPS：2 核、962M 内存（可用 390M，Swap 已用 286M）、46G 磁盘（剩 32G）；1 分钟上报时我方估算稳妥 150-250 台、上限 300-400 台

## ChatGPT 核心结论
- 不抄 status.sh、不抄 HetrixTools SaaS 重架构
- 中心端：FastAPI + SQLite（WAL + SQLAlchemy + Alembic），v1.0 先 SQLite，v1.1 换 PostgreSQL
- Agent：第 4 轮改成 Go 单二进制（推翻第 1 轮 Python + psutil），gopsutil + modernc.org/sqlite（纯 Go，无 CGO），客户机不用装 Python/pip
- 多租户从第一天就做数据模型（tenant_id 全表全查询），v1.0 只实现单用户体验，不做计费/复杂权限/分片；事后改多租户成本极高，一开始做只多约 20% 工作量

## P0（v1.0 必须有）
- Host 注册：Agent ID + Token，Web 添加给一行安装命令；Token 按机器发，泄露只影响一台
- Agent 采集：CPU/内存/磁盘/网络、load 1/5/15、steal/IOWait、在线时间；本地算 avg/max/latest，原始点必传，p95 中心端算
- 离线判：心跳超时 3 个上报周期或 180 秒
- 监控：HTTP/HTTPS、TCP、DNS、Ping；v1.0 只做 1 个 Probe
- 告警：阈值 + 持续时间防抖（默认持续 3 分钟）、恢复通知、去重合并（30 分钟内同一告警只发一次）、静默 30 分钟
- 通知 v1.0：Telegram + Email（Webhook 放 v1.1）
- 总览：每台一张卡片，红黄绿 + 关键指标 + 迷你图，手机端响应式；故障时间线分清 uptime 检查 / agent 上报 / 服务端口
- 本地缓存：断网 SQLite Spool 暂存 2 小时，超了丢最旧保最新；重连按 Batch ID 幂等补传
- Agent 运维闭环进 v1.0：自动升级、故障自报、有限远程处理、首次安装成功率

## P1 / P2
- P1：自定义变量、批量规则模板、维护窗口、状态页、SSL/DNS/域名到期、公共 API、服务端口/进程监控、Agent 内部健康
- P2：RBL、SNDS、独立外部 Probe、AI 根因分析（MCP）、高级报表、计费、Slack/Discord、日志关联、Agent 自动修复
- 不值得抄：Hetrix 12 节点全球探测（v1.0 1 个 Probe，v1.1 加第 2 个，2 中 1 失败 + 重试 3 次才告警）、全量 RBL（只查 3-5 个主流：Spamhaus Zen、Barracuda、SORBS、UCEPROTECT L1、SpamCop）、20+ 通知渠道、短信/电话

## 数据库切换阈值（ChatGPT 给的，偏保守）
- SQLite 够：50 台以下、1 年 10-20GB、并发查询 <10
- 必须换 PostgreSQL：>50 台，或上报 >10,000 条/分钟，或保留 >90 天，或并发查询 >20
- 500-1,000 台：PostgreSQL + TimescaleDB；1,000 台以上再评估 ClickHouse
- 留口子：SQLAlchemy Repository 抽象、不直接写 SQL、按月分表（metrics_2026_11）、时间全 UTC、查询全带 tenant_id
- 保留：原始 7 天、1 分钟 30 天、5 分钟 90 天、1 小时 1 年；每天 TTL 清理
- 注意分歧：我方按 1 分钟批量上报估算这台 VPS 稳妥 150-250 台，ChatGPT 的 50 台阈值是按更频繁写入算的偏保守值；v1.1 换 Postgres 的路线不变，v1.0 上线后按实测再定准确切换点

## 并发与探测
- 上报：HTTP 短连接，批量；中心端内存队列 + 每 5 秒批量写 SQLite + 每租户每分钟最多 100 次请求；单台中心端（2 核 4GB）约带 200-500 台
- 扩展：按 tenant_id 分片，v1.0 不做，v1.1 再做；先不用 MQ
- 外部探测低成本做法：Tristan 自己的 VPS + 1 台便宜 VPS 做第 2 个 Probe，或接 UptimeRobot 免费版做第三方印证
- 告警风暴：按故障指纹去重，30 分钟只发一次；通知限流每租户每分钟最多 10 条、每小时最多 100 条

## Agent 自动升级（v1.0，默认开，按 Tenant/Host 可关）
- 检查：上报回包带 desired version 为主，每 6 小时独立检查为辅（±10% 抖动）
- 流程：HTTPS 下载 → SHA-256 + 数字签名双校验 → 备份旧版（保留当前 + 最近一个正常版）→ 原子切换 → 重启 → 3 分钟健康验证（启动、采集初始化、连接、至少一次上报 + ACK）→ 失败自动回滚，同一失败版不无限重试
- 灰度：1 台（15 分钟）→ 5%（30 分钟）→ 25%（30-60 分钟）→ 100%；失败率 >5% 暂停，严重立即停
- 升级重启 5-30 秒，不断上报不做热更新；升级期不触发普通 Offline 告警

## 故障自报与远程处理（v1.0）
- 自报：采集失败、核心采集器全失败、上报失败、Spool 异常、崩溃、签名校验失败等分 Warning/Critical；首次立即报、重复合并计数、持续每 5 分钟更新、恢复立即报；日志只取 Agent 自身最近 200-500 行，脱敏，不含 Token
- 断网本地存：监控数据 2 小时、故障事件 7 天、日志 7 天滚动（20MB/10MB 上限）；重连先报故障/恢复，再补监控数据
- 后台能做：看状态/错误/脱敏日志/故障摘要、远程重启、回滚、升级、改安全配置、重新获取配置
- v1.0 禁止：任意 Shell/PowerShell、任意文件上传执行
- 远程任务走 AgentOperation（任务 ID、Host/Tenant、过期时间、白名单操作、签名、幂等、审计），Agent 每分钟上报时领取，90 秒内开始执行；v1.0 用 SQLite 任务表，不用 Redis/MQ
- 远程改配置只允许：采样 5s/2s、上报 60s/120s、Collector 开关、升级通道/开关、诊断级别等；有 revision、校验、失败恢复旧配置

## 多系统 Agent（Go 单二进制）
- 依赖：客户机只需 curl/PowerShell + HTTPS + 管理员权限 + systemd/Windows Service/launchd；离线给 tar.gz/zip（含二进制、安装/卸载脚本、校验文件）
- 服务：Linux systemd（argus-agent.service，专用用户 argus，Restart=on-failure）；Windows Service（ArgusAgent，优先 Local Service）；macOS launchd（com.argus.agent，LaunchDaemon）
- 指标缺失：统一标 Unsupported/Unavailable/PermissionDenied，不伪装成 0；前端显示 N/A、不画图、不报错、不生成告警；Windows 无 Load/Steal/IOWait，macOS 无 Steal，温度/SMART v1.0 不承诺
- 首发顺序：P0 Debian 12/13、Ubuntu 22.04/24.04、Rocky 9、AlmaLinux 9；P1 CentOS Stream 9、Windows 10/11、Server 2019/2022/2025、macOS 13/14/15/26

## 路线与工作量（ChatGPT 修正版）
- v1.0 约 20-30 个工作日（之前 12-18 天已修正，因自动升级/远程管理/故障自报/首次安装闭环都进了 v1.0），10 个阶段：中心端/多租户 3-5 天、Go Agent 3-4 天、指标/历史/Dashboard 2-3 天、Probe/告警 2-3 天、Agent 自检 1-2 天、自动升级 2-4 天、远程管理 1.5-3 天、安装器 2-3 天、跨平台/安全/负载 3-5 天、发布
- v1.1：PostgreSQL + RLS、2FA、第 3 个 Probe、SSL/DNS/域名到期、API/Webhook、公共状态页
- v2.0：计费 Stripe、SSO、分片、Timescale/ClickHouse、AI 根因分析、RBL、SLA
- v1.0 之后最值得先加的 3 项：Agent 自动升级已进 v1.0，接下来是维护窗口/状态页、SSL/DNS/域名到期
