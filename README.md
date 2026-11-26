# BTVM — 纯平衡三进制存算一体虚拟机

**BTVM（Balanced Ternary Virtual Machine）** 是一套采用纯平衡三进制与存算一体（TCIM, Ternary Computing-in-Memory）架构的独立计算系统及 Rust 参考实现。

- 当前版本：`0.1.0`（Rust 2021）
- 外部依赖：`0`（仅使用 Rust 标准库）
- 安全性：全仓库零 `unsafe`
- 架构规范：[docs/BTVM-Specification.md](docs/BTVM-Specification.md)

---

## 核心架构特性

- **纯平衡三进制底座**：数位 `T = {-1, 0, +1}`（文本记号 `-`、`0`、`+`），固定 `27T` 机器字（`±3,812,798,742,493`），对称值域无补码符号位缺陷，支持平衡模归约与三值逻辑（`LUT3` 真值表恰可存入单个 27T 机器字）。
- **存算一体（TCIM）无寄存器模型**：控制器仅持有 `ID`、`PC`、`EXEC` 与 `Fault`，不设通用寄存器组、硬件操作数栈、条件标志或中央数据 ALU；标量运算即长度为 `1` 的内存向量运算。
- **稀疏压缩 Bank 内存**：`[-H, +H]` 单 Trit 平衡寻址（`0` 不是空指针，无对齐限制），独立 `R/W/X` 映射区间与粒度 `19,683T`（`3^9`）的 5T/Byte 稀疏压缩 Bank（全零块编码为 `121`，信息利用率约 99.06%）。
- **58 条原生内存到内存指令**：
  - **P0 基础指令（40 条）**：数据（`FILL`/`COPY`）、整数算术（`ADD`~`SIGN`）、扩展精度（`ADDO`/`SUBO`/`ADDC`/`SUBC`/`MULW`/`DIVR`）、逐 Trit 三值逻辑（`NOT`~`LUT3`）、移位排列（`SHL`~`REV`）、关系选择（`CMP`/`EQ`/`SEL3`）、归约向量（`SUM`/`DOT`/`TDOT`）、三向控制流（`JMP`/`JAL`/`BR3`/`BRS`/`BRCMP`）与系统控制（`NOP`/`HALT`/`TRAP`）。
  - **P1-A 原生平衡三进制浮点 BTF（扩展操作码 `78`，12 条）**：纯整数 `U256` SoftFPU 实现 `Float27`（21T+6T）与 `Float54`（45T+9T），全零即唯一规范 `0.0`，采用最近可表示值、等距向零舍入，包含 `FADD`/`FSUB`/`FMUL`/`FDIV`/`FNEG`/`FABS`/`FSQRT`/`FCMP`/`FCLASS`/`ITOF`/`FTOI`/`FCVT`。
  - **P1-B 多控制器并发与原子操作（扩展操作码 `79`，6 条）**：兼容 TEF v1，提供 `CAS`/`XCHG`/`SPAWN`/`JOIN`/`CID`/`YIELD`、单控制器异常隔离、环路 `JOIN` 死锁检测（`ControllerDeadlock`），以及**确定性轮转（`round-robin`）与 Bank 级无冲突多线程并行（`parallel`）双模式顺序一致性引擎**。
- **完整无损工具链**：双遍 TASM 汇编器、原生 TEF（`.tef`）可执行映像格式、严格满足 `assemble(disassemble(P)) == P` 的无损反汇编器与 `btvm` CLI。

---

## 目录结构

```text
src/
  core.rs          # 平衡三进制算术、逻辑、移位、u64 快路径编码与 5T/Byte 打包
  btf.rs           # 零堆分配 U256 纯整数 SoftFPU（Float27 / Float54）
  memory.rs        # 排序权限映射表、UNPACK_5TRITS L1 查表解包与 64 路缓存行对齐按需稀疏 Bank 分片表
  isa.rs           # 唯一指令描述表（58 条指令）与按字段流式编解码
  tcim.rs          # 内存到内存执行引擎、5T 压缩块直算（COPY/FILL.1/NOT/AND/OR/XOR）与跨 Bank 分片规划器
  vm.rs            # 无寄存器多控制器状态、异常隔离、死锁检测与双模式调度器
  worker_pool.rs   # 零 unsafe 持久常驻线程池（惰性启停、支持多控制器批次与单指令跨 Bank 分片）
  tef.rs           # TEF v1 流式序列化、防 OOM 校验与装载器
  assembler.rs     # 双遍 TASM 汇编器
  disassembler.rs  # 无损 TEF 反汇编器
  cli.rs / main.rs # btvm 命令行入口
examples/
  bigint_81t.tasm           # 81-Trit 显式进位链加减与 54-Trit 精确乘法
  lut3_full_adder.tasm      # LUT3 真值表向量单 Trit 全加器
  float54_newton_sqrt.tasm  # Float54 牛顿迭代平方根与原生 FSQRT.54 校验
  cas_work_queue.tasm       # 多控制器 CAS 无锁任务认领与并发汇总
  ternary_nn_parallel.tasm  # 多控制器独立 Bank 并行三值神经网络层（TDOT + Float54）
  btvm_bench.rs             # 零依赖 Release 性能与多 Bank 并行加速比基准
tests/
  p0_acceptance.rs              # P0 全量验收（40 条指令、7 种异常、自修改代码、CLI）
  p1a_float_acceptance.rs       # P1-A 浮点全量验收（12 条指令、舍入边界、FTOI 原子异常）
  p1b_concurrency_acceptance.rs # P1-B 并发全量验收（6 条指令、5T 字节隔离、死锁、双模式）
  examples_verify.rs            # 全部 5 个示范程序汇编、无损往返与执行校验
  stress_and_fuzz.rs            # 确定性 TEF 模糊、58 指令随机往返、SoftFPU 与并发压测
```

