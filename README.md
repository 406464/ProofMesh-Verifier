# ProofMesh Verifier

独立验证服务的协议校验、执行租约队列与回执状态机（关联 `#1` / `#3`）。

本仓有三层，先分清再看下文：

- **离线协议工具**：根 crate `pm-verifier-contract` 的 stdin 校验模式、队列子命令（`preview` / `enqueue` / `claim` / `renew` / `reap` / `complete` / `status`）和它自带的 `serve` HTTP 服务面。默认 offline-only，永不签发 `passed`。它的 HTTP 路由见 [docs/HTTP_SERVICE.md](docs/HTTP_SERVICE.md)。
- **草稿验证**（`lean4:l1-draft`）：由 `pm-verifier-server` 的内存队列承载，30 分钟 TTL，不落盘、不签名。个人设备上的验证节点（Client 安装器菜单 4）默认连到这里只接草稿；管理员给令牌授可信权限后才承接正式 L1。见 [deploy/README.md](deploy/README.md)。
- **受信服务**：`pm-verifier-server`（`pm-verifier-server` 二进制）+ `pm-worker --service`（一次性准入用 `--service-once`，容器探针用 `--healthcheck`），跑正式 L1 与五个专用档位（AXIOMS / L2 / BUILD_L1 / BUILD_L2 / CERTIFICATE），回执带签名。部署、档位与验收见 [受信 Lean 验证服务](docs/TRUSTED_LEAN_LANES.md)，环境变量见 [deploy/README.md](deploy/README.md)。

离线工具和受信服务共用同一套队列侧规则；租约、重排与终态见下文「共用的队列与回执规则」（草稿池不走这套）。

## 离线协议工具

- 默认无参数模式向后兼容：从 `stdin` 读取单个不超过 `16 KiB` 的 JSON，校验协议 v1 字段并返回 `execution=not_run`、`verdict=null`。
- 队列子命令：`preview`、`enqueue`、`claim`、`renew`、`reap`、`complete`、`status`，使用跨进程锁与原子替换持久化到本地 `<state-dir>/queue.json`。
- 独立 HTTP 服务面：`serve` 子命令在既有 11 项绑定协议与离线队列之上提供 `GET /healthz`、`POST /v1/jobs`、`POST /v1/claims`、`POST /v1/leases/renew`、`POST /v1/receipts`、`POST /v1/reap`、`GET /v1/jobs/{request_id}`；默认回环监听、默认 offline-only，默认要求 Bearer 鉴权并按 submit/worker/executor/admin 角色隔离（`--auth-token` / 角色令牌 / 环境变量 / `--auth-token-file`，或显式 `--allow-anonymous-loopback` 仅回环测试模式）；受控执行端需独立 `--executor-token`，非回环绑定需 `--allow-non-loopback-bind`，响应 JSON 与 CLI 子命令一致。详见 [docs/HTTP_SERVICE.md](docs/HTTP_SERVICE.md)。
- **信任边界**：默认离线模式永不签发 `passed` 回执；`--trusted-executor <worker_id>` 仅对当次进程生效，绝不落盘到 `queue.json`。
- **执行与故障契约**：不透明 22 字节 `lease_id`、单调 `epoch` 与时钟保护、`InfraFault` 在 `max_attempts` 内自动重排、超时毒丸自动进入 `exhausted` 防止队头饥饿。

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo run --locked --quiet -p pm-verifier-contract -- < examples/lean4-proof.json
cargo run --locked --quiet -p pm-verifier-contract -- < examples/parity-725.json
PM_VERIFIER_AUTH_TOKEN='<至少 16 位随机令牌>' cargo run --locked --quiet -p pm-verifier-contract -- serve --state-dir ./state --bind 127.0.0.1:8787 --logical-clock --clock-start 100
```

## 共用的队列与回执规则

- **尝试上限**：离线 `serve` 用 `--max-attempts` 设置，默认 3、范围 1–32；受信队列用同一个默认值（`QueueStore` 的 `max_attempts`，目前没有环境变量可改）。每次 `InfraFault` 回执（`resource_limit` / `timeout` / `environment`）算一次尝试。
- **InfraFault 重排**：`attempts < max_attempts` 时清掉租约回到 `queued` 等下一次；到上限的那一次按终态 `completed` 保存这份回执，不再重排。
- **租约超时**：受信服务由 `PM_VERIFY_LEASE_TTL_SECS` 设置，默认 120 秒，范围 5–3600；Worker 按 TTL 的约 1/3 自动续租（封顶 40 秒；`PM_VERIFY_RENEW_SECS` 可在 1–60 秒里显式指定）。离线 `serve` 的 TTL 是每次 `claim` / `renew` 请求里的 `ttl` 字段。租约过期在下次 `claim` 或 `reap` 时回收：记一条 `infra_fault` / `timeout`（`detail=lease_expired`）的尝试历史；未到上限回 `queued`，到上限进 `exhausted`。
- **终态边界**：`passed`、`failed`（`proof_rejected`）、`not_run` 和到上限的 `infra_fault` 回执都是终态 `completed`；只有租约过期到上限是 `exhausted`，它没有回执，不等于证明失败。同一回执重放返回 `replayed`；同请求换回执报 `receipt_conflict`；旧租约/旧 epoch 报 `stale_lease`。
- **草稿不参与这套状态机**：`lean4:l1-draft` 只在内存里，30 分钟 TTL，不写 `queue.json`、不签名。

参见 [docs/PARITY.md](docs/PARITY.md)、[docs/QUEUE_BRIDGE.md](docs/QUEUE_BRIDGE.md)、[docs/CUTOVER_AND_SWITCHOVER.md](docs/CUTOVER_AND_SWITCHOVER.md)、[主仓架构提案](https://github.com/ProofMesh-org/ProofMesh/issues/885) 与 [本仓 #1](https://github.com/ProofMesh-org/ProofMesh-Verifier/issues/1) / [#3](https://github.com/ProofMesh-org/ProofMesh-Verifier/issues/3) / [#9](https://github.com/ProofMesh-org/ProofMesh-Verifier/issues/9)。开发变更请基于 `dev`，稳定基线保留在 `main`。
