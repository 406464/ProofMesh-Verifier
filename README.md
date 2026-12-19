# ProofMesh Verifier

独立验证服务的第一步：锁定请求与回执的关联关系，并提供离线队列/回执状态机。
本仓不执行 Lean、不联网、不持有凭据、不签发真实 verdict；真实验证仍由 v3 Python Worker 承担。正式执行接入前需另验产物摘要、身份、作业租约、执行环境与结果回放。

## 协议 v1（`src/protocol.rs`）

- `Request`：`schema_version=1`、`request_id`、`project_id`、`bench_id`、`manifest_version`、`work_id`、`work_version`、`delivery_id`、`capability`、`environment_id`、`content_sha256`（64 位小写十六进制）。未知字段拒绝，标识符为 1–128 个 ASCII 字母/数字/`-_:.`。
- `ExecutionLease`：`lease_id`、`epoch`、`worker_id`、`request_id`、`attempt`、`expires_at`（逻辑时间）。执行租约独立于 PM 的用户工作租约，不引用任何 PM lease 字段。
- `Receipt`：绑定上述请求字段 + `lease_id`、`lease_epoch`、`issued_by`、`outcome`、`failure_class`、`trusted`。
  - `outcome`：`not_run` / `passed` / `failed` / `infra_fault`。
  - `failure_class`：`failed` 仅允许 `proof_rejected`；`infra_fault` 允许 `resource_limit` / `environment` / `timeout`；`passed` 与 `not_run` 不允许 failure_class。
- **离线保证**：队列配置 `trusted_executor` 默认为 `None`；任何非 `not_run` 回执必须 `trusted:true` 且 `issued_by == trusted_executor`，否则 `UntrustedVerdict`。`passed` 还需 `trusted:true`。仅显式传入 `--trusted-executor`（模拟受控执行端）时才会记录通过/失败。

## 离线队列与回执状态机（`src/queue.rs`）

- 状态：`queued → leased → completed`。`claim` 取最早入队的 `queued` 请求；租约 `expires_at <= now` 时在 `claim`/`reap` 中回收为 `queued`，`attempts` 累计，下次认领获得新 `epoch`。
- 幂等与冲突：同 `request_id` 同内容重入队 → `duplicate`；同 `request_id` 异内容 → `RequestConflict`；同一 `request_id` 相同回执重放 → `duplicate`（原回执）；不同回执 → `ReceiptConflict`。
- 绑定校验：回执的 `project_id`、`bench_id`、`manifest_version`、`work_id`、`work_version`、`delivery_id`、`capability`、`environment_id`、`content_sha256` 任一与请求不符 → `BindingConflict`；旧 `lease_id`/`lease_epoch`/`worker_id` → `StaleLease`；过期租约写入 → `LeaseExpired`。
- 并发认领：共享同一队列的调用方用 `Mutex` 包裹；`claim` 把作业从 `queued` 改到 `leased` 只发生一次（测试覆盖 8 线程并发认领仅一个成功）。
- 存储：`<state-dir>/queue.json`（原子写 `queue.json.tmp` → rename）。这是离线参考实现；最终存储（Host 配置或数据库）与在途作业排空策略尚未决定，当前使用调用方传入的逻辑时间 `now`，不依赖墙钟。
- **PM 解耦**：队列只写本地状态文件，没有 PM 客户端/凭据，不修改 PM 工单、交付或复核状态；PM 可在验证集群停机时继续人工协作。

## CLI

原有离线预览（无参数，读 stdin ≤16 KiB，输出原请求 + `execution=not_run`、`verdict=null`）保持不变。新增子命令（逻辑时间 `--now` 为整数）：

```sh
# 入队 / 认领 / 查询
./pm-verifier-contract enqueue --state-dir ./state --now 100 < examples/lean4-proof.json
./pm-verifier-contract claim   --state-dir ./state --now 100 --worker worker-a
./pm-verifier-contract query   --state-dir ./state --request-id demo-lean4-proof
# 续租 / 超时重排
./pm-verifier-contract renew   --state-dir ./state --now 120 --worker worker-a --lease-id <lease-id> --epoch 1
./pm-verifier-contract reap    --state-dir ./state --now 200
# 回执（离线只能 not_run；模拟受控执行端时显式传 --trusted-executor）
./pm-verifier-contract complete --state-dir ./state --now 110 < receipt-not-run.json
```

错误以 `{"error":"...","schema_version":1}` 输出，退出码 1。

## 测试与复现

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

- `tests/envelopes.rs`：原有离线预览契约（2 条）。
- CLI 的 `--trusted-executor <id>` 只用于离线模拟受控执行端（把 `trusted_executor` 写入本地 queue.json 以记录 `passed`/`failed`）；`--offline-only` 可显式撤销该信任回到纯离线，默认（无 flag）永远是 `None`。
- `tests/offline_queue.rs`：协议校验、入队幂等/冲突、8 线程并发认领、租约过期重排与新 epoch、旧租约拒绝、回执重放/冲突、全部绑定字段冲突、离线永不签发 verdict、受控执行端模拟、outcome/failure_class 组合、旧租约不能改写新 work_version、重启持久化、请求绑定不被修改（11 条）。
- `tests/queue_cli.rs`：CLI 入队/重复/认领/查询/回执/拒绝伪造 pass/受控通过/reap 换租（1 条）。

## 回滚

- 默认离线配置下不会签发任何非 `not_run` 回执；停用本服务或删除本地 `<state-dir>/queue.json` 即可回滚，不影响 PM 数据库、迁移或 v3 Worker。
- 本仓未新增 PM schema/迁移；不写入 PM 状态，无需要回滚的 PM 侧改动。

## 分项对拍与迁移

见 `docs/PARITY.md`；`public_verification_jobs` ↔ `verification_jobs` 的桥接调查、`enqueue_no_worker_bridge` 诊断与防重复派发约束见 `docs/QUEUE_BRIDGE.md`。

## 协作

使用 Rust 1.88+，建议在 Linux 运行。参见 [ProofMesh 架构提案](https://github.com/ProofMesh-org/ProofMesh/issues/885) 和 [本仓首期任务](https://github.com/ProofMesh-org/ProofMesh-Verifier/issues/1)。开发变更请基于 `dev`，稳定基线保留在 `main`。
