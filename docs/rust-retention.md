> 现状注（2026-12-24）：Go 客户端已移除，现为 sh 客户端（双 cron 30 秒）；本文为历史记录，正文不逐句更新。

# Argus Rust 服务端：保留策略与降采样（子任务 C）

> 本地实现，未推未部署。代码：`server-rs/src/retention.rs`（策略+后台任务+
> 聚合查询），`handlers.rs` history 路由改动。演练：`tmp/retention-drill.py`，
> 结果 `tmp/retention-drill/result.json`。
> 背景：生产库 1.40 GB 无保留策略只涨（基线 docs/rust-baseline.md §4：
> metric 117.6 万 / disk 169.5 万 / process 98.0 万 / batches 9.8 万行，
> 约 23 天、6 台、10 s 采样），冷缓存总览约 23 s。

## 1. 策略参数（env，启动时读，改后重启生效）

| 变量 | 缺省 | 说明 |
|---|---|---|
| `ARGUS_RETENTION_ENABLED` | `1` | `0/false/no/off` 关闭后台清理（聚合表仍建、history 仍读聚合，见 §5） |
| `ARGUS_RETENTION_RAW_DAYS` | `7` | metric_points / disk_points 原始保留天数（可小数，下限 0.25） |
| `ARGUS_RETENTION_PROCESS_HOURS` | `48` | process_points 保留小时（无聚合，总览只看最新批进程） |
| `ARGUS_RETENTION_ROLLUP_5M_DAYS` | `90` | 5 分钟聚合保留天数（下限 1） |
| `ARGUS_RETENTION_ROLLUP_1H_DAYS` | `0` | 1 小时聚合保留天数，`0`=永久（6 台约 5.2 万行/年/表，见 §4） |
| `ARGUS_RETENTION_INITIAL_DELAY_SEC` | `300` | 启动后延迟首跑（避开冷启动） |
| `ARGUS_RETENTION_INTERVAL_SEC` | `3600` | 周期（下限 60） |
| `ARGUS_RETENTION_MAX_ROWS_PER_RUN` | `300000` | 单轮删除行数上限，超了下轮继续 |
| `ARGUS_RETENTION_MAX_RUN_SEC` | `120` | 单轮时长上限（块间检查） |

分级理由：history 桶宽随范围放大（7d→1210 s、30d→5184 s、3m→15552 s、
6m→31104 s、1y→63072 s、6y→378432 s，见 rust-endpoints §1.24）。
原始 7 天覆盖 ≤7d 范围的原样查询与详情页 720 点；5 分钟聚合覆盖
15d/30d/3m（桶 2592–15552 s，聚合粒度细一个数量级）；1 小时聚合覆盖
6m 及更长（桶 ≥31104 s）。1 分钟聚合只比原始省 6 倍、行数仍大，不取。

## 2. 数据模型与封存水位

新表（启动时幂等建，Python 版忽略、回滚兼容）：
- `metric_rollup(tenant_id, host_id, grain_sec, bucket_start, min_ts,
  n_points, sum_<18 指标>, cnt_<18 指标>)`，grain ∈ {300, 3600}，
  WITHOUT ROWID。存 **SUM+COUNT 不存 AVG**：重组桶均值是计数加权均值，
  与原始 `AVG` 同口径；NULL 指标 cnt=0、sum=NULL，重组仍为 NULL。
- `disk_rollup(..., mount, min_ts, n_points, sum_pct, cnt_pct)` 同构。
- `retention_state(key, value)`：`sealed_until`（封存水位，epoch 秒，
  整点对齐）、`pruned_5m_until`、`last_run_at`。
- `retention_preserved(tenant_id, host_id, batch_id)`：已折进聚合但
  因「最新批」保留原始行的批次，防止重复折算。

不变量：**聚合覆盖 `bucket_start < sealed_until`，原始覆盖
`ts >= sealed_until`，永不重叠**，history 不会重复计数。删除只发生在
「折算+删除+推进水位」同一事务内（6 小时数据一块，块间停 50 ms），
崩溃回滚整块、重跑幂等。后台任务独立连接、独立线程，不占请求路径的
连接锁；每轮结束 `wal_checkpoint(PASSIVE)`。

