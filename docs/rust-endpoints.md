> 现状注（2026-12-24）：Go 客户端已移除，现为 sh 客户端（双 cron 30 秒）；本文为历史记录，正文不逐句更新。

# Argus 服务端 Rust 重写：端点兼容清单与黑盒测试适配方案

> 子任务 A 产出（只写文档）。依据：`server/*.py` 全部（app/db/models/schemas/security/
> email_codes/settings/system_settings/status/version）、`tests/*.py`（13 文件 76 个
> test 函数）、`docs/rust-baseline.md`（v0.1.2，main 50413dd0）。
> 存储格式与框架隐含行为已用本地临时库实测（2026-12-24），标注「实测」处为实测结果，
> 其余为代码对照。Rust 版目标：同一 SQLite 库文件可直接接管、前端与 Agent 无感知。

## 0. 通用约定（所有端点先看这里）

### 0.1 鉴权四种，勿混

| 鉴权 | 头 | 校验 | 失败 |
|---|---|---|---|
| 无 | — | — | — |
| 登录用户 | `Authorization: Bearer <token>` | token 的 SHA-256 查 `user_sessions`（按 tenant），过期（30 天）或用户不存在/`is_active=false` 均拒 | 401 `{"detail":"未登录"}` |
| 管理员 | 同上 + `role=="admin"` | 先过登录校验再查角色 | 未登录 401 同上；非管理员 403 `{"detail":"需要管理员权限"}` |
| Agent | `X-Agent-Token: <token>`（缺省空串） | bootstrap token（一次性）或 agent token 的 SHA-256 比对（常数时间） | 401 `{"detail":"bad token"}` |
| 公开页 | 路径里的 `{token}` | 查 settings 里 `public_token` 明文值反查 tenant，且该 tenant `public_enabled=true` | 一律 404 `{"detail":"not found"}`（不泄露存在性） |

- Bearer 前缀大小写敏感：必须恰好 `"Bearer "` 开头，之后 strip 空白。无 token、
  格式不对、token 不存在、已过期、用户停用——五种情况**同一个** 401 文案。
- 登录会话 TTL 30 天（`SESSION_TTL`），每次登录/注册新建一行 session，旧 session
  不失效（改密码时才批量吊销，见 §1.7）。无登出端点。
- `X-Tenant-Id` 头：几乎所有端点都读，缺省/空串 → `"default"`。注意三处例外：
  change-password / change-email 用登录用户自身的 `tenant_id`（不读头）；
  公开页两端点不读头（tenant 由 token 反查）。租户隔离全靠每条查询带 tenant 过滤；
  `hosts.agent_id` 却是**全局唯一**（见 §3），跨租户同 agent_id 查不到对方的行
  （404），但新建时 agent_id 随机生成不会撞。
- ⚠️ `POST /api/hosts`（建机）**无鉴权**，任何人可建机拿 bootstrap token。
  这是现状，Rust 版照抄，不要顺手「修好」——前端添加机器流程依赖它。

### 0.2 错误信封与状态码

- 业务错误：`{"detail": "<中文文案>"}`，文案逐字见各端点（前端可能按文案展示，
  不许改字）。英文文案只有三处：`host not found`、`bad token`、`not found`，
  外加 install 脚本缺失时的 `install.sh not found` / `install.ps1 not found`。
- 参数校验失败（FastAPI/Pydantic）：422，`{"detail":[{"type":...,"loc":[...],
  "msg":...,"input":...,"ctx":{...}}]}`。Rust 版至少要做到状态码 422 一致；
  detail 数组的 `type/loc/msg` 英文措辞是 Pydantic 内部格式，前端不依赖
  （测试只断言状态码），可不逐字复刻，但要在验收时明确降级。
- 未知路径 404 `{"detail":"Not Found"}`；路径对方法错 405
  `{"detail":"Method Not Allowed"}`（实测 POST /health → 405）。
  尾斜杠不重定向：`GET /api/hosts/` → 404（实测，无 307）。
  `HEAD /health` → 404（实测，GET 路由不自动带 HEAD；静态文件 HEAD 正常）。
- Pydantic 强转（实测，Rust serde 默认更严，需显式放宽或接受差异）：
  数字字段收字符串 `"10"`/`"4.5"`、int 字段收 `10.0`、bool 字段收 `"yes"`、
  float 字段收 `"80"`；但 `30.5` 给 int 字段 → 422。多余字段默认忽略，
  **唯独** `PUT /api/settings/system` 的 body `extra="forbid"`，未知键 422。
  查询参数 `?deleted=1/true/false/0` 均可，`banana` → 422。
- JSON 数字：float 字段序列化带小数（`80.0`），int 字段整数。`null` 表示
  「无数据」，绝不造 0（多处刻意）。速率异常值（负/超限）走 §2.4
  拦截存 null，不整批拒绝。

### 0.3 时间戳三种格式并存（易漏，逐字复刻）

| 来源 | 格式 | 例 |
|---|---|---|
| `_iso_utc()`：总览/公开页/详情/status 的 `last_report_at`、`deleted_at`、points[].ts | ISO-8601 `T` 分隔 + `+00:00`（naive 按 UTC 补偏移；有微秒才带微秒） | `2026-12-24T04:02:17.348001+00:00` |
| history 的 points[].ts、disk_mounts[].points[].ts | SQLite 原始文本（**空格分隔**）+ 尾 `Z`，恒带 6 位微秒 | `2026-12-24 04:02:17.348001Z`（实测） |
| history 的 `from`/`to` | `datetime.isoformat()`，`T` + `+00:00`，带微秒 | `2026-12-24T03:02:17.364871+00:00` |
| UserOut.created_at | Pydantic 序列化 naive datetime，`T` 分隔、**无偏移后缀** | `2026-12-24T04:02:17.348001` |

前端靠这些格式 parse，Rust 版若统一成 RFC3339 `Z` 需先确认前端兼容；
最稳妥是逐处复刻上表。

### 0.4 启动副作用（lifespan）

进程启动时：`create_all`（建缺失的表与索引）+ `_ensure_host_lifecycle_columns`
（给老库补列、补 5 个复合索引，全部幂等，清单见 §3.4）。Rust 版启动必须做
同样的事，否则接管老库后 history 慢/列缺失报错。WAL + `synchronous=NORMAL`
在每条连接上设置（见 §3.5）。

### 0.5 框架自带端点（不在 29 个内，但现在存在）

FastAPI 自动挂了 `GET /docs`（Swagger UI，CDN 加载）、`GET /redoc`、
`GET /openapi.json`（title=Argus、version=APP_VERSION）。Rust 版默认没有；
是否保留需拍板（建议明确放弃并在验收说明，不要无声消失）。注意这三个路径
若被静态文件兜底会返回 404 JSON，行为变化可感知。

---

## 1. 29 端点逐个清单

编号与 `server/app.py` 中路由注册顺序一致（静态挂载在最后，见 §1.29 注）。

### 1.1 `GET /health` — 无鉴权
响应 200 `{"ok": true}`。无副作用。基线测速与保活都打它。

### 1.2 `GET /api/version` — 无鉴权
响应 200 `{"version": APP_VERSION}`。APP_VERSION 读仓库根 `VERSION` 文件
（strip 后非空才用），读不到/为空回退写死 `"0.2.0"`；进程启动时读一次
（模块级常量），改 VERSION 需重启。Rust 版部署形态若无 VERSION 文件，
须保证回退值与当前版一致或把版本号编译进二进制并同步发版流程。

### 1.3 `POST /api/auth/send-code` — 可选登录（见下）
请求：`email: str`（必填）、`purpose: str = "register"`。
校验顺序（顺序即文案优先级，照抄）：
- `purpose="change-email"`：须已登录（可选鉴权解析失败即视为未登录）
  → 401 `未登录`；邮箱格式 → 400 `邮箱格式不正确`；与当前邮箱相同
  （norm 后比）→ 400 `新邮箱与当前邮箱相同`；已被本租户他人占用
  → 409 `该邮箱已被使用`。
