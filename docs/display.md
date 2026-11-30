# Argus 百眼 v1.0 展示设计方案（ChatGPT，2026-11-30）

对话：https://chatgpt.com/c/6b07bea6-d134-83e9-8af1-76601e14dc37
原对话续问，12:52 一次问完一次答完，无次数限制。只聊展示，不改架构/采集项。
注意：回答个别处引用旧文写“2 个独立 Probe”，以本次已定 1 个 Probe 为准；部分 ASCII 草图在提取中截断，完整以对话页为准。

## 方向一句话
总览轻、快、一屏扫完，详情深、有历史、有事件，表面轻、里面深。状态优先，指标其次，历史再次，操作最后。

## 总览页
- 顶部标题栏（白底卡片）：总览 + Live + 刷新 / 显示已删除 / 添加服务器
- 统计卡片四张一行（机器总数、正常、警告、异常=严重+离线，异常卡下标“严重 X · 离线 Y”）
- 服务器卡片，一台一张（设计稿结构，配色方案 A，设计稿的鲜艳大红/亮黄/亮绿不抄）：4px 状态色顶栏 + 状态底色顶栏（名称 + 规格 + 状态徽章，名称过长省略号截断）、CPU/内存/磁盘三列（标签在上、大数值、6px 进度条，三列 flex:1 等分 + min-width:0，标签与数值永不互相覆盖）、底部网络 / Load 1/5/15 / 运行时间 / Agent 行（可换行、单项不换行）；桌面端 ≥900px 两列网格，手机端单列
- 附加层默认收起，卡片顶栏 ⌄ 展开（点展开区不进详情页，点主体进详情页）：Swap（用量/已用/总量）、磁盘 I/O 读/写、最高进程、Agent 版本、CPU 核心/型号、内存总量、磁盘总量、系统；无数据项直接省略，不填零；展开不影响排序与刷新；IP 在规格行，可点复制
- 磁盘取最危险的有效挂载点，不是平均值，如 Disk 96% · /data；排除 tmpfs、空挂载、虚拟挂载
- 排序：Offline > Critical > Warning > Normal，同级按最近严重异常优先
- 离线卡片灰化，保留最后已知值但必须标 Last Seen，不能当实时数
- 不展示的数据：进程总数、累计流量——Agent 不上报，不编造；最高进程取最新批次 Top 10 快照的第一名
- 时间戳：API 所有时间一律带 +00:00（SQLite 读回 naive 时间会丢时区，浏览器按本地解析曾导致 Last Seen 统一偏 8 小时，见 server/app.py `_iso_utc`）

## 详情页：8 个区，纵向分区、可折叠
A. Header：机器名、OS/架构、状态、Last Report、Agent 版本、硬件、未恢复事件数；操作只放 3 个：重启 Agent、查看日志、静默告警（重启要二次确认，说明只重启 Agent 不重启整机）
B. 当前资源摘要：2×2 / 2×3 小卡，CPU、内存、磁盘（最危险挂载点）、网络、Load、Ping、Swap、Agent
C. CPU / Load：CPU 数字 + 进度条 + 曲线（时间范围 3h–6y，默认 24h，各标签记住各自最后选中的范围）；Load 1/5/15 只用数字 + 曲线，不用进度条（不是百分比）；Steal、IOWait 各数字 + 曲线
D. Memory / Swap：内存数字 + 进度条 + 曲线，同时给 Used/Available/Total（GB 别只给 %）；Swap 单独，不和内存合并
E. Disk / I/O：容量每挂载点一行（挂载点、总量、已用、可用、%、进度条），按 Critical > Warning > 使用率降序；I/O 用 Read/Write 两条曲线，先总体再分设备折叠
F. Network / Ping：总体 RX/TX 数字 + 两条曲线；网卡表按活动流量排，默认隐藏 lo，点网卡看该卡曲线；出站 Ping（Latency/Loss + 曲线）与外部 Probe Ping 分开标，不能共用一个标签
G. Processes：Top 10 表格，默认只 4 列 PID / Name / CPU / Memory，CPU/Memory 切换排序；超阈值只红那个数字，不整行变红；不做单进程长期历史（P1）
H. Uptime / Agent / Events：Host Uptime、Agent Connectivity、External Check 三者分开，不能合成一个绿灯；重启历史里系统重启和 Agent 重启分开记；Agent Health 面板：版本、Last Report、启动时间、重启次数、Spool 积压、升级状态、最近事件/错误摘要（脱敏）

