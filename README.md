# BTVM — 纯平衡三进制存算一体虚拟机

**BTVM（Balanced Ternary Virtual Machine）** 是一套采用纯平衡三进制与存算一体（TCIM, Ternary Computing-in-Memory）架构的独立计算系统及 Rust 参考实现。

- 当前版本：`0.1.0`（Rust 2024）
- 依赖分层：核心执行库（`--no-default-features`）、TASM 汇编/反汇编工具链（`crates/tasm`）与 Tril 编译器（`crates/tril` / `talc`）**0 外部依赖**；`std-host`（`btvm` CLI/`StdHost` 默认特性）仅引入 `cap-std = "4.0.3"` 提供 OS 句柄级目录沙箱（规避 `RUSTSEC-2026-0482`）；工程包管理器 `crates/trit`（`trit` CLI）仅引入 `serde` + `toml` 解析 `trit.toml`；可选默认开启的 GPU 计算 crate `crates/btvm-gpu` 仅引入 `wgpu = "31.0.1"` / `pollster` / `bytemuck`
- 安全性：核心引擎、`tasm`、`tril`、`trit` 与 `btvm-gpu` 全量 Rust 源码**零 `unsafe`**（`btvm` 与 `btvm-gpu` 启用 `#![forbid(unsafe_code)]`）；默认开启的原生加速 crate `crates/btvm-simd`（AVX2/NEON）与 `crates/btvm-jit`（Cranelift `0.138.1`）仅在隔离 crate 内受控封装 SIMD intrinsics / JIT W^X 内存并暴露 100% Safe Rust 接口，在不支持设备或显式通过 `--backend` / `--no-*` 关闭时自动平滑降级
- 架构与语言规范：[docs/BTVM-Specification.md](docs/BTVM-Specification.md) · [docs/Tril-Specification.md](docs/Tril-Specification.md) · [docs/BTVM-Library-Specification.md](docs/BTVM-Library-Specification.md)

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
- **高性能解码与异构多层执行加速引擎**：支持特化 5T/Byte 查表解包、5-word/27-byte `W27` 批量编解码、栈内联零堆分配指令解码、O(1) `code_epoch` 失效直接映射指令解码缓存（`DecodeCache`）、无 SipHash 开销的 Bank-ID 整数快速哈希、栈内联 Bank 冲突追踪、标量 `count == 1` / 短 `COPY` 零栈清空快路径与同相位 5T 压缩块直算（`COPY`/`FILL.1`/`NOT`/`AND`/`OR`/`XOR`）；在此之上通过 `VectorBackend` + `BankResidency` 抽象默认挂载三重可选加速引擎（均通过逐比特/逐异常差分测试）：
  - **Stage B `btvm-simd`（AVX2 / NEON，默认开启）**：提供 `add_w27`/`sub_w27`/`tdot_w27`/`sum_w27`/`lut3`/`packed_not`/`packed_logic` 原生向量核函数；
  - **Stage C `btvm-jit`（Cranelift `0.138.1` Tier-1 JIT，默认开启）**：沿回边计数（`DEFAULT_JIT_THRESHOLD = 4096`）识别热循环闭环区域并执行寄存器槽位提升（最多 12 个 `W27` 槽位）与高精度别名/除零守护；
  - **Stage D `btvm-gpu`（`wgpu 31.0.1`，默认开启、`#![forbid(unsafe_code)]`）**：跨平台 WGSL 计算后端（Vulkan / DX12 / Metal / GLES），`Auto` 模式下按算子计算密度分级阈值（`DEFAULT_GPU_MIN_ELEMENTS = 65_536`，无 SIMD 的 `MUL`/`DOT` 自 65k 起、带 AVX2 的访存类算子自 1M 起），`--backend gpu` 可显式调度全 9 类向量核函数。