- `purpose="register"`：注册已关闭（本租户已有任一用户）→ 403 `注册已关闭`
  （**先查关闭再查邮箱格式**）；邮箱格式 → 400 `邮箱格式不正确`。
- 其他 purpose → 400 `不支持的用途`。
- 邮箱 norm：strip + 全小写，正则 `^[^@\s]+@[^@\s]+\.[^@\s]+$`。
发码规则（email_codes）：6 位数字（可带前导零），TTL 10 分钟，同
(tenant,email,purpose) 60 秒冷却 → 429 `发送太频繁，请稍后再试`；
同邮箱（跨 purpose）UTC 自然日内已发 ≥10 次 → 429
`今日验证码发送次数已达上限，请明天再试`。新码覆盖旧码（attempts 归零）。
副作用：写/更新 `email_codes` 一行（只存 SHA-256，见 §3.6）+ `email_code_log`
一行；发邮件（SMTP 或日志模式，见 §2.7）。**邮件发送抛异常时**：删掉刚写的
码行与最新一条发送日志，返回 502 `邮件发送失败，请稍后重试`（冷却与日限
不被失败发送占用）。成功 200 `{"sent": true}`。

### 1.4 `POST /api/auth/register` — 无鉴权，201
请求：`email`、`code`（恰 6 字符，否则 422）、`password`（8–128 字符）。
顺序：注册已关闭 → 403 `注册已关闭`（先于一切）；邮箱格式 → 400
`邮箱格式不正确`；验码失败 → 400，文案按内部错误映射：
无码/已消费 `验证码不存在或已失效，请重新获取`、过期 `验证码已过期，请重新获取`、
尝试次数耗尽 `验证码错误次数过多，请重新获取`、码错 `验证码不正确`。
验码语义：成功即删码行（一次性）；码错 attempts+1 并立即提交，第 5 次错
删行（之后再验报「不存在或已失效」）；过期删行。注意验码时 code 先 strip。
副作用：建用户（租户首个用户，`role="admin"`，PBKDF2 存密码）+ 建 session。
响应 201 `{"token": <明文 session token>, "user": UserOut}`，
UserOut = `{id, email, role, created_at}`（created_at 格式见 §0.3）。

### 1.5 `POST /api/auth/login` — 无鉴权
请求：`email`、`password`（1–128 字符）。邮箱 norm 失败、用户不存在、
`is_active=false`、密码错——全部 401 `邮箱或密码不正确`（防枚举，同文案）。
副作用：新建 session 行（旧 session 不动）。响应同 register（200）。

### 1.6 `GET /api/auth/me` — 登录
响应 UserOut。无副作用。

### 1.7 `POST /api/auth/change-password` — 登录
请求：`current_password`（1–128）、`new_password`（8–128）。
当前密码错 → 401 `当前密码不正确`。副作用：更新 PBKDF2 哈希；
**吊销该用户全部其他 session，只保留本次请求用的那个**（按请求头 token
哈希排除；理论上无头进不来此端点）。响应 200 `{"ok": true}`。

### 1.8 `POST /api/auth/change-email` — 登录
请求：`new_email`、`code`（恰 6 字符）。tenant 取用户自身（不读 X-Tenant-Id）。
顺序：格式 400 `邮箱格式不正确` → 与当前相同 400 `新邮箱与当前邮箱相同`
→ 被占用 409 `该邮箱已被使用` → 验码（purpose=`change-email`，文案映射
同 §1.4）。副作用：改 `users.email`；**session 不失效**（按 token 不按邮箱）。
响应 200 UserOut（新邮箱）。

### 1.9 `POST /api/admin/users` — 管理员，201
请求：`email`、`password`（8–128）、`role = "user"`。
顺序：格式 400 `邮箱格式不正确` → role 不在 {user,admin} 400 `角色不正确`
→ 本租户邮箱已存在 409 `邮箱已存在`（注意与 §1.3/1.8 的「该邮箱已被使用」
文案不同，照抄）。副作用：建用户（不建 session、不发邮件）。响应 201 UserOut。

### 1.10 `GET /api/settings/intervals` — 登录（任何角色可读）
响应 `{"sample_interval_sec": int, "report_interval_sec": int}`，
缺省 10/120。读 settings 表两键；存的值解析失败或组合不合法（见下）
→ 整体回退缺省 10/120（不报错）。

### 1.11 `PUT /api/settings/intervals` — 管理员
请求同上两字段（必填 int）。校验：sample 2–60，否则 400
`采样间隔须在 2–60 秒之间`；report 30–300，否则 400
`上报间隔须在 30–300 秒之间`；report 须为 sample 整数倍，否则 400
`上报间隔必须是采样间隔的整数倍`（文案含全角破折号 `–`，照抄）。
副作用：upsert settings 两键（字符串存）。响应 200 回显请求体本身。
Agent 在下次 report 响应里拿到新值（§1.16），无推送。

### 1.12 `GET /api/settings/system` — 登录（任何角色可读）
响应 SystemSettings 全字段（缺省值见 §2.6 表）+ `public_url`：
仅当 `public_enabled=true` 且已有 public token 时为
`<public_centre_url>/public/<token>`（域名自动识别 §2.1），否则 `null`。
**token 本身永不单独返回**，只出现在 public_url 里。存量值解析失败
按字段回退缺省（bool 认 `1/true/yes/on`，大小写不敏感）。

### 1.13 `PUT /api/settings/system` — 管理员
请求：SystemSettingsUpdate，17 个可选字段（§2.6），未知键 422（extra=forbid）。
**部分更新**：只改 body 里出现的字段（`exclude_unset` 语义；显式传 `null`
算「出现」，但校验会因类型不对报 400——Rust 版需区分缺失与 null）。
校验（400，文案逐字）：未知项 `未知设置项：{name}`（API 层先被 422 拦，
此文案实际走不到，保留逻辑即可）；bool 字段非 bool `{name} 须为 true/false`；
int 字段非 int（bool 也算非 int）`{name} 须为整数`、越界
`{name} 须在 {lo}–{hi} 之间`；num 字段非数字 `{name} 须为数字`、越界同上；
合并后 warn≥crit（cpu/mem/disk 任一）`{metric} 的告警上限须大于下限`
（metric 为英文 cpu/mem/disk；按「现值+patch」合并校验，只降 crit 也会被拦）。
注意 Pydantic 先强转（`"yes"`→true、`"80"`→80.0），校验看到的是强转后值。
副作用：upsert settings 各键（bool 存 `"1"/"0"`，数字存 `str(value)`，
如 70.0 存 `"70.0"`）；若本次 `public_enabled=true` 且尚无 token，
**先铸 token**（`secrets.token_hex(16)`，32 位小写 hex，明文存 settings
`public_token` 键）再写设置。关公开页不删 token，只是所有公开端点 404，
再开恢复同一链接（除非 regenerate）。响应同 §1.12。
⚠️ 本端点只是**存配置**：告警引擎、Agent 侧 monitor 开关均未实现，
Rust 版不要顺手实现出行为差异。

### 1.14 `POST /api/settings/system/public/regenerate` — 管理员
公开页未开 → 400 `公开状态页未开启`。副作用：换新 token（旧链接立即失效）。
响应同 §1.12（含新 public_url）。

### 1.15 `POST /api/hosts` — **无鉴权**，201
请求：`name`（1–128 字符）、`os=""`、`arch=""`、`cpu_cores=0`、
`mem_total_gb=0.0`、`metric_scope="host"`（非 `host`/`container` 的值
**静默归一为 `host`**，不报错）。
副作用：建 host 行，`agent_id="agt_"+16位hex`（8 字节随机），
bootstrap token = `secrets.token_urlsafe(24)`（32 字符 URL-safe），
只存其 SHA-256；`bootstrap_used=false`、`agent_token_hash=""`，
间隔缺省 sample=10/report=120，`created_at=now(UTC)`。
响应 201 `{"agent_id","name","bootstrap_token"（明文，仅此一次）,
"install_command"}`，install_command 生成见 §2.2。

