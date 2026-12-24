# 受信 Lean 验证服务

`pm-verifier-server` 和 `pm-worker --service` 共用 v1 绑定协议。统一的 L1/草稿验证池由双监听 `pm-verifier-server`（内部回环 + Worker 监听端口）承载；专用重档位（`AXIOMS`/`L2`/`BUILD_*`/`CERTIFICATE`）与独立的 725 Runner 仍各跑独立单监听实例并遵守原有权限边界。组织者无需让普通成员重装客户端来增加这些槽位。

| 档位 | capability | 必备条件与通过含义 |
| --- | --- | --- |
| AXIOMS | `lean4:axioms` | 校验冻结签名，编译后对指定声明运行传递公理检查。 |
| L2 | `lean4:l2` | Lean 和 Lake 加本地 toolkit。完整预检包括上游守卫和公理检查。 |
| BUILD_L1 | `lean4:module-build` | 签名环境以 `:build-l1` 结尾。在该环境的独占锁下构建已部署模块。 |
| BUILD_L2 | `lean4:module-build` | 签名环境以 `:build-l2` 结尾。在独立的 L2 基线上执行同一 Lake 构建协议。 |
| CERTIFICATE | `lean4:certificate` | 受控项目内的 `.lake/build/bin/checklemma` 检查命题、导出依赖及叶子，再回读验证。回执 `detail` 只包含叶子证书的 `sha256:<hex>`。 |

构建层级由运维预先选定的基线和环境决定。构建成功只说明本地模块生成了非空 `.olean`。五档结果均作为附加证据，不能代替 L1 的主证明结果或人工验收。现有 `lean4:l1` 和 `lean4:l1-glue` 路径保留。

## 部署一个队列

1. 固定通过审核的二进制、Lean、Lake、项目和所有外部工具，单独配置进程权限、网络隔离、资源上限和工作空间。用不同的队列目录、地址、Worker ID 和凭据隔离项目与档位。不要把 Host 数据库、成员凭据或签名密钥挂给 Worker。
2. 服务端设置 `PM_VERIFY_BIND`、`PM_VERIFY_STATE`。与 Worker 共用 `PM_VERIFY_CAPABILITY`、`PM_VERIFY_ENVIRONMENT`、`PM_VERIFY_WORKER_ID`、`PM_VERIFY_WORKER_TOKEN`。服务端与 Host 共用 `PM_VERIFY_SUBMIT_TOKEN` 和 `PM_VERIFY_RECEIPT_KEY`。三类密钥均独立生成，每个至少 32 个可见 ASCII 字符。先启动队列。
3. Worker 设 `PM_VERIFY_URL`，指向本队列。使用下面的基线和各档配置。先执行 `pm-worker --service-once` 做准入验证，再以 `pm-worker --service` 持续轮询。重启时检查心跳路径与工作目录权限。

```dotenv
# 示例为 L2，服务与 Worker 的前三项必须一致
PM_VERIFY_CAPABILITY=lean4:l2
PM_VERIFY_ENVIRONMENT=lean436:preflight
PM_VERIFY_WORKER_ID=alpha-l2
# 以下仅在 Worker 配置
PM_VERIFY_URL=http://127.0.0.1:8795
PM_VERIFY_LEAN_BIN=/opt/lean/bin/lean
PM_VERIFY_LAKE_BIN=/opt/lean/bin/lake
PM_VERIFY_LEAN_DIR=/srv/lean/alpha
PM_VERIFY_LEAN_TOOLCHAIN=leanprover/lean4:v4.36.0
PM_VERIFY_LEAN_TIMEOUT_SECS=300
PM_VERIFY_LEAN_MEMORY_MB=8192
PM_VERIFY_TOOLKIT_BIN=/opt/toolkit/scripts/check_guards.py
PM_VERIFY_TOOLKIT_REPO=/srv/goldbach-proofs
```

另从可信发布清单提供 `PM_VERIFY_PROJECT_REVISION`（40 位小写十六进制）和 `PM_VERIFY_LAKE_MANIFEST_SHA256`（64 位小写十六进制）。项目目录的 `lean-toolchain`、`lake-manifest.json` 和已发布版本必须相符。版本依次从 `PROOFMESH_PROJECT_REVISION`、`PROOFMESH_IMAGE_REVISION`、项目根目录的 `.proofmesh-revision` 读取。专用档位不读同机计划。检查器的 `LEAN_SYSROOT` 取自指定编译器的 `--print-prefix`，进程不会继承服务环境。

