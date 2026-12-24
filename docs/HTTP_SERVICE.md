# 独立 HTTP 队列服务面（`pm-verifier-contract serve`，`#7` 切片）

> **适用边界**：本文档描述根 crate `pm-verifier-contract` 的离线/协议对拍 HTTP 服务面（默认 `offline_only`，不执行 Lean/Runner、不做 HMAC 签发）。现行生产受信验证服务与草稿池由 `pm-verifier-server` + `pm-worker --service` 承载，部署与接口见 [deploy/README.md](../deploy/README.md) 与 [受信 Lean 验证服务](TRUSTED_LEAN_LANES.md)。

本切片把已有的 11 项绑定协议（`Request` / `Receipt`）与离线队列（`QueueStore` / `TrustPolicy`）暴露为可部署的独立 HTTP 服务面，供早期主仓桥接（ProofMesh#985）以网络方式派发与查询，不再依赖本机 CLI 子进程。服务不新增第三方依赖，不改 CLI 输出与 `queue.json` 格式，也不直连或回写 ProofMesh。

## 启动

```sh
cargo build --locked --release -p pm-verifier-contract --bin pm-verifier-contract
export PM_VERIFIER_AUTH_TOKEN='<至少 16 位随机令牌>'
./target/release/pm-verifier-contract serve \
  --state-dir /var/lib/pm-verifier/queue \
  --bind 127.0.0.1:8787 \
  --max-attempts 3 \
  --wall-clock
```

参数（严格解析，重复或冲突的 flag 直接失败）：

| flag | 默认 | 说明 |
| --- | --- | --- |
| `--state-dir DIR` | 必填 | 队列目录，使用 `<DIR>/queue.json` 与跨进程锁 `<DIR>/queue.json.lock`。与 CLI 子命令共享同一格式。 |
| `--bind ADDR` | `127.0.0.1:8787` | 监听地址；`127.0.0.1:0` 由系统分配端口。**默认只允许回环地址**；绑定非回环地址必须同时显式传 `--allow-non-loopback-bind` 并配置令牌。启动成功后 stdout 第一行输出 `{"status":"listening","addr":"127.0.0.1:<port>","mode":"offline_only\|controlled","clock":"wall\|logical"}`。 |
| `--auth-token TOKEN` | 无 | 授予全部角色（submit / worker / executor / admin）的 Bearer 令牌。 |
| `--submit-token TOKEN` | 无 | 仅允许 `POST /v1/jobs` 与 `GET /v1/jobs/{id}`。 |
| `--worker-token TOKEN` | 无 | 允许 `POST /v1/claims`、`POST /v1/leases/renew`、`POST /v1/receipts`（非权威回执）与 `GET /v1/jobs/{id}`。 |
| `--executor-token TOKEN` | 无 | 包含 worker 权限，另允许提交权威回执（`trusted=true` 或 `outcome=passed\|failed`）；受控模式必需。 |
| `--admin-token TOKEN` | 无 | 仅允许 `POST /v1/reap`、`GET /v1/jobs/{id}` 以及 `X-Verifier-Now` 时钟请求头；`--allow-client-clock` 必需。 |
| `--auth-token-file PATH` | 无 | 从文件加载令牌：仅当 `=` 前的名字是已知角色（`all`/`submit`/`worker`/`executor`/`admin`）时才解析为 `<role>=TOKEN`；否则整行作为 `all` 令牌（因此含 `=` 填充的原始 base64 令牌可直接按行写入）。`#` 开头为注释，空白行忽略；以 `File::open(...).take(64 KiB + 1)` 限长读取，超限拒绝。错误信息不回显令牌值；建议文件权限 `0600`。 |
| `--allow-anonymous-loopback` | 关 | 显式 opt-in 的**仅回环**无鉴权测试模式。要求未配置任何令牌、未设 `--trusted-executor`、未开 `--allow-client-clock`；与令牌或非回环绑定同时使用会拒绝启动。 |
| `--allow-non-loopback-bind` | 关 | 显式允许绑定非回环地址；仍强制要求令牌（匿名模式不可能通过）。 |
| `--max-attempts N` | 3（空队列） | `1..=32`；已有队列的 `max_attempts` 不一致时启动失败。 |
| `--wall-clock` | 默认 | Unix 秒；若系统时钟回退，钳制在持久化的 `last_clock`，保证队列单调。 |
| `--logical-clock` | — | 确定性逻辑时钟：首个变更请求使用 `--clock-start`（若高于持久化水位），之后每次变更请求 `last_clock + 1`。与 `--wall-clock` 互斥。 |
| `--clock-start N` | 0 | 仅 `--logical-clock` 可用。 |
| `--allow-client-clock` | 关 | 允许**管理员**用 `X-Verifier-Now: <u64>` 指定本次逻辑时间（仅用于确定性对拍/测试）。要求配置 `--admin-token` 或 `--auth-token`；非管理员携带该头返回 403，未开启时返回 400。每次可推进的上限为 `MAX_CLIENT_CLOCK_ADVANCE = 86400`（相对 `max(last_clock, clock_start)`），越界（含 `u64::MAX`）返回 400 `clock_out_of_range`，不会写坏单调水位。 |
| `--trusted-executor WORKER_ID` | 无 | 进程内受控执行端标识，可签发 `passed` / `failed`；**永不落盘**。要求配置 `--executor-token` 或 `--auth-token`，与 `--offline-only` 互斥。 |
| `--offline-only` | 默认 | 显式声明离线模式：仅接受 `not_run` 回执。 |