- **P3 原生高级语言 Tril 与 `talc` 编译器（`crates/tril`）**：目标驱动 `TCIM-MIR` 及跨基本块优化器（`opt`，含精确区间活跃性、`BranchCmp`/`BRCMP` 与 `BranchSign`/`BRS` 比较分支融合/特化、循环常量外提 LICM、循环旋转、循环内小叶函数内联、fallthrough `JMP` 省略、常量传播、死函数及虚表裁剪、单次使用临时槽转发与栈帧压缩）、多文件源码级高亮诊断（含次级对照 `note:` 标签与多错误聚合）、TASM 源码行号注释（`--emit=tasm`）、基于 `(PackageId, ModulePath)` 的包命名空间隔离与库模式（`--kind bin|lib`、`--lib`）、明确 `Move`/`Borrow`/`Drop` 与编译期 RAII、元组/区间/上下文 `type` 别名、54T 胖指针一等函数与闭包、全量单态化泛型、`interface` 超接口继承/默认方法/静态与动态双态多态、运算符重载（`std.cmp`/`std.ops`/`Clone`）、栈打包可变参数与 `Display`、内建诊断原语（`panic`/`assert`/`assert_eq`）、完整 `list<T>` 方法与高阶函数、完整标准库（`std.{sys,io,fs,env,dyna,parallel,option,cmp,ops,time,rand,math,str,collections,algo,test,json}`，含双模式字节/5T 块流与 `BufReader`/`BufWriter`、泛型 `Map`/`Set`/`Queue`/`Deque`/`Heap`/`StringBuilder`、`Duration`/`Instant`、`Rng`、BTF 数学与三进制操作、`AtomicBool`/`Mutex`/`Barrier`/`Channel`/`parallel_for`、`std.test`、`std.json`），以及直通 BTVM 硬件的 `unsafe { asm { ... } }`，全编译器 0 外部依赖、0 `unsafe`。
- **完整无损工具链与 `trit` 包管理管线**：`trit` 工程包管理器（类 Cargo 的 `trit.toml` 清单 + `trit.lock` v1 + pnpm/Nix 混合内容寻址 `Store`、SemVer 约束、多版本共存与隔离 `<target>/tril/dyna` 视图、`.tlib` 预编译静态库与 `.dyna` 运行时动态共享库——启动期原生装载器与 `SYS_DYNA_OPEN` 共用同一递归解析/SHA-256 校验/重定位/IAT 回填/`init`/`fini` 管线，亦支持 `std.dyna` 显式加载；内置模板 `template list|new` 与 `new`/`init`/`check`/`build`/`update`/`run`/`test`/`store path|list|add|verify|gc`/`ldd`，示例工程见 `examples/projects/`，规范见 [BTVM-Library-Specification.md](docs/BTVM-Library-Specification.md)）、`talc` 编译器（`check`/`build`/`--kind bin|lib|dyna`/`--pkg-name`/`--pkg-version`/`--lib`/`--tlib`/`--dyna`/`--emit-map`/`--help`/`--version`）、独立 `tasm` 工具箱（`--emit-map`、`--inspect` 支持 `.tef`/`.tlib`/`.dyna`、`--version`，严格满足 `assemble(disassemble(P)) == P`）、原生 TEF（`.tef`，兼容 `v1` 与携 `.meta`/动态链接表的 `v2`）可执行映像格式，以及支持 `--store`/`--no-local-dyna`/`--dyna-dir`、`--symbols` 符号化剖析、ATI v1 完整故障调用栈回溯（含主 `.tef` 与 `.dyna` 混合栈帧）、`--trace`/`--trace-limit` 与 `--max-steps` 的 `btvm run` 虚拟机 CLI。

---

## 目录结构

