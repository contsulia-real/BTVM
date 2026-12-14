# BTVM

**纯平衡三进制存算一体（TCIM）虚拟机与 Tril 全栈工具链。**

BTVM 使用 Rust（2024 Edition）从零构建了一套不依赖二进制补码假设的独立计算栈——包含平衡三进制 27-Trit 指令集、无通用寄存器存算一体执行引擎、自动异构加速后端，以及原生高级语言 **Tril**、包管理器 **trit**、语言服务器 **tril-lsp** 与原生 GUI 框架。

[核心特性](#核心特性) · [Tril 一瞥](#tril-一瞥) · [快速开始](#快速开始) · [生态组件](#生态组件) · [性能快照](#性能快照) · [规范文档](#规范文档)

---

## 核心特性

- **纯平衡三进制与存算一体（TCIM）**：基于对称数位 `{-1, 0, +1}` 与固定 `27T` 机器字，不设通用寄存器组、硬件操作数栈或条件标志，标量运算即长度为 `1` 的内存向量运算；原生支持三值逻辑（`LUT3`）、三向控制流及纯整数平衡三进制浮点（`Float27` / `Float54`）。
- **零 `unsafe` 核心与自动异构加速**：核心执行引擎与编译器保持零外部依赖、零 `unsafe`；默认启用 AVX2/NEON SIMD、Cranelift JIT、`wgpu` GPU（纯 Safe WGSL + VRAM 常驻缓存）与跨 Bank 多控制器并行，全部通过逐 Trit 差分验证，并在不支持设备上自动平滑降级。
- **Tril 语言与一体化工具链**：内置零依赖编译器 `talc`、无损汇编/反汇编器 `tasm`、包与工程管理器 `trit`（支持 `.tlib` 静态库、`.dyna` 运行时动态库与内容寻址 Store）、交互式调试器及 `tril-lsp`。
- **能力沙箱与反伪造权限模型**：基于 `cap-std` 目录沙箱与嵌入 `.tef` 映像的客观权限清单，提供四级按需提权提示；内置网络（TCP / UDP / TLS / QUIC）与原生 `wgpu` 2D 图形合成器。

---

## Tril 一瞥

```tril
use std.io.println

func main() -> i27 {
    a: vec<i27, 4> = [4, -2, 7, 1]
    b: vec<i27, 4> = [3, 5, -1, 2]
    signs: vec<trit, 4> = [0t+, 0t-, 0t0, 0t+]

    val combined = a + b
    val blended = select3(signs, b, a, combined)
    println("sum=${combined.sum}, dot=${a.dot(b)}, tdot=${blended.tdot(signs)}")
    return 0
}
```

更多汇编、Tril 语言、多控制器并发、动态库插件与 GUI 完整工程示例见 [examples/](examples/)。

---

## 快速开始

需要 Rust 2024 工具链。克隆仓库后构建全套工具链：

```sh
cargo build --workspace --release
```

使用 `trit` 创建并运行一个 Tril 项目（支持 `bin` / `lib` / `dyna` / `workspace` / `parallel` / `gui` 等模板）：

```sh
cargo run --release -p trit -- new hello
cd hello
trit run
```

或直接运行仓库自带的示例工程与单文件示例：

```sh
# 运行并发统计示例工程
cargo run --release -p trit -- run --manifest-path examples/projects/parallel_stats/trit.toml

# 编译并运行单个 Tril 文件
cargo run --release -p tril --bin talc -- build examples/tril/matrix_reduction.tril -o target/matrix.tef
cargo run --release -- run target/matrix.tef
```

所有 CLI（`btvm` / `tasm` / `talc` / `trit`）均提供 `--help` 查看完整子命令与选项（如 `--backend`、`--schedule`、`--profile`、`debug`、`perm` 等）。

---

## 生态组件

| 组件 | 说明 |
|---|---|
| `btvm` / `btvmw` | 核心虚拟机与运行、交互式调试（`debug`）、权限管理（`perm`）CLI；`btvmw` 为 Windows 无控制台 GUI 启动器 |
| `btvm-simd` / `btvm-jit` / `btvm-gpu` | 默认开启的 SIMD（AVX2/NEON）、Cranelift JIT 与 `wgpu` GPU 加速后端 |
| `btvm-tls` / `btvm-quic` / `btvm-gui` | 零 `unsafe` TLS、QUIC 网络后端与 `winit + wgpu` 2D 图形合成宿主层 |
| `tasm` | 零依赖汇编器、反汇编器与映像检视工具（支持 `.tef` / `.tlib` / `.dyna`） |
| `tril`（`talc`） | 零依赖 Tril 语言编译器与 22 个内置 `std.*` 标准库模块（支持预编译缓存） |
| `trit` | 工程与包管理器（Workspace、增量缓存、格式化、测试、调试与内容寻址 Store） |
| `tril-lsp` / `editors/` | Tril 语言服务器与编辑器插件 |
| `libs/btvm_ui` | 纯 Tril 编写的声明式 Material Design 3 UI 组件库（以 `btvm_ui.dyna` 分发） |

---

## 性能快照

以下为 20 逻辑核宿主上的 Release 实测代表项（AVX2 + Cranelift JIT + Vulkan `wgpu` 自动启用，全项逐 Trit 校验与参考引擎一致）：

| 场景 | 实测结果 |
|---|---|
| 标量紧循环（200k 轮，Tril + JIT） | **2.83 ms**（手写 TASM 为 3.74 ms / 160.5M insns/s） |
| 单控制器大向量跨 Bank 并行（`ADD.27`，65k × 8 轮） | **187.1M elements/s**（5.05G trits/s） |
| GPU VRAM 常驻流水线（`ADD + MUL + TDOT`，262k × 4 轮） | **10.79 ms**（相对 AVX2 CPU **1.91×**） |
| 多控制器独立 Bank 并行（8 控制器，持久线程池） | **2.68×** 加速比 |

复现基准：

```sh
cargo run --release --example btvm_bench
```

---

## 规范文档

BTVM 各层架构与语义以 `docs/` 下的规范文档为唯一真源：

- [BTVM-Specification.md](docs/BTVM-Specification.md) — 平衡三进制底座、TCIM ISA、BTF 浮点、并发与系统调用规范
- [Tril-Specification.md](docs/Tril-Specification.md) — Tril 语言语法、类型与所有权系统、TCIM-MIR 与 ABI 规范
- [BTVM-Library-Specification.md](docs/BTVM-Library-Specification.md) — `.tlib` 静态库、`.dyna` 动态共享库与 `trit` 包管理规范
- [BTVM-Network-and-Permissions-Specification.md](docs/BTVM-Network-and-Permissions-Specification.md) — 原生网络、TLS/QUIC 与按需提权安全规范
- [BTVM-GUI-Specification.md](docs/BTVM-GUI-Specification.md) — 图形系统调用与可信提权 UI 防伪造规范
- [BTVM-UI-Specification.md](docs/BTVM-UI-Specification.md) — `btvm_ui.dyna` 声明式 UI 引擎与组件规范

---

## 开发与验证

```sh
cargo fmt --all --check
cargo test --no-default-features --lib   # 验证核心零依赖构建
cargo test --workspace --release         # 全工作区单元/验收/差分测试
```