### 1.16 `POST /api/hosts/{agent_id}/report` — Agent token
请求头 `X-Agent-Token`；body ReportBatch：
`batch_id`（1–64 字符，必填）、`agent_version=""`、`restart_count=0`、
`upgrade_status=""`、`spool_backlog=0`、`host_info=null|HostInfo`、
`points`（≤120，缺省 []）、`processes`（≤10，缺省 []）。
MetricSample：`ts`（datetime，必填）、17 个可空 float
（cpu_pct/cpu_user_pct/cpu_system_pct/mem_pct/mem_used_gb/swap_pct/
load1/load5/load15/steal_pct/iowait_pct/net_rx_mbps/net_tx_mbps/
disk_read_mbps/disk_write_mbps/ping_ms/ping_loss_pct）、
`uptime_sec`（可空 int）、`disks`（缺省 []，每项 mount 必填、pct 必填、
used_gb/total_gb 缺省 0）。
HostInfo：hostname/os/platform/platform_version/cpu_model（字符串缺省 ""）、
cpu_cores/cpu_threads（int 缺省 0）、cpu_mhz/mem_total_gb/swap_total_gb
（float 缺省 0）——其中 os/platform/platform_version **服务端不落库**，收下即弃。
ProcessSample：pid/name 必填，cpu_pct/mem_mb 缺省 0。

处理顺序（每步都影响副作用，照抄）：
1. 按 (tenant, agent_id) 查 host，不存在 → 404 `host not found`
   （**先查存在再验 token**，未知 id 不验 token）。
2. 验 token：未用过的 bootstrap token 命中 → 消费它（`bootstrap_used=true`）、
   铸新 agent token（明文随响应返回 `agent_token`，只存哈希）；
   agent token 命中 → `agent_token=null`；都不命中 → 401 `bad token`。
   注意：bootstrap 消费的落库时机——后续所有分支（已删/重复/正常）都会
   commit，所以「首报同时是重复批次/机器已删」也会消费 bootstrap 并发新 token。
3. 读全局间隔（§1.10 逻辑），**每个分支的响应都带**
   `sample_interval_sec/report_interval_sec/desired_version`（§2.3 灰度）。
4. host 已软删 → 不存任何点，commit（仅 bootstrap 消费），响应
   `{accepted:false, duplicate:false, points_stored:0, agent_token,
   desired_version, sample_interval_sec, report_interval_sec,
   action:"delete"}`（Agent 据此自毁，见 §2.5）。
5. (tenant,host,batch_id) 已存在 → 幂等重复：不存点，commit（仅 bootstrap
   消费），响应 `accepted:true, duplicate:true, points_stored:0, …,
   action:"none"`。**不更新** last_report_at 等 host 字段。
6. 正常：写 metric_batches 一行（point_count=len(points)）；逐点写
   metric_points（snap 过滤与速率拦截见 §2.4；worst disk = 过滤后 pct
   最大挂载，**并列时取先出现者**——Python max 取首个最大值；无可用挂载
   则 disk_* 四字段全 null）；逐挂载写 disk_points；processes 逐行写
   process_points（ts 取 points 末点 ts，points 为空取服务端 now）。
   更新 host：`last_report_at=now(UTC)`；`agent_version` 非空才覆盖；
   `last_report_ip` = X-Forwarded-For 首跳（strip），无则直连 peer IP，
   结果为空则保留旧值；host_info 非空时逐字段「新值真值才覆盖」
   （空串/0 不覆盖旧值，含 cpu_cores/mem_total_gb）；
   `sample/report_interval_sec` 记为本次下发值（离线判定用）；
   `upgrade_status` 仅当以 `upgrade_failed:` 开头才落库（普通上报不清旧事件）；
   `restart_count/spool_backlog` 无条件覆盖（缺省 0 也覆盖）。
   全部一个事务 commit。响应 `accepted:true, duplicate:false,
   points_stored=len(points), agent_token, desired_version,
   sample_interval_sec, report_interval_sec, action:"none"`。
空 points 批次合法（points_stored=0，仍更新 host 字段与 last_report_at）。
points 的 ts 带时区偏移时存储行为见 §3.5 大坑。

### 1.17 `POST /api/hosts/{agent_id}/reissue-install` — 登录
不存在或已软删 → 404 `host not found`。副作用：铸新 bootstrap token、
`bootstrap_used=false`、**`agent_token_hash=""`（旧 agent token 立即失效）**；
agent_id/name 不变。响应同 §1.15（200，非 201），install_command 按本次
请求重新识别域名。

### 1.18 `PUT /api/hosts/{agent_id}` — 登录
请求 `name`（1–64 字符，注意比建机时 128 更严）。不存在/已删 → 404
`host not found`。副作用：`name=name.strip()`（strip 后可为空串也照存，
校验只看 strip 前长度）。响应 `{"agent_id","name"}`。

### 1.19 `DELETE /api/hosts/{agent_id}` — 登录
软删：`deleted=true, deleted_at=now, cleanup_confirmed=false`。
**未知 id、已删 id、正常删，三种情况响应完全相同**：
200 `{"deleted": true, "agent_id": <路径值>}`（防枚举，勿改）。
不删任何历史数据行。

### 1.20 `POST /api/hosts/{agent_id}/cleanup-confirm` — Agent token
Agent 自毁前最后一报。未知 id → 404 `host not found`（此处与 §1.19 不同，
会泄露存在性，照抄）；验 token（bootstrap 未用时命中也会被消费并铸
agent token，但**响应不返回新 token**，铸了即弃）；仅当
`deleted && !cleanup_confirmed` 时置 `cleanup_confirmed=true` 并 commit，
其余情况（未删/已确认）无副作用。恒响应 200 `{"ok": true}`，幂等。

### 1.21 `GET /api/hosts` — 登录
查询参数 `deleted: bool = false`（`?deleted=1` 看已删列表）。
响应 `{"hosts": [row…], "total": n, "sample_interval_sec",
"report_interval_sec"}`（间隔为当前全局值，非各机记录值）。
row 字段（顺序即代码顺序，前端按名取）：
`agent_id, name, os, arch, status, metric_scope, cpu_pct, mem_pct,
disk_pct, disk_mount, net_rx_mbps, net_tx_mbps, load1, load5, load15,
uptime_sec, agent_version, upgrade_status, last_report_ip（空串→null）,
swap_pct, disk_read_mbps, disk_write_mbps, cpu_cores（0→null）,
cpu_model（""→null）, mem_total_gb（0→null）, swap_total_gb（0→null）,
disk_total_gb, batch_id, points, processes, last_report_at,
deleted, deleted_at, cleanup_confirmed`。
- 标量（cpu/mem/disk/net/load/uptime/swap/disk IO/disk_total）取
  **最新批次的最后一个点**（与回放 points 末点一致）；从未上报全 null。
- 「最新批次」= 按 `metric_batches.received_at DESC, id DESC` 的第一批
  （接收顺序，非 ts 最大；补发旧批次不抢位）。points = 该批 metric_points
  按 `ts ASC, id ASC` **截前 12 个**，每点字段：`ts（§0.3 格式一）,
  cpu_pct, mem_pct, disk_pct, disk_mount, net_rx_mbps, net_tx_mbps,
  load1, load5, load15, uptime_sec, swap_pct, disk_read_mbps,
  disk_write_mbps, disk_total_gb`。无批次时 batch_id=null、points=[]。
- processes = 最新批次的 process_points 按 `cpu_pct DESC` 全量
  （`{pid,name,cpu_pct,mem_mb}`），无批次为 []。
- status 计算见 §2.8。排序：status 序 Offline<Critical<Warning<Normal，
  同级按 last_report_at 字符串升序（null 当 ""，排最前）。
- 性能注：逐机 3 条查询（N+1），6 台无碍；Rust 版可优化但结果须一致，
  尤其「最新批次」与截断语义。

