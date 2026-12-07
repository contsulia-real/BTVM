# BTVM / Tril 库系统与动态共享库规范（`.tlib` & `.dyna`）

**状态**：
- **一期（开发时包与工程系统：`talc` + `trit`）**：已在工作区完整实现并验收通过；
- **二期 A（预编译静态库 `.tlib` 与静态链接器：`tasm::tlib` + `talc` + `trit`）**：已在工作区完整实现并验收通过；
- **二期 B（运行时共享库 `.dyna` 二进制机制：`btvm` + `tasm::dyna` + `talc` + `trit` + `std.dyna`）**：已在工作区完整实现并验收通过。

**版本基线**：
- 虚拟机 / 工具链 crate 版本：`0.1.0`
- 原生可执行文件格式：**TEF `v1` / `v2`**：纯静态零依赖可执行文件默认保持 **TEF `v1`（`Version = +1`）** Canonical 字节布局；包含包元数据 `.meta` 或动态库需求 `dyna_needs` / `dyna_imports` 时自动封装为 **TEF `v2`（`Version = +2`）**，装载器对 `v1`/`v2` 双向兼容且严格满足 `tasm` 无损反汇编往返。
- 预编译静态库：**TLIB `v1` / `v2`**，全产物统一内嵌 `PackageMeta { name, version: SemVer, content_hash: SHA-256 }`。

---

## 1. 架构分层与核心原则

BTVM / Tril 明确区分 **开发时库** 与 **运行时库**，两者共享同一套 ATI v1 调用帧契约（参见 [docs/BTVM-Specification.md §12.4](BTVM-Specification.md)）与纯平衡三进制 `5T/Byte` 编码底座，但在编译器、包管理与虚拟机层保持职责正交：

| 组件 | 定位 | 外部依赖约束 | 安全性 | 主要产物 / 职责 |
|---|---|---|---|---|
| `btvm` 核心库 | 61 指令 TCIM 虚拟机 | **0 外部依赖** | 零 `unsafe` | `.tef`（v1/v2）/`.dyna` 原生装载、`init`/`fini`、SemVer + SHA-256 校验与多版本共存、`SYS_DYNA_*`（`StdHost` 可选引入 `cap-std = "4.0.3"`） |
| `tasm` | TASM/TEF/TLIB/DYNA 工具箱 | **0 外部依赖** | 零 `unsafe` | 汇编、无损反汇编（含 `.meta`/`.dyna_need`/`.dyna_import`）、`.tlib`/`.dyna` 容器与链接器（`--inspect`）、`.map` 符号映射 |
| `tril` / **`talc`** | Tril 编译器（原 `tric` 更名） | **0 外部依赖** | 零 `unsafe` | 词法/语法/类型/借用检查、`TCIM-MIR` 优化、`--kind bin\|lib\|dyna`、`--pkg-name`/`--pkg-version`、`--lib`/`--tlib`/`--dyna`、原生 IAT/GOT/PLT 表生成与 `std.dyna` |
| **`trit`** | 工程与 Store 包管理器（pnpm+Nix） | 仅允许 `serde` + `toml` 解析 `trit.toml` / `trit.lock` | 零 `unsafe` | 解析 `trit.toml`（SemVer Store 依赖 / `path` / `tlib` / `dyna`）、管理 `TRIT_STORE` 不可变内容寻址 Store 与 `<target>/tril/dyna` 隔离视图、生成 `trit.lock`、`new`/`init`/`check`/`build`/`run`/`test`/`store`/`ldd` |

### 三种产物形态（`kind`）

1. **`bin`（`.tef`，TEF `v1`）**：自包含可执行映像，保持既有 TEF `v1` 头部与段语义不变，严格满足 `tasm` 无损反汇编往返特性。
2. **`lib`（开发时库 / 二期预编译静态库 `.tlib`）**：
   - 一期支持独立 `PackageId` 隔离源码包组织与无 `main()` 的库模式检查（`--kind lib`），随引用程序静态编入单个 `.tef`；
   - 二期引入 **`.tlib` 预编译静态库产物**，使消费方在链接非泛型/已有库接口时**无需持有源码或在本地就地重编第三方库**。
