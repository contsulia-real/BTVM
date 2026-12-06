# Tril v0.1 语言与 `talc` / `trit` 编译器与工程规范（P3 冻结版）

**状态**：v0.1 正式冻结并完成全量实现与验收（P3-A1 ~ P3-B4 + 跨块 TCIM-MIR 优化（含精确区间活跃性、`BranchCmp`/`BRCMP` 与 `BranchSign`/`BRS` 比较分支融合/特化、循环常量外提 LICM、循环旋转、循环内小叶函数内联、fallthrough `JMP` 省略、死函数/虚表裁剪、临时拷贝转发与栈帧压缩）、语言与标准库强化三阶段（元组/区间/上下文 `type` 别名/54T 闭包/接口默认方法与超接口继承/运算符重载/内建诊断原语 `panic`·`assert`·`assert_eq`；`std.cmp`/`std.ops`/通用 `Clone`/泛型 `std.collections` 与 `std.algo`/完整 `list<T>` 方法集；双模式与缓冲 `std.io`、`std.time`、`std.rand`、`std.math` 扩充、`std.parallel` 同步原语与 `parallel_for`、`std.test`、`std.json`）、次级诊断标签/多错误聚合、TASM 源码注释、`PackageId` 包隔离 / `--kind bin|lib` / `--lib`、`tric` → `talc` 改名及 `crates/trit` 工程系统（详见 [BTVM-Library-Specification.md](BTVM-Library-Specification.md)））
**语言名称**：Tril（`.tril`）  
**编译器 CLI**：`talc`（仓库子 crate `crates/tril`，零第三方依赖、零 `unsafe`；配套工程管理 CLI `trit` 位于 `crates/trit`）  
**执行目标**：BTVM v0.1.0（纯平衡三进制 TCIM 61 条原生指令 + 13 个原生系统调用 + ATI v1 分离调用帧；**不修改既有 ISA 或系统调用表**）

---

## 1. 设计哲学与两层架构

Tril 是专为 **BTVM 存算一体（TCIM）无通用寄存器架构**设计的**存储中心式、静态类型、原生平衡三进制高级系统语言**。整门语言只分清晰的两层，不存在夹在中间的"伪汇编外壳"：

1. **纯净的高层 Tril 语言**：
   - **目标驱动计算（Destination-driven Computation）**：编译器以目标存储位置（Destination Place）为核心，通过目标地址传播、活跃性分析与安全目标复用，将定长向量与标量计算直接降级至原生 TCIM 内存指令（不改变表达式自身的语义求值宽度）；
   - **零 GC + 明确的所有权与编译期 RAII**：动态容器（`list<T>`、`string`）与系统句柄采用明确的 Copy / Move / Borrow / Drop 契约与固定 81T 布局，在词法作用域退出时确定性释放；
   - **现代精简语法**：模块与成员一律使用 `.`（语法中**不存在 `::`**）、全部声明默认 `val`（`val` 可省略或显式标注为无效果，仅可变处需显式 `var`）、字符串 `'...'`/`"..."` 支持 `${expr}` 插值、无参实例/扩展/接口方法支持省略 `()`、纯语法无歧义单参前缀与自动去点中缀调用、`as` vs `to` 转换分流、`interface` 静/动双态多态、栈打包变参，以及严格隔离的 `bool != trit` 与三路 `match`。
2. **直通硬件的下潜层（`ptr<T>` + `unsafe` + 原生内联 `asm { ... }`）**：
   - 编写标准库（`std.sys`、`std.io`、`std.fs`、`std.env`、`std.dyna`、`std.parallel`、`std.option`、`std.cmp`、`std.ops`、`std.time`、`std.rand`、`std.math`、`std.str`、`std.collections`、`std.algo`、`std.test`、`std.json`、`list<T>`、`string`）或底层并发原语时，通过显式 27T 指针（`ptr<T>` / `var ptr<T>` / `ptr<T>?`，空指针为 `-H`）与原生内联 **`asm { ... }`** 直接书写 BTVM TASM 指令（Tril 内存槽直接绑定至 TASM `[slot]` 操作数），彻底消除冗余伪汇编包装层。

---

## 2. 正式词法、语法文法与优先级表（契约一）

### 2.1 Token 分类与硬保留关键字

- **注释**：单行 `// ...` 与非嵌套块注释 `/* ... */`。
- **路径分隔符**：模块导入、枚举变体、静态构造、成员访问统一使用 `.`（不存在 `::`）。
- **标识符**：`[A-Za-z_][A-Za-z0-9_]*`，严格区分大小写，不可与硬关键字同名。
- **硬保留关键字（禁止用作变量、字段、类型或普通函数名）**：
  - 声明与控制：`val` `var` `func` `struct` `enum` `interface` `extend` `match` `if` `else` `while` `for` `in` `loop` `break` `continue` `return` `use` `pub` `const` `move` `unsafe` `asm`
  - 上下文关键字（仅顶层声明识别，不占用通用标识符）：`type`（如 `type Pair<T> = (T, T)`）
  - 布尔与字面关键字：`true` `false` `null`
  - **保留文字运算符**：`add` `sub` `mul` `div` `mod` `and` `or` `not` `xor` `is` `is_not` `as` `to`（严禁两词连写 `is not`）。

### 2.2 字面量词法规范（Lexer 依据）