### 1.22 `GET /api/hosts/{agent_id}/status` — **无鉴权**（公开探活）
不存在/已删 → 404 `host not found`。响应
`{"agent_id","online": bool,"last_report_at"}`，
online = status（只看 last_report_at 与该机 report_interval，指标传 null）
≠ Offline。安装脚本靠它确认本机已上报；不含指标/token。

### 1.23 `GET /api/hosts/{agent_id}` — 登录（详情）
不存在/已删 → 404 `host not found`。响应：
`agent_id, name, os, arch, status, metric_scope, agent_version,
upgrade_status, restart_count, spool_backlog, last_report_at,
last_report_ip（空→null）, host_info{hostname,cpu_model,cpu_cores,
cpu_threads,cpu_mhz,mem_total_gb,swap_total_gb}（0/""→null）,
cpu{avg,max,latest,p95}, latest{cpu_pct,mem_pct,disk_pct,disk_mount,
load1,load5,load15,uptime_sec}`。
cpu 统计与 latest 取**最近 720 个点**（`ts DESC LIMIT 720` 后反转；
注意只按 ts 排，并列顺序未定义）：avg/max/latest/p95 只算非 null 的
cpu_pct（latest = 720 点内最后一个非 null 值，不一定是最新点的值；
latest.* 标量则取最新点本身）。p95 = 最近秩：排序后第
`ceil(0.95*n)` 个（1-indexed）。无点时 cpu 四值与 latest 全 null。
status 用最新点的 cpu/mem/disk。

### 1.24 `GET /api/hosts/{agent_id}/history` — 登录
查询参数 `range = "3h"`，合法值与秒数：1h/3h/6h/12h/24h/72h/7d/15d/30d/
3m(=90d)/6m(=180d)/1y(=365d)/3y/6y；非法 → 400 `不支持的时间范围`
（**先查 host 存在/已删 404，再查 range**）。
响应 `{agent_id, range, from, to, bucket_sec, points, mounts, disk_mounts}`：
- 窗口 `[now-range_sec, now]`，只按 `ts >= start` 过滤（无上界，未来点也进）。
- 分桶：`bucket_sec = max(120, ceil(range_sec/500))`，即 ≤16.7h 的范围
  恒 120s，更长范围桶宽=range/500 上取整（7d→1210s、30d→5184s、
  1y→63072s、6y→378432s），点数 ≤~500。桶号 =
  `CAST((julianday(ts)-2440587.5)*86400/bucket AS INTEGER)`
  （epoch 秒整除，向零截断；ts 恒为正无差异）。空桶不出现（前端留缺口，
  不补点不连线）。
- points 每桶一行：`ts` = 桶内 `MIN(ts)` 原始文本 + `Z`（§0.3 格式二），
  加 18 个指标的桶内 AVG：cpu_pct, cpu_user_pct, cpu_system_pct,
  steal_pct, iowait_pct, mem_pct, mem_used_gb, swap_pct, load1, load5,
  load15, net_rx_mbps, net_tx_mbps, disk_pct, disk_read_mbps,
  disk_write_mbps, ping_ms, ping_loss_pct。AVG 忽略 null；桶内全 null
  则该字段 null。按桶号升序。
- mounts：最新批次（§1.21 定义）每挂载最新一行
  `{mount,pct,used_gb,total_gb}`，按 pct 降序；无批次 []。
  （取法：该批 disk_points 按 ts DESC,id DESC 扫描，每 mount 首见者胜。）
- disk_mounts：disk_points 同窗口同分桶，按 mount 分组
  `[{mount, points:[{ts（格式二）, pct=AVG}]}]`；组顺序为 SQL
  `ORDER BY mount, b` 的首见序（mount 字典序）。
- 缓存：进程内 dict，键 `(tenant, host_id, range, 最新batch_id)`，
  TTL 60s，上限 512 条 FIFO 淘汰（满时删最旧一条再插入；命中不刷新
  顺序与时间戳）。缓存只存 points/mounts/disk_mounts/bucket_sec，
  from/to 每响应现算。新批次到达即换键，不会被旧缓存遮住；
  同批次内数据不变故 60s 内结果恒定。Rust 版须保留等价语义
  （尤其 batch_id 入键），实现可换。
- 实现注：主序列与 disk 两条聚合 SQL 并发跑（2 线程池、各自连接）；
  这是性能手段非语义，Rust 版单查也行，但月级数据两条各 ~0.8s，
  冷缓存总览 23s 的教训在基线文档，勿串行化到更慢。

### 1.25 `GET /api/public/{token}/hosts` — 公开 token
token 无效或公开页未开 → 404 `not found`。响应
`{"hosts":[row…],"sample_interval_sec","report_interval_sec"}`，
只含未删机器，排序同 §1.21。row 字段（**故意瘦身**，勿加）：
`agent_id, name, os, status, cpu_pct, mem_pct, disk_pct, disk_mount,
net_rx_mbps, net_tx_mbps, load1, load5, load15, uptime_sec, batch_id,
points（同 §1.21 的 12 点形状）, last_report_at`。
无 IP、无 agent_version、无 processes、无规格、无 arch/metric_scope。

### 1.26 `GET /public/{token}` — 公开 token
校验同 §1.25，失败 404 `not found`（JSON）。成功返回 web/index.html
文件（`text/html`）；index.html 不存在也 404 `not found`。
注意：有效 token 才回退到 SPA 首页；无效 token **不**回退（见 §2.9）。

### 1.27 `GET /` — 无鉴权
web/index.html 存在 → 返回它（text/html）；不存在 → 200 纯文本提示
「Argus 中心端已运行，前端尚未部署（web/index.html 不存在）。API 见
/api/version、/api/hosts，安装脚本见 /install.sh、/install.ps1。」
（永不报错，照抄文案。）

### 1.28 `GET /install.sh` / `GET /install.ps1` — 无鉴权
返回 scripts/ 下对应文件；sh 的 media_type `text/x-sh`、ps1 为
`text/plain`，均带 `Content-Disposition: attachment; filename=...`
（FileResponse filename 参数行为）。文件缺失 → 404
`install.sh not found` / `install.ps1 not found`。
注册顺序在静态挂载之前，否则会被 web/ 同名文件抢走。

### 1.29 静态文件兜底 `GET /{path}`（挂载，非 @app 路由；29 端点之外第 30 个面）
web/ 目录存在时以 StaticFiles(html=True) 挂在 `/`，**最后**匹配：
- web/ 下真实文件直接返回（/app.js、/style.css、/index.html 等），
  content-type 按扩展名（.js → `text/javascript; charset=utf-8` 实测）。
- `.js`/`.css` 响应加 `Cache-Control: no-cache`（含 304 响应也加；
  其余文件不加）。ETag/Last-Modified/条件请求由框架处理，
  Rust 版须支持 If-None-Match/If-Modified-Since 回 304，否则 no-cache
  每次全量下载。
- 目录路径回退该目录 index.html（html=True）；文件不存在 → 404
  `{"detail":"Not Found"}`，**不回退 SPA 首页**（未知 API 路径同理 404）。
- 路径穿越由框架拦截。web/ 不存在则不挂载，未知路径全 404（`GET /`
  仍走 §1.27 提示文案）。

---

## 2. 跨端点易漏细节

### 2.1 域名自动识别 public_centre_url（install 命令与 public_url 共用）

优先级，逐级回退（security.py）：
1. env `ARGUS_PUBLIC_URL` 非空 → strip + 去尾 `/` 后直接用（不校验格式）。
2. 请求 Host 头非空且**非本地地址** → `{scheme}://{host}`，host 原样保留
   （含端口）；scheme = `X-Forwarded-Proto` 首段（逗号分隔取首、strip），
   为空则用请求自身 scheme。注意 X-Forwarded-Proto 不校验取值，原样拼。
3. Host 是本地地址（见下）或为空 → 依次看 `Origin`、`Referer` 头：
   解析出 scheme∈{http,https} 且有 netloc 时取 `{scheme}://{netloc}`
   （丢 path/query/fragment，netloc 含端口原样保留）；解析失败/不合规跳过。
4. 全无 → 写死 `http://127.0.0.1:7000`。

