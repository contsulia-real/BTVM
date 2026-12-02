# BTVM — 纯平衡三进制存算一体虚拟机

**BTVM（Balanced Ternary Virtual Machine）** 是一套采用纯平衡三进制与存算一体（TCIM, Ternary Computing-in-Memory）架构的独立计算系统及 Rust 参考实现。

- 当前版本：`0.1.0`（Rust 2021）
- 依赖分层：核心执行库（`--no-default-features`）、TASM 汇编/反汇编工具链（`crates/tasm`）与 Tril 编译器（`crates/tril`）**0 外部依赖**；`std-host`（`btvm` CLI/`StdHost` 默认特性）仅引入 `cap-std = "4.0.3"` 提供 OS 句柄级目录沙箱（规避 `RUSTSEC-2026-0482`）
- 安全性：全工作区 Rust 源码零 `unsafe`（`clippy --workspace --all-targets -- -F unsafe_code`）
- 架构与语言规范：[docs/BTVM-Specification.md](docs/BTVM-Specification.md) · [docs/Tril-Specification.md](docs/Tril-Specification.md)

---

## 核心架构特性

- **纯平衡三进制底座**：数位 `T = {-1, 0, +1}`（文本记号 `-`、`0`、`+`），固定 `27T` 机器字（`±3,812,798,742,493`），对称值域无补码符号位缺陷，支持平衡模归约与三值逻辑（`LUT3` 真值表恰可存入单个 27T 机器字）。
- **存算一体（TCIM）无通用寄存器模型**：控制器仅持有控制状态 `ID`、`PC`、`FP`、`EXEC` 与 `Fault`，不设通用数据寄存器组、硬件操作数栈、条件标志或中央数据 ALU；标量运算即长度为 `1` 的内存向量运算。
- **稀疏压缩 Bank 与动态内存**：`[-H, +H]` 单 Trit 平衡寻址（`0` 不是空指针，ATI 规范空指针为 `-H`），独立 `R/W/X` 映射区间、64 路缓存行对齐按需稀疏 5T/Byte Bank（全零块编码为 `121`），支持运行时 `MEM_MAP` / `MEM_UNMAP`（清零并回收空闲 Bank） / `MEM_PROTECT`。
- **61 条原生内存到内存指令与统一 12 态寻址**：
  - **P0 基础指令（40 条）**：数据（`FILL`/`COPY`）、整数算术（`ADD`~`SIGN`）、扩展精度（`ADDO`/`SUBO`/`ADDC`/`SUBC`/`MULW`/`DIVR`）、逐 Trit 三值逻辑（`NOT`~`LUT3`）、移位排列（`SHL`~`REV`）、关系选择（`CMP`/`EQ`/`SEL3`）、归约向量（`SUM`/`DOT`/`TDOT`）、三向控制流（`JMP`/`JAL`/`BR3`/`BRS`/`BRCMP`）与系统控制（`NOP`/`HALT`/`TRAP`）。
  - **P1-A 原生平衡三进制浮点 BTF（扩展操作码 `78`，12 条）**：纯整数 `U256` SoftFPU 实现 `Float27`（21T+6T）与 `Float54`（45T+9T），全零即唯一规范 `0.0`，采用最近可表示值、等距向零舍入，包含 `FADD`/`FSUB`/`FMUL`/`FDIV`/`FNEG`/`FABS`/`FSQRT`/`FCMP`/`FCLASS`/`ITOF`/`FTOI`/`FCVT`。
  - **P1-B 多控制器并发与原子操作（扩展操作码 `79`，6 条）**：提供 `CAS`/`XCHG`/`SPAWN`/`JOIN`/`CID`/`YIELD`、单控制器异常隔离、两阶段 `JOIN` 权限重检与死锁检测（`ControllerDeadlock`），以及**确定性轮转（`round-robin`）与持久线程池跨 Bank 并行（`parallel`）双模式顺序一致性引擎**。
  - **P2 系统接口、统一 `FP` 寻址与 ATI v1（新增 3 条：`SYSCALL`/`GETFP`/`SETFP` + 13 个原生系统调用）**：全指令对称支持 12 态寻址（Abs / PC 相对 / FP 相对各 4 态 + 4T `next`）、ATI v1 分离调用帧 ABI（天然支持独立编译、递归与多控制器重入）、内存消息块 `SYSCALL [D_resp], [A_req]`（9T UTF-8 字节流 + 1T 5T/Byte 原始 Trit 块流、能力沙箱文件 I/O、动态内存、时钟与命令行参数）及可插拔 `Host` / `MemoryHost` / `StdHost`。