| 字面量类别 | 词法形式与分隔符规则 | 默认推断类型与精度要求 |
|---|---|---|
| 十进制整数 | `[0-9]([0-9_]*[0-9])?`（`_` 仅允许位于有效数字之间；前导 `-` 属于一元负号运算符，不属于数字 Token） | 有操作数/上下文按 §4.2 推断；无约束时默认 `i27`。超出目标宽度报错 |
| 十进制浮点 | `[0-9]([0-9_]*[0-9])?\.[0-9]([0-9_]*[0-9])?([eE][+-]?[0-9]([0-9_]*[0-9])?)?` | 无约束时默认 `f54`。**必须经纯整数/十进制有理数精确算法舍入至 BTF**，严禁使用宿主 `f64` 决定值 |
| 平衡三进制 | `0t[+-0]([+-0_]*[+-0])?`，高位在左，`_` 仅允许位于合法数字 `-`/`0`/`+` 之间 | **采用贪婪最长匹配**：如写 `0t+ + 1` 必须在 `+` 前留空格，否则 `0t++` 整体作为单个三进制字面量。单位默认 `trit`（允许上下文推断），多位默认 `i27` |
| 字符串 | `'...'` 与 `"..."` 语义完全等价，均支持 `${expr}` 字符串插值 | 支持 `\n`、`\r`、`\t`、`\\`、`\'`、`\"`、`\$`、`\0`、`\xNN`（2 位十六进制字节）；不含未转义 `${` 的串生成 `.ro` 静态只读 `string`（零堆分配）；含 `${expr}` 时支持 `string`（只读借用，不消耗原变量）与任意 `Display` 类型（支持嵌套括号、嵌套插值、任意表达式），编译期去糖构造拥有型 `string`；`\$` 输出字面量 `$`；空 `${}`、未闭合 `${`、非法转义与未转义物理换行报错 |

### 2.3 上下文敏感的换行与分隔规则

分号 `;` 在行末可选；同写在一行内的多条语句必须以 `;` 分隔。换行在不同语法上下文中的行为严格如下表规定：

| 语法上下文 | 换行行为 | 说明 |
|---|---|---|
| 函数体、`if`/`else`/`while`/`for`/`loop`/`unsafe`/`asm` 块 `{ ... }` | **终止语句** | 同行多语句需 `;`；行末以二元运算符结尾时除外 |
| 圆括号 `( ... )` 与方括号 `[ ... ]`（索引、向量字面量）内部 | **忽略换行** | 表达式自动跨行延续 |
| `struct` / `enum` / `interface` / `match` 的 `{ ... }` | **单行 `,` / 多行换行** | 写在同一行内必须用 `,` 分隔条目；跨多行时换行自动分隔（允许尾随 `,`） |
| 结构体初始化字面量 `Type { ... }` | **同单/多行 `,`/换行** | 多行初始化每行一个 `field: expr` |
| 二元运算符后 | **续行** | 行末留下二元运算符延续到下一行；**换行后再以二元运算符开头不续行**（需包在 `(...)` 内） |

- **控制流头部的结构体字面量消歧**：`if`、`while`、`match` 头部条件中若顶层直接出现结构体初始化字面量，**必须加圆括号**，如 `if (Color { hue: 0, saturation: 1, lightness: 1 }) is c { ... }`，确保控制头后的第一个顶层 `{` 永远开启块体/分支体。

### 2.4 `val` / `var` 默认绑定规则

- **全语言默认 `val`**：局部与顶层全局声明、结构体字段、枚举载荷字段、函数/方法/Lambda 形参（含 `self`）与 `for x in xs` 迭代变量**全部默认只读 `val`**；显式标注 `val` 合法且等效（无额外效果）；仅需修改绑定或内部成员时显式标注 `var`（如 `var count: i27 = 0`、`func inc(var n: i9)`、`for var x in nums`）。
  - 局部无 `val`/`var` 关键字但带类型标注的 `name: Type = expr`（及确定初始化 `name: Type`）解析为**默认 `val` 局部绑定**；不带类型标注且无 `val`/`var` 的 `name = expr` 仍为对已有变量的**赋值语句**（避免静默遮蔽或掩盖拼写错误）。
- **函数返回**：返回类型非 `unit` 的函数所有可达路径**必须显式 `return expr`**；`unit` 函数可省略末尾 `return`。

### 2.5 纯语法层解析、无括号消歧与完整优先级表（零 Parser↔Resolver 循环依赖）

- **Primary 与 Postfix 原子表达式定义**：
  ```text
  Primary    := Ident | Literal | '(' Expr ')' | '[' ArrayOrRepeat ']' | StructLit
  GenericArg := '<' TypeOrConstExpr (',' TypeOrConstExpr)* '>'
  Postfix    := '.' Ident
              | '.' Ident '(' ArgList? ')'
              | '[' Expr ']'               /* 左方括号在 Atom 内紧随前项，也可无空白 */
              | GenericArg? '(' ArgList? ')'
              | GenericArg '.' Ident       /* 支持 list<i27>.new() 等泛型静态成员路径 */
  Atom       := Primary Postfix*
  ```
  - 注意：**一元负号 `-5`、前缀 `!`、`*ptr` 属于一元前缀运算，不是 `Atom`**。因此无括号调用传负数必须写括号：`rect move_x (-5)`，彻底消除 `f - x` 是"`f(-x)`"还是"减法 `f - x`"的二义性。
- **显式泛型调用前瞻**：在表达式位置遇到 `Ident '<'` 时，若能括号平衡扫描到配对 `>` 且 `>` 之后**紧跟 `(` 或 `.`**，则按 `GenericArg` 解析；否则 `<` 按比较运算符解析。
- **调用语法的纯语法 AST 形状与消歧铁律（Parser 不查符号表）**：