3. **`dyna`（二期运行时共享库 `.dyna`，对标 `.dll` / `.so`）**：独立分发的纯平衡三进制动态共享库，在 BTVM 运行期通过能力沙箱按需加载、重定位并由多控制器直接以原生 `JAL` 调用。

---

## 2. 一期规范：开发时库、包隔离与 `trit` 工程管线

### 2.1 编译器包隔离模型（`PackageId`）

为解决多库同名内部模块冲突（如库 A 与库 B 均存在 `util.tril`）与菱形依赖类型不互通问题，Tril 编译器 `Loader` 将模块唯一键由扁平 `ModulePath` 升级为 `(PackageId, ModulePath)`：

1. **三层解析优先级**：当包 `P` 内执行 `use seg0.seg1...` 时：
   - 第一优先级：`seg0 == "std"` → 解析到编译器内置标准库 `std.*`（用户包不可覆盖或遮蔽）。
   - 第二优先级：`seg0` 命中包 `P` 显式声明的外部依赖别名（`deps[seg0] = DepPkgId`）：
     - 若只有一段 `use pkg;`，指向依赖包的根模块 `lib.tril`（导入名仍绑定为 `pkg`，支持导入其 `pub` 声明与 `pub use` 重导出）；
     - 若有多段 `use pkg.a.b;` / `use pkg.Item;`，先在依赖包的 `lib.tril` 或子模块 `a/b.tril` 中按可见性规则解析。
   - 第三优先级：回退至包 `P` 自身根目录下的 `<root_p>/seg0/...`。
2. **菱形依赖共享**：若包 `app` 同时依赖 `geom` 和 `physics`，且二者都指向同一物理库 `core_math`，`PackageGraph` 仅分配**一个** `PackageId`，使两者导出的类型、结构体布局与 `interface` 实现全程序唯一且互通。
3. **函数符号防碰撞**：非入口模块按 `m{mod_id}__{fn}` 独立编码符号，`std` 与各外部包的同名私有函数在生成的 TASM 中天然互不冲突。

### 2.2 `talc` 命令行契约（替代 `tric`）

```sh
talc check <input.tril> [--kind bin|lib|dyna] [--lib <name>=<dir>]... [--tlib <name>=<file.tlib>]... [--dyna <name>=<file.dyna>[:<ver_req>]]... [--emit=mir]
talc build <input.tril> -o <output.tef|output.tlib|output.dyna> [--kind bin|lib|dyna] [--pkg-name <name>] [--pkg-version <semver>] [--lib <name>=<dir>]... [--tlib <name>=<file.tlib>]... [--dyna <name>=<file.dyna>[:<ver_req>]]... [--emit=tef|mir|tasm] [--emit-map <output.map>]
talc --help | -h
talc --version | -V
```

- `--kind bin`（默认）：要求入口文件定义且仅定义一次合法的 `func main() -> i27` 或 `Result<i27, Error>`；
- `--kind lib`：`talc check --kind lib <src/lib.tril>` 验证库包并跳过 `func main()`；`talc build --kind lib <src/lib.tril> -o <out.tlib>` 产出纯 5T/Byte `.tlib` 预编译静态库（含 `PackageMeta` 与 finalized SHA-256）；
- `--kind dyna`：`talc build --kind dyna <src/lib.tril> -o <out.dyna>` 产出对标 `.dll`/`.so` 的运行时动态共享库（携带 `PackageMeta`、可重定位代码/数据/只读接口存根、`init`/`fini` 生命周期钩子与 27T ABI 指纹）；
- `--lib <name>=<dir>` / `--tlib <name>=<file.tlib>` / `--dyna <name>=<file.dyna>[:<ver_req>]`：分别绑定源码库目录、预编译 `.tlib` 静态库或 `.dyna` 动态共享库（`--dyna` 默认衍生 `^<ver>` 约束或使用冒号后显式 `ver_req`，拒绝保留字 `std` 与重复别名）。

### 2.3 `trit.toml` 清单与标准项目布局

标准项目目录结构：