- **高性能解码与内存到内存执行引擎**：支持特化 5T/Byte 查表解包、栈内联零堆分配指令解码、O(1) `code_epoch` 失效直接映射指令解码缓存（`DecodeCache`），以及同相位 5T 压缩块直算（`COPY`/`FILL.1`/`NOT`/`AND`/`OR`/`XOR`）。
- **P3 原生高级语言 Tril 与 `tric` 编译器（`crates/tril`）**：目标驱动 `TCIM-MIR` 及跨基本块常量传播/活跃性优化器（`opt`）、多文件源码级高亮诊断（含次级对照 `note:` 标签与多错误聚合）、TASM 源码行号注释（`--emit=tasm`）、明确 `Move`/`Borrow`/`Drop` 与编译期 RAII、全量单态化泛型、`interface` 静/动双态多态、栈打包可变参数与 `Display`、完整标准库（`std.{sys,io,fs,env,parallel,option,math,str,collections,algo}`，含 `StringSet`/`IntSet` 与迭代堆排序/二分查找），以及直通 BTVM 硬件的 `unsafe { asm { ... } }`，全编译器 0 外部依赖、0 `unsafe`。
- **完整无损工具链**：`tric` 编译器（`check`/`build`）、独立 `tasm` 双遍汇编与无损反汇编器（含 `.utf8` 与 `FP` 语法，严格满足 `assemble(disassemble(P)) == P`）、原生 TEF（`.tef`）可执行映像格式与 `btvm run` 虚拟机运行时 CLI。

---

## 目录结构

```text
src/
  core.rs          # 平衡三进制算术、逻辑、移位、u64 快路径编码与 5T/Byte 打包
  btf.rs           # 零堆分配 U256 纯整数 SoftFPU（Float27 / Float54）
  memory.rs        # 排序权限映射表、动态映射/回收、UNPACK_5TRITS L1 查表解包与 64 路按需稀疏 Bank 分片表
  isa.rs           # 唯一指令描述表（61 条指令、12 态统一寻址）与栈内联零分配编解码
  host.rs          # Host trait、零依赖确定性 MemoryHost 与 cap-std 能力沙箱 StdHost
  tcim.rs          # 内存到内存执行引擎、DecodeCache、5T 压缩块直算与跨 Bank 分片规划器
  vm.rs            # 无通用寄存器多控制器状态（ID/PC/FP）、O(1) epoch 解码缓存、SYSCALL、ExecutionProfile 与双模式调度器
  worker_pool.rs   # 零 unsafe 持久常驻线程池（惰性启停、支持多控制器批次与单指令跨 Bank 分片）
  tef.rs           # TEF v1 流式序列化、防 OOM 校验与装载器
  cli.rs / main.rs # btvm 运行时命令行入口（btvm run，支持 --dir / --ro-dir / --profile / -- <args>）
crates/tasm/
  src/             # 独立零依赖 TASM/TEF 工具箱（assembler/disassembler/tasm CLI）
  tests/           # tasm 二进制 CLI 往返与错误码验收测试
crates/tril/
  src/             # Tril 编译器与标准库注入（lexer/parser/check/lower/mir/opt/codegen/tric）
  tests/           # P3-A1 ~ P3-B4 全量语言/并发/标准库/多错误诊断验收与 tril_examples_verify 示范程序校验
examples/
  bigint_81t.tasm           # 81-Trit 显式进位链加减与 54-Trit 精确乘法
  lut3_full_adder.tasm      # LUT3 真值表向量单 Trit 全加器
  float54_newton_sqrt.tasm  # Float54 牛顿迭代平方根与原生 FSQRT.54 校验
  cas_work_queue.tasm       # 多控制器 CAS 无锁任务认领与并发汇总
  ternary_nn_parallel.tasm  # 多控制器独立 Bank 并行三值神经网络层（TDOT + Float54）
  ati_recursive_parallel.tasm # ATI v1 分离调用帧递归与多控制器共享代码重入并发
  p2_sandbox_io.tasm        # 动态内存、沙箱文件双模式（9T UTF-8 + 1T 5T 块流）I/O 与命令行参数
  tril/
    string_concat.tril       # 默认 val 绑定、var 字段内部可变、隐式 Move、无参省括号调用与字符串插值
    ternary_nn_parallel.tril # Tril 结构化并发（Scope + AtomicI27）三值神经元向量 TDOT 与 f54 激活
    matrix_reduction.tril    # 常量泛型定长向量融合计算、select3 与 Display 格式化输出
    sandbox_wordcount.tril   # Result<i27, Error> + std.env/std.fs 沙箱文本行/词/字节统计
  btvm_bench.rs             # Release 标量控制流、大向量与多 Bank 并行加速比基准
tests/
  p0_acceptance.rs              # P0 全量验收（40 条指令、7 种异常、自修改代码、CLI）
  p1a_float_acceptance.rs       # P1-A 浮点全量验收（12 条指令、舍入边界、FTOI 原子异常）
  p1b_concurrency_acceptance.rs # P1-B 并发全量验收（6 条指令、5T 字节隔离、稀疏按需分配、死锁、双模式）
  p2a_fp_abi_acceptance.rs      # P2-A 全量验收（12 态统一寻址、GETFP/SETFP/SPAWN、.utf8、ATI v1 递归重入）
  p2b_syscall_io_acceptance.rs  # P2-B 全量验收（13 个系统调用、11 种错误码、动态内存回收、cap-std CLI 沙箱）
  examples_verify.rs            # 全部 7 个示范程序汇编、无损往返与执行校验
  stress_and_fuzz.rs            # 确定性 TEF 模糊、61 指令随机往返、SoftFPU 与并发压测
```