```text
src/
  core.rs          # 平衡三进制算术、逻辑、移位、u64 快路径编码与 5T/Byte 打包
  btf.rs           # 零堆分配 U256 纯整数 SoftFPU（Float27 / Float54）
  memory.rs        # 排序权限映射表、动态映射/回收、UNPACK_5TRITS L1 查表解包与 64 路按需稀疏 Bank 分片表
  isa.rs           # 唯一指令描述表（61 条指令、12 态统一寻址）与栈内联零分配编解码
  host.rs          # Host trait、零依赖确定性 MemoryHost 与 cap-std 能力沙箱 StdHost
  tcim.rs          # 内存到内存执行引擎、DecodeCache、5T 压缩块直算、GPU 大块调度与跨 Bank 分片规划器
  backend.rs       # VectorBackend 抽象、BackendConfig/BackendCaps、Scalar/Simd/Gpu 后端调度与差分测试（backend/tests.rs）
  vm.rs            # 无通用寄存器多控制器状态、O(1) epoch 解码缓存、fast/JIT 桥接（vm/fast.rs, vm/jit_bridge.rs, vm/region_cache.rs）、SYSCALL 与双模式调度器
  worker_pool.rs   # 零 unsafe 持久常驻线程池（惰性启停、支持多控制器批次与单指令跨 Bank 分片）
  tef.rs           # TEF v1/v2 流式序列化、防 OOM 校验与装载器
  pkg_meta.rs      # SemVer / VersionReq、零依赖 SHA-256 与 PackageMeta
  cli.rs / main.rs # btvm CLI（run, 支持 --backend/--no-simd/--no-jit/--no-gpu/--schedule/--store/--dyna-dir/--symbols/--profile/--trace/--max-steps/--dir）
crates/btvm-simd/  # 默认开启 AVX2/NEON SIMD 向量核加速 crate（Safe Rust 对外边界）
crates/btvm-jit/   # 默认开启 Cranelift 0.138.1 Tier-1 热循环 JIT crate（Safe Rust 对外边界）
crates/btvm-gpu/   # 默认开启 wgpu 31.0.1 跨平台纯 core-WGSL GPU 计算 crate（#![forbid(unsafe_code)]）
crates/tasm/
  src/             # 独立零依赖 TASM/TEF 工具箱（assembler/disassembler/tlib/dyna/符号表生成/--inspect CLI）
  tests/           # tasm 二进制 CLI 往返与错误码验收测试
crates/tril/
  src/             # Tril 编译器与标准库注入（lexer/parser/check/lower/mir/opt/codegen/talc，零第三方依赖）
  tests/           # P3-A1 ~ P3-B4 全量语言/并发/标准库/多包隔离/多错误诊断与 .dyna 生命周期/多版本共存验收
crates/trit/
  src/             # 类 Cargo + pnpm/Nix 包管理与工程管线驱动（trit.toml/trit.lock/store/Workspace/依赖图/trit CLI：new/init/check/build/run/test/store/ldd）
  tests/           # trit Workspace / 路径依赖 / 文件级 tests/*.tril 端到端集成测试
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
    expr_eval.tril           # std.str / Queue / Map<string, i27> 平衡三进制表达式解析求值与 0t 格式化输出
  btvm_bench.rs             # Release 标量控制流、大向量与多 Bank 并行加速比基准
tests/
  p0_acceptance.rs              # P0 全量验收（40 条指令、7 种异常、自修改代码、CLI）
  p1a_float_acceptance.rs       # P1-A 浮点全量验收（12 条指令、舍入边界、FTOI 原子异常）
  p1b_concurrency_acceptance.rs # P1-B 并发全量验收（6 条指令、5T 字节隔离、稀疏按需分配、死锁、双模式）
  p2a_fp_abi_acceptance.rs      # P2-A 全量验收（12 态统一寻址、GETFP/SETFP/SPAWN、.utf8、ATI v1 递归重入）
  p2b_syscall_io_acceptance.rs  # P2-B 全量验收（13 个系统调用、11 种错误码、动态内存回收、cap-std CLI 沙箱）
  examples_verify.rs            # 全部 7 个示范程序汇编、无损往返与执行校验
  stress_and_fuzz.rs            # 确定性 TEF 模糊、61 指令随机往返、SoftFPU 与并发压测
.github/workflows/ci.yml        # GitHub Actions 跨平台（Linux/Windows）fmt/clippy/无特性单测/Release 验证工作流
```

---

## 快速开始

### 构建与命令行用法

```sh
cargo build --workspace --release
```

工具链命令行用法：