```text
my_project/
  trit.toml
  src/
    lib.tril        # 库入口（可选；与 main.tril 可共存）
    main.tril       # 默认二进制入口（可选）
  examples/         # 示例程序入口（*.tril，自动挂载本包 lib 与依赖）
  tests/            # 文件级集成测试（*.tril，自带 main 校验断言）
  target/           # 统一构建产物目录（绝对不在依赖库源码目录内生成产物）
```

`trit.toml` 标准 Schema（支持单包与 `[workspace]`）：

```toml
[package]
name = "my_app"
version = "0.1.0"
# 可选；默认根据 src/lib.tril 与 src/main.tril 自动推断
# 允许值：字符串 "bin" | "lib" | "dyna"，或数组 ["lib", "bin"]
kind = ["lib", "bin"]

[dependencies]
# 一期路径依赖（支持递归传递依赖与 Workspace 内共享 target/）
math_core = { path = "../math_core" }
# 二期预留字段（一期遇到将给出清晰规划提示）
# fast_fft = { tlib = "./prebuilt/fast_fft.tlib" }
# plugin_a = { dyna = "./plugins/plugin_a.dyna" }

[dev-dependencies]
test_helper = { path = "../test_helper" }

[workspace]
members = ["crates/math_core", "crates/my_app"]

# 权限清单字段（P2-C，仅允许声明精确权限，严禁携带说明/理由文本），详见 BTVM-Network-and-Permissions-Specification.md：
# [permissions]
# net = ["connect:127.0.0.1:8080", "listen:127.0.0.1:9000"]
# fs = ["read:assets", "rw:saves"]
```

### 2.4 `trit` CLI、pnpm+Nix Hybrid Store 与 `trit.lock`

- **Store 布局**：环境变量 `TRIT_STORE`（默认 `~/.trit/store`）按不可变内容寻址主键 `<hash16>-<name>-<ver>/<name>.dyna` 存储已校验 SHA-256 的 `.dyna` 产物；
- **工程隔离视图与 `trit.lock`**：每次 `trit build`/`run`/`test` 在 `<target>/tril/dyna/<store_key>/<name>.dyna` 生成仅包含本项目闭包所需的独立硬链接/拷贝视图（与全局 Store 解耦、天然支持多版本共存），并同步写出确定性的 **`trit.lock` v1** 锁定各产物版本、SHA-256 与依赖图；
- `[dependencies]` 支持 `pkg = "^1.2.0"`、`pkg_alias = { version = "^2.0.0", package = "pkg" }`（Store SemVer 解析）以及带可选 `version` 约束的 `{ path = "..." }`、`{ tlib = "..." }`、`{ dyna = "..." }`；
- `trit new <dir> [--template <tpl>|--lib|--bin|--dyna]` / `trit init` / `trit template list|new`：脚手架与内置模板工程创建；
- `trit check` / `trit build` / `trit update [--manifest-path <path>]` / `trit run [...] [--store <dir>]... [--dyna-dir <dir>]... [-- <args>...]` / `trit test [<filter>]`；
- `trit store path|list|add <file.dyna>|verify|gc [--manifest-path <p>]... [--lock <p>]...`：检查与向 Store 注册带签名哈希的 `.dyna` 共享库，校验全部条目完整性与 `store_key`，并按工程 `trit.lock` 安全垃圾回收未引用的旧版本产物；
- `trit ldd <file.tef|file.dyna> [--store <dir>]... [--dyna-dir <dir>]...`：递归解析并校验二进制或共享库的全部动态 `.dyna` 依赖闭包。

---

## 3. 二期规范：预编译静态库格式（`.tlib`）

为彻底消除“消费方必须持有或重编第三方库源码”的限制（区别于 Rust `Cargo` 的全源码重编译模型），二期引入独立的预编译静态库文件 **`.tlib`**。

### 3.1 设计目标与 ABI 分界

1. **消费方零重编静态链接**：
   - 作者端运行 `talc build --kind lib` / `trit build --kind lib` 生成自包含的 `<pkg>.tlib`（可选附加只读公共签名清单 `.tril.sig`）；
   - 消费方在 `trit.toml` 中通过 `{ tlib = "..." }` 或命令行 `--tlib <name>=<file.tlib>` 依赖该静态库，编译自身代码时**不解析、不降级、不重编**库内非泛型函数的实现体，仅导入接口签名并调用链接器完成地址重定位与段合并，输出标准单一 **TEF `v1`** 可执行文件。
