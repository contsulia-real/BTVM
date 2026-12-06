# BTVM 多智能体开发与 Git 协作规范

本项目采用 **主控智能体（架构与审查）+ Codex（代码执行）** 分工协作模式。所有在仓库内工作的代码执行智能体必须严格遵守以下规则。

## 1. 架构与实现红线

- 架构唯一真源：`docs/BTVM-Specification.md`。严禁擅自修改架构规范或偏离规范语义（除非主控明确指示）。
- 核心执行库（`btvm --no-default-features` 下的 `core`、`btf`、`memory`、`tcim`、`isa`、`vm`、`backend`、`worker_pool`、`tef`、`Host` trait 与 `MemoryHost`）、汇编器/反汇编器（`tasm`）及编译器库（`crates/tril`、`talc`）**严格保持零外部依赖、零 `unsafe` 代码**（`btvm` 根 crate 本身启用 `#![forbid(unsafe_code)]`）。
- 仅 P2-B 的 `StdHost`/CLI 层允许按规范 §12.5 引入 `cap-std = "4.0.3"`；工程包管理与构建驱动 `crates/trit`（`trit` CLI）允许引入 `serde` 与 `toml` 解析 `trit.toml`，且项目自身 Rust 源码始终保持 **零 `unsafe`**（不得将外部依赖反向渗入核心库、`tasm` 或 `tril`）。
- 独立可选加速 crate（`crates/btvm-simd`、`crates/btvm-jit`、`crates/btvm-gpu`）**默认开启**（仅在不支持的设备或用户显式关闭时自动降级/关闭）：允许仅在这些隔离加速 crate 内受控使用经审计的 `unsafe`（如 SIMD intrinsics、JIT W^X 内存、GPU FFI）与必要外部依赖（如 `cranelift-*`、`wgpu`），通过核心 `backend` trait 向 `btvm` 暴露 100% Safe Rust 接口，且必须全部通过与核心参考引擎（Reference Engine）的逐比特/逐异常差分测试。
- 版本号保持 `0.1.0`（TEF `Version +1`），未经主控明确要求不得修改 `Cargo.toml` 版本号。
- 禁止上帝文件（God File）：单个生产源码文件应保持职责单一，原则上控制在约 700–800 行以内；当模块继续膨胀或承担多项独立职责时，应按 Rust 2024 子模块方式（`foo.rs` + `foo/*.rs`，避免 `mod.rs`）拆分为内聚子模块，严禁继续向超大单文件追加代码。
- 不得扩大需求范围，不得跳过格式化与静态检查。

## 2. Git 操作纪律（强制）

- **允许执行的只读命令**：`git status`、`git diff`、`git log --oneline -n 10`。
- **严禁 Codex 擅自执行的写/历史操作**：
  - 禁止 `git add`、`git commit`、`git commit --amend`
  - 禁止 `git branch`、`git checkout`、`git switch`、`git merge`、`git rebase`、`git tag`
  - 禁止 `git reset`、`git revert`、`git clean`、`git stash`、`git push`
  - 禁止修改 `.git/` 或 `.gitignore`（除非主控明确下达任务）
- 所有代码改动保留在当前工作区中，由主控完成 `git diff` 独立逐行审查与全量验证后，统一由主控在 `main` 或特性分支提交并合并。

## 3. 构建与验证约定

- 本机如配置了 `sccache` 导致编译失败，仅在当前命令进程中临时设 `$env:RUSTC_WRAPPER = ''`。
- 提交前必须全部通过：
  - `cargo fmt --all --check`
  - `cargo clippy --workspace --all-targets -- -F unsafe_code -D warnings`（核心库、`tasm`、`tril`、`trit` 始终保持零 `unsafe`；独立加速 crate 单独核验）
  - `cargo test --no-default-features --lib`（核验核心引擎零外部依赖构建）
  - `cargo test` 与 `cargo test --release`
