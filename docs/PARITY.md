# 验证器分项对拍与迁移记录（#1）

本仓目前只有离线协议、离线队列与回执状态机（`src/protocol.rs` / `src/queue.rs`），**不执行 Lean，也不签发真实 verdict**。真实验证/证书仍由 v3 Python Worker（`proofmesh/verifier.py`、`proofmesh/verifier_contract.py`）与 Host 回执流程承担；本仓的 `trusted_executor` 默认为空，只接受 `not_run` 回执。

## 逐项矩阵

| 阶段 | capability 示例 | 当前权威实现 | 本仓状态 | 对拍证据（离线） | 迁移 / 回滚 |
| --- | --- | --- | --- | --- | --- |
| L1 环境编译 | `lean4:l1` | v3 Python Worker | 仅协议/队列模拟；未执行 | `examples/lean4-proof.json` 经 `preview`/`enqueue`+`claim`+`complete` 只得到 `execution=not_run`；`tests/offline_queue.rs`、`tests/queue_cli.rs` | 未迁出：v3 继续签发；回滚=删除本地 state-dir（无 PM 改动） |
| AXIOMS 审计 | `lean4:axioms` | v3 Python Worker | 未迁移；离线 `not_run` | 同上（队列按 capability 原样绑定，不解释执行） | 同上 |
| 模块构建 | `lean4:module-build` | v3 Python Worker | 未迁移；离线 `not_run` | 同上 | 同上 |
| L2 验证 | `lean4:l2` | v3 Python Worker | 未迁移；离线 `not_run` | 同上 | 同上 |
| 证书/通过回执 | `lean4:certificate` | v3 Worker + Host 回执 | 仅协议占位；默认不可签发通过 | `offline_queue_never_issues_a_verdict_but_controlled_executor_can`（离线拒绝伪造；仅显式 `--trusted-executor` 模拟可记录 `passed`） | 回滚=清空 `trusted_executor` 或不启用本服务 |

## 说明

- 本次交付未在本机执行 Lean 或 Python Worker 对拍（本机无 Lean 工具链；真实执行需在 Verifier 部署环境另验）。上表如实标记为「离线契约对拍」而非执行结果对拍；正式迁出前需在受控执行环境补实际 L1/AXIOMS/模块构建/L2/证书 回执对照，并保留 v3 Worker 作为可回滚权威。
- 隔离/身份/授权：本仓不持有任何凭据或 KPM 材料；`Request`/`Receipt` 只做字段绑定与校验。执行租约（`lease_id`/`epoch`）独立于 PM 用户工作租约；`queue_never_mutates_request_bindings` 断言队列不改写请求字段、无 PM 状态字段。
- 集群停机：队列只访问本地 `<state-dir>/queue.json`，没有 PM 客户端；PM 工单/交付可独立人工协作。
- 未决项（沿用 issue）：执行队列的最终存储与在途作业排空策略；当前用逻辑时间 `now` + 显式 `reap`，不依赖墙钟，便于确定性回放。

## 结果分类映射（与 v3 / Rust 分类器）

| 本仓 `Receipt.outcome` / `failure_class` | v3 `execution_class` / Rust `ExecutionClass` | 说明 |
| --- | --- | --- |
| `not_run`（无） | （无，未执行） | 离线占位；`execution=not_run`，`verdict=null` |
| `passed`（无） | ok=true（无执行分类） | 仅受控执行端（`trusted_executor` + `trusted:true`）可写入 |
| `failed` + `proof_rejected` | `LEAN_DIAG` | 证明/编译诊断；计入 job outcome，不换 Worker 重试 |
| `infra_fault` + `resource_limit` | `RESOURCE_LIMIT` | 资源/线程耗尽/预算类；可换租重试、不计入 job outcome |
| `infra_fault` + `timeout` | 超时/传输类（v3 `TRANSPORT`、租约 `LeaseExpired`） | 执行或租约超时；重排后新 epoch |
| `infra_fault` + `environment` | `ENV_FAULT` / `TRANSPORT` | 环境/传输故障；换 Worker 重试 |

`tests/offline_queue.rs::parity_capability_matrix_stays_not_run_offline` 对五个 capability 样例逐一验证：可入队、可绑定、可查回，但离线队列永远只产出 `not_run`；`outcome_and_failure_class_combinations_are_classified` 固定 outcome/failure_class 组合约束。