「本地地址」判定 `_host_is_local`：取 Host 冒号前段、去 `[]`、小写；
空或 `localhost` → 本地；能解析为 IP 且 is_loopback/is_private/
is_link_local → 本地；解析不了（域名）→ 非本地。注意：公网 IP 字面量
Host 算非本地（直接用）；`testserver` 这类无点主机名也算非本地。
Origin/Referer 回退**不查**其 host 是否本地（Origin 是 127.0.0.1 也照用）。
无请求上下文（内部调用）且无 env → `http://127.0.0.1:7000`。

### 2.2 install 命令生成

`curl -fsSL {base}/install.sh | bash -s -- --centre {base} {agent_id} {token}`
——base 出现两次（§2.1 结果），**不加 sudo**（脚本内自查 root），
token/agent_id 明文拼入（均为 URL-safe/hex 字符集，无需转义）。
§1.15 与 §1.17 共用；ps1 无对应命令生成（Windows 命令由前端拼，勿臆造）。

### 2.3 DesiredVersion 灰度（report 响应 desired_version）

- desired = env `ARGUS_DESIRED_AGENT_VERSION`（strip 后非空）否则 APP_VERSION；
  每次请求现读 env（改 env 不重启即生效——Rust 版若启动时读，行为差异
  仅在运维改 env 不重启场景，测试适配见 §5）。
- pct = env `ARGUS_ROLLOUT_PERCENT`，缺省 100；非整数 → 100；
  clamp 到 [0,100]。同样每请求现读。
- pct≥100 → desired；pct≤0 → 本机上报的 agent_version（为空则 desired）；
  0<pct<100 → bucket = `SHA256(agent_id 的 UTF-8) 十六进制前 8 位
  按 16 进制整数 % 100`，bucket<pct → desired，否则同 pct≤0 分支。
  同一 agent_id 结果恒定（稳定分桶，Rust 版哈希口径必须逐字一致，
  否则灰度名单漂移）。
- 三个 report 分支（正常/重复/已删）都下发 desired_version 与间隔。

### 2.4 上报数据清洗（入库前，report 内）

- **snap 过滤**：mount 恰为 `/snap` 或以 `/snap/` 开头 → 该挂载整行丢弃
  （不进 disk_points、不参与 worst）。`/snapshot` 不滤。只按路径，
  不看 fstype（Agent 侧另有 fstype 过滤，老 Agent 靠这里兜底）。
  过滤后无挂载 → disk_* 全 null（前端 N/A），不造 0。
- **>10Tbps 拦截**：net_rx/net_tx/disk_read/disk_write 四个速率字段
  过 `sanitize_rate_mbps`：null→null；负数/NaN/Inf/>10,000,000 Mbps
  （=10 Tbps，**等于**上限保留）→ 存 null；其余原样。只废该字段，
  整批照常入库。cpu/mem 等百分比字段**不做**范围清洗（>100 照存）。
- worst disk 并列取首个（§1.16）；disk_points 只存过滤后挂载。

### 2.5 软删与 Agent 自毁链

`DELETE`（§1.19）只置标志 → Agent 下次 report 收到 `action:"delete"`
且点不入库 → Agent 自删后打 cleanup-confirm（§1.20）置
`cleanup_confirmed` → 已删列表 `?deleted=1` 可见全过程状态。
已删机器：详情/history/status/reissue/rename 全 404；公开页不出现；
report 仍验 token（bootstrap 仍可被消费，见 §1.16 步 2/4）；
行与全部历史点永不物理删除。reissue 不能复活已删机器。

### 2.6 系统设置字段表（§1.12/1.13 的 17 字段）

| 字段 | 类型 | 范围 | 缺省 |
|---|---|---|---|
| mail_freq_min | int | 1–1440 | 30 |
| alert_debounce_min | int | 0–1440 | 3 |
| alert_dedup_min | int | 0–1440 | 30 |
| alert_rate_per_min | int | 1–1000 | 10 |
| alert_rate_per_hour | int | 1–10000 | 100 |
| alert_{cpu,mem,disk}_warn | num | 0–100 | 80 |
| alert_{cpu,mem,disk}_crit | num | 0–100 | 95 |
| monitor_{cpu,mem,disk,net,load,processes} | bool | — | true |
| public_enabled | bool | — | false |

响应里 num 字段恒为 float（80.0）；int 字段 int。存储编码见 §3.6。
间隔两键（sample/report_interval_sec）与系统设置同表不同键，互不干扰；
`public_token` 也是同表一键（明文）。

### 2.7 邮件验证码（§1.3/1.4/1.8 共用）

- 真发条件：`EMAIL_AUTH=1` **且** `SMTP_HOST` 非空；否则**日志模式**：
  验证码明文打服务端日志（logger `argus.email`，WARNING 级，
  格式 `[email-code] to={email} purpose={purpose} code={code} (log mode)`）。
  真发时绝不打码。Rust 版日志格式若变，黑盒测试抓码方式随之变（§5）。
- 邮件内容：主题 `【Argus 百眼】验证码`，正文
  `您的验证码是：{code}\n\n验证码 10 分钟内有效，请勿泄露给他人。\n如非本人操作，请忽略本邮件。\n`，
  From=SMTP_FROM、To=收件人。`SMTP_SSL` 真 → SMTPS 直连；
  假 → 明文连接后 STARTTLS。SMTP_USER 非空才 login。超时 15s。
- 规则：6 位数字、TTL 10 分钟、冷却 60s（按码行 created_at）、
  日限 10 次/邮箱（UTC 自然日、跨 purpose、按发送日志计数）、
  验码错 5 次作废。冷却/日限的判定在生成新码之前；被限流时不写任何行。
- 配置在**进程启动时**读 env（模块级常量），改 SMTP 须重启（与 §2.3 相反）。

### 2.8 status 计算（总览/公开/详情/status 共用）

- last_report_at 为 null，或距今 > `max(180, 3×该机report_interval_sec)`
  秒（interval 为 0/null 时按 120）→ `Offline`。恰等于阈值不算离线
  （严格大于）。naive 时间按 UTC 理解。
- 否则 cpu/mem/disk 任一 ≥80 → `Critical`；任一 ≥50 → `Warning`；
  否则 `Normal`。50/80 含界。null 指标跳过（全 null 且刚上报 → Normal）。
- 这是展示阈值，与 §2.6 的 alert 阈值（80/95）无关，勿混。
- 排序序：Offline 0、Critical 1、Warning 2、Normal 3。

### 2.9 静态与公开页回退关系

路由匹配顺序：29 个显式路由（含 `/`、`/install.sh`、`/install.ps1`、
`/public/{token}`）先于静态挂载。`/public/{token}` 校验通过才返回
index.html，失败 JSON 404——**不是** SPA 通配回退；任意未知路径
（/foo、/api/不存在）都是 404 JSON，不回首页。前端是单页无路由，
刷新只发生在 `/` 与 `/public/{token}` 两处。

### 2.10 令牌与 ID 格式（新铸时）

| 物件 | 格式 |
|---|---|
| agent_id | `agt_` + 16 位小写 hex（8 随机字节） |
| bootstrap / agent / session token | `secrets.token_urlsafe(24)`：32 字符 `[A-Za-z0-9_-]` |
| public token | `secrets.token_hex(16)`：32 位小写 hex |
| 验证码 | 6 位数字，`%06d`（前导零保留） |

明文只在铸造响应出现一次（public token 例外：明文存库、经 public_url
反复下发）。其余只存 SHA-256 hex（§3.6）。

---

## 3. DB schema 清单（SQLite，10 表）

### 3.1 表与列

类型为 SQLAlchemy 声明（SQLite 实际亲和类型见 §3.5）。`NN`=NOT NULL。
除标注可空外全部 NN。**默认值全是 Python 侧 default，DDL 里无 DEFAULT**
（老库补列的 ALTER 除外，§3.4）——Rust 版 INSERT 必须自己填齐所有 NN 列，
不能指望 DB 默认值。