| 源码形态 | AST 节点 | 语法消歧与 Resolver 校验规则 |
|---|---|---|
| `f(args...)` / `f<T>(args...)` | `Call` | 常规括号调用：左括号 `(` 允许与 `f` 存在空白；遇到 `Ident '(' ... ')'`（非前缀条件允许的括号实参，见下方消歧）**优先解析为 `Call`** |
| `x.m(args...)` / `x.m` | `MemberCall` / `MemberAccess` | 常规点号成员/扩展调用；**任意零参数实例、扩展或接口方法（`self` 与 `var self` 均适用）亦可省略括号直接写 `x.m`**（同名成员存在时结构体字段优先于零参方法；1 个及以上实参的方法不可省略括号） |
| `f atom` | `PrefixCall` | **仅当不满足 `Atom Ident Atom`（且参数不是以单独 `(` 开头作为普通调用）**；Resolver 校验 `f` 可见且**恰好接受 1 个必选参数（后续允许有可空尾随变参，如 `println msg`、`println env.arg(0)`）** |
| `lhs_atom m rhs_atom` | `InfixCall` | **当同行同时可匹配 `Atom Ident Atom` 与 `Ident Atom` 时（例如 `rect move_x (-5)`、`a b(c)`），语法上恒优先解析为 `InfixCall`**；Resolver 校验 `m` 是 `lhs` 类型上**恰好接受 1 个显式参数**的成员/扩展函数（且非保留关键字运算符） |

- **确定性调用形状消歧表**（完全由纯语法形状决定，不查符号表）：

| 源码 | 确定的 AST | 说明 |
|---|---|---|
| `f(x)` / `f (x)` | `Call` | 普通括号调用优先级最高 |
| `f x` / `f env.arg(0)` / `f values[0]` | `PrefixCall` | 仅 2 个 `Atom`（左 `Ident` 右非括号起始 `Atom`） |
| `a b c` / `a b(c)` / `rect move_x (-5)` | `InfixCall` | 满足 `Atom Ident Atom`，恒优先于 `PrefixCall` |
| `f(g(x))` | `Call` | 将完整调用作为实参传入单参函数时使用普通括号 |
- **完整运算符优先级表（1 最高 → 13 最低）与禁用项**：

| 优先级 | 运算符 / 构造 | 结合性 | 备注 |
|---:|---|---|---|
| 1 | `.` 成员访问、`[...]` 索引、`(...)` 调用 | 左结合 | Postfix，构成 `Atom` |
| 2 | `?` 错误传播后缀 | 左结合 | 仅限返回兼容 `Result<T, E>` 的函数内部 |
| 3 | 一元 `-`、`!`、`not`、`~`、`*ptr`（解引用，仅 `unsafe` 内） | 右结合 | 非 `Atom` |
| 4 | `as Type`、`to Type` | 左结合 | 显式类型转换中缀 |
| 5 | `*` / `mul`、`/` / `div`、`%` / `mod` | 左结合 | 乘除取余 |
| 6 | `+` / `add`、`-` / `sub` | 左结合 | 加减 |
| 7 | `<`、`<=`、`>`、`>=` | **不可连写** | **v0.1 严禁比较链 `a < b < c`** |
| 8 | `==` / `is`、`!=` / `is_not` | **不可连写** | **通用相等/不等比较**（支持整数/浮点/`bool`/`trit`/可空指针） |
| 9 | `&`（Kleene 三值 AND） | 左结合 | 仅 `trit` / `vec<trit, N>` |
| 10 | `^` / `xor`（平衡模 3 和） | 左结合 | 仅 `trit` / `vec<trit, N>` |
| 11 | `\|`（Kleene 三值 OR） | 左结合 | 仅 `trit` / `vec<trit, N>` |
| 12 | `&&` / `and`（`bool` 短路与） | 左结合 | 仅 `bool` |
| 13 | `\|\|` / `or`（`bool` 短路或） | 左结合 | 仅 `bool` |

- **受限无括号调用表达式与赋值**：`PrefixCall` 与 `InfixCall` 作为独立非嵌套表达式形式，不参与 1–13 级二元运算符混合竞争（必须加括号如 `(a cmp b) is 0t+`）。赋值（`=`、`+=` 等）是**语句（Statement）**，不能嵌套在表达式中。

### 2.6 `match` 命名空间、求值与穷尽性规则

- 同一作用域下禁止值、常量、枚举变体与函数名冲突（单一值命名空间）。
- `match scrutinee { arms }` **对 `scrutinee` 仅求值一次**；各分支严格按源码先后顺序测试，第一个命中者执行。
- **普通名称分支模式**：仅能解析为命名常量、无载荷枚举变体或**唯一可解析的单参 `bool` 谓词函数**（形参不得为 `var`，且允许 `scrutinee` 按 §4.2 无损隐式拓宽至其形参类型）。
- **穷尽性与融合降级**：谓词分支不参与静态穷尽证明（含谓词或未覆盖全值的 `match` 必须写 `_`）。纯常量三路模式（`trit`、`a cmp b`、`sign(x)`、`fx fcmp fy`）通过静态穷尽检查并直接融合降级为 `BR3`/`BRCMP`/`BRS`/`FCMP`。
- 若 `match` 用作表达式，所有分支体类型必须相同或按 §4.2 存在唯一统一无损目标类型。

### 2.7 多模块、文件映射、`use` 导入与 `pub` 可见性规则