## 外部检查（独立区，别混进 Agent 指标）
HTTP/HTTPS、Ping、TCP、DNS 各给状态、响应时间、曲线、Down/Recovery 时间线；另有 24h 状态时间条；v1.0 只有 1 个 Probe，不做多节点地图。

## 动静结合（核心）
- 动：总览卡片的当前数字、进度条、状态灯、Last Report、Top N、检查状态、Agent 状态（总览 1 秒插值显示）；只让这些动，别满屏闪
- 静：详情页历史曲线、Avg/Max、阈值线、告警/重启/Agent 时间线、Check 历史——详情页不跳动，曲线只画真实历史点
- 详情页结构（ChatGPT 方案 ~/workspace/argus-detail-design.md，2026-11-30）：Server Info 单卡四组（运行状态/系统信息/CPU 信息/资源配置，默认展开可折叠）→ All/CPU/RAM/Net/Disk/Misc 标签 → 时间范围 3h/6h/12h/24h/72h/7d/15d/30d/3m/6m/1y/3y/6y（默认 24h，各标签记住各自范围）→ 历史曲线（多曲线用紧凑统计表，单曲线用 Current/Average/Max 三列；缺失断线不补零；离线保留历史、不灰化整页）；All 标签顺序：CPU、Memory、Swap、Network、Disk Usage、Disk I/O、Load
- 每个指标区都是“上面当前值、下面历史图”；总览是动为主、历史为辅
- 每指标最多 Current / Avg / Max，且必须跟当前范围一致；p95 只放历史统计区，不跟回放跳，v1.0 不必全指标都给，P1 再扩
- 阈值线只画当前生效的告警阈值（Warning 黄虚线、Critical 红虚线），没规则的不画假线；曲线上标事件：红 Critical、黄 Warning、灰运维、绿 Recovery，点标记能看事件名/时间/持续/触发值/阈值/恢复值，点时间线能定位到当时曲线

## 缺失指标
只渲染支持的模块，不留空白占位；Windows 无 Load/Steal/IOWait、macOS 无 Steal，直接不显示那块；暂时不可用写 N/A + 原因（Unsupported / Unavailable / Permission Denied / Disabled / No History / Stale），不填 0、不画假曲线、不触发阈值告警；缺失不算恢复。

## 手机端
- 总览卡片、异常优先，关键数字始终可见，点卡片进详情，不在总览里展开完整详情
- 详情单列，2×2 摘要，图表 100% 宽，CPU/Memory/Disk/Network 180-220px，Load/Ping 160-200px；时间范围共享；进程表 4 列内，Name 可截断，横向滚动兜底
- 磁盘每挂载点一行，网络先总体再折叠网卡；重启/日志/静默在 Header 就能找到，重启要确认，静默要选时间、不默认永久

## P0 / P1
- P0：上面总览、CPU、内存、磁盘、网络、进程、Uptime/Agent、外部检查、动静结合、手机端全部
- P1：Host 搜索、自定义排序/分组、按 CPU/内存/磁盘排序、更多 Sparkline、7d 趋势摘要、p95 扩展、进程 User/Command/Parent PID、单进程历史、网卡独立历史、磁盘分设备 I/O 历史、自定义时间范围、图表导出/全屏、历史下载、诊断包、更复杂日志筛选、自定义卡片/拖拽/多布局

## 导航（建议）
总览 / 检查 / 告警 / 设置；总览与机器列表可合并；点总览卡片进详情。

## 公开状态页（2026-11-30 Tristan 定）
- 可设置：登录可见（默认）或公开可见，方便公开展示
- 公开页只给状态 + 基础指标（CPU/内存/磁盘/网络/Load/Uptime），不给进程、日志、Agent 详情、操作入口
- 建议按机器选哪些公开，而不是一开全开；公开链接可带独立地址，不暴露登录后台