- AXIOMS 需要本地 Lean。涉及依赖时也应提供 Lake。其余档位同时要求 Lake。
- L2 的可执行守卫须能在清空环境后找到官方 CLI、Python、Node.js、`.github/scripts/outside-guard.mjs` 以及所需依赖。以声明名 `Conjectures.Demo.Test` 为例，L2 和证书接收 `Conjectures.<大写开头的字母数字段>.<大写开头的字母数字段>`。证书还要求签名为 `theorem <名称> : <命题>`，量词写入命题。
- BUILD_L1 和 BUILD_L2 各自提供 `PM_VERIFY_BUILD_MODULES`。最多 256 个互异模块名，以逗号分隔。路径由模块名在项目目录中推导。提交内容必须逐字节匹配本地源码，构建前后均核对，禁止用传入文本覆盖文件。
- 证书工作区预先编译 `checklemma`、Mathlib 和定义模块。目标模块不能已有同名可见对象。按真实基线测定内存和超时，长任务由 Worker 自动续租。

## 派发与回滚

使用 `POST /v1/enqueue-lean` 发送 11 字段 `request`、`source`、`signatures`、`target_module` 和 `allowed_imports`。证明类仅一个冻结签名，构建类的签名和导入列表均为空。每次重试保持请求 ID、摘要、目标和全部载荷一致。专用档位拒绝无正文的 `/v1/enqueue`，不接收命令、工具路径或草稿标志。