```sh
tasm <input.tasm> -o <output.tef> [--emit-map <output.map>]
tasm -d <input.tef> -o <output.tasm>
tasm --disassemble <input.tef> -o <output.tasm>
tasm --inspect <input.tef|input.tlib|input.dyna>
talc build <input.tril> -o <output.tef|output.tlib|output.dyna> [--kind bin|lib|dyna] [--pkg-name <name>] [--pkg-version <semver>] [--lib <name>=<dir>]... [--tlib <name>=<file.tlib>]... [--dyna <name>=<file.dyna>[:<ver_req>]]... [--emit=tef|mir|tasm] [--emit-map <output.map>]
talc check <input.tril> [--kind bin|lib|dyna] [--lib <name>=<dir>]... [--tlib <name>=<file.tlib>]... [--dyna <name>=<file.dyna>[:<ver_req>]]... [--emit=mir]
trit template list | template new <tpl> <dir> | new <dir> [--template <tpl>|--lib|--bin|--dyna] | init | check | build | update | run | test | store <path|list|add|verify|gc> | ldd <file>
btvm run <input.tef> [--schedule <round-robin|parallel>] [--backend <auto|interp|simd|jit|gpu>] [--no-simd] [--no-jit] [--no-gpu] [--profile] [--symbols <file.map>] [--trace] [--trace-limit <N>] [--max-steps <N>] [--dir <path>]... [--ro-dir <path>]... [--dyna-dir <path>]... [--store <path>]... [--no-local-dyna] [--memory <address>:<length>]... [-- <prog_args>...]
```

全部四个二进制（`btvm` / `tasm` / `talc` / `trit`）均支持 `-h`/`--help` 与 `-V`/`--version`。运行内置示范程序（以 4 控制器独立 Bank 并行三值神经网络为例）：

```sh
cargo run --release -p tasm -- examples/ternary_nn_parallel.tasm -o target/nn.tef
cargo run --release -- run target/nn.tef --schedule parallel --memory 2000:54 --memory 2054:54
cargo run --release -p tasm -- -d target/nn.tef -o target/nn_roundtrip.tasm
```

编译、生成符号映射并运行 Tril 高级语言示范程序（支持 `--profile` 符号化函数热点与 `--trace` 指令轨迹）：

```sh
cargo run --release -p tril --bin talc -- build examples/tril/expr_eval.tril -o target/expr_eval.tef --emit-map target/expr_eval.map
cargo run --release -- run target/expr_eval.tef --symbols target/expr_eval.map --profile --trace-limit 25
cargo run --release -p tril --bin talc -- build examples/tril/ternary_nn_parallel.tril -o target/tril_nn.tef
cargo run --release -- run target/tril_nn.tef --schedule parallel
```

### 运行全量测试与性能基准

```sh
cargo fmt --all --check
cargo test --no-default-features --lib   # 零外部依赖核心单测
cargo clippy --no-deps -p btvm -p tasm -p tril -p trit -p btvm-gpu --all-targets -- -F unsafe_code -D warnings
cargo clippy -p btvm-simd -p btvm-jit --all-targets -- -D warnings
cargo test --workspace --release
cargo run --release --example btvm_bench
```

核心执行引擎、编译器、`tasm`、`trit` 与 `btvm-gpu` 均保持零 Rust `unsafe`；`btvm-simd` 与 `btvm-jit` 仅在各自独立 crate 内部封装底层加速并暴露 100% Safe Rust 接口，全工作区单元与集成/验收/示范/差分/压测套件全部零警告通过。

---

## 实测性能基准（Release）

在 20 逻辑核宿主上运行 `cargo run --release --example btvm_bench` 的参考实测结果（运行时检测：`SIMD: avx2 (active: true) | JIT: x86_64 (active: true) | GPU: vulkan (active: true)`；执行时间不含汇编与校验；启用特化 `5T/Word` 编解码、AVX2 SIMD 向量核、Cranelift Tier-1 热循环 JIT、`wgpu` GPU 卸载、持久常驻线程池与跨 Bank 分片，以及 Tril `BRCMP`/`BRS` 融合、LICM、循环旋转与叶函数内联；每项均断言各执行模式/后端映射内存逐 Trit 完全一致）：

- **标量紧循环控制流**（`200,000` 次迭代，每轮 3 条指令 `ADD.27 + SUB.27 + BRCMP.27`，`RoundRobin`）：**2.670 ms**（**224.74 M insns/s**，较优化前解释器 `264.467 ms` 提速 **99×**）

### 单控制器大向量跨 Bank 并行（1 个 BTVM 控制器，每项重复 8 轮，下表时间为 8 轮累计耗时）

