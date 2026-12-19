# 队列桥接调查（ProofMesh dev `828074bf`，2026-12-19）

按本仓 #1 的第一步要求，核对当前部署中 `public_verification_jobs` 与 `verification_jobs` 的责任方、`enqueue_no_worker_bridge` 诊断以及重复派发风险。以下行号均指 ProofMesh `dev` = `828074bf`（clean main + 隔离提交后）。

## 两张表各管什么

| 表 | 定义 | 写入/读取方 | 作用 |
| --- | --- | --- | --- |
| `public_verification_jobs` | `proofmesh/schema/sql/base/verification/16-public_verification_jobs.sql` | 写：`pm-data/src/repo/nodes/verification.rs::enqueue_verification_job`（INSERT / REQUEUE）、`CAS_SYNC_PUBLIC_VERIFICATION_JOB` 回填终态；读：`get_verification_job`（MCP `verify_draft`/`submit_proof` 与 HTTP `/api/verification-jobs/{job_id}`） | PM 侧提交幂等回执（键：`operation, member_id, agent_id, node_id, lease_epoch, submission_id` + `request_digest`）；状态 `QUEUED/RUNNING/DONE/FAILED` |
| `verification_jobs` | schema `verification_jobs`（`job_id, kind∈L1/L2/AXIOMS, backend, status∈QUEUED/CLAIMED/DONE/FAILED/EXPIRED, lease_epoch, lease_expires_at, attempts, max_attempts, submission_*`） | 认领：`pm-data/src/repo/verifier_jobs.rs`，入口 `POST /api/verifiers/jobs/claim`（`pm-router/src/lib.rs` verifier 路由）；`nodes/runner.rs`（PR #866 新增）负责派发/结算 | 真正的 Worker 执行队列与租约（执行租约独立于用户节点租约），Worker 回报 `result_json`/`execution_class` |

## 桥接现状与 `enqueue_no_worker_bridge`

- `enqueue_verification_job`（`nodes/verification.rs:494`）在两条路径——requeue（`REQUEUE_PUBLIC_VERIFICATION_JOB`，约 :668）与首次 INSERT（约 :770-825）——都只写 `public_verification_jobs` 并 `emit_notify("public_verification_queued:<job_id>")`（:672 / :829），随后在 `mcp.enqueue.done` checkpoint 上打 `anomaly: "enqueue_no_worker_bridge"`（:687 / :844，`detail.requeued` 区分新入队与重排）。
- 在 `828074bf` 全仓搜索（排除 `schema_bundle.json` 与测试）：
  - `public_verification_queued` 只有上面两处**发出**，没有消费方；
  - 除测试外没有任何代码从 `public_verification_jobs` 行创建 `verification_jobs` 行；
  - `sync_terminal_verification_job`（:371）只能通过 `submission_*` 列在 `verification_jobs` 中找 `latest_settled_worker_job`（:1119 查询），没有 Worker 作业就无从回填；`get_verification_job` 只能读到 `QUEUED`。
- 结论：当前 dev 里 **public 作业入队与 Worker 队列之间存在缺口**，`enqueue_no_worker_bridge` 正是标记这一缺口（每次入队/重排都会打）。桥接就是 `nodes/runner.rs` 的派发/结算（PR #866 `fix/native-job-runner` 引入 `runner::dispatch`/`settle_native_verification`，另见 #875 的 4 项缺陷清单）。

## 责任划分（本仓 Verifier 的边界）

- `public_verification_jobs`：PM 的提交回执/幂等层（`pm-data nodes/verification.rs`），负责 `submission_receipts` 重放、节点额度与最终 `commit_verified_proof` 上账。
- `verification_jobs`：Worker 执行队列（`pm-data repo/verifier_jobs.rs` + 路由 `/api/verifiers/*`），负责执行租约、重试、`trust_tier`。
- 独立 Verifier 服务（本仓的协议/队列/回执）：只持有**执行租约**（`ExecutionLease`）与**执行回执**（`Receipt`），不回写 PM 的 `nodes`/交付/复核状态，也不读取 `submission_receipts`；PM 是否把 Worker 终态提交为节点证明仍由 `commit_verified_proof` 决定。
- 本仓 `Receipt.outcome` 映射到 v3/Rust 分类：`passed` ↔ ok；`failed+proof_rejected` ↔ `LEAN_DIAG`；`infra_fault+resource_limit` ↔ `RESOURCE_LIMIT`；`infra_fault+timeout` ↔ 超时/`TRANSPORT`；`infra_fault+environment` ↔ `ENV_FAULT`。

## 避免重复派发（给桥接实现的约束）

1. 一个 public 作业（`operation/member/agent/node/lease_epoch/submission_id/request_digest`）在任一时刻最多对应一个**活跃** worker 作业（`verification_jobs.status ∈ QUEUED/CLAIMED`）；`verification_jobs` 已有 `vjobs_submission` 索引与 `submission_*` 列，可用于按 submission 键去重。
2. **`submission_receipts` 命中重放**（`check_receipt_replay` 分支）必须直接返回已落库终态，**不得**调用 `runner::dispatch`（#875 P0：否则会新插 `QUEUED` 的 worker 作业并把已完成的 public 作业改写回 `RUNNING`）。
3. 只有「首次 INSERT public 作业」或「显式 REQUEUE 失败 public 作业」两条路径允许触发一次派发；requeue 应复用/重置既有 worker 作业或先确认无活跃 worker 作业，不能与 receipt 重放共享派发代码路径。
4. 派发与 public 作业写入应在同一事务（#875 的要求），`emit_notify("public_verification_queued:<job_id>")` 也要在桥接完成后可见；`verify_glue`（#875 项 4）同样需要 `NOTIFY` 唤醒。
5. 结算：`settle_native_verification` 只能按 submission 键取最早的活跃作业并处理毒丸（`request_json` 损坏/`trust_tier != AUTHORITATIVE` 要隔离失败而非挡住后续作业），终态回填走 `CAS_SYNC_PUBLIC_VERIFICATION_JOB`。
6. 本仓离线队列的参考实现与之对齐：`claim` 的 `lease_id/epoch/attempt` 即执行租约；`expires_at` 过期重排 = Worker 租约超时换租；`receipt` 的绑定字段（project/bench/manifest/work/work_version/delivery/environment/content_sha256）保证旧版本/旧租约不能改写当前请求。

## 对 #875 的衔接

- #875 列出的 4 项（缓存重放误派单、`settle_native_verification` 队头毒丸、`required_imports`/`required_modules` 填充、`verify_glue` 漏 NOTIFY + 20s 同步轮询）属于 PM/Worker 桥接实现本身，不在本仓；本仓只提供独立执行租约/回执协议与离线状态机，二者以 `submission_*` 键和 `Receipt` 绑定字段对齐。真实执行对拍需在 Verifier 部署环境完成（见 `docs/PARITY.md`）。