**令牌来源**：每个角色取对应 CLI flag；未给 flag 时读取环境变量 `PM_VERIFIER_AUTH_TOKEN`、`PM_VERIFIER_SUBMIT_TOKEN`、`PM_VERIFIER_WORKER_TOKEN`、`PM_VERIFIER_EXECUTOR_TOKEN`、`PM_VERIFIER_ADMIN_TOKEN`；`--auth-token-file` 可追加多条。令牌必须为 16–4096 位可打印 ASCII 且不含空白；比较使用常量时间比较（长度不同不在早期分支提前返回）；`Debug` 输出、启动错误与任何响应都不回显令牌值。

**启动顺序**：先解析并校验参数、令牌/角色/受控执行端/时钟与回环约束，再校验队列状态（损坏、容量、`max_attempts` 不匹配、非法受控执行端标识），全部通过后才 `bind` 并进入 accept 循环；任一失败不监听端口。收到 `SIGINT` / `SIGTERM`（Windows 为控制台 Ctrl+C/Ctrl+Break）后停止接受新连接，等待在途请求结束（受请求总超时约束）后以 0 退出。

## 鉴权与角色

除 `GET /healthz`（只返回 `status/mode/clock/schema_version`）外，所有端点默认要求 `Authorization: Bearer <token>`。缺失或无效令牌返回 `401 unauthorized`（带 `WWW-Authenticate: Bearer`）；令牌有效但缺少端点所需角色返回 `403 forbidden`。

| 端点 | 所需角色 |
| --- | --- |
| `GET /healthz` | 公开 |
| `POST /v1/jobs` | `submit` |
| `GET /v1/jobs/{id}` | 任意已认证角色（submit / worker / executor / admin） |
| `POST /v1/claims` | `worker`（`executor` 令牌也具备 worker 权限） |
| `POST /v1/leases/renew` | `worker` |
| `POST /v1/receipts` | `worker`；当回执为权威回执（`trusted=true` 或 `outcome=passed\|failed`）时另需 `executor` |
| `POST /v1/reap` | `admin` |
| 任意请求携带 `X-Verifier-Now` | 需 `admin`，且服务开启 `--allow-client-clock` |

安全默认：

- 未配置令牌且未显式 `--allow-anonymous-loopback` → **拒绝启动**。
- `--allow-anonymous-loopback` 只允许回环绑定、无令牌、无 `--trusted-executor`、无 `--allow-client-clock`；所有请求按全角色处理，仅用于本地测试。
- 非回环绑定必须同时有 `--allow-non-loopback-bind` 与令牌；匿名模式与非回环绑定互斥。
- 受控模式（`--trusted-executor WORKER_ID`）下：
  - 只有 `executor` 角色可提交 `passed`/`failed`/`trusted=true` 回执；队列仍用 `TrustPolicy` 校验 `receipt.worker_id == trusted_executor`。
  - 凡 `claim`/`renew`/`receipts` 的 `worker_id` 等于 `trusted_executor`，同样强制要求 `executor` 角色——普通 `worker` 令牌不能冒充受控执行端领取作业、续租、或用 `not_run`/`infra_fault` 提前关闭/耗尽它的活跃租约。
  - `GET /v1/jobs/{id}` 对非 `executor`/`admin` 角色（submit、worker）把 `active_lease.lease_id` 脱敏为 `"<redacted>"`（其余字段与结构保持不变）；仅 executor/admin 能看到完整 `lease_id`。