每轮顺序：① 已保留批次不再是最新批 → 删其原始副本（聚合里已有）；
② 迟到点（spool 补发、ts 已封存）加法合并进两档聚合后删除；
③ 封存推进：`[sealed_until, now-RAW_DAYS)` 逐块折算（REPLACE，
原始完整）+ 删除；④ process 超期删除；⑤ 5 分钟聚合超 90 天删除
（1 小时档已覆盖，不需再折算——两档都在封存时直接由原始折出）；
⑥ 1 小时聚合按配置过期（缺省永久）；⑦ 空批次清理（received_at 超
原始截止且三张点表无残留行；有残留点的批次一律保留）。

**最新批永不删**：每 (tenant, host) 按 received_at 最新的一批，其
metric/disk/process 行与批次行保留不限龄——总览/详情/mounts/进程
都读它，长死机器也不能变空。其点封存时照常折进聚合并记
retention_preserved；机器复活、该批不再最新后，原始副本在下一轮
删除、聚合计数不变（有测试覆盖）。

## 3. history 查询口径

- 窗口起点 `>= sealed_until`（含从未跑过保留、sealed=0）：走原有
  原始 `AVG` 分桶 SQL，逐字不变。缺省参数下 1h–7d 恒走此路。
- 窗口跨过水位（15d 及更长，或调小 RAW_DAYS 后更短范围）：三段
  不重叠合并——1 小时聚合 `[起点对齐, pruned_5m_until)`、5 分钟聚合
  `[pruned_5m_until, sealed_until)`、原始 `[sealed_until, ∞)`——每段
  按 history 桶贡献 SUM/COUNT，外层取加权均值；`ts` 取段内最早
  min_ts。disk_mounts 同构（pct）。mounts（最新批容量）不变。
- 偏差来源只有一处：聚合桶按其 bucket_start 落入 history 桶，
  跨界的聚合桶整桶归一侧（相位偏移 ≤ 聚合粒度）。演练实测见 §6：
  30d cpu 均值偏差 mean 0.37 / max 1.45（百分点，信号为正弦+噪声），
  3m mean 0.17 / max 0.56；24h/7d 走原始路径偏差恰为 0。曲线形状不变，逐点数值与原始 AVG 有此量级差异。
- 长期曲线影响：90 天内 5 分钟精度、90 天外 1 小时精度，6y 范围
  桶宽 378432 s 下无可见损失；空桶仍不补点（缺口语义不变）；
  详情页 cpu 统计（最近 720 原始点）对停报 >7 天的机器只剩最新批
  的点（约 12 个），统计变粗但不为空；总览/公开页不受影响。
- 迟到点在下一轮保留任务合并前不进长范围曲线（≤1 小时），短范围
  与总览照常可见（若在窗口内）。

## 4. 体积预期（生产口径估算）

稳态行数（6 台、10 s 采样、2 挂载）：原始 metric 7d≈36 万、
disk≈52 万、process 48h≈8.6 万、batches 7d≈3 万；5 分钟聚合 90d
metric≈15.5 万、disk≈31 万；1 小时聚合每年 metric+5.2 万、
disk+10.4 万。按演练行宽外推，VACUUM 后库约 300–400 MB 且基本
有界（年增仅 1 小时聚合约 24 MB），对比现状 1.40 GB 且约
+60 MB/天。注意原始 7 天占大头；调小 RAW_DAYS 是最有效的瘦身钮，
代价是更短范围改读聚合（偏差见 §3）。

**文件不会自动缩小**：删除只进 freelist 并被新写入复用（增长有界），
`auto_vacuum` 对存量库不生效。要真正回收磁盘，维护窗口停服跑一次
`VACUUM`（需约一倍库大小的临时空间、独占锁；演练 393 MB→85 MB
用 4.1 s，生产 1.4 GB 量级预计分钟内）。不做自动 VACUUM：长锁与
请求路径冲突，收益只是磁盘占用。

## 5. 开关、回滚与风险

- 关闭（`ENABLED=0`）：不再封存/删除；但聚合表照建、history 照读
  已封存段——否则关开关即丢长曲线。原始数据从关闭起重新累积。