先按[部署说明](../deploy/README.md#resource-protocol-v1)升级 Server 和反向代理。新 Worker 经容量协商后使用 `POST /v1/resource-claim`，旧 Worker 使用 `POST /v1/claim`。两者均使用 Worker 令牌，专用档位还核对 `X-PM-Capability`、`X-PM-Environment`、`X-PM-Worker-Id`。不匹配返回 422，保留原任务的尝试次数。先核对鉴权后的 `GET /v1/stats` 中 `effective_kinds` 和在线时间，再用合成输入验证 `/v1/status` 的签名回执。只有真实工具完成正反例才开放正式流量。

运行仓库回归时使用 `cargo build --workspace --bins --locked`，然后执行 `python3 tests/service_e2e.py target/debug/pm-verifier-server target/debug/pm-worker /opt/lean/bin/lean`。此套件使用真实 Lean 和 Lake，守卫与证书工具使用合成夹具。搭配主仓的 `scripts/e2e_verifier_lanes.py` 可指定真实守卫和证书工作区。

灰度按项目逐档打开。异常时先停止 Host 对该档的派发，排空或冻结该队列，保留状态、载荷目录和用于核对旧回执的密钥。恢复时沿用原环境和请求 ID，重查 `status` 后继续。任何离线、超时或工具不可用的结果都不能替代通过回执。

## 租约、重排与终态

- 租约 TTL 由服务端 `PM_VERIFY_LEASE_TTL_SECS` 设置，默认 120 秒，范围 5–3600。Worker 按 TTL 的三分之一自动续租（封顶 40 秒；`PM_VERIFY_RENEW_SECS` 可显式设为 1–60 秒），长任务不用靠调大 TTL。
- 尝试上限是队列的 `max_attempts`：默认 3，上限 32。受信服务目前不提供环境变量改它；离线 `serve` 用 `--max-attempts` 设置（默认 3、范围 1–32）。每次 `InfraFault` 回执（`resource_limit` / `timeout` / `environment`）算一次尝试：未到上限返回 `requeued` 并把任务放回 `queued`；到上限的那一次按终态 `completed` 保存回执，不再重排。
- 租约过期由下一次 `claim` 或 `reap` 回收：记一条 `infra_fault` / `timeout`（`detail=lease_expired`）的尝试历史；未到上限回 `queued`，到上限进 `exhausted`。离线 `serve` 的 TTL 是每次 `claim` / `renew` 请求里的 `ttl` 字段。
- 终态：`passed`、`failed`（`proof_rejected`）、`not_run` 与到上限的 `infra_fault` 回执都是 `completed`；`exhausted` 只由租约过期到上限产生，没有回执，不等于证明失败。
- 草稿池（`lean4:l1-draft`）不走这套重排：它在 `pm-verifier-server` 的内存队列里，30 分钟 TTL，不写 `queue.json`、不签名，尝试上限固定为 3。第 3 次 `InfraFault` 回执按未签名的 `completed` 保存（`outcome=infra_fault`），第 3 次租约过期同样进入未签名的 `completed` / `infra_fault` / `timeout`，不会出现持久队列的 `exhausted`；排障时不能按 `exhausted` 查找。

## 与 Host 的分工

- **Host**：项目、交付与派发状态的权威（主库状态由 Host 维护）；决定哪些 Worker 可接单（`PM_VERIFY_WORKER_ID` 固定单节点，或用 `*` 接收多节点、`PM_VERIFY_REQUIRED_MODULES`；`*` 只适用于 `lean4:l1` / `lean4:l1-glue` 池，专用档位队列仍绑定具体 Worker）；验收签名回执并回写结果。
- **`pm-verifier-server`**：队列、租约、重排与终态、签名回执（`PM_VERIFY_RECEIPT_KEY` / `PM_VERIFY_RECEIPT_KEY_ID`）、防自验证（`PM_VERIFY_ALLOW_SELF_VERIFY=0`）、负向金丝雀隔离；配置 `PM_VERIFY_HOST_URL` 时向 Host 核验 Worker 的 PAT（`GET /api/health`）；只有同时配置 `PM_VERIFY_HOST_CALLBACK_TOKEN` 才会异步回调 `POST /internal/verifiers/quarantine` 上报隔离，仅设 URL 时隔离记录可能只留在 Verifier 本地。
- **`pm-worker`**：领取、执行、续租、上报回执与资源/健康信息；不持有 Host 或 PM 数据库凭据，也不写 Host 状态。

## 资源配置（#35 / #36 之后）

- 不再给 Lean 设固定的 16 GiB `RLIMIT_AS`：沿用进程已有地址空间限制，实际内存由 Lean 的 `-M` 堆上限和容器 cgroup 限制约束。
- 默认超时 180 秒（`PM_VERIFY_LEAN_TIMEOUT_SECS`，1–600）。普通任务默认堆 1024 MiB；导入可能涉及 Mathlib 时默认至少 8192 MiB，显式设置更小会被拒绝。`PM_VERIFY_LEAN_MEMORY_MB` 允许 256–32768。
- 线程默认按 CPU 配额向上取整、封顶 16；显式 `PM_VERIFY_LEAN_THREADS` 允许 1–64，但不能超过可分配线程数。资源准入与压力暂停细节见 [RESOURCE_BUDGET.md](RESOURCE_BUDGET.md)。

## 可信 L1 的项目依赖

此配置只用于通过 `/v1/enqueue-lean` 发送源码的 `lean4:l1` 终审。先升级 Server，再升级有对应项目基线的 Worker，最后在 Host 启用要求。不要把同名但不同版本的项目放到同一个环境 ID 下。

- 多节点终审池的 Host 使用既有的 `PM_VERIFY_WORKER_ID=*` 来接收不同合格节点的签名结果。固定单节点配置仍只接受指定 ID。Host 在固定环境中设置 `PM_VERIFY_REQUIRED_MODULES=Project.Core,Project.Facts`。它只把项目白名单中、本次组装出的导入头实际使用的配置项写入 `required_modules`。仅允许导入的模块没有可用性承诺。未配置时省略此字段。
- Worker 在已有本地 Lean/Lake 基线配置上设置 `PM_VERIFY_CAPABILITY=lean4:l1`、与 Server 相同的 `PM_VERIFY_ENVIRONMENT` 和 `PM_VERIFY_LEAN_MODULES=Project.Core,Project.Facts`。使用容器时要把这些变量传入进程。两份列表均为精确模块名，最多 128 项、8192 字节。启用时不能同时设置本地计划目录 `PM_VERIFY_PLANS`。
- Worker 在首次领取前预留本地资源，逐项运行独立导入检查。只把通过检查的模块放入 `/v1/resource-claim` 的 `X-PM-Lean-Modules` 请求头，并同时发送通道、环境和节点 ID。能力不授予信任，也不豁免防自验证。旧版 `/v1/claim` 和兼容草稿入口即使带模块头也只能领取无此要求的任务。常驻 Worker 只撤回独立导入检查确认不可用的模块。组合导入失败时，在原探测时限内逐项复查。源码错误不会撤回健康模块。临时 CPU 或内存不足时暂停领取或推迟高内存探测，资源恢复后重试待测模块。修复缺失产物或 Lake 搜索路径后，重启 Worker 重新探测。

队列在发放租约前同时检查资源资格和模块集合。资源不足时沿用 [资源准入协议](../deploy/README.md#resource-protocol-v1)，在 `/v1/start` 之前拒领不消耗尝试次数。在 `/v1/status` 中，`queued` 且 `scheduling.reason=waiting_for_eligible_worker` 表示仍在等待合格节点。检查 `scheduling.required_modules` 和 `scheduling.environment_fault_workers`。等待本身不消耗尝试次数。

Worker 在执行前及拒证前用相同基线独立复查声明的模块。环境探针失败时返回 `infra_fault/environment`，资源或超时故障保留原有分类。队列沿用尝试上限。未确认模块故障时，新 Worker 在环境错误回执上附带 `X-PM-Module-Fault: none`，允许同一节点重试。已确认模块故障或旧版未区分故障原因时，当前请求跳过该节点，重启后仍生效。未声明的错误导入和真正的证明错误不会仅因诊断文本触发环境重试。

声明任务未结清时请保留新版 Server 和队列数据。旧 Server 不识别新增字段，不能用于承接这些请求。草稿、专用通道和旧任务不自动推断依赖。