1. **1 文件 = 1 模块 + 包命名空间隔离**：单个入口文件无需 `mod` 声明或清单，传给 `talc` 的 `<entry.tril>` 所在目录为根包根目录，相对 `use` 解析 `<root>/a/b.tril`；配合 `talc --lib <name>=<dir>` 或 `trit.toml` 时，每个外部库拥有独立 `PackageId` 与 `lib.tril` 包根（模块键为 `(PackageId, ModulePath)`，既隔绝不同库内部同名文件冲突，又保证菱形共享依赖类型互通）。`<root>/math.tril` 与 `<root>/math/vec.tril` 可自然共存；`std` / `std.*` 保留给内置标准库，用户包或文件不可抢占或遮蔽。
2. **`use` 导入与 `pub use` 重导出**：支持 `use a.b`、`use a.b.Sym`、`use a.b as alias` / `use a.b.Sym as Alias`、`use a.b.{X, Y as Z}` 与 `use a.b.*`；支持 `pub use` 对目标模块中已标为 `pub` 的符号/模块/通配符进行重导出（严禁重导出私有项）。
3. **跨模块解析与消歧**：跨模块引用须通过 `use` 静态声明；`use a.b` 同时绑定短名 `b` 与完整路径 `a.b`。若导入名称发生冲突，直接写无限定短名将编译报错，须通过完整路径 `a.b.Sym` 或 `as` 别名消歧。
4. **`pub` 可见性**：顶层声明（`func` / `struct` / `enum` / `interface` / `val` / `var` / 扩展方法 `func T.m`）默认模块私有，须显式加 `pub` 对外导出。`pub struct` 内部字段（`pub val` / `pub var`）与方法（`pub func`）亦默认私有；只要存在任何私有字段，模块外部禁止直接用结构体字面量构造（须通过 `pub func` 工厂构造）。`pub enum` 自动导出其全部变体与载荷。
5. **跨模块扩展方法**：`pub func T.m(self / var self, ...)` 须显式导入其定义模块（`use a.b` / `use a.b.*`）或方法名（`use a.b.m`）后方可在当前文件调用；若同时引入多个同名扩展方法则编译报错。
6. **严格 DAG、拓扑全局初始化与入口**：禁止模块级循环 `use`；跨模块全局变量按模块依赖拓扑序（被依赖模块先于依赖模块、模块内自上而下）完成初始化；仅入口文件可定义程序入口 `func main()`。

---

## 3. 类型系统、确定初始化与固定内存布局（契约二）

### 3.1 原生标量与基本类型表

| 类型 | 别名 / 说明 | 宽度 | 合法值编码与硬件映射 |
|---|---|---:|---|
| `trit` | `i1` | `1T` | `-1` (`0t-`), `0` (`0t0`), `+1` (`0t+`) |
| `bool` | 严格独立于 `trit` | `1T` | `false = -1`、`true = +1`；**`0` 为非法 `bool` 编码** |
| `i3` / `i9` / `i27` | 平衡整数 | `3T`/`9T`/`27T` | `.3` / `.9`（Tryte）/ `.27`（主机字 `[-H, H]`） |
| `f27` / `f54` | BTF 浮点 | `27T`/`54T` | 21T+6T 与 45T+9T；全零即唯一 `0.0` |
| `unit` | 空单元 | `0T` | 仅可用于函数返回与空元组语义 |
| `vec<T, N>` | 编译期定长向量 | `N × width(T)` | 按元素紧密连续排布（当 $N > 0$ 时要求 `width(T) > 0`） |
| `Interface` | 接口借用胖指针 | `54T` | `(data_addr: 27T, vtable_addr: 27T)`（借用，不拥有对象） |
| `func(A...) -> R` / `var func(A...) -> R` | 54T 一等函数与闭包 | `54T` | `(fn_ptr: 27T, env_ptr: 27T)`；无捕获时 `env_ptr = -H` 可自由返回存储；捕获闭包受防逃逸与借用约束 |
| `(A, B, ...)` / `()` | 匿名元组 / 单元 | $\sum \text{width}(T_i)$ | `()` 等价 `unit`；支持 `.0`/`.1`、`val/var (a, b) = ...`、`for (a, b) in ...`、按字段所有权/逆序 Drop 与元素递归 `Eq`/`Ord`/`Hash`/`Clone` |
| `a..b` / `a..=b` | 半开/闭区间 | `54T` | `(start: i27, end: i27)`，支持零开销 `for i in a..b` / `a..=b` 与 `.contains`/`.len`/`.is_empty` |
| `ptr<T>` / `var ptr<T>` | 非空只读/可写指针 | `27T` | 有效非空地址（永不为 `-H`） |
| `ptr<T>?` / `var ptr<T>?` | 可空指针 | `27T` | `null = -H`（`-3,812,798,742,493`）；`0` 是合法非空地址 |

- **零宽度容器元素禁止规则（v0.1）**：因 BTVM `SYS_MEM_MAP` 不支持 `len = 0` 映射且 `cap * width(T) = 0` 语义无意义，**禁止将任何 `width(T) == 0` 的类型（如 `unit`、`vec<i27, 0>`）作为 `list<T>` 或非空定长向量 `vec<T, N>`（$N > 0$）的元素类型**（保留 `func f() -> unit` 与 `vec<T, 0>` 本身）。
- **确定初始化铁律（Definite Initialization）**：由于 BTVM 新映射内存（`MEM_MAP`）初始全零，而 `bool`（有效编码仅 `-1`/`+1`）、含非零标签 `enum`、非空 `ptr<T>` 与拥有型句柄不能以全零表示，**一切安全 Tril 对象在读取前必须完成确定性完整初始化**，未初始化存储绝非合法值。
- **`struct` 与 `enum` 布局**：`struct` 字段按声明顺序紧致排列（偏移 $\sum_{j<k}\text{width}(F_j)$，零填充）；`enum` 为最小平衡整数 `tag`（`1T`/`3T`/`9T`/`27T`）紧接最大变体载荷区 `max(width(payload_k))`（未用载荷位初始化清零）。

### 3.2 `string` 与 `list<T>` 固定布局（81T 不变量）

