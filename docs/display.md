# Argus 百眼 v1.0 展示设计方案（ChatGPT，2026-11-30）

对话：https://chatgpt.com/c/6b07bea6-d134-83e9-8af1-76601e14dc37
原对话续问，12:52 一次问完一次答完，无次数限制。只聊展示，不改架构/采集项。
注意：回答个别处引用旧文写“2 个独立 Probe”，以本次已定 1 个 Probe 为准；部分 ASCII 草图在提取中截断，完整以对话页为准。

## 方向一句话
总览轻、快、一屏扫完，详情深、有历史、有事件，表面轻、里面深。状态优先，指标其次，历史再次，操作最后。

## 总览页
- 顶部：紧凑摘要一行（总机器数、正常 / Warning / Critical / Offline 数 +“异常优先 · 实时更新”），不再是四张大数字卡片
- 紧凑列表，一台机子占主行 + 辅助行 + 可展开附加层（ChatGPT 布局方案 ~/workspace/argus-overview-layout-design.md §11）。桌面端（≥900px）单行多列表格：状态、节点名、IP、CPU、内存、磁盘、网络、Load 1/5/15、运行时间、最后上报 + 展开，标准行高 56px；CPU/内存/磁盘用迷你进度条（4px，width 1s linear 顺滑过渡）+ 百分比；网络用 ↓/↑ 两个数字（单位在列头）；Load 三值全显
- 手机端（<900px）两行紧凑列表：主行状态（图标+文字）+ 节点名 + CPU/内存/磁盘，辅助行 IP + 网络 + Load 1 + 运行时间 + 最后上报，标准行高 66px（主行 34px + 辅助行 24px）；360px 屏一屏 ≥8 台，整页不横向滚动
- 附加层默认收起，行尾 ⌄ 展开（点展开区不进详情页，点主体进详情页）：Swap（用量/已用/总量）、磁盘 I/O 读/写、最高进程、Agent 版本、CPU 核心/型号、内存总量、磁盘总量、系统；无数据项直接省略，不填零；展开不影响排序与刷新
- 磁盘取最危险的有效挂载点，不是平均值，如 Disk 96% · /data；排除 tmpfs、空挂载、虚拟挂载
- 排序：Offline > Critical > Warning > Normal，同级按最近严重异常优先
- 离线行灰化，保留最后已知值但必须标 Last Seen，不能当实时数
- 不展示的数据：进程总数、累计流量——Agent 不上报，不编造；最高进程取最新批次 Top 10 快照的第一名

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
- 动：总览表格的当前数字、进度条、状态灯、Last Report、Top N、检查状态、Agent 状态（总览 1 秒插值显示）；只让这些动，别满屏闪
- 静：详情页历史曲线、Avg/Max、阈值线、告警/重启/Agent 时间线、Check 历史——详情页不跳动，曲线只画真实历史点
- 详情页结构（ChatGPT 方案 ~/workspace/argus-detail-design.md，2026-11-30）：Server Info 单卡四组（运行状态/系统信息/CPU 信息/资源配置，默认展开可折叠）→ All/CPU/RAM/Net/Disk/Misc 标签 → 时间范围 3h/6h/12h/24h/72h/7d/15d/30d/3m/6m/1y/3y/6y（默认 24h，各标签记住各自范围）→ 历史曲线（多曲线用紧凑统计表，单曲线用 Current/Average/Max 三列；缺失断线不补零；离线保留历史、不灰化整页）；All 标签顺序：CPU、Memory、Swap、Network、Disk Usage、Disk I/O、Load
- 每个指标区都是“上面当前值、下面历史图”；总览是动为主、历史为辅
- 每指标最多 Current / Avg / Max，且必须跟当前范围一致；p95 只放历史统计区，不跟回放跳，v1.0 不必全指标都给，P1 再扩
- 阈值线只画当前生效的告警阈值（Warning 黄虚线、Critical 红虚线），没规则的不画假线；曲线上标事件：红 Critical、黄 Warning、灰运维、绿 Recovery，点标记能看事件名/时间/持续/触发值/阈值/恢复值，点时间线能定位到当时曲线

## 缺失指标
只渲染支持的模块，不留空白占位；Windows 无 Load/Steal/IOWait、macOS 无 Steal，直接不显示那块；暂时不可用写 N/A + 原因（Unsupported / Unavailable / Permission Denied / Disabled / No History / Stale），不填 0、不画假曲线、不触发阈值告警；缺失不算恢复。

## 手机端
- 总览紧凑表格、异常优先，关键数字始终可见，点行进详情，不在总览里展开完整详情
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