- 每个 `POST` 端点（含 `/v1/reap`）都要求 `Content-Type: application/json`（允许 `; charset=utf-8` 等参数）；缺失或其它类型返回 `415 unsupported_media_type`，阻止跨站 `text/plain` 简单请求。
- 不内置 TLS 与鉴权代理：默认只监听回环地址；对外暴露时必须置于受信网络或带 TLS/鉴权的反向代理之后。请求体不携带交付正文，只携带摘要与绑定字段。

## 接口

所有请求/响应体均为 JSON（`schema_version = 1`）。响应与现有 CLI 子命令的 JSON 输出逐字段一致，便于后续主仓客户端从子进程切换到 HTTP。

| 方法 | 路径 | 请求体 | 成功响应（200） |
| --- | --- | --- | --- |
| `GET` | `/healthz` | — | `{"status":"ok","schema_version":1,"mode":"offline_only\|controlled","clock":"wall\|logical"}` |
| `POST` | `/v1/jobs` | `Request`（11 项绑定字段，`deny_unknown_fields`；`request_id` 对齐 runner-v1 标识符规则：首字符为字母/数字，拒绝 `.`/`..`） | `{"status":"enqueued\|replayed","request_id":"…","enqueue_seq":N}` |
| `POST` | `/v1/claims` | `{"worker_id":"w1","ttl":30,"capabilities":["lean4:l1-glue"]}`（`capabilities` 可省略，空表示任意能力；最多 32 项，逐项校验合法标识符并去重） | `{"status":"claimed","lease":{…}}` 或 `{"status":"empty","lease":null}` |
| `POST` | `/v1/leases/renew` | `{"request_id":"…","lease_id":"lease-<16hex>","worker_id":"w1","ttl":30}` | `{"status":"renewed","lease":{…}}` |
| `POST` | `/v1/receipts` | `Receipt`：11 项请求绑定 + `lease_id`/`worker_id`/`epoch`/`attempt`/`outcome`/`failure_class`/`trusted`（+ 可选 `detail`） | `{"status":"completed\|replayed","receipt":{…}}` 或 `{"status":"requeued","request_id":"…","attempt":N,"remaining_attempts":N,"failure_class":"…"}` |
| `POST` | `/v1/reap` | 无（请求体忽略，建议空体或 `{}`；仍需 JSON Content-Type） | `{"requeued":["…"],"exhausted":["…"]}` |
| `GET` | `/v1/jobs/{request_id}` | — | `JobStatusView`：`request`、`state`(queued/leased/completed/exhausted)、`attempts`、`max_attempts`、`active_lease`、`attempt_history`、`receipt`；非 executor/admin 角色看到的 `active_lease.lease_id` 为 `"<redacted>"` |

`Request` 字段：`schema_version`、`request_id`、`project_id`、`bench_id`、`manifest_version`、`work_id`、`work_version`、`delivery_id`、`capability`、`environment_id`、`content_sha256`。`request_id` 为 1–128 位 ASCII 字母/数字/`-_:.`；路径只接受单段 `/v1/jobs/{id}`，多段（如 `/v1/jobs/a/b`）返回 404，`.`/`..` 或首字符非字母数字的标识返回 400 `invalid_request_id`。

### 错误响应

统一为 `{"error":"…","code":"…","schema_version":1}`；所有响应带 `Cache-Control: no-store`，`405` 带 `Allow`，`401` 带 `WWW-Authenticate: Bearer`。`500`/`503` 的 `queue_storage_error`、`queue_lock_timeout` 等消息不包含 `--state-dir` 或锁文件路径。