**hosts**：id INTEGER PK；tenant_id VARCHAR(64) 默认 'default'；
agent_id VARCHAR(64) **全局唯一**；name VARCHAR(128)；os VARCHAR(64) 默认 ''；
arch VARCHAR(32) 默认 ''；cpu_cores INTEGER 默认 0；mem_total_gb FLOAT 默认 0.0；
metric_scope VARCHAR(16) 默认 'host'；hostname VARCHAR(128) 默认 ''；
cpu_model VARCHAR(128) 默认 ''；cpu_threads INTEGER 默认 0；
cpu_mhz FLOAT 默认 0.0；swap_total_gb FLOAT 默认 0.0；
last_report_ip VARCHAR(64) 默认 ''；bootstrap_token_hash VARCHAR(64) 默认 ''；
bootstrap_used BOOLEAN 默认 false；agent_token_hash VARCHAR(64) 默认 ''；
agent_version VARCHAR(32) 默认 ''；upgrade_status VARCHAR(64) 默认 ''；
restart_count INTEGER 默认 0；spool_backlog INTEGER 默认 0；
report_interval_sec INTEGER 默认 120；sample_interval_sec INTEGER 默认 10；
last_report_at DATETIME 可空；deleted BOOLEAN 默认 false；
deleted_at DATETIME 可空；cleanup_confirmed BOOLEAN 默认 false；
created_at DATETIME 默认 now(UTC)。
（注：models.py 里 cpu_cores 声明了两次，后者覆盖前者，实际一列。）

**metric_batches**：id PK；tenant_id VARCHAR(64)；host_id INTEGER FK→hosts.id；
batch_id VARCHAR(64)；point_count INTEGER 默认 0；
received_at DATETIME 默认 now(UTC)。唯一约束 (tenant_id,host_id,batch_id)。

**metric_points**：id PK；tenant_id VARCHAR(64)；host_id FK；batch_id VARCHAR(64)；
ts DATETIME；以下 FLOAT 全部可空：cpu_pct, cpu_user_pct, cpu_system_pct,
mem_pct, mem_used_gb, swap_pct, load1, load5, load15, steal_pct, iowait_pct,
net_rx_mbps, net_tx_mbps, disk_read_mbps, disk_write_mbps, ping_ms,
ping_loss_pct, disk_pct, disk_used_gb, disk_total_gb；
uptime_sec INTEGER 可空；disk_mount VARCHAR(128) 可空。

**disk_points**：id PK；tenant_id；host_id FK；batch_id；ts DATETIME；
mount VARCHAR(128)；pct/used_gb/total_gb FLOAT（NN）。

**process_points**：id PK；tenant_id；host_id FK；batch_id；ts DATETIME；
pid INTEGER；name VARCHAR(128)；cpu_pct/mem_mb FLOAT（NN）。

**settings**：复合 PK (tenant_id VARCHAR(64) 默认 'default', key VARCHAR(64))；
value VARCHAR(256) 默认 ''。键：sample_interval_sec、report_interval_sec、
§2.6 的 17 字段名、public_token。

**users**：id PK；tenant_id VARCHAR(64) 默认 'default'；email VARCHAR(128)；
password_hash VARCHAR(256)；role VARCHAR(16) 默认 'user'；
is_active BOOLEAN 默认 true；created_at DATETIME 默认 now(UTC)。
唯一约束 (tenant_id,email)。

**email_codes**：id PK；tenant_id 默认 'default'；email VARCHAR(128)；
purpose VARCHAR(32) 默认 'register'；code_hash VARCHAR(64)；
expires_at DATETIME；attempts INTEGER 默认 0；created_at 默认 now(UTC)。
唯一约束 (tenant_id,email,purpose)。

**email_code_log**：id PK；tenant_id 默认 'default'；email；
purpose VARCHAR(32) 默认 'register'；sent_at DATETIME 默认 now(UTC)。

**user_sessions**：id PK；tenant_id 默认 'default'；user_id INTEGER FK→users.id；
token_hash VARCHAR(64)；expires_at DATETIME；created_at 默认 now(UTC)。
（无唯一约束；token_hash 有普通索引。）

### 3.2 索引（create_all 新建库时共 35 个含自动索引，与基线生产数一致）

- 单列索引 `ix_{表}_{列}`：hosts(tenant_id)、hosts(agent_id，**UNIQUE**)；
  metric_batches/metric_points/disk_points/process_points 各
  (tenant_id)、(host_id)、(batch_id)，后三者另加 (ts)；
  users(tenant_id)、users(email)；email_codes/email_code_log 各
  (tenant_id)、(email)；user_sessions(tenant_id)、(user_id)、(token_hash)。
- 复合索引 5 个：ix_metric_points_tenant_host_ts (tenant_id,host_id,ts)、
  ix_metric_points_tenant_host_batch_ts (tenant_id,host_id,batch_id,ts)、
  ix_disk_points_tenant_host_ts、ix_disk_points_tenant_host_batch_ts（同构）、
  ix_metric_batches_tenant_host_received (tenant_id,host_id,received_at)。
- 唯一约束自动索引：users(tenant_id,email)、email_codes(tenant_id,email,purpose)、
  metric_batches(tenant_id,host_id,batch_id)、settings 复合 PK。
- process_points 无复合索引（靠 batch_id 单列索引查最新批进程）。

### 3.3 外键

声明了 FK（host_id→hosts.id、user_id→users.id）但连接未开
`PRAGMA foreign_keys`（实测 =0），**不强制**。Rust 版保持不开，
否则老库若有孤儿行会写失败；也不要加级联删除（软删语义）。

### 3.4 老库补列/补索引（启动时幂等执行，§0.4）

hosts 缺列则 ALTER ADD：deleted BOOLEAN NN DEFAULT 0、deleted_at DATETIME、
cleanup_confirmed BOOLEAN NN DEFAULT 0、upgrade_status VARCHAR(64) NN DEFAULT ''、
hostname VARCHAR(128) NN DEFAULT ''、cpu_model VARCHAR(128) NN DEFAULT ''、
cpu_cores INTEGER NN DEFAULT 0、cpu_threads INTEGER NN DEFAULT 0、
cpu_mhz FLOAT NN DEFAULT 0、swap_total_gb FLOAT NN DEFAULT 0、
last_report_ip VARCHAR(64) NN DEFAULT ''。
metric_points 缺列则加 cpu_user_pct/cpu_system_pct FLOAT（可空）。
5 个复合索引 `CREATE INDEX IF NOT EXISTS`。其余表/列不补
（老库若缺整表，create_all 补建）。Rust 版启动照做，顺序：先建表后补列补索引。

### 3.5 存储格式（实测，Rust 版读写必须兼容）

- **datetime**：SQLAlchemy SQLite DATETIME 存 **TEXT**
  `YYYY-MM-DD HH:MM:SS.ffffff`（空格分隔、恒 6 位微秒、无时区标记）。
  ⚠️ 大坑：写入时**直接丢弃 tzinfo、不做时区换算**（实测 +08:00 的
  12:00 存成 `12:00:00.000000`，不是 UTC 04:00）。服务端自己写的
  时间全是 UTC aware，落库即 UTC 墙钟，读回 naive 按 UTC 理解，自洽；
  但 Agent 上报 points.ts 若带非 UTC 偏移（如 +08:00），存的是其本地
  墙钟，后续 history/回放会整体偏移。现网 Agent 发 UTC 故未爆。
  Rust 版决策点：逐字复刻「丢 tz 存墙钟」最兼容（含 history 的
  julianday 分桶与 MIN(ts) 文本比较都依赖此格式）；若改为先换算 UTC
  再存，对现网数据无差异、对带偏移的假想 Agent 是修正——须明确拍板，
  不能无声改变。读侧必须能解析无微秒变体（老数据/手工改库可能出现
  `YYYY-MM-DD HH:MM:SS`），history 的 `ts+"Z"` 拼接对两种都成立。
- **布尔**：INTEGER 0/1（typeof 实测 integer）。读侧非 0 即真
  （SQLAlchemy 行为）；写侧只写 0/1。