---

## 快速开始

### 构建与命令行用法

```sh
cargo build --workspace --release
```

工具链命令行用法：

```sh
tasm <input.tasm> -o <output.tef>
tasm -d <input.tef> -o <output.tasm>
tasm --disassemble <input.tef> -o <output.tasm>
btvm run <input.tef> [--schedule <round-robin|parallel>] [--profile] [--dir <path>]... [--ro-dir <path>]... [--memory <address>:<length>]... [-- <prog_args>...]
```

运行内置示范程序（以 4 控制器独立 Bank 并行三值神经网络为例）：

```sh
cargo run --release -p tasm -- examples/ternary_nn_parallel.tasm -o target/nn.tef
cargo run --release -- run target/nn.tef --schedule parallel --memory 2000:54 --memory 2054:54
cargo run --release -p tasm -- -d target/nn.tef -o target/nn_roundtrip.tasm
```

编译并运行 Tril 高级语言示范程序：

```sh
cargo run --release -p tril --bin tric -- build examples/tril/ternary_nn_parallel.tril -o target/tril_nn.tef
cargo run --release -- run target/tril_nn.tef --schedule parallel
```

### 运行全量测试与性能基准

```sh
cargo fmt --all --check
cargo test --no-default-features --lib   # 零外部依赖核心单测
cargo clippy --workspace --all-targets -- -F unsafe_code -D warnings
cargo test --workspace --release
cargo run --release --example btvm_bench
```

当前全工作区共包含 **358 项测试**（140 项单元测试 + 218 项集成/验收/示范/压测：其中 `btvm` 175 项、`tasm` 16 项、`tril` 167 项），全部零警告、零 Rust `unsafe` 通过。

---

## 实测性能基准（Release）

在 20 逻辑核宿主上运行 `cargo run --release --example btvm_bench` 的参考实测结果（不含汇编与校验时间；启用特化编解码、`O(1)` epoch 解码缓存、同相位 5T 压缩块直算、持久常驻线程池与单指令跨 Bank 分片；每项均断言 `RoundRobin` 与 `BankParallel` 全部映射内存逐 Trit 完全相等）：

- **标量紧循环控制流**（`200,000` 次迭代，每轮 3 条指令 `ADD.27 + SUB.27 + BRCMP.27`，`RoundRobin`）：**393.825 ms**（**1.52 M insns/s**）

### 单控制器大向量跨 Bank 并行（1 个 BTVM 控制器，每项重复 8 轮，下表时间为 8 轮累计耗时）

| 向量运算 | 规模 | `RoundRobin`（8 轮累计） | `BankParallel`（8 轮累计） | 实测加速比 | 吞吐（单核 → 并行） |
|---|---:|---:|---:|---:|---|
| `ADD.27` | 65,536 元素（1,769,472T） | 74.965 ms | 16.372 ms | **4.58×** | 188.8 → **864.6 M trits/s**（32.02 M elements/s） |
| `TDOT.27` | 65,536 元素 | 17.955 ms | 6.046 ms | **2.97×** | 29.20 → **86.72 M MACs/s** |
| `COPY` | 262,144 Trit | 2.163 ms | 2.080 ms | 1.04×\* | **969.6 → 1,008.2 M trits/s** |
| `LUT3` | 262,144 Trit | 11.290 ms | 3.949 ms | **2.86×** | 185.7 → **531.0 M trits/s** |
| `FADD.54` | 8,192 元素 | 80.522 ms | 19.187 ms | **4.20×** | 813.9K → **3.42 M ops/s** |
| `FMUL.54` | 8,192 元素 | 208.810 ms | 37.835 ms | **5.52×** | 313.9K → **1.73 M ops/s** |
| `FSQRT.54` | 8,192 元素 | 353.707 ms | 63.414 ms | **5.58×** | 185.3K → **1.03 M ops/s** |

> \* `COPY` 启用同相位 5T 压缩块直拷后，262,144 Trit（压缩后约 52 KB）单次指令平均耗时约 0.26 ms（并行吞吐约 **1,008.2 M trits/s**）；在该规模下多线程唤醒与同步开销与并行收益基本持平。

### 多控制器独立 Bank 并行（持久常驻线程池，每控制器 2,048 元素跨 23 个独立 Bank，1 组配对样本 × 16 轮 `ADD.27 + FMUL.54 + TDOT.27`）

| 控制器数 | `RoundRobin` 耗时 | `BankParallel` 耗时 | 实测加速比 | 并行批次数 | 最大并行批次 |
|---:|---:|---:|---:|---:|---:|
| 4 | 397.828 ms | 299.414 ms | **1.329×** | 56 | 4 |
| 8 | 899.219 ms | 405.414 ms | **2.218×** | 60 | 8 |