| HTTP 状态 | `code` | 场景 |
| --- | --- | --- |
| 400 | `invalid_http` | 畸形 HTTP 行/头、非 CRLF 行尾、裸 `\r`、冒号前空白、非法头名（严格 RFC `tchar`）、缺失/重复 `Host`、截断请求体、非法/带 `+` 的 `Content-Length` |
| 400 | `invalid_json` / `invalid_request` / `invalid_request_id` | 非法 JSON、协议校验失败（含非法 ttl/capability、`ttl` 溢出导致的 `TimeOverflow` 也映射此处） |
| 400 | `query_not_supported` / `unsupported_http_version` / `transfer_encoding_unsupported` | 查询串/片段、HTTP 版本、分块传输不支持 |
| 400 | `client_clock_disabled` / `invalid_clock` / `clock_out_of_range` | 未开启 `--allow-client-clock`、`X-Verifier-Now` 不是纯 ASCII 数字、超出单次可推进上限 |
| 400 | `invalid_config` | 仅启动阶段：认证/绑定/受控执行端/时钟配置非法 |
| 401 | `unauthorized` | 缺令牌或令牌不匹配（`WWW-Authenticate: Bearer`） |
| 403 | `forbidden` / `untrusted_verdict` | 角色不足 / 离线或非受控执行端伪造权威回执 |
| 404 | `not_found` / `unknown_job` | 未知路径 / 未知 `request_id` |
| 405 | `method_not_allowed` | 已知路径的方法不符（方法名大小写敏感；带 `Allow`） |
| 408 | `request_timeout` | 整条请求（请求行 + 头 + 体）超过总读取截止时间（默认 10 秒） |
| 409 | `request_conflict` / `binding_mismatch` / `stale_lease` / `receipt_conflict` / `clock_rollback` | 同 ID 异内容、回执绑定不符、旧/过期租约、回执冲突、时钟回退 |
| 413 | `body_too_large` / `headers_too_large` | 请求体 > 16 KiB（`MAX_PREVIEW_BYTES`）或请求行+头 > 8 KiB |
| 415 | `unsupported_media_type` | `POST` 缺少 `Content-Type: application/json` 或类型不符 |
| 429 | `capacity_exceeded` | 队列作业/回执达到容量上限 |
| 500 | `counter_overflow` / `queue_storage_error` / `serialization_error` | 计数器溢出、持久化/状态损坏（不回显路径） |
| 503 | `server_busy` / `queue_lock_timeout` | 超过 64 个并发连接（非阻塞快速 503 后关闭）/ 10 秒内未取得跨进程队列锁（不回显路径） |

### HTTP/1.1 解析与连接行为

- 请求行与头部必须以 `CRLF` 结尾；拒绝裸 `\r`/裸 `LF`。头部名按 RFC `tchar` 校验，冒号前不得有空白（`Content-Length : 10` 返回 400）；头部值只允许可见字符与制表符。
- HTTP/1.1 必须带且仅带一个 `Host`；`Host` 重复（即使同值）或缺失返回 400。
- 仅对单值敏感头（`content-length`、`host`、`x-verifier-now`、`authorization`、`content-type`）拒绝冲突重复；`Via`、`X-Forwarded-For`、`Forwarded`、`Accept`、`Cache-Control` 等可合法重复（保留首个值），兼容多跳代理。
- `Content-Length` 与 `X-Verifier-Now` 仅接受非空纯 ASCII 数字（拒绝 `+10`、负数、空格、非数字）；`Transfer-Encoding: chunked` 不支持，返回 400。
- 支持 `Expect: 100-continue`：校验头部与长度后先写 `HTTP/1.1 100 Continue`，再读取请求体（`curl` 发送较大请求时不卡顿）。
- 方法名大小写敏感（`get` 返回 405）；不支持 keep-alive，响应后关闭连接。
- **整次请求总截止时间**：默认 10 秒，从连接开始计时，覆盖请求行、全部头部与请求体；每次底层读取前把 socket 读超时设为剩余时间，超时返回 408 并关闭，慢速逐字节发送无法延长占用。写超时 10 秒。
- 并发上限 64 个连接；`accept` 线程只做非阻塞提交，超限连接以非阻塞单次写入 `503 server_busy` 后立即关闭（不会在 accept 线程阻塞写）；`thread::Builder::spawn` 失败时丢弃连接并继续服务，不会 panic 杀死进程。`accept()` 后立即 `set_nonblocking(false)`，避免 Windows/macOS 继承非阻塞模式。
- 进程内用 `Mutex<()>` 串行化队列操作，避免多连接同时争抢文件锁；跨进程仍由 `QueueStore` 文件锁与原子替换保证一致性。
- 请求体上限 16 KiB，请求行+头上限 8 KiB；无 `try_clone()` 额外文件描述符。

## 时钟、租约与重试

- 逻辑时钟：`enqueue`、`status`、`healthz` 不推进时钟；`claim`、`renew`、`receipts`、`reap` 推进。`claim`/`renew` 的 `ttl` 与当前时钟同单位（逻辑模式为逻辑步，墙钟模式为秒），必须 `> 0` 且不得溢出（溢出返回 400 `invalid_request`）。
- 空 `claim` 短路：没有可匹配的排队作业、也没有已过期租约可回收时，不重写 `queue.json`、不执行 fsync、不推进逻辑时钟，直接返回 `{"status":"empty","lease":null}`。
- 租约过期在 `claim`/`reap` 中回收：记录一条 `infra_fault` / `timeout` / `detail="lease_expired"` 的尝试历史；达到 `max_attempts` 进入 `exhausted`，否则重新 `queued`。
- `infra_fault` 回执（`resource_limit` / `timeout` / `environment`）在未达 `max_attempts` 时返回 `status="requeued"` 并清空活动租约；达到上限时按终态完成。
- 旧租约、旧 epoch 或已被换租的回执返回 409 `stale_lease`；同一回执重放返回 200 `replayed`；同请求不同回执返回 409 `receipt_conflict`。
- `X-Verifier-Now` 仅在 `--allow-client-clock` 且调用方具备 `admin` 角色时生效；同样遵守单调与回退规则（回退返回 409 `clock_rollback`），单次可推进不得超过 `MAX_CLIENT_CLOCK_ADVANCE = 86400`，超过返回 400 `clock_out_of_range`。