2. **泛型混合策略**：
   - **非泛型 `pub` 函数 / 结构体方法 / 静态全局变量 / 虚表**：直接编译为 5T/Byte 打包的可重定位原生机器码段与数据段，零源码携带。
   - **泛型模板（`func foo<T>` / `struct Box<T>`）**：若库声明了泛型公开项，`.tlib` 仅附带经类型检查/单态化前校验通过的轻量 `TCIM-MIR` 泛型模板节点，由链接阶段按消费方实际传入的类型实参按需单态化生成并合并（与非泛型段彻底正交）。

### 3.2 `.tlib` 纯三进制容器结构（概念布局）

所有整数元信息与字节流复用 BTVM 标准 `5T/Byte` 打包格式（非 `0/-/+` 合法 byte 报错退出）：

| 节区 | 内容 |
|---|---|
| Header（69T） | 独立魔数 `TLIB` 9-trit 编码 + 格式版本 `+1` + 段数量 + 导出符号数 + 重定位条目数 + 模板存根数量 |
| Sections | 节类型（`RX` 代码段 / `R` 只读常量段 / `RW` 全局数据段 / `BSS` 零初始化保留区）、局部基址 `0` 起的 `memory_size` 与原始 Trit 流 |
| Export Table | 对外可见的 `pub` 符号名（9T UTF-8 长度+内容）、所属节索引、节内偏移、**27T ABI 签名指纹**、可见性/类型签名元数据（结构体尺寸/字段偏移/`interface` 契约） |
| Reloc Table | 需要链接器在合并段后修补的重定位记录：`(节索引, 节内偏移, 目标符号索引或外部导入索引, RelocKind, addend)`；其中 `RelocKind ∈ {Abs27, Abs9, Rel27, Rel9}` |
| Import Table | 该 `.tlib` 调用的未定义外部符号名与期望 27T ABI 签名指纹（由静态链接器解析校验） |
| Generic Stubs（可选） | 经类型检查冻结的公开泛型 AST/MIR 模板字节块 |

### 3.3 静态链接器流程

1. 读取主程序与全部 `.tlib` 的节区，对未引用导出的 `.tlib` 孤立节按符号可达图执行节级死代码消除（GC Sections）；
2. 将存活的代码段、只读段与全局数据段按节区权限顺序拼装到目标 TEF `v1` 地址区间，为每个输入节分配最终基址 `base_addr`；
3. 校验所有外部符号的 **27T ABI 指纹** 一致性，若不一致则报错拒绝链接（杜绝静默栈帧损坏）；
4. 根据 `base_addr` 与每个 `RelocKind` 回填指令流与数据表里的 27T/9T 绝对/相对编码字段，生成完全标准、可被 `tasm -d` 正常反汇编的 **TEF `v1`** 映像。

---

## 4. 二期规范：运行时动态共享库（`.dyna`，对标 `.dll` / `.so`）

`.dyna` 是 BTVM 虚拟机的**运行期原生动态共享库**，严格对标桌面操作系统的 `.dll` / `.so` 模型：由虚拟机装载器在指令执行前完成依赖解析、映射、重定位、初始化与槽位回填，并完整保留 `MemoryHost` 确定性重放与能力沙箱隔离特性。

### 4.1 格式与 TEF `v1` / `v2` 的关系

