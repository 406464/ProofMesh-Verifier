# 独立 HTTP 队列服务面（#7 切片）

本切片把已有的 11 项绑定协议（`Request` / `Receipt`）与离线队列（`QueueStore` / `TrustPolicy`）暴露为可部署的独立 HTTP 服务面，供后续主仓桥接（ProofMesh#985）以网络方式派发与查询，不再依赖本机 CLI 子进程。服务不新增第三方依赖，不改 CLI 输出与 `queue.json` 格式，也不直连或回写 ProofMesh。

## 启动

```sh
cargo build --locked --release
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
| `--bind ADDR` | `127.0.0.1:8787` | 监听地址；`127.0.0.1:0` 由系统分配端口，便于测试。启动成功后 stdout 第一行输出 `{"status":"listening","addr":"127.0.0.1:<port>","mode":"offline_only\|controlled","clock":"wall\|logical"}`。 |
| `--max-attempts N` | 3（空队列） | `1..=32`；已有队列的 `max_attempts` 不一致时启动失败。 |
| `--wall-clock` | 默认 | Unix 秒；若系统时钟回退，钳制在持久化的 `last_clock`，保证队列单调。 |
| `--logical-clock` | — | 确定性逻辑时钟：首个变更请求使用 `--clock-start`（若高于持久化水位），之后每次变更请求 `last_clock + 1`。与 `--wall-clock` 互斥。 |
| `--clock-start N` | 0 | 仅 `--logical-clock` 可用。 |
| `--allow-client-clock` | 关 | 允许客户端用 `X-Verifier-Now: <u64>` 指定本次逻辑时间（仅用于确定性对拍/测试；不开启时该请求头返回 400）。 |
| `--trusted-executor WORKER_ID` | 无 | 进程内受控执行端标识，可签发 `passed` / `failed`；**永不落盘**。与 `--offline-only` 互斥。 |
| `--offline-only` | 默认 | 显式声明离线模式：仅接受 `not_run` 回执。 |

启动时先校验队列状态（损坏、容量、`max_attempts` 不匹配、非法受控执行端标识均在监听前失败），再进入 accept 循环。

## 接口

所有请求/响应体均为 JSON（`schema_version = 1`）。响应与现有 CLI 子命令的 JSON 输出逐字段一致，便于后续主仓客户端从子进程切换到 HTTP。

| 方法 | 路径 | 请求体 | 成功响应（200） |
| --- | --- | --- | --- |
| `GET` | `/healthz` | — | `{"status":"ok","schema_version":1,"mode":"offline_only\|controlled","clock":"wall\|logical"}` |
| `POST` | `/v1/jobs` | `Request`（11 项绑定字段，`deny_unknown_fields`） | `{"status":"enqueued\|replayed","request_id":"…","enqueue_seq":N}` |
| `POST` | `/v1/claims` | `{"worker_id":"w1","ttl":30,"capabilities":["lean4:l1-glue"]}`（`capabilities` 可省略，空表示任意能力） | `{"status":"claimed","lease":{…}}` 或 `{"status":"empty","lease":null}` |
| `POST` | `/v1/leases/renew` | `{"request_id":"…","lease_id":"lease-<16hex>","worker_id":"w1","ttl":30}` | `{"status":"renewed","lease":{…}}` |
| `POST` | `/v1/receipts` | `Receipt`：11 项请求绑定 + `lease_id`/`worker_id`/`epoch`/`attempt`/`outcome`/`failure_class`/`trusted`（+ 可选 `detail`） | `{"status":"completed\|replayed","receipt":{…}}` 或 `{"status":"requeued","request_id":"…","attempt":N,"remaining_attempts":N,"failure_class":"…"}` |
| `POST` | `/v1/reap` | 无（请求体忽略） | `{"requeued":["…"],"exhausted":["…"]}` |
| `GET` | `/v1/jobs/{request_id}` | — | `JobStatusView`：`request`、`state`(queued/leased/completed/exhausted)、`attempts`、`max_attempts`、`active_lease`、`attempt_history`、`receipt` |

`Request` 字段：`schema_version`、`request_id`、`project_id`、`bench_id`、`manifest_version`、`work_id`、`work_version`、`delivery_id`、`capability`、`environment_id`、`content_sha256`。`request_id` 为 1–128 位 ASCII 字母/数字/`-_:.`。

错误响应统一为 `{"error":"…","code":"…","schema_version":1}`：

| HTTP 状态 | `code` | 场景 |
| --- | --- | --- |
| 400 | `invalid_http` / `invalid_json` / `invalid_request` | 畸形 HTTP、非法 JSON、协议校验失败（含非法 ttl/worker/capability） |
| 400 | `invalid_request_id` / `query_not_supported` / `client_clock_disabled` / `invalid_clock` / `transfer_encoding_unsupported` | 路径/查询串/时钟请求头/分块传输不支持 |
| 403 | `untrusted_verdict` | 离线或非本进程受控执行端伪造 `passed`/`failed`/`trusted=true` |
| 404 | `not_found` / `unknown_job` | 未知路径 / 未知 `request_id` |
| 405 | `method_not_allowed` | 已知路径的方法不符 |
| 409 | `request_conflict` / `binding_mismatch` / `stale_lease` / `receipt_conflict` / `clock_rollback` | 同 ID 异内容、回执绑定不符、旧/过期租约、回执冲突、时钟回退 |
| 413 | `body_too_large` / `headers_too_large` | 请求体 > 16 KiB（`MAX_PREVIEW_BYTES`）或请求行+头 > 8 KiB |
| 429 | `capacity_exceeded` | 队列作业/回执达到容量上限 |
| 500 | `counter_overflow` / `queue_storage_error` / `serialization_error` | 计数器溢出、持久化/状态损坏 |
| 503 | `queue_lock_timeout` | 10 秒内未取得跨进程队列锁 |

## 时钟、租约与重试

- 逻辑时钟：`enqueue`、`status`、`healthz` 不推进时钟；`claim`、`renew`、`receipts`、`reap` 推进。`claim`/`renew` 的 `ttl` 与当前时钟同单位（逻辑模式为逻辑步，墙钟模式为秒），必须 `> 0`。
- 租约过期在 `claim`/`reap` 中回收：记录一条 `infra_fault` / `timeout` / `detail="lease_expired"` 的尝试历史；达到 `max_attempts` 进入 `exhausted`，否则重新 `queued`。
- `infra_fault` 回执（`resource_limit` / `timeout` / `environment`）在未达 `max_attempts` 时返回 `status="requeued"` 并清空活动租约；达到上限时按终态完成。
- 旧租约、旧 epoch 或已被换租的回执返回 409 `stale_lease`；同一回执重放返回 200 `replayed`；同请求不同回执返回 409 `receipt_conflict`。
- `X-Verifier-Now` 仅在 `--allow-client-clock` 时生效，并遵守与 CLI `--now` 相同的单调与回退规则（回退返回 409 `clock_rollback`）。

## 信任边界与并发

- 默认 `offline_only`；离线回执仅允许 `not_run`。`--trusted-executor` 只存在于当前服务进程内存，`queue.json` 不写入该字段；服务重启后若不带该 flag 自动回到离线语义。
- 不内置 TLS 与鉴权：默认只监听回环地址；对外暴露时必须置于受信网络或带鉴权/TLS 的反向代理之后。请求体不携带交付正文，只携带摘要与绑定字段。
- 每次连接一个线程处理（最多 64 个并发连接，超出返回 503 `server_busy`），单连接读/写超时 10 秒，`Connection: close`；`QueueStore` 的跨进程文件锁与原子替换保证与 CLI 或多实例共享同一 `--state-dir` 时的串行化与并发认领互斥。
- 不持有 PM 凭据、不读写 PM 数据库或工单/交付/复核状态；服务停机不影响 PM。

## 端到端示例

```sh
# 1) 入队
curl -sS -X POST http://127.0.0.1:8787/v1/jobs \
  -H 'content-type: application/json' \
  -d @examples/lean4-proof.json