1. **`string`（81T）**：`(data_addr: 27T, len: 27T, cap: 27T)`
   - `cap = -1`：静态只读字面量（指向 `.ro` 段，`len >= 0`，Drop 无操作）。
   - `cap = 0`：空拥有串（`len = 0`，`data_addr = -H`，Drop 无操作）。
   - `cap > 0`：动态拥有串（通过 `SYS_MEM_MAP` 拥有 `[data_addr, data_addr + cap * 9)`，`0 <= len <= cap`，Drop 执行 `SYS_MEM_UNMAP`）。内容自身不可变；`var string` 仅可整体重新绑定。
2. **`list<T>`（81T，要求 `width(T) > 0`）**：`(data_addr: 27T, len: 27T, cap: 27T)`
   - 不变量 `0 <= len <= cap`；`cap = 0` 时 `data_addr = -H`；`cap > 0` 时拥有 `allocated_trits = cap * width(T)`（**容量乘法必须使用编译器/运行期防溢出检查算术**，严禁普通 27T 模乘）。
   - 扩容按"分配新区域 → 按元素 Move 至新区域 → `UNMAP` 旧区域"执行；若新分配 `ENOMEM` 失败则保持原容器不变。
   - **析构顺序**：销毁 `list<T>` 时**必须按索引 `len - 1` 递减至 `0` 先析构全部已初始化元素，再调用 `SYS_MEM_UNMAP` 释放缓冲区**。

---

## 4. 算术、转换矩阵、求值规则与 `?` 错误返回

### 4.1 整数 vs 浮点算术

| 运算 | 整数 (`trit`/`i3`/`i9`/`i27`) | 浮点 (`f27`/`f54`) |
|---|---|---|
| `+ - *` | 原生平衡模绕回（`ADD`/`SUB`/`MUL`） | BTF 无陷入舍入传播（`FADD`/`FSUB`/`FMUL`） |
| `/` (`div`) | 向零截断（`DIV`），除零报 `DivisionByZero` Fault | BTF 除法传播（`FDIV`，无陷入产生 `±∞`/`NaN`） |
| `%` (`mod`) | 带余取模（`REM`，与被除数同号），除零报 `DivisionByZero` | **v0.1 不支持浮点 `%` / `mod`**（编译期拒绝） |
| 比较 `< <= > >= == !=` | `CMP` / `EQ` 返回 `bool` | `FCMP` 返回 `bool`（`NaN` 时 `< <= > >= ==` 均为 `false`，`!=` 为 `true`） |

### 4.2 隐式无损拓宽、字面量推断与 `as` / `to` 转换矩阵

- **隐式无损拓宽链（完整定义）**：
  ```text
  trit (i1)  ──▶  i3  ──▶  i9  ──▶  i27  ──▶  f54
                                    f27  ──▶  f54
  ```
  - 说明：`i27 -> f27`（21T 有效数）因可能损失精度，**不在隐式拓宽链中**，必须显式写 `x to f27`。
  - **`var` 形参禁止隐式拓宽**：`var x: i27` 不接受 `var n: i9` 实参。
- **无类型字面量与混合宽度求值规则**：
  - 未标注类型的数字字面量**优先采用其配对操作数的类型**，仅在完全无上下文约束时采用默认类型（整数 `i27` / 浮点 `f54`）；
  - 表达式运算宽度完全由操作数确定，**目标类型（如赋值右侧的目标槽或返回值类型）绝不倒推改变表达式自身运算宽度**：
    ```tril
    val a: i3 = 13
    val b: i27 = a + 1   // `1` 推断为 `i3`，`a + 1` 按 i3 模回绕得 `-13`，再无损拓宽存为 i27 = -13（绝非 14！）
    ```
- **`as` vs `to` 转换矩阵**：
  - **`x as Type`**：**语义无损**（沿上方无损链拓宽，或 `rect as Drawable` 构造接口胖指针，`raw_ptr as ptr<T>` 同宽视角转换），**但不保证零指令、零写入或零内存开销**（如 `ITOF.54` / `FCVT.27to54` / 补零高位 / 构造 54T 胖指针）。
  - **`x to Type`**：**显式数值或表示变换**：
    - 窄化整数（如 `i27 to i9` / `i9 to i3` / `i27 to trit`）：保留低 $w$ 位 Trit（精确等价平衡模归约 $\text{bmod } 3^w$）。
    - **整数（`trit`/`i3`/`i9`/`i27`）`to f27`**：经 `ITOF.27` 并按 BTF 最近可表示值、等距向零舍入规则转为 `f27`。
    - `f54 to f27`：发射 `FCVT.54to27`（BTF 等距向零舍入）。
    - `f27/f54 to i27`：发射 `FTOI`（向零截断，遇到 `NaN`/`±∞`/超出 `[-H, H]` 触发硬件精确异常 `InvalidFloatConversion`）。
    - `f27/f54 to i9/i3/trit`：先执行 `FTOI` 转为 `i27`（完整保留越界检查），再按低 $w$ 位平衡模窄化。
    - `bool to trit`：合法映射 `false -> 0t-`、`true -> 0t+`。
    - `to string`：格式化构造拥有型 `string`。
  - **跨逻辑体系禁令**：**严格禁止 `bool as trit`**（必须写 `b to trit`），**严格禁止 `trit to bool`**（必须用 `match` 显式裁决 `0t0`）。
- **逻辑与相等运算符归属修正**：
  - `==`/`is` 与 `!=`/`is_not` 属于**通用相等比较运算符**（可用于整数、浮点、`bool`、`trit`、枚举与可空指针；其中用于 `bool` 时的 `!=` 兼作布尔异或）；
  - `&&`/`and`、`||`/`or`、`!`/`not` 属于 **`bool` 专有逻辑运算**（`&&`/`||` 短路求值）；
  - `&`/`|`/`~` 与 `^`/`xor` 属于 **`trit` / `vec<trit, N>` 专有三值逻辑**（Kleene min/max/取反 与平衡模 3 和）。