- 纯静态自包含 `.tef` 默认保持 **TEF `v1`（`Version = +1`）**；一旦携带 `.meta`、`dyna_needs` 或 `dyna_imports`，则使用 **TEF `v2`（`Version = +2`）** 原生表头描述运行期动态库依赖与 RW IAT/GOT 槽位；
- `.dyna` 采用与 TEF 同源的 **5T/Byte 平衡三进制段与权限编码**，具备独立魔数 `DYNA`（9T）与版本 `+1`，内部携带：
  1. `PackageMeta`：`name`、严格三段 `SemVer` 与针对整包载荷的纯 Rust零依赖 FIPS 180-4 **SHA-256** 内容哈希；
  2. `Segments`：按相对基址 `0` 布局的代码段（`RX`）、只读段（`R`）与全局变量数据段（`RW`）；
  3. `Exports`：导出函数/结构体方法/虚表实现方法/全局变量表：`{ sym_name, seg_idx, offset, abi_fingerprint_27t }`；
  4. `Relocs`：库内代码与常量相互引用所需的重定位项（加载器确定全局基址 `lib_base` 后一次性修补 `RX`/`RW` 内容并在写入 `RX` 后刷新 `DecodeCache`）；
  5. `Stubs`：公开接口存根与泛型模板（`InterfaceHeader` 携带 `extern dyna` 签名与 27T ABI 指纹，`GenericTemplate` 携带公开泛型定义，供消费方零源码 `use pkg` 编译检查）；
  6. `DynaNeeds / DynaImports`（支持 `.dyna -> .dyna` 传递动态依赖）与可选 `Init/Fini` 钩子：由当前控制器按拓扑顺序在首条主程序指令执行前完成下级依赖装载、自身重定位、IAT/GOT 填充与 `init` 执行；当 VM 正常退出（`Halted`）时按**逆拓扑装载顺序**串行执行各 `.dyna` 的 `fini` 钩子。

### 4.1.1 原生装载器隐式动态链接（主模式：IAT / GOT / PLT）与显式加载

- **原生隐式动态链接（主模式）**：消费方通过 `talc --dyna <name>=<file.dyna>[:<ver_req>]` 或 `trit.toml` Store / `{ dyna = "<path>" }` / Workspace `kind = "dyna"` 依赖声明，直接以常规 `use pkg.{...}` 语法调用导出函数、结构体/方法、跨库 `interface` 虚表分派、读写全局变量与单态化泛型；编译器在目标 `.tef`/`.dyna` 中直接生成 `.meta`、`.dyna_need`、`.dyna_import` 表、RW `.word 0` 槽位以及 PLT `JMP [__iat_f_*]` 跳板（彻底不生成运行期 `crt0` syscall 引导代码）。**VM 装载器 `Vm::link_program_dyna`** 在首条主指令执行前递归解析 `SemVer` 与校验 `SHA-256`、允许同一 VM 进程内同时挂载同库多个不兼容主版本（按 `(name, version, hash16)` 共存隔离）、校验 27T ABI 指纹并填充全部 IAT/GOT 槽位；支持兼容 SemVer 补丁热替换并在出错时于首条指令之前立即失败退出；
- **显式插件加载（补充模式）**：同时保留 `std.dyna.DynaLib`（`open`/`open_default`/`resolve_raw`/`call_raw_*`），服务于运行期按动态路径按需加载插件的 `dlopen`/`LoadLibrary` 场景。

### 4.2 原生系统调用契约（扩展编号 `27..=29`）

沿用 P2 `SYSCALL [D_resp], [A_req]` 统一请求/响应块规范，新增 3 个动态库系统调用（不更改既有 P2 的 `0..=20` 编号；静态 `.tef` 若不使用这些系统调用则 100% 不受影响）：

