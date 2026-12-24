# Argus 服务端（Rust 版）

Python/FastAPI 服务端（`../server/`）的等效重写：29 个端点路径/方法/字段/
状态码/错误文案一致，同一 SQLite `argus.db` 直接沿用（schema 不变、WAL），
前端 `../web/` 不动。Python 版原地保留，可随时回滚（换回 uvicorn 启动即可，
库不用迁移）。

## 构建与运行

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd server-rs
cargo build --release        # 产物 target/release/argus-server（已 strip）
cd ..                        # 仓库根目录（web/ scripts/ VERSION 所在处）
./server-rs/target/release/argus-server
```

监听 `127.0.0.1:7000`（`HOST`/`PORT` 环境变量可覆盖，与 Python 版一致），
前面照旧挂 nginx 反代。仓库根目录的定位顺序：`ARGUS_ROOT` 环境变量 →
当前工作目录 → 可执行文件祖先目录（找同时含 `web/` 与 `scripts/` 的目录）。

## 环境变量（与 Python 版完全一致）

| 变量 | 说明 |
|---|---|
| `ARGUS_DB_URL` | 默认 `sqlite:///./argus.db`（相对 cwd）；`sqlite:////abs/path` 绝对路径 |
| `ARGUS_PUBLIC_URL` | 可选强制中心地址；不配则从 Host/X-Forwarded-Proto 自动取，Host 为本地地址时回退 Origin/Referer |
| `ARGUS_DESIRED_AGENT_VERSION` | 期望 Agent 版本，默认取 `VERSION` 文件 |
| `ARGUS_ROLLOUT_PERCENT` | 灰度百分比 0–100，默认 100（SHA-256(agent_id) 稳定分桶） |
| `EMAIL_AUTH` | `=1` 且配了 SMTP 才真发验证码，否则日志模式（验证码写服务端日志） |
| `SMTP_HOST/PORT/USER/PASS/FROM/SSL` | SMTP 配置；SSL 未配时 465 端口默认隐式 TLS，否则 STARTTLS |
| `HOST` / `PORT` | 监听地址/端口，默认 `127.0.0.1` / `7000` |
| `ARGUS_ROOT` | 新增可选：仓库根目录（部署时二进制不在仓库内才需要） |

## 选型

- axum + tokio：主流异步 HTTP；rusqlite（bundled SQLite，免系统库依赖）；
  serde/serde_json；sha2（PBKDF2-HMAC-SHA256 手写 HMAC，与 Python
  `hashlib.pbkdf2_hmac` 互验，格式 `pbkdf2$iterations$salt_hex$hash_hex`）。
- SMTP 用 lettre（rustls + webpki 根证书，免系统 OpenSSL 依赖）：
  465 隐式 TLS / 其余 STARTTLS、15 秒超时，与 Python smtplib 口径一致；
  同步发送走 `spawn_blocking`，不阻塞请求处理。
- 依赖从简：无 ORM、无模板引擎、无静态文件中间件（手写等效逻辑，
  含 JS/CSS `Cache-Control: no-cache` 与 ETag 304）。

## 与 Python 版的等效要点

- 启动时建表（IF NOT EXISTS）+ 补旧库缺失列 + 5 个复合索引，与
  `_ensure_host_lifecycle_columns` 等效；时间戳存储格式与 SQLAlchemy
  一致（naive UTC `YYYY-MM-DD HH:MM:SS[.ffffff]`），两版可互开同一库。
- 上报：batch 幂等、>10 Tbps 速率字段置空、snap 挂载入库前过滤、
  DesiredVersion 灰度、间隔下发、删除后 `action: "delete"`、
  cleanup-confirm，口径照搬。
- 总览异常优先排序 + 最新批次点回放；另加 5 秒短缓存（任何写操作
  立即失效）防冷库重复打库。历史分桶 120 秒起、范围/500 封顶约
  500 点，60 秒缓存按最新 batch_id 键控（与 Python 版一致）；
  p99 轴缩放是前端逻辑，服务端只供分桶均值。
- 验证码：哈希存储、10 分钟 TTL、60 秒冷却、每日 10 次、5 次尝试上限。

## 未做（预留挂载点）

保留策略/降采样不在本子任务范围：`src/retention.rs::spawn()` 是启动时
调用的空挂载点，后续子任务在此接后台任务。告警引擎与 Python 版一样
只有配置存储、未执行。

## 测试

```bash
cargo test                              # 单元测试（鉴权/令牌/拦截/分桶等）
python3 ../tmp/rust-smoke.py target/release/argus-server 17003
# 全流程冒烟：注册→登录→建机→上报→总览→详情→历史→设置→公开页→删除，
# 含与 Python hashlib 互验 PBKDF2/令牌哈希
```