### 4.3 `?` 错误传播与 `main` 入口规范

- **P3-A `?` 规则（非强制）**：`?` 仅作为可选早退语法糖存在（用户亦可用 `match` 显式处理或按语义忽略 `Result`）；在返回 `Result<U, E>` 的函数体内部可对兼容错误（同型或已实现 `From`）使用 `?`。
- **`main` 入口仅支持两种签名**：`func main() -> i27`（直接 `SYS_EXIT(code)`）或 `func main() -> Result<i27, Error>`（`Ok(code)` 时 `SYS_EXIT(code)`，`Err(e)` 时输出完整诊断至 `stderr` 并 `SYS_EXIT(1)`）。`crt0` 对标准 BTVM 错误码 `-1..-11` 输出 `Error: <NAME> (<code>)\n`（如 `Error: ENOENT (-5)\n`），对自定义错误码输出 `Error: code <N>\n`（如 `Error: code 42\n`）。

---

## 5. 所有权、显式 `move`、借用、接口生命周期与 RAII 边界（契约三）

### 5.1 Copy / Move / Borrow / Drop 与重新赋值顺序

| 场景 | 行为与编译器规则 |
|---|---|
| `val b = a`（`a` 为 Copy 类型：原生标量、`ptr`、全 Copy `struct`/`enum`/`vec`） | **Copy**（按值复制） |
| `val b = a` / `f(a)`（`a` 为局部拥有型变量或 `move` 形参，且位于消耗位置） | **隐式所有权转移（Move）**：`a` 立即标记为已移动（不可再读，退出作用域不再 Drop）；显式 `move a` 仍兼容有效 |
| `val b = a`（`a` 为借用型 `val`/`var` 形参） | **编译期报错**（不可从非拥有型借用参数中移出所有权） |
| `return a`（`a` 为局部拥有型变量） | 隐式移动返回至调用方 `sret` 目标槽（`a` 不再在局部被 Drop） |
| `func f(x: T)`（普通 `val` 形参，实参为 Move 类型） | **只读借用（Borrow）**：不消耗调用方所有权，可连续调用 `render_all(x); render_all(x)` |
| `func f(move x: T)`（显式 `move` 形参） | **消耗所有权**：调用点按 `move` 语义移交，函数体内使用 `x` 时同样支持隐式 Move，由被调函数负责最终 Drop |

- **拥有型变量重新赋值顺序（`x = expr`，`x` 为 `Move` 类型）**：必须严格按以下顺序执行——**先将 `expr` 完整求值至独立临时槽 → 再对旧 `x` 执行 `Drop` → 最后将新值移动到 `x`**，彻底避免在 `x = x.concat("!")` 或类似自引用右值尚未读完旧 `x` 时提前释放底层内存。
  经 `var` 形参、字段或索引投影、`*var_ptr` 替换拥有型值时，同样先求值右侧、再析构旧值、最后移入新值；被调函数退出时不析构借入的 `var` 形参。
- **自定义 RAII 析构器（`func drop(var self) -> unit`）**：结构体只要声明 `func drop(var self) -> unit`，即自动成为 `Move`/`Drop` 拥有型类型（包含其作为字段、变体载荷或非空定长向量元素的复合类型亦自动继承 `Move`/`Drop` 属性）；编译器在作用域退出、`return`/`break`/`continue`/`?` 提前退出及重新赋值时按逆序确定性调用，且禁止用户代码显式手动调用 `.drop()`。

### 5.2 独占可变借用、绑定与字段可变性边界及 `self` / `var self`

- **绑定可变性 vs 内部可变性**：
  - 本地或全局**拥有型** `val` 复合绑定（`struct` / `vec` / `list`）**禁止整体重新绑定**（如 `Jason = Person { ... }`），但**允许修改其显式标为 `var` 的内部字段、向量/列表元素、调用 `var self` 方法、`as var Interface` 与 `for var`**。
  - 函数只读 `val` 形参、只读 `self` 方法接收者以及只读 `for x in xs` 循环变量均为**只读借用**，既不可重新绑定，也不可修改内部字段或调用 `var self` 方法。
  - 原生标量、`string`、`enum`（含 `Result`）、指针与接口视图的 `val` 绑定不可修改或传入 `var` 形参。
- 同一作用域活期内针对同一对象：允许多个只读借用；至多存在一个 `var` 可写借用（严禁 `update(x, x)` 别名与写/读重叠）；禁止借用逃逸出其被借用对象的生命周期；`for var x in list` 迭代期间锁定 `list`（禁止并发修改、增删或移动）。
- **方法可写性显式入签名与显式 `self`**：实例方法首参必须显式写明 `self`（只读）或 `var self`（可写）；任何修改 `self`（或其字段）的方法**必须在 `struct`、`extend` 与 `interface` 声明中显式写为 `func m(var self, ...)`**，且方法体内访问自身字段或方法**必须显式写 `self.field` / `self.method`（或 `self.method()`）**；同时禁止在复合类型 `var self` 方法内执行 `self = ...` 整体覆盖。不带 `self` 参数的结构体内/扩展函数为静态关联函数（通过 `Type.func_name(...)` 调用）。

### 5.3 借用型接口与防悬垂约定

- 54T `(data_addr, vtable_addr)` 接口胖指针是**非拥有型词法借用**，绝不隐藏堆分配。持有借用视图的容器（如 `list<Drawable>`）生命周期受限于其内部全部被借用对象的交集生命周期，**禁止将借用了局部变量的 `list<Drawable>` 返回或移出作用域**，且借用存活期间严禁移动、析构或重分配原对象所在容器。