## 信任边界与并发

- 默认 `offline_only`；离线回执仅允许 `not_run`。`--trusted-executor` 只存在于当前服务进程内存，`queue.json` 不写入该字段；服务重启后若不带该 flag 自动回到离线语义。
- 受控模式下权威回执需 `executor` 角色令牌 + `TrustPolicy` 的 `worker_id == trusted_executor` 双重校验；针对 `trusted_executor` 的 claim/renew/receipt 一律要求 `executor` 角色，`worker` 令牌无法劫持或提前关闭其租约；非 executor/admin 读取状态时 `active_lease.lease_id` 已脱敏。`executor` 令牌不落盘、不写入 `queue.json`。
- 不持有 PM 凭据、不读写 PM 数据库或工单/交付/复核状态；服务停机不影响 PM。
- 队列状态只写 `<state-dir>/queue.json`（原子替换）与临时锁文件；与 CLI 子命令兼容共享同一 `--state-dir`。

## 端到端示例

```sh
export TOKEN='<至少 16 位随机令牌>'
# 1) 入队
curl -sS -X POST http://127.0.0.1:8787/v1/jobs \
  -H "Authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' \
  -d @examples/lean4-proof.json
# {"status":"enqueued","request_id":"...","enqueue_seq":1}

# 2) Worker 认领（按能力过滤）
curl -sS -X POST http://127.0.0.1:8787/v1/claims \
  -H "Authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' \
  -d '{"worker_id":"lean4-worker-1","ttl":30,"capabilities":["lean4:l1-glue"]}'
# {"status":"claimed","lease":{...}}

# 3) 续租
curl -sS -X POST http://127.0.0.1:8787/v1/leases/renew \
  -H "Authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' \
  -d '{"request_id":"...","lease_id":"lease-...","worker_id":"lean4-worker-1","ttl":30}'

# 4) 回执（离线只能 not_run；受控执行端用 --executor-token 对应的令牌）
curl -sS -X POST http://127.0.0.1:8787/v1/receipts \
  -H "Authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' -d @receipt.json
# {"status":"completed","receipt":{...}}

# 5) 查询
curl -sS http://127.0.0.1:8787/v1/jobs/<request_id> \
  -H "Authorization: Bearer $TOKEN"
# {"request":{...},"state":"completed","attempts":1,"max_attempts":3,...}

# 6) 回收过期租约（admin 令牌）
curl -sS -X POST http://127.0.0.1:8787/v1/reap \
  -H "Authorization: Bearer $ADMIN_TOKEN" \
  -H 'content-type: application/json' -d '{}'
# {"requeued":[],"exhausted":[]}
```

离线/未受信任执行端伪造 `passed` 会被 403 拒绝；`passed` 仅代表 Runner/受控执行端判定，不等于 PM 的 `verification_status="verified"`，本服务也不修改 PM 状态。

## 与 ProofMesh#985 / #7 的关系

- 主仓 #985（切流前置）第一阶段已由 PR #1002 的只读 `verifier-shadow` 工具通过本仓 CLI 子进程完成：按项目/研究台/能力/环境校验 v4 交付、重算摘要、提交 11 项绑定字段并比对末次租约回执，始终输出 `verification_status="unverified"`，不改 PM。本 HTTP 服务面保持与那些 CLI 子命令完全相同的 JSON（`enqueue`/`status` 等），下一步主仓可把子进程调用替换为 HTTP 客户端并增加目标 URL 与 Bearer 令牌配置，实现真正跨机的独立验证机派发。
- 本切片**未包含**：Lab Runner Contract v1 `job.json` / `result.json` 与本仓 `Request`/`Receipt` 的字段映射与摘要校验（worker 领取 `Request` 后包装成 Runner job，以及 `result.json` → `Receipt` 的转换）；主仓 Host 的受控桥接/灰度开关与双跑对拍；TLS/鉴权代理与多节点共享存储。这些仍留在 #7 / #985 的后续切片。
- 回滚：停止 `serve` 进程即可；`<state-dir>/queue.json` 可保留审计或删除，不涉及 PM schema/迁移/状态。