| 编号 | 名称 | 请求参数 `[arg0, arg1, arg2, arg3]` | 语义与返回 `[r0, r1]` |
|---:|---|---|---|
| `27` | `SYS_DYNA_OPEN` | `[dir_id, path_ptr, path_len, flags]` | 仅允许从授权库目录（`--dyna-dir` 或显式允许库加载的 `--ro-dir`）按沙箱安全路径校验并打开 `.dyna`；复用虚拟机统一装载管线执行 SHA-256 校验、传递 `dyna_needs` 递归解析加载、`dyna_imports` IAT/GOT 槽位回填、防循环引用检测与 `init`/`fini` 生命周期注册（重复打开同一规范库增加引用计数并返回已有 `lib_handle`）；首次加载按段需求向 VM 稀疏地址空间 `MAP_ANY` 分配连续不重叠且不含 `-H` 的地址窗口，执行重定位并严格设置各段最终 `R/W/X` 权限（不残留 `W+X`），返回 `r0 = lib_handle > 0`。错误码沿用 `SysError`（`Enoent`/`Eacces`/`Einval`/`Enomem`/`Efault`）。 |
| `28` | `SYS_DYNA_SYM` | `[lib_handle, sym_ptr, sym_len, expected_abi_fp]` | 在 `lib_handle` 对应导出表中查找 `sym_name`；若 `expected_abi_fp != 0` 且与导出项的 `abi_fingerprint_27t` 不一致，立即拒绝并返回 `Einval`（防止错误函数签名破坏 ATI v1 栈帧）；校验通过返回 `r0 = fn_addr`（位于有效 `X` 段内），调用方直接使用原生 `JAL [fn_addr_ptr]` 执行，**零跨边界序列化开销，可直接传递共享内存指针与多控制器并发重入**。 |
| `29` | `SYS_DYNA_CLOSE` | `[lib_handle, mode, 0, 0]` | 递减 `lib_handle` 的引用计数（支持 `refcount` 安全保护）：仅当引用计数归 `0` 且**当前没有任何控制器正处于该库地址区间内**（或仅在安全点 `mode = DEFER` 标记延迟回收并禁止新 `SYS_DYNA_SYM` 查询）时，才执行段清零与 `MEM_UNMAP` 释放，防止并发控制器执行到一半遇到悬垂代码页。 |

### 4.3 27T ABI 签名指纹（安全防误用）

为防范动态绑定时的参数宽度错位与栈溢出，`.dyna` 与 `.tlib` 统一采用确定性的 **27T ABI 签名指纹**：
- 编码输入：参数个数 + 按从左到右排列的各参数传输类别（标量 `i27`/`f54`/`ptr`/固定位宽 `W`、复合值按传值或 `by_addr` 与 Trit 尺寸、`var` 视图指针、`sret` 隐藏首参槽位）+ 返回值槽位尺寸；
- 由编译器 `talc` 确定性折叠散列为合法的 27T 平衡整数（规定 `0` 保留为“原始汇编裸符号 / 跳过指纹校验”）；
- 当且仅当双方对接口类型布局完全一致时，非零 27T 指纹方才相等。

### 4.4 能力沙箱与确定性重放边界

1. **`btvm run` 挂载边界**：新增 `--dyna-dir <path>`（只读库目录挂载标志），`.dyna` 加载严格禁止路径逃逸（`..`、符号链接逃出根目录），并与文件读写目录 `--dir` 隔离，遵循最小权限原则；
2. **`MemoryHost` 与确定性测试**：`MemoryHost` 内置内存镜像 `.dyna` 注册表，保证无需宿主磁盘 I/O 即可完整测试 `SYS_DYNA_OPEN`/`SYM`/`CLOSE`、重定位及多控制器共享库重入；
3. **Tril 语言绑定（`std.dyna`）**：在标准库中提供安全包装句柄 `DynaLib`（RAII `Drop` 自动触发 `SYS_DYNA_CLOSE`）、`resolve_raw(name, abi_fp)` 与类型安全绑定接口契约（动态外部调用进入显式 `unsafe` 边界或受检查的包装桩）。

---

## 5. 演进路线

| 阶段 | 核心内容 | 当前状态 |
|---|---|---|
| **一期（已实施）** | `tric` → `talc`；`crates/tril` `PackageId` 隔离、`lib.tril` 包根、`--kind bin\|lib`、`--lib`；新建 `crates/trit`（`trit.toml`、`new`/`init`/`check`/`build`/`run`/`test`、`tests/*.tril`、统一 `target/`） | **本阶段完成并验收** |
| **二期 A（静态库分发）** | `tasm::tlib` 5T/Byte 容器/静态链接器、`InterfaceHeader`+`GenericTemplate` 存根与零源码body泄露、`talc build --kind lib`/`--tlib`、`trit build --lib` 与 `{ tlib = ... }` 菱形去重与静态链接 | **本阶段完成并验收** |
| **二期 B（运行时共享库）** | `.dyna` 生成器与重定位表、`btvm` `SYS_DYNA_*` 与 `--dyna-dir` 沙箱、27T ABI 指纹、`MemoryHost` 虚拟 `.dyna` 与 `std.dyna` 标准库模块 | **本阶段完成并验收** |