### 5.4 RAII 边界承诺与 P3-B 父控回收

- RAII `Drop` 按构造逆序严格在**作用域自然结束、`return`、`break`、`continue`、`?` 提前退出**时执行；在 **BTVM 硬件同步 `Fault` 与裸内联 `asm { SYSCALL(SYS_EXIT) }` 时无法执行**。因此 P3-B `std.parallel` 结构化并发规定由**父控制器托管并回收子控制器私有栈等资源**，防止子控制器 Fault 造成内存泄漏。

---

## 6. Tril ATI v1 扩展 ABI、虚表分发与内联 `asm` 契约（契约四）

### 6.1 统一复合类型间接传参与 `sret`（兼容 BTVM `0/1/3/9/27/54T`）

不增加 BTVM ATI v1 的槽宽度枚举，也不按宽度零碎分类，Tril 统一规定：

| 参数 / 返回类别 | ATI v1 接口区真实槽位 | 说明 |
|---|---|---|
| 原生标量 `val` 参数/返回值（`trit`/`bool`/`i3`/`i9`/`i27`/`f27`/`f54`/`ptr<T>`/`ptr<T>?`/`unit`） | 原生 `1/3/9/27/54/0T` 槽 | 按值直接传递或返回（注意：**`var` 标量形参如 `increase(var n: i9)` 必须使用 `27T` 地址槽**，不可按值传入） |
| `54T` 固定借用描述符（`Interface` 视图、变参 `(addr, count)`） | 连续两个 `27T` 槽 | 只读/借用描述符 |
| **所有复合类型参数**（一切 `struct`/`enum`/`vec<T, N>`/`string`/`list<T>`，**不论宽度为 `2T`、`6T`、`28T` 或 `81T`**） | 统一 **`27T` 地址槽**（指向调用方不可变/借用/已移动源槽，或 `var` 可写槽） | 消除所有非标宽度兼容漏洞 |
| **所有复合类型返回值**（一切 `struct`/`enum`/`vec`/`string`/`list`） | **间接返回 `sret`**：原生返回槽 **`0T`**，隐藏第一个 `27T` 参数传入调用方目标槽地址 | 直接写入目标，零多余拷贝 |

- **`sret` 别名防踩踏铁律**：对于 `data = transform(data)` 这类**调用方目标与仍待读取的输入发生别名重叠**的场景，编译器**严禁直接把原 `data` 地址传作 `sret` 目标**，必须先分配独立局部临时槽作为 `sret` 目标传入，待 `transform` 返回后再（如为 Move 类型则先 `Drop` 旧 `data` 后）提交至 `data`。

### 6.2 虚表布局与精确 `SETFP` 前解址 `JAL` 序列

- 每个 `(ConcreteType, Interface)` 在 TEF `.ro` 段生成静态虚表：按接口声明顺序每方法占 `27T` 入口地址；`self` 为间接 `27T` 对象地址，`var self` 接口方法仅可在持有 `var Interface` 时调用。
- **精确调用序列（严禁使用跨控制器共享全局槽，遵循 BTVM §9.2 跳转寻址）**：
  ```asm
  ; 1. 仍在当前 FP 下从胖指针虚表读出入口地址，写入子帧接口区预留的 27T 隐藏目标槽 [FP - child_frame_size + target_offset]
  ; 2. 准备好新子帧 ret_addr/prev_fp/sret/self/args（target_offset 计入该调用的 io_size）
  SETFP [FP - child_frame_size]
  JAL   [FP + 0], [FP + target_offset]
  SETFP [[FP + 27]]
  ```
  其中 `target_offset` 为子帧接口区固定预留的 `27T` 隐藏参数槽偏移（绝不使用未经保留的被调方局部槽，多控制器并发时绝对线程安全）。

### 6.3 栈打包可变参数细节

- `...nums: T` 传入不可逃逸 `54T` `(addr, count)` 视图；`sum_all(...arr)` 零拷贝展开仅在 `arr` 底层元素连续且布局完全一致（`vec<T, N>` / `list<T>`）时允许。
- 异构 `...args: Display` 先求值并把全部临时实参固定在调用方局部帧，再构建 `54T` 胖指针数组；整次调用返回前禁止回收或覆写这些临时槽。

### 6.4 原生内联 `asm { ... }` 编译器契约（含间接字段预求址）

- 仅可在 `unsafe { ... }` 块中使用。由于 BTVM 地址描述符不提供"`*([FP+arg]) + field_offset`"一步复合寻址，编译器按如下规则降级：
  1. **本地对象或局部字段 `[local]` / `[local.field]`** → 直接替换为精确 `[FP - off]`；
  2. **原生值参数 `[arg]`** → `[FP + off]`；
  3. **间接复合参数或 `var` 参数字段 `[arg.field]`** → 在 `asm` 块入口前，编译器自动于私有局部区预留 `27T` 临时槽 `__asm_addr_k` 并生成一条算术指令计算 `*(FP + arg_off) + field_offset` 写入该槽，随后将 `asm` 内的 `[arg.field]` 替换为 **`[[__asm_addr_k]]`**（零 ISA/TASM 改动）；
  4. **指针与目标 `[ptr]` / `[[ptr]]`** → 分别指向指针槽本身与所指内存；
  5. **保守屏障**：每个 `asm { ... }` 在 `TCIM-MIR` 中构成 **`AsmBarrier`** 内存副作用屏障（禁止死存储消除与期间槽复用）；遵守 `FP` 与返回帧不变式由 `unsafe` 编写者自负。

---

## 7. 目标驱动 `TCIM-MIR`、求值顺序与动态容器首版边界