| 向量运算 | 规模 | `RoundRobin`（8 轮累计） | `BankParallel`（8 轮累计） | 实测加速比 | 吞吐（单核 → 并行） |
|---|---:|---:|---:|---:|---|
| `ADD.27` | 65,536 元素（1,769,472T） | 4.342 ms | 3.100 ms | **1.40×** | 120.737 → **169.103 M elements/s**（3,259.9 → **4,565.8 M trits/s**） |
| `TDOT.27` | 65,536 元素 | 1.349 ms | 1.444 ms | **0.93×** | **388.621** / 363.105 M MACs/s |
| `COPY` | 262,144 Trit | 0.284 ms | 0.584 ms | **0.49×** | **7,371.4** / 3,593.5 M trits/s |
| `LUT3` | 262,144 Trit | 1.159 ms | 1.266 ms | **0.92×** | **1,809.8** / 1,656.9 M trits/s |
| `FADD.54` | 8,192 元素 | 10.246 ms | 3.442 ms | **2.98×** | 6.397 → **19.041 M ops/s** |
| `FMUL.54` | 8,192 元素 | 12.210 ms | 3.682 ms | **3.32×** | 5.368 → **17.800 M ops/s** |
| `FSQRT.54` | 8,192 元素 | 14.691 ms | 4.229 ms | **3.47×** | 4.461 → **15.496 M ops/s** |

### 多控制器独立 Bank 并行（持久常驻线程池，每控制器 2,048 元素跨 23 个独立 Bank，20 组配对样本 × 16 轮 `ADD.27 + FMUL.54 + TDOT.27`）

| 控制器数 | `RoundRobin` 累计 | `BankParallel` 累计 | 实测加速比 | 并行批次数 | 最大并行批次 |
|---:|---:|---:|---:|---:|---:|
| 4 | 563.867 ms | 241.361 ms | **2.336×** | 1,120 | 4 |
| 8 | 1,107.764 ms | 473.055 ms | **2.342×** | 1,200 | 8 |

### GPU 向量卸载实测（Vulkan，默认 `Auto` 与 `--backend gpu` 差分校验）

- **`MUL.27` 262,144 元素 × 4 轮（`RoundRobin`，`Auto` 启用 GPU vs `--backend simd` CPU）**：CPU **22.332 ms** vs GPU **28.556 ms**（`0.78×`；同机多次实测随笔记本 GPU P-state 处于 `25.781–31.246 ms` 区间，即每次指令含 5T/Byte 内存编解码、PCIe 往返与 Vulkan 同步回读在 262k 元素处与 CPU 基本持平，同时全量 5 类向量算子 `ADD.27`/`MUL.27`/`TDOT.27`/`DOT.27`/`LUT3` 逐比特与参考引擎完全一致）

### Tril 编译产物 vs 手写 TASM 与标准库对比基准

| 基准项 | 手写 TASM | Tril 编译产物 | 说明 |
|---|---|---|---|
| 标量紧循环（`200,000` 次迭代） | 2.670 ms（600,001 insns，144 B TEF） | **1.868 ms**（**600,032 insns**，**542 B TEF**） | 经 `BRS.27` 特化 + 循环旋转与 Cranelift Tier-1 JIT，耗时为手写 TASM 的 **0.70×** |
| 向量 `ADD.27 + TDOT.27`（2,048 元素 × 16 轮） | RR 0.414 ms / Par 0.731 ms（229 B TEF） | RR 0.440 ms / Par 0.640 ms（**955 B TEF**） | AVX2 向量核加速下与手写 TASM 基本持平 |
| `std.algo` 堆排序 + 验证 + 二分查找（512 `i27`） | — | **14.648 ms**（**345,080 insns**，**23.56 M insns/s**） | 较优化前 `149.067 ms` 提速 **10.2×**（裁剪后 TEF `11,541 B`） |
| `std.collections` + `std.json` 编译与运行时（`Map` + 排序 + JSON 往返） | — | 编译 **140.448 ms** / 运行 **33.376 ms**（**412,968 insns**，**12.37 M insns/s**） | 编译分阶段：`check 12.089` / `lower 34.924` / `opt 37.603` / `codegen+asm 55.832` ms（TEF `157,427 B`） |
| `std.math` BTF 软件数学库（256 次 `sin_f54 + exp_f54`） | — | **21.914 ms**（**284,704 insns**，**12.99 M insns/s**） | 纯软件 `Float54` 超越函数全量校验通过 |