- **FLOAT**：SQLite REAL（IEEE754 double）；INTEGER 列存整数；
  VARCHAR(n) 长度**不强制**（SQLite 亲和），超长字符串照存——
  长度约束只在 API 校验层，Rust 版不要在 DB 层加严。
- **settings.value**：一律 TEXT。间隔存十进制字符串；系统设置 bool
  存 `"1"/"0"`、int 存 `str(int)`、num 存 `str(float)`（如 `"70.0"`、
  `"80.0"`）；public_token 明文 hex。读侧解析容错见 §1.10/§1.12。
- 连接参数：`PRAGMA journal_mode=WAL`、`PRAGMA synchronous=NORMAL`
  每连接设置；`check_same_thread=False`（多线程共用连接池）。
  busy_timeout 未设（默认 0，写锁冲突直接报错）——Rust 版若加
  busy_timeout 是行为放宽，生产单进程单写者影响小，但要记录。
- 无保留策略、无 vacuum 逻辑，库只涨（基线：1.40GB）。Rust 版不顺手加清理。

### 3.6 密码与令牌哈希格式

- 密码：PBKDF2-HMAC-SHA256，210,000 次迭代，16 字节随机盐，
  存 `pbkdf2$210000$<salt_hex 32位>$<hash_hex 64位>`。
  校验按存量串里的迭代次数算（老迭代数也能验），常数时间比对；
  格式损坏 → 校验失败（不抛错）。Rust 版新哈希保持同格式同迭代，
  否则回滚 Python 版时新改的密码验不了。
- bootstrap/agent/session token：存 `SHA256(token 的 UTF-8).hexdigest()`
  （64 位小写 hex），比对常数时间；空 token 或空存量哈希恒不命中
  （reissue 后 agent_token_hash="" 即靠此失效）。
- 验证码：存 `SHA256("{email}:{purpose}:{code}").hexdigest()`
  （email 为 norm 后值）。public token：**明文**存 settings（见 §2.10）。

---

## 4. env 配置清单

| 变量 | 缺省 | 读取时机 | 说明 |
|---|---|---|---|
| `ARGUS_DB_URL` | `sqlite:///./argus.db` | 启动（import） | SQLAlchemy URL；Rust 版须解析同格式，至少 `sqlite:///<path>` 与相对路径 `./argus.db`（相对进程 cwd）。生产 systemd 的 cwd/URL 以现网为准，切换时原样沿用 |
| `ARGUS_PUBLIC_URL` | 空 | 每请求 | 非空则覆盖域名自动识别（§2.1 步 1），strip+去尾 `/` |
| `ARGUS_DESIRED_AGENT_VERSION` | 空（→APP_VERSION） | 每请求 | §2.3 |
| `ARGUS_ROLLOUT_PERCENT` | `100` | 每请求 | 非整数→100，clamp 0–100，§2.3 |
| `EMAIL_AUTH` | `0` | 启动 | strip 后恰为 `"1"` 才真发邮件 |
| `SMTP_HOST` | 空 | 启动 | strip；为空则日志模式（哪怕 EMAIL_AUTH=1） |
| `SMTP_PORT` | `465` | 启动 | 空串→465；非数字启动即崩（int() 抛错，照抄与否自定，勿静默改端口） |
| `SMTP_USER` | 空 | 启动 | strip；非空才 login |
| `SMTP_PASS` | 空 | 启动 | **不 strip**（密码含空格原样） |
| `SMTP_FROM` | 空→SMTP_USER | 启动 | strip |
| `SMTP_SSL` | 空（→端口==465） | 启动 | strip 后 `"1"` 为真、其他非空值为假；空则按端口推断 |
| `HOST` | `127.0.0.1` | 启动 | 仅 `python -m server.app` 入口用；生产 uvicorn 命令行参数优先。Rust 版监听地址须与现网一致（127.0.0.1:7000，反代在前） |
| `PORT` | `7000` | 启动 | 同上 |

非 env 但同类：仓库根 `VERSION` 文件（§1.2）；web/、scripts/ 目录
相对仓库根定位（`Path(__file__).parent.parent`）——Rust 版部署目录
结构若变，静态与脚本路径定位方式要等价且不依赖 cwd。

---

## 5. 现有 76 pytest 黑盒适配 Rust 版方案

### 5.1 现状耦合（先说清为什么不能直接换 base URL）

- 全部用 FastAPI `TestClient(app)` 进程内调用，无真实端口；
  `TestClient(app)` 不带 context manager 时 **lifespan 不执行**，
  各文件靠 import 时 `Base.metadata.create_all(engine)` 建表——
  即现有测试其实没覆盖启动建表/补列路径（仅 test_history 一条手工调）。
- 共享状态耦合：test_api 先设 `ARGUS_DB_URL` 临时库，其余多文件
  `setdefault` 共用同一临时库同一进程，**文件执行顺序即语义**
  （test_api 用 dependency override 假装登录，就是怕建真用户关掉注册、
  破坏 test_auth 的首用户用例；test_auth 的 admin 被 intervals 等复用）。
  黑盒化时应借机解耦：每文件（或每组）独立临时库+独立服务进程，
  种子数据自给，不再依赖顺序。
- 种子手法三类：直连 DB 建用户（SessionLocal+hash_password）、
  patch `server.email_codes._send_code_mail` 抓验证码、
  dependency override 跳过登录。黑盒版全部要换（见 §5.3）。

### 5.2 归类口径与计数

按「断言与关键造数是否必须碰 Python 内部」分三类（setup 种子可替换的不降类）：

- **A 纯 HTTP 黑盒**：断言全走 HTTP；setup 改为 API 种子即可原样跑。
- **B HTTP + 外部替身**：断言走 HTTP，但需要邮件抓码、env 注入（重启服务）、
  直改 DB 时间/查 DB 结构等进程外手段。
- **C 纯内部函数**：直接调 Python 函数断言，HTTP 层无对应入口或不经济。

| 文件 | 用例数 | A | B | C | 关键内部耦合与适配 |
|---|---:|---:|---:|---:|---|
| test_api.py | 10 | 10 | 0 | 0 | autouse dependency override 假登录 → 改真注册 admin 拿 token（独立库后无顺序顾虑） |
| test_auth.py | 8 | 0 | 8 | 0 | patch 抓码（全部）；过期/日限两条直改 email_codes 时间行 → sqlite3 改临时库（§5.3） |
| test_authz.py | 4 | 4 | 0 | 0 | DB 直建 admin → API 注册种子 |
| test_auto_upgrade.py | 6 | 0 | 5 | 1 | monkeypatch env（rollout/desired）→ 带 env 重启服务或分组起服务；stable 一条含 `_desired_version_for` 直调 → 改重复 report 断言；distribution 一条纯内部 → C（§5.4） |
| test_history.py | 8 | 5 | 3 | 0 | composite_indexes 直查 PRAGMA → 对临时库文件 sqlite3 查；cache 一条断言 `_history_cache` 内部 dict → 删该断言只留行为断言；lifespan 一条换 engine 调内部函数 → 预置老 schema 库文件后启动 Rust 服务再查索引（§5.4） |
| test_host_lifecycle.py | 5 | 5 | 0 | 0 | DB 直建 admin → API 种子 |
| test_install_command.py | 8 | 2 | 0 | 6 | 6 条直调 `public_centre_url` 假 request → C（§5.4）；2 条 API 的 session 直造 → 真登录 |
| test_intervals.py | 4 | 4 | 0 | 0 | patch 抓码仅为种子 admin → API 注册+抓码通道（§5.3） |
| test_playback.py | 3 | 3 | 0 | 0 | 同 authz |
| test_processes.py | 2 | 2 | 0 | 0 | 同 authz |
| test_settings.py | 5 | 4 | 1 | 0 | change_email 需抓码 → B；change_password 的第二 session 直造 → 第二次真登录；其余 DB 直建用户 → API 种子（注意多用户/角色：首用户 admin 后用 §1.9 建其余） |
| test_static.py | 4 | 4 | 0 | 0 | 无耦合；注意它 import 时**覆盖** ARGUS_DB_URL（非 setdefault），黑盒版删除该行 |
| test_status.py | 9 | 0 | 0 | 9 | 纯函数 compute_status/worst_disk/summarize/p95/is_excluded/sanitize → C（§5.4） |
| **合计** | **76** | **43** | **17** | **16** | |