- **`TCIM-MIR`**：始终以 Place（根槽 + 字段/索引投影 + 精确 Trit 区间）和显式生命周期节点（`Move`/`Drop`/`Borrow`/`Call`/`AsmBarrier`）作为唯一中间表示；按从左到右确定性求值（不提供复合表达式硬件故障原子回滚，仅保障安全语义与无副作用破坏）。
- **P3-A 动态容器运算边界**：**P3-A 明确禁止对 `list<T>` 直接使用通用算术运算符**（通用向量运算符 `+ - * /`、`dot`/`select3` 仅限标量与定长 `vec<T, N>`）；`list<T>` 在 P3-A 提供构建、读写、索引、迭代与安全归约方法。
- **TCIM 原语合法元素与 `TDOT` 映射**：`dot`/`sum` 仅支持原生整数（`N = 0` 返回 `0`，不发非法 `n = 0` 指令）；`tdot` 硬件恒要求整数在前、`trit` 在后，当用户写成 `(trit_vec tdot int_vec)` 时编译器自动交换两个输入地址；`COPY` 与逐元素计算长度 `0` 时跳过发射指令。
- **基于真实保护区宽度的精确栈探针**：`crt0` 为主栈（及 P3-B 子栈）设定宽度为 `guard_trits` 的 `none` 保护区后，对任何可能跨越大局部区或大子帧接口的调用，按**步长 `<= guard_trits`** 生成逐段读写探针（调用方写参数前与被调方进大局部区前），确保触及保护页时立即捕获越界 Fault。

---

## 8. `talc` / `trit` 工程组织与 P3-A → P3-B 无循环依赖切分

- Workspace 成员 `crates/tril`（库 `tril`、编译器 CLI `talc`，零第三方依赖、全项目零 `unsafe`，依赖 `btvm` `--no-default-features`）与 `crates/trit`（工程管线 CLI `trit`，仅引入 `serde` + `toml` 解析 `trit.toml`，零 `unsafe`），提供 `talc build`（含 `--emit=tef|mir|tasm`、`--emit-map <file.map>`、`--lib`）、`talc check`（含 `--kind bin|lib`、`--lib`）、`trit new|init|check|build|run|test`、`PackageId` 包隔离、`TCIM-MIR` 保守优化（常量传播、精确区间活跃性死写消除、`BranchCmp`/`BRCMP` 与 `BranchSign`/`BRS` 比较分支融合/特化、循环常量外提 LICM、循环旋转、循环内小叶函数内联、fallthrough `JMP` 省略、死函数/虚表裁剪、单次临时拷贝转发与栈帧压缩）、多文件次级对照标签与多错误聚合诊断以及 `--emit=tasm` 源码行号注释。完整库系统与二期 `.tlib`/`.dyna` 规范参见 [BTVM-Library-Specification.md](BTVM-Library-Specification.md)。
- **分期实施表（从 P3-A1 起直接构建 Place-based MIR 子集，绝不写完再推翻）**：

| 阶段 | 核心实现范围 | 阶段可运行验收目标 |
|---|---|---|
| **P3-A1** | Lexer（含 `0t` 最长匹配、上下文换行、硬关键字）、LL+Pratt Parser（4 种调用 AST + 13 级优先级 + 消歧）、Resolver、标量类型、确定初始化、基础控制流与纯 `trit` 常量三路 `match` 子集、**Place-based `TCIM-MIR` 标量子集**、原生 ATI 标量调用、基础静态栈帧与极简 `crt0`、TASM 发射 | **标量端到端闭环**：真实编译并执行含循环、算术、三向分支与函数的 `main() -> i27` `.tef` 程序 |
| **P3-A2** | `struct`、`enum`、完整 `match`（常量/枚举/三向/谓词）、`var` 标量/复合形参（`27T` 地址槽）、显式 `self`/`var self`/扩展方法/自动中缀、**统一间接复合 ABI 与 `sret`（含别名临时槽）**、递归与基于保护区宽度的精确栈探针 | 编译运行复合结构体、方法/扩展中缀、谓词 `match` 与递归程序 |
| **P3-A3** | 在既有 Place-based MIR 上扩展定长 `vec<T, N>`、向量目标传播与安全复用、静态临时槽活跃性分析、原生归约（`sum`/`dot`/`tdot`/`select3`，含 `N=0` 跳过与 `TDOT` 换序） | 验证 `d = (a + b) * c` 零临时复用、`eval_width` 分离与精确别名 |
| **P3-A4** | 完整 `Move`/`Borrow`/`Drop`（含显式 `move` 与重赋值析构序）、`ptr<T>`/`ptr<T>?`（`-H` null）、`unsafe { asm { ... } }`（含间接字段预寻址与 `AsmBarrier`）、`Result<i27, Error>` 入口、固定 81T `string` 与 `list<T>`、最小沙箱 `std`（`env`/`fs`/`io.print_str`/`io.print_i27` 等具体函数） | **P3-A 闭环验收**：沙箱读写文件、`list<T>` + `vec<T, N>` 融合与 `tdot` 归约、RAII 释放并输出至 `STDOUT`（`btvm --schedule parallel` 通过） |
| **P3-B** | 用户自定义全量单态化泛型、`interface` RO 虚表与 `SETFP` 前解址动态分发、超接口继承与默认方法、`std.cmp`/`std.ops`/`Clone`/运算符重载、元组/区间/闭包/`type` 别名/诊断原语（`panic`/`assert`/`assert_eq`）、泛型容器与 `list<T>` 高阶函数、`std.{io,fs,time,rand,math,parallel,test,json}` 完整标准库（双模式字节/5T 块流与缓冲流、`AtomicBool`/`Mutex`/`Barrier`/`Channel`/`parallel_for`、纯 Tril JSON） | 编译并运行完整版 Tril 语言特性与标准库验收套件 |
