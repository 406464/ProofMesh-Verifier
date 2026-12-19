# ProofMesh Verifier

独立验证服务的第一步是锁定输入与回执的关联关系。当前 CLI 只校验协议 v1 的元数据。读取单个不超过 16 KiB 的 JSON，检查标识、内容摘要格式和版本，拒绝未知字段。合法输入返回原请求、`execution=not_run` 和空判定。退出码 0 只表示输入合法。

```sh
cargo test --locked
cargo run --locked --quiet < examples/lean4-proof.json
cargo run --locked --quiet < examples/parity-725.json
```

样例使用研究台 ID 的 UTF-8 字节作为合成产物。部署前还需验证实际产物摘要、身份、作业租约、执行环境及结果回放。目前无队列、网络、编译、证书或可信签发功能。v3 Worker 继续独立运行。

## 协作

使用 Rust 1.88+，建议在 Linux 运行。参见[主仓架构提案](https://github.com/ProofMesh-org/ProofMesh/issues/885)和[本仓首期任务](https://github.com/ProofMesh-org/ProofMesh-Verifier/issues/1)。开发变更请基于 `dev`，稳定基线保留在 `main`。