---

## 快速开始

### 构建与命令行用法

```sh
cargo build --release
```

CLI 子命令：

```sh
btvm assemble <input.tasm> -o <output.tef>
btvm disassemble <input.tef> -o <output.tasm>
btvm run <input.tef> [--schedule <round-robin|parallel>] [--memory <address>:<length>]...
```

运行内置示范程序（以 4 控制器独立 Bank 并行三值神经网络为例）：

```sh
cargo run --release -- assemble examples/ternary_nn_parallel.tasm -o target/nn.tef
cargo run --release -- run target/nn.tef --schedule parallel --memory 2000:54 --memory 2054:54
cargo run --release -- disassemble target/nn.tef -o target/nn_roundtrip.tasm
```

### 运行全量测试与性能基准

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --release
cargo run --release --example btvm_bench
```

当前共包含 **159 项测试**（110 项单元测试 + 49 项集成/验收/压测），全部零警告通过。

---

## 实测性能基准（Release）

在 20 逻辑核宿主上运行 `cargo run --release --example btvm_bench` 的参考实测结果（不含汇编与校验时间；启用 L1 `UNPACK_5TRITS` 查表解码、同相位 5T 压缩块直算、持久常驻线程池与单指令跨 Bank 分片；每项均断言 `RoundRobin` 与 `BankParallel` 全部映射内存逐 Trit 完全相等）：

### 单控制器大向量跨 Bank 并行（1 个 BTVM 控制器，每项重复 8 轮，下表时间为 8 轮累计耗时）

| 向量运算 | 规模 | `RoundRobin`（8 轮累计） | `BankParallel`（8 轮累计） | 实测加速比 | 吞吐（单核 → 并行） |
|---|---:|---:|---:|---:|---|
| `ADD.27` | 65,536 元素（1,769,472T） | 103.1 ms | 27.9 ms | **3.70×** | 137.3 → **507.7 M trits/s** |
| `TDOT.27` | 65,536 元素 | 21.4 ms | 7.2 ms | **2.99×** | 24.55 → **73.29 M MACs/s** |
| `COPY` | 262,144 Trit | 1.58 ms | 1.66 ms | 0.95×\* | **1,327.3** / 1,265.3 M trits/s |
| `LUT3` | 262,144 Trit | 10.3 ms | 3.9 ms | **2.65×** | 204.3 → **541.2 M trits/s** |
| `FADD.54` | 8,192 元素 | 75.7 ms | 17.8 ms | **4.26×** | 866.3K → **3.69 M ops/s** |
| `FMUL.54` | 8,192 元素 | 182.9 ms | 41.4 ms | **4.42×** | 358.4K → **1.58 M ops/s** |
| `FSQRT.54` | 8,192 元素 | 272.7 ms | 55.2 ms | **4.94×** | 240.3K → **1.19 M ops/s** |

> \* `COPY` 启用同相位 5T 压缩块直拷后，262,144 Trit（压缩后约 52 KB）单次指令平均耗时约 0.20 ms（单核吞吐约 **1.33 Gtrits/s**）；在该规模下多线程唤醒与同步开销与并行收益基本持平。

### 多控制器独立 Bank 并行（持久常驻线程池，每控制器 2,048 元素跨 23 个独立 Bank，2 组配对样本 × 16 轮 `ADD.27 + FMUL.54 + TDOT.27`）

| 控制器数 | `RoundRobin` 耗时 | `BankParallel` 耗时 | 实测加速比 | 并行批次数 | 最大并行批次 |
|---:|---:|---:|---:|---:|---:|
| 4 | 879.2 ms | 624.9 ms | **1.41×** | 112 | 4 |
| 8 | 1,724.3 ms | 700.2 ms | **2.46×** | 120 | 8 |