### 5.3 黑盒 harness 设计（A/B 共用）

1. **服务拉起**：pytest fixture 以子进程启动被测二进制（路径由 env
   `ARGUS_BIN` 给，缺省指向 Rust 构建产物；也可指 Python 版启动命令
   做对照跑），env 注入：`ARGUS_DB_URL=sqlite:///<tmp>/argus.db`、
   `HOST=127.0.0.1`、`PORT=<空闲端口>`，stdout/stderr 落日志文件。
   轮询 `GET /health` 至 200（超时判失败并打印日志尾）。
   `ARGUS_BASE_URL` 若已设置则直接用现成服务、不拉子进程
   （打生产只读冒烟时用，写用例禁止指向生产）。
2. **客户端**：httpx 同步 Client(base_url)，把现有 `client.get/post/...`
   调用面保持同名，43 条 A 类用例基本只换 fixture 与种子。
   每个测试文件一个服务实例+临时库（module 级 fixture），文件内用例
   仍共享库（与现状一致，避免大改断言）；跨文件零耦合。
3. **种子 admin**：走真实注册流——`POST /api/auth/send-code` 后抓码
   （下条）→ register 拿 admin token。需要普通用户时 admin 调 §1.9 建。
   这样顺带覆盖注册链，替代全部 SessionLocal 直建与 dependency override。
4. **验证码抓取**（替代 patch，B 类核心）：服务以日志模式启动
   （不设 EMAIL_AUTH/SMTP_HOST），fixture 读服务日志文件，按
   `[email-code] to=… purpose=… code=(\d{6})` 正则取最新一条。
   前提：Rust 版保留 §2.7 日志格式（写进兼容要求）。备选：fixture 起
   本地假 SMTP 服务器 + `EMAIL_AUTH=1/SMTP_HOST=127.0.0.1/SMTP_SSL=0`
   从邮件正文抓码——更黑盒且顺带验 SMTP 路径，但要处理 STARTTLS
   （Python 版非 SSL 分支强制 starttls，假服务器须支持或给它配自签证书），
   成本高；建议日志抓码为主，假 SMTP 只留一条冒烟（可选）。
5. **时间造数**（过期码、日限冷却、离线状态等）：停服务或不停均可，
   用 sqlite3 直改临时库对应行的时间文本（格式 §3.5，如把
   email_codes.expires_at 改到过去、created_at 前移 61s、hosts.last_report_at
   前移）。这是「白盒 DB、黑盒服务」，同时反向验证 Rust 版存储格式兼容；
   改后若服务有缓存（history）注意换 batch 或等 TTL。
6. **env 注入用例**（auto_upgrade 5 条 B）：按 env 组合分组起服务
   （rollout=0/50/100、desired=9.9.9 各一实例），或 fixture 支持
   「带 env 重启同一临时库」。Python 版 env 每请求现读、Rust 版若启动时读，
   黑盒用例按重启语义写即可兼容两者——但要在兼容清单里注明此差异已接受。
7. **结构断言**（history 索引 2 条 B）：sqlite3 打开临时库查
   `PRAGMA index_list/index_info`；老库迁移一条改为：预置老 schema
   库文件（旧 hosts/metric_points 等四表）→ 启动服务 → 查补列补索引
   → 重启一次验幂等。比现有手工换 engine 更真实。
8. **隔离与清理**：临时目录每文件一份，结束杀子进程、删目录；
   端口用 bind 0 探测空闲端口避免并行冲突。76 条全跑时长主要花在
   PBKDF2（每次登录/注册 ~210k 迭代）与服务拉起，量级可接受。

### 5.4 C 类 16 条去向（不进黑盒套件，改 Rust 单元测试）

- test_status 9 条 → Rust `status` 模块单元测试逐条移植
  （离线阈值、50/80 含界、worst disk 排除 snap、p95 最近秩、
  sanitize 上限含界/负/NaN/Inf）。其中阈值与 snap/sanitize 已有
  A 类 API 用例部分覆盖（test_api 的 snap 与 implausible rates），
  单元测试补边界即可，不必再造 HTTP 场景（离线时间边界靠 §5.3.5
  改 last_report_at 也能黑盒补一条，推荐补）。
- test_install_command 6 条 public_centre_url → Rust 单元测试移植
  （Host 优先/loopback 回退 Origin/Referer/private 回退/只取 origin/
  无可用头回退 127.0.0.1:7000）；另在黑盒套件补 2–3 条 API 级：
  带 Host/Origin 头建机断言 install_command 域名（现有 2 条 A 已覆盖
  loopback+Origin，补公网 Host+X-Forwarded-Proto 一条）。
- test_auto_upgrade distribution 1 条 → Rust 单元测试移植
  （200 个合成 id、25% 落桶 25–75）；黑盒不做 200 台建机上报。
  分桶公式本身由 stable 用例的重复 report 在黑盒层兜底。

### 5.5 适配后覆盖缺口与新增建议（不属现有 76 条，列出供验收参考）

- 启动路径：全新空库启动建表、老库启动补列补索引（§5.3.7 已含）、
  同一库文件 Python→Rust→Python 轮换启动后数据可读（格式兼容总验）。
- §0.5 的 /docs、/openapi.json 去留断言（按拍板结果写）。
- 422 形状、Pydantic 强转（§0.2）若决定降级，黑盒用例只断言状态码；
  若决定复刻，补字符串数字/bool 强转用例。
- 时间戳三格式（§0.3）各补一条正则断言（history 空格+Z 最易漏）。
- X-Tenant-Id 隔离：现有 76 条几乎没测多租户，补建机/列表跨租户不可见一条。

---

## 6. 关键兼容风险 Top 5

1. **datetime 存储格式与丢 tz 语义**（§3.5）：存 TEXT 空格分隔恒微秒、
   写入丢 tz 不换算。Rust 若用 chrono 存 RFC3339 或换算 UTC，
   老库 history 分桶（julianday）、MIN(ts) 文本、字符串排序、
   `ts+"Z"` 拼接全线受影响，且回滚 Python 版读新数据会错位。
2. **域名自动识别回退链**（§2.1）：Host 本地判定、Origin/Referer 回退、
   X-Forwarded-Proto 首段——生产 nginx 不转发 Host 时靠它生成可用
   install 命令/public_url，漏一级回退就生成 127.0.0.1 的废命令。
3. **report 分支副作用顺序**（§1.16）：bootstrap 消费在已删/重复分支
   也落库、重复批次不更新 host、已删仍验 token 并下发间隔与
   desired_version、upgrade_status 只进不清、host_info 真值覆盖。
   顺序错一处，Agent 升级/自毁/幂等链就断，且难在总览上看出来。
4. **哈希与令牌格式**（§3.6）：PBKDF2 串格式与 210000 迭代、
   token/验证码 SHA-256 口径、灰度分桶 SHA-256 前 8 hex %100。
   任一不一致 = 存量用户登不上、存量 Agent 全掉线、灰度名单漂移。
5. **「不泄露存在性」与文案细节**（§0.1/§1.19/§1.25）：DELETE 恒同响应、
   公开页恒 404、登录恒同文案、错误文案逐字（含全角破折号与
   「邮箱已存在」vs「该邮箱已被使用」之别）。顺手「规范化」即破坏前端
   与安装脚本的既有判断。

次级风险：422/强转降级（§0.2）、/docs 等框架端点消失（§0.5）、
history 缓存键不含 batch_id 导致新数据被遮（§1.24）、静态 no-cache
与 304（§1.29）、env 读取时机差异（§2.3 vs §2.7）、settings 编码
（bool "1"/"0"、num "70.0"，§3.5）。