# {"status":"enqueued","request_id":"...","enqueue_seq":1}

# 2) Worker 认领（按能力过滤）
curl -sS -X POST http://127.0.0.1:8787/v1/claims \
  -H 'content-type: application/json' \
  -d '{"worker_id":"lean4-worker-1","ttl":30,"capabilities":["lean4:l1-glue"]}'
# {"status":"claimed","lease":{...}}

# 3) 续租
curl -sS -X POST http://127.0.0.1:8787/v1/leases/renew \
  -H 'content-type: application/json' \
  -d '{"request_id":"...","lease_id":"lease-...","worker_id":"lean4-worker-1","ttl":30}'

# 4) 回执（离线只能 not_run；受控进程则可带 passed/failed）
curl -sS -X POST http://127.0.0.1:8787/v1/receipts \
  -H 'content-type: application/json' -d @receipt.json
# {"status":"completed","receipt":{...}}

# 5) 查询
curl -sS http://127.0.0.1:8787/v1/jobs/<request_id>
# {"request":{...},"state":"completed","attempts":1,"max_attempts":3,...}

# 6) 回收过期租约
curl -sS -X POST http://127.0.0.1:8787/v1/reap
# {"requeued":[],"exhausted":[]}
```

离线/未受信任执行端伪造 `passed` 会被 403 `untrusted_verdict` 拒绝；`passed` 仅代表 Runner/受控执行端判定，不等于 PM 的 `verification_status="verified"`，本服务也不修改 PM 状态。

## 与 ProofMesh#985 / #7 的关系

- 主仓 #985（切流前置）第一阶段已由 PR #1002 的只读 `verifier-shadow` 工具通过本仓 CLI 子进程完成：按项目/研究台/能力/环境校验 v4 交付、重算摘要、提交 11 项绑定字段并比对末次租约回执，始终输出 `verification_status="unverified"`，不改 PM。本 HTTP 服务面保持与那些 CLI 子命令完全相同的 JSON（`enqueue`/`status` 等），下一步主仓可把子进程调用替换为 HTTP 客户端并增加目标 URL 配置，实现真正跨机的独立验证机派发。
- 本切片**未包含**：Lab Runner Contract v1 `job.json` / `result.json` 与本仓 `Request`/`Receipt` 的字段映射与摘要校验（worker 领取 `Request` 后包装成 Runner job，以及 `result.json` → `Receipt` 的转换）；主仓 Host 的受控桥接/灰度开关与双跑对拍；TLS/鉴权与多节点共享存储。这些仍留在 #7 / #985 的后续切片。
- 回滚：停止 `serve` 进程即可；`<state-dir>/queue.json` 可保留审计或删除，不涉及 PM schema/迁移/状态。
