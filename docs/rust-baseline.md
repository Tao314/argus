> 现状注（2026-12-24）：Go 客户端已移除，现为 sh 客户端（双 cron 30 秒）；本文为历史记录，正文不逐句更新。

# Argus 服务端 Rust 改版前基线（Python 版）

测量日期：2026-12-24（Asia/Shanghai）。目的：服务端改 Rust 后同口径对比。
版本：v0.1.2（main 50413dd0）。生产：sj2（2 核、MemTotal 985,776 kB、swap 1,049,596 kB，
Debian 内核 6.12.122），uvicorn 127.0.0.1:7000，systemd 服务 argus。
本地桩测机：4 核、MemTotal 约 8 GB、Python 3.12.3。

## 1. 代码与体积

| 项 | 数值 | 方法 |
|---|---|---|
| 服务端 Python | 2,245 行（server/*.py，app.py 1,192 行最大） | `wc -l server/*.py` |
| 前端 | 3,179 行（app.js 2,035 / i18n.js 536 / style.css 313 / index.html 295） | `wc -l web/*` |
| 测试 | 1,819 行、76 个 test 函数 | `wc -l tests/*.py`、`grep -c "def test_"` |
| API 端点 | 29 个（app.py 中 @app.* 路由） | grep 计数 |
| 直接依赖 | fastapi、uvicorn[standard]、sqlalchemy、pydantic、httpx、pytest（requirements.txt 6 项） | 文件 |
| venv 实际包 | 31 个（生产 pip list，不含 pip 本身；含 pytest/playwright 等开发包在本地 venv） | `pip list --format=freeze` |
| 生产 venv 大小 | 99 MB（/opt/argus/.venv） | `du -sh` |
| 本地 venv 大小 | 267 MB（含 playwright 等开发依赖） | `du -sh` |
| 部署目录 | /opt/argus 共 1.5 GB（绝大部分是 argus.db 1.40 GB + 备份）；server/ 268 KB、web/ 168 KB | `du -sh` |
| 本地仓库 | 288 MB（含 .venv 267 MB、dist/ 20 MB） | `du -sh` |

注：生产 venv 99 MB 里含 pytest 等非运行必需包；纯运行依赖更小，Rust 版对比时
应以「部署所需全部文件」为口径（Rust 版预计单个二进制 + web 静态文件）。

## 2. 生产进程资源（sj2，只读，2026-12-24 11:51 CST）

进程已运行 20 小时 25 分（2026-12-23 07:26:56 UTC 启动）。

| 项 | 数值 | 方法 |
|---|---|---|
| RSS | 42,548 kB（约 41.6 MiB） | /proc/<pid>/status VmRSS、ps |
| 已换出 swap | 34,080 kB（VmSwap） | /proc status |
| VSZ | 409,768 kB | ps |
| cgroup MemoryCurrent | 114,167,808 B（约 108.9 MiB，含 page cache 等） | systemctl show |
| 上一生命周期内存峰值 | 97.3 MB、swap 峰值 70.5 MB（systemd 记录，12-23 停机时） | journalctl |
| 线程数 | 6 | /proc status Threads |
| 打开文件数 | 21 | ls /proc/<pid>/fd |
| CPU 瞬时（10 秒采样） | 0.20%（单核口径，/proc stat utime+stime 差分） | 两次采样间隔 10 s |
| CPU 生命周期平均 | 约 0.27% 单核（CPUUsageNSec 195.8 s ÷ 运行 73,501 s） | systemctl show |
| 占整机内存 | RSS 约占 MemTotal 4.3%（ps %MEM）；当时 MemAvailable 412,100 kB、swap 已用约 343 MB | /proc/meminfo |

## 3. 接口性能

### 生产（sj2 本机 curl 127.0.0.1:7000，各 3 次）

| 接口 | 首次 | 热后 | 响应大小 |
|---|---|---|---|
| GET /health | 49.0 ms | 1.4–1.6 ms | 11 B |
| GET /api/version | 3.3 ms | 1.4–1.5 ms | 19 B |
| GET /（首页 HTML） | 10.7 ms | 4.4–7.8 ms | 16,227 B |
| GET /install.sh | 10.0 ms | 2.4–3.0 ms | 10,862 B |

需登录态的总览 /api/hosts 未在生产带凭据测；已知冷缓存首查约 23 秒
（2026-12-24 上午实测，1.40 GB 库索引页不在内存、sj2 内存紧），热缓存约 7 ms
（同日排查实测）。Rust 版对比须区分冷/热，并注明库大小。

### 本地桩测（临时空库，6 台模拟机器，方法见下）

方法：本地 uvicorn 起服务（临时 SQLite），建 6 台机器、每批 12 个采样点
（2 个挂载点、10 个进程），httpx 本机请求；总览/详情/历史用临时库内
自种会话测。脚本 /tmp/argus-bench.py（测量时版本）。

| 项 | 数值 |
|---|---|
| 启动到 /health 可响应 | 0.91 s |
| 空载 RSS | 72,860 kB（约 71 MiB），线程 6 |
| GET /health | p50 0.5 ms / p95 1.8 ms |
| GET / | p50 0.6 ms / p95 1.0 ms |
| GET /api/hosts（6 台） | p50 10.1 ms / p95 10.8 ms |
| GET 详情 | p50 8.8 ms / p95 11.5 ms |
| GET 历史 24h | p50 1.8 ms / p95 2.2 ms（小库） |
| 上报单批延迟（12 点，顺序 60 批） | p50 5.6 ms / p95 6.9 ms |
| 上报吞吐（6 线程并发 300 批） | 114 批/秒、1,368 点/秒，0 错误（两次测 114–131 批/秒） |
| 桩测后 RSS | 89,348 kB（约 87 MiB） |

注：本地空载 RSS（71 MiB）高于生产 RSS（41.6 MiB + 34 MB swap），
因生产进程部分页面已被换出；对比时用「RSS + VmSwap」或同条件空载口径。

## 4. 数据库（生产，只读）

| 项 | 数值 |
|---|---|
| argus.db | 1,399,599,104 B（约 1.40 GB），WAL 10.6 MB |
| 页 | page_size 4,096、page_count 341,765、freelist 0（无空闲页可回收） |
| metric_points | max(id) 1,175,639（追加型表，约等于行数） |
| disk_points | max(id) 1,695,364 |
| process_points | max(id) 979,700 |
| metric_batches | max(id) 97,970 |
| hosts / users | max(id) 7 / 1（6 台在用 + 1 台软删） |
| 索引 | 35 个 |

dbstat 全表扫描在生产冷缓存下过慢（SSH 连接被远端关闭），未取得
表/索引大小占比；Rust 版若沿用同一 SQLite 库，此项不变，对比时可补测。
无保留策略、只涨不删是库大的主因，与语言无关。

## 5. 启动时间

- 本地：进程启动到 /health 200 约 0.91 s。
- 生产（12-23 重启日志）：systemd 07:26:56 UTC 拉起（整机重启中），
  uvicorn 07:27:26 开始、07:27:27 Application startup complete，
  进程自身启动约 1 s（前面 30 s 是整机启动排队，非 Argus 本身）。

## 对比口径备忘（Rust 版测时照此）

1. 同一台 sj2、同一数据库文件（或同规模副本）测冷/热总览。
2. 内存报 RSS + VmSwap + cgroup MemoryCurrent 三个数。
3. 上报吞吐用同一桩测脚本参数（6 机、12 点/批、6 线程 300 批）。
4. 体积报「部署所需全部文件」（二进制 + 静态文件 + 配置），不含数据库。
5. 启动时间报进程启动到 /health 可响应。