- 回滚 Python 版：新表被忽略，总览/详情正常（最新批保留），但
  Python history 只读原始，长范围曲线只剩原始保留期（7 天）。
  **首次开启前先备份 argus.db**；封存删除不可逆（聚合是唯一副本）。
- 首次运行追赶：生产待删约 294 万行，缺省上限 30 万行/轮、每小时
  一轮约 10 轮清完（期间服务正常、曲线口径随水位推进自动切换）。
  想快可首轮临时调大 `MAX_ROWS_PER_RUN`/`MAX_RUN_SEC` 并盯日志
  `[retention] ... capped=...`；演练 130 万行删除量级见 §6。
- 调大 RAW_DAYS 不能找回已封存原始数据（水位不后退，长曲线继续
  读聚合）；调小则下一轮加速封存。5 分钟保留调小同理不可逆。
- 时钟/时间戳：封存按 ts 文本与 epoch 对齐（strftime 整数秒），
  Agent 发未来 ts 的点不删（批次清理也因残留点保留）；带非 UTC
  偏移的 ts 沿用现网「存墙钟」口径，聚合与原始一致地偏移，
  不新增偏差（见 rust-endpoints §3.5 大坑）。
- 并发：保留任务写事务与上报写事务靠 WAL+busy_timeout(5 s) 排队，
  单块 6 小时数据事务短；上报延迟尖峰风险低但首轮追赶时建议
  避开业务高峰或调小单轮上限。
- 未纳入：user_sessions 过期行、email_code_log 不清理（量级小，
  另议）；hosts 软删行与保留数据不物理删（与现网语义一致）。

## 6. 本地演练（tmp/retention-drill.py）

模拟库：6 台 × 30 天 × 60 s 采样（生产 10 s/约 23 天；行数约生产
39%：metric 25.9 万 / disk 51.8 万 / process 64.8 万 / batches
13.0 万），2 挂载、每批 5 进程、cpu 正弦+噪声、ping 20% NULL。
流程：关保留查 history（24h/7d/30d/3m）+总览 → 开保留跑一轮 →
同查对照 → VACUUM → 再查。数字见 result.json，摘要：

| 项 | 清理前 | 清理后（未 VACUUM） | VACUUM 后 |
|---|---|---|---|
| 文件 | 393.3 MB | 393.5 MB（freelist 73652 页≈302 MB） | **84.6 MB（-78%）** |
| metric / disk 原始 | 259200 / 518400 | 60618 / 121236（7 天） | 同左 |
| process / batches | 648000 / 129600 | 43170（48 h）/ 30312（7 天） | 同左 |
| metric / disk 聚合 | 0 / 0 | 43032 / 86064（5m+1h 两档） | 同左 |
| history 30d 首查 | 0.271 s | 0.045 s | 0.059 s |
| history 3m 首查 | 0.157 s | 0.034 s | 0.069 s |
| history 24h / 7d 首查 | 0.074 / 0.112 s | 0.068 / 0.108 s | 0.022 / 0.029 s |
| 总览首查 | 0.139 s | 0.184 s | 0.008 s |

- 一轮保留（演练临时调高上限）：删 metric 198582 / disk 397164 /
  process 604830 / batches 99288 行，126 块，102 s（本机 1.5 核共享；
  生产首轮待删约 2.3 倍行数，缺省上限下分约 10 轮、每小时一轮）。
- 均值偏差（按桶号对齐、去边缘部分桶）：24h/7d 恰为 0（原始路径）；
  30d cpu mean 0.367 / max 1.455、mem mean 0.019、ping mean 0.122；
  3m cpu mean 0.172 / max 0.563。点数不变（501/167）。
- 总览清理后仍 6 台、最新批 points/processes 完整。
- 耗时为新进程首查但 OS 页缓存已热，非真冷缓存；生产冷查收益
  主要来自库体积与索引页数下降（freelist 页在 VACUUM 前仍占文件，
  冷读可能扫过，VACUUM 后最干净）。

## 7. 测试

`cargo test` 新增 6 个保留测试：封存只删过期且保留最新批/死机批、
聚合加权均值与原始 AVG 对照、幂等+迟到点只合并一次、5 分钟过期后
长范围读 1 小时档、死机复活不重复计数、配置缺省/钳制。全量测试结果
见交付摘要。
