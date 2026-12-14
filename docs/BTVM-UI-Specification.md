# BTVM 官方图形用户界面动态库规范（`btvm_ui.dyna`）

**状态**：架构设计待评审（配套更新 [docs/BTVM-GUI-Specification.md](BTVM-GUI-Specification.md)）  
**版本基线**：`btvm_ui` `0.1.0`（`.dyna` 运行时动态共享库）  
**前置与关联规范**：[docs/BTVM-GUI-Specification.md](BTVM-GUI-Specification.md) · [docs/BTVM-Library-Specification.md](BTVM-Library-Specification.md) · [docs/Tril-Specification.md](Tril-Specification.md) · **视觉规范**：Material Design 3 Expressive

---

## 1. 架构定位、核心原则与依赖红线

### 1.1 三层职责边界

BTVM 官方 GUI 体系严格划分为三个正交层次，各层仅通过冻结契约通信：

| 层次 | 载体 / 位置 | 依赖与 `unsafe` 约束 | 核心职责 |
|---|---|---|---|
| **核心执行与协议层** | `btvm` 核心库（`--no-default-features`，`src/gui.rs`、`src/host.rs`、`src/vm/syscall_gui.rs`） | **0 外部依赖、0 `unsafe`** | 定义纯数据化的 `SYSCALL` `45..=52` GUI 协议、事件/绘制指令布局，以及确定性无头虚拟显示器 `MemoryDisplay`（用于零窗口 CI 测试与可重放验证）。 |
| **宿主薄合成与可信安全层** | `crates/btvm-gui`（Cargo feature `gui`） | 允许隔离使用 `winit`、`wgpu 31`、`fontdue`、`arboard`（仍保持 `#![forbid(unsafe_code)]`） | 在进程主线程运行 `winit` 事件循环；**强制禁用全部 OS 原生窗体装饰边框**；通过 `wgpu 31` 合成 2D 指令（含阴影、亚克力模糊、渐变、圆角裁切、弧线与多字体字重）；在目标应用窗体内渲染**宿主内嵌可信权限弹窗（In-Window Trusted Overlay）**。 |
| **官方 UI 动态库层** | `libs/btvm_ui`（产物 `btvm_ui.dyna`） | **纯 Tril 编写**，仅依赖 Tril 标准库 `std.*` | 封装无边框自定义窗体框架（Window Chrome）、声明式组件树与内部保留态协调引擎（Reconciler + ElementArena + 2-Pass 约束布局 + 事件冒泡）、Material Design 3 Expressive 动态色调设计系统与 17 类官方组件。 |

### 1.2 强制接管与显式依赖原则

1. **全量无边框自绘窗体**：BTVM 桌面端不再使用操作系统默认标题栏与系统窗体边框。宿主 `btvm-gui` 对所有 Guest 窗口强制关闭 OS 原生装饰边框；窗口圆角、M3 Expressive 色调表面、自定义标题栏、最小化/最大化/关闭按钮及边缘缩放热区均由 `btvm_ui.dyna` 统一创建与接管。
2. **GUI 项目显式依赖 `btvm_ui`**：所有使用官方 GUI 能力的应用项目均在 `trit.toml` 中显式声明依赖 `btvm_ui = "^0.1.0"`（并声明 `[permissions] gui = ["window", ...]`），由 `trit` 自动同步至 `TRIT_STORE`、锁定 `trit.lock` 并映射至 `<target>/tril/dyna` 隔离视图，运行期通过 `.dyna` 原生 IAT/GOT/PLT 机制完成动态链接。
3. **非泛型具体 ABI 共享红线**：为充分发挥 `.dyna` 动态库二进制共享、增量更新与 SemVer 补丁热替换优势，`btvm_ui.dyna` 对外导出的 `Widget`、布局引擎、保留态存储、窗体 Chrome、主题与 17 类组件全部采用**非泛型具体类型与方法**。库内实现编译一次驻留 `btvm_ui.dyna`，消费方仅通过 27T ABI 指纹校验与原生 `JAL` 调用，避免跨包泛型单态化代码膨胀。

---

## 2. 宿主层扩展协议摘要与协同边界

为支撑全量无边框自绘窗体、亚克力毛玻璃视觉及多字体排版，在既有 `SYSCALL 45..=52` 体系上作如下向后兼容扩展（完整系统调用表见 [docs/BTVM-GUI-Specification.md](BTVM-GUI-Specification.md#3-原生图形系统调用规范9-进制分组-4552)）：

### 2.1 强制无边框与 `SYS_GUI_OPEN_WINDOW (45)` 表面标志

- **强制无边框**：`btvm-gui` 创建任何 Guest 窗口时一律设置 `with_decorations(false)`。原有三进制 `3^k` 标志位语义保持兼容，并新增表面材质标志：
  - `1` (`GUI_WIN_RESIZABLE`)：允许窗体缩放（由 `btvm_ui` 边缘热区配合 `GUI_CTL_DRAG_RESIZE` 驱动）；
  - `3` (`GUI_WIN_VSYNC`)：开启垂直同步；
  - `9` (`GUI_WIN_FULLSCREEN`)：无边框全屏模式（需 `gui:fullscreen` 权限）；
  - `27` (`GUI_WIN_BORDERLESS`)：向后兼容保留位（由于全量窗口均无原生边框，该位恒视为生效）；
  - `81` (`GUI_WIN_TRANSPARENT`)：请求透明窗口表面（用于 `16px` 圆角窗体外部透明与桌面透底抗锯齿）；
  - `243` (`GUI_WIN_BACKDROP_ACRYLIC`)：请求 OS 级亚克力/Mica 背景材质（Windows 11 DWM 优先协商，不支持的平台或无透明表面时自动回退至宿主 `wgpu` 合成亚克力）。

### 2.2 `SYS_GUI_WINDOW_CTL (52)` 扩展子命令与光标

保留 `0..=6` 不变，扩展 `3` `GUI_CTL_SET_CURSOR` 光标枚举并新增 `7..=15` 窗体控制子命令：

- **扩展光标枚举（`GUI_CTL_SET_CURSOR`，`arg0 = cursor_kind`）**：
  - 既有：`0=Default`、`1=Pointer`、`2=Text`、`3=Crosshair`、`4=NotAllowed`
  - 新增：`5=Move`、`6=Grab`、`7=Grabbing`、`8=ResizeN`、`9=ResizeS`、`10=ResizeE`、`11=ResizeW`、`12=ResizeNE`、`13=ResizeNW`、`14=ResizeSE`、`15=ResizeSW`、`16=Wait`
- **新增子命令（`7..=15`）**：

| `cmd` | 名称 | 参数 `[arg0, arg1]` | 返回 `[r0, r1]` 与语义 |
|---:|---|---|---|
| `7` | `GUI_CTL_DRAG_WINDOW` | `[0, 0]` | 触发 OS 原生窗口拖拽移动（Windows 上完整保留 Aero Snap 贴边分屏与多屏 DPI 迁移）；返回 `0, 0`。 |
| `8` | `GUI_CTL_DRAG_RESIZE` | `[dir, 0]` | 触发 OS 原生边缘缩放，`dir ∈ 0..=7` 依次对应 `N, S, E, W, NE, NW, SE, SW`；无效 `dir` 报 `EINVAL`；返回 `0, 0`。 |
| `9` | `GUI_CTL_SET_MINIMIZED` | `[enable (1\|0), 0]` | 最小化或还原窗口；返回 `0, 0`。 |
| `10` | `GUI_CTL_SET_MAXIMIZED` | `[enable (1\|0), 0]` | 最大化或还原窗口；返回 `0, 0`。 |
| `11` | `GUI_CTL_GET_WINDOW_STATE` | `[0, 0]` | 查询综合窗口与系统偏好状态：`r0 = state_bits`（`3^k` 编码：`1=maximized`、`3=minimized`、`9=fullscreen`、`27=focused`、`81=prefers_dark`、`243=reduced_motion`），`r1 = 0`。 |
| `12` | `GUI_CTL_SET_MIN_SIZE` | `[min_w, min_h]` | 设置窗口逻辑像素最小尺寸（`0, 0` 表示清除限制，否则须在 `1..=4096`）；返回 `0, 0`。 |
| `13` | `GUI_CTL_SET_MAX_SIZE` | `[max_w, max_h]` | 设置窗口逻辑像素最大尺寸（`0, 0` 表示清除限制，否则须在 `1..=4096`）；返回 `0, 0`。 |
| `14` | `GUI_CTL_SET_BACKDROP` | `[mode, corner_radius]` | 动态配置背景材质与圆角提示（`mode`: `0=None`, `1=Acrylic`, `2=Mica`；`corner_radius`: `0..=64`）；返回 `0, 0`。 |
| `15` | `GUI_CTL_SET_IME_CURSOR` | `[x, y]` | 上报逻辑像素输入法光标位置，供 OS 定位 IME 候选框；返回 `0, 0`。 |

### 2.3 事件结构扩展（`8 × 27T = 216T`）

保持事件定长 `8×27T` 不变，保留 `1..=8`，新增 `9..=11`：

- `9` `CursorLeft`：`p0..=p5 = 0`（指针离开窗口表面时派发，用于清理组件 Hover 态）。
- `10` `WindowStateChanged`：`p0 = state_bits`（同 `GUI_CTL_GET_WINDOW_STATE` 的 `3^k` 编码，窗口最大化/还原/最小化、获失焦、系统明暗主题切换或无障碍减弱动效变更时触发）。
- `11` `ImeStatus`：`p0 = active`（`1` 开启输入法组合态，`0` 关闭）。

### 2.4 2D 绘制命令扩展（`10 × 27T = 270T`）

保持定长 `10×27T` `[op, a0..=a8]` 布局不变，保留 `0..=7`，新增 `8..=12`：

| `op` | 名称 | 参数 `[a0..=a8]` | GPU 渲染语义 |
|---:|---|---|---|
   - `8` | `BoxShadow` | `[x, y, w, h, rgba, radius, blur_px, spread_px, offset_y]` | 单 Pass WGSL SDF 解析柔和阴影，支撑 Material Design 3 柔和高度层次与浮层阴影。 |
| `9` | `BackdropBlurRect` | `[x, y, w, h, radius, blur_px, saturate_milli, tint_rgba, border_rgba]` | 离屏降采样双程 Kawase 模糊当前已绘制背景 + 饱和度增强（如 `1750` = `1.75×`）+ 半透明 `tint_rgba` 着色 + `1px` 顶部高光镜面边（Specular Rim Highlight）。 |
| `10` | `FillLinearGradient` | `[x, y, w, h, rgba_start, rgba_end, angle_deg_milli, radius, 0]` | 圆角矩形线性渐变填充（角度千分度）。 |
| `11` | `PushRoundedClip` | `[x, y, w, h, radius, 0, 0, 0, 0]` | 压入圆角矩形裁切区（用于窗体 `16px` 外框裁切与卡片内容溢出裁切），与 `PopClip (5)` 配对使用。 |
| `12` | `Arc` | `[cx, cy, radius, start_deg_milli, sweep_deg_milli, rgba, thickness, cap_round, 0]` | 抗锯齿圆弧（`cap_round = 1` 为圆头端点），用于 Loading 旋转环、进度环与内置圆角矢量图标。 |

### 2.5 字体与 `style` 24 位无损打包编码

`SYS_GUI_MEASURE_TEXT (51)` 的 `a3 = size_px + style * 65536` 与 `DrawText (6)` 的 `a6 = style` 统一采用确定性 24 位无损打包（最大值 `16_777_215`，合并 `size_px` 后远小于 `i27` 上限 `3_812_798_742_493`）：

```text
style = family + weight * 8 + flags * 64 + letter_spacing_code * 1024
```

- `family = style % 8`：`0 = Spline Sans`（正文/标签/通用 UI，带系统 CJK 回退）、`1 = Sora`（标题/Display）、`2 = JetBrains Mono`（等宽遥测数据/代码）。
- `weight = (style / 8) % 8`：`0 = 400 Regular`、`1 = 500 Medium`、`2 = 600 SemiBold`、`3 = 700 Bold`。
- `flags = (style / 64) % 16`：位掩码 `1 = Italic`、`2 = Underline`、`4 = Strikethrough`、`8 = TabularNums`。
- `letter_spacing_code = (style / 1024) % 256`：`0` 表示 `0.0px`；`1..=127` 表示 `+code * 0.05px`；`128..=255` 表示 `-(code - 128) * 0.05px`（精确覆盖 `-0.75px` 到 `+0.30px` 全部设计系统字距）。
- `style == 0` 等价于 `(Spline Sans, Regular 400, flags=0, letter_spacing=0.0px)`，100% 向后兼容已有测试与程序。

### 2.6 宿主内嵌可信权限弹窗（In-Window Host-Composited Trusted Overlay）

按安全铁律与统一窗体体验要求，权限确认弹窗不再另起独立 OS 模态窗体，而是作为 **BTVM 原生宿主内嵌覆盖层** 附加在目标应用窗体内部：

1. **独立末端渲染通道（Post-Guest Host Overlay Pass）**：
   - 宿主 `Wgpu2dRenderer` 在执行完 Guest 提交的 `DrawCmd` 列表后，于同一 SwapChain Frame 末端直接叠加渲染全窗半透明 Scrim 遮罩与居中的 **Material Design 3 Expressive 原生安全模态卡片**。
   - Guest 没有任何接口感知、截屏、覆盖、篡改或阻断该通道；该通道也绝不经过 `btvm_ui.dyna` 或 Guest 内存。
2. **输入全拦截与反点击劫持**：
   - 弹窗激活期间，宿主在 `winit` 事件分发前直接截获全部键盘、鼠标、滚轮与文本输入，**所有 Guest 窗口（含自定义标题栏拖拽、窗口控制按钮与快捷键）均冻结无响应**。
   - 若目标窗口处于全屏或置顶状态，宿主先强制退出全屏并取消置顶。
   - 默认焦点严格锁死在 **「不允许（Deny）」**；允许类按钮（「一直允许」「使用时允许」「本次允许」）保持 `400ms` 防误触延迟解锁。
   - 严禁展示 Guest 通过 `SYS_GUI_OPEN_WINDOW` 或 `SYS_GUI_WINDOW_CTL` 设置的窗体标题或任何开发者可控文本，仅展示 `.tef` 签名校验后的 `pkg_name`、`version`、`sha256` 短哈希与客观权限标识。
3. **三类边界场景宿主兜底**：
   - **目标窗体已打开且逻辑尺寸 `>= 520×320`**：直接在当前目标窗体内居中合成内嵌弹窗。
   - **尚无 Guest 窗体（例如首次 `SYS_GUI_OPEN_WINDOW` 触发 `gui:window` 裁决，或开窗前触发 `fs`/`net` 权限）**：宿主以请求尺寸（钳制至最小 `540×340`）创建一个**无原生装饰边框的待授权 BTVM 宿主窗体**并立即挂载内嵌弹窗。若为 `OPEN_WINDOW` 且用户允许，则直接解锁该窗体句柄交付 Guest（避免二次闪烁建窗）；若拒绝则销毁窗体并返回 `EACCES`。
   - **目标窗体已最小化或尺寸小于 `520×320`**：宿主自动取消最小化并临时扩展至最小可读尺寸承载弹窗，裁决完成后恢复窗口原尺寸与状态。

---

## 3. 声明式组件树与保留态引擎架构

### 3.1 设计选型：声明式 `Widget` 树 + 内部 Arena 保留态

结合 Tril 无 GC、明确所有权/RAII `Drop`、禁止引用循环、54T 捕获闭包防逃逸约束以及 `.dyna` 非泛型具体导出要求，`btvm_ui` 采用与 Flutter / SwiftUI 一致的**声明式组件树 / 保留态（Retained Declarative Tree）**模型，并针对 Tril 所有权模型做如下工程化落地：

1. **轻量不可变描述树（`Widget`）**：`UiApp.view()` 每当状态变更时构造一棵纯值描述树 `Widget`（无循环引用，按所有权值传递，帧结束即 RAII 释放）。
2. **无捕获 Action ID + 语义事件路由**：为避免捕获闭包跨帧逃逸问题，组件交互通过 `action_id: string`（或整型 ID）绑定，由运行时统一路由至 `UiApp.on_event(var self, ev: UiEvent, var ctx: UiContext)` 处理。
3. **内部保留态协调（`ElementArena` + `RetainedStateStore`）**：跨帧持久化对象（布局树节点、弹簧动效轨迹、输入框光标/选区/撤销栈、滚动偏移与惯性、Tab 焦点链、Popover/Menu/Toast 浮层）全部由 `btvm_ui` 内部 Arena 持有并按稳定 `key` / 路径协调复用。

### 3.2 六阶段单向渲染管线

```text
  [1] View 构造: app.view(ctx) ──▶ Widget 描述树
          │
          ▼
  [2] Reconciler 差分协调: 按 (key, kind, child_index) 复用/更新/销毁 ElementArena 节点与 RetainedState
          │
          ▼
  [3] 2-Pass 约束布局:
        Pass 1 (Measure): 自顶向下传递 BoxConstraints(min_w..max_w, min_h..max_h)，自底向上返回 Size
        Pass 2 (Arrange): 自顶向下确定每个节点精确逻辑矩形 layout_rect 与裁切区 clip_rect
          │
          ▼
  [4] 合成与绘制列表生成 (DrawListBuilder):
        Layer 0: 窗口背景 / 亚克力底板
        Layer 1: 主内容树 (Widget + RetainedState 动效插值)
        Layer 2: 浮层 Portal (Menu / Popover / Tooltip / Toast)
        Layer 3: 自定义窗体框架 (Window Chrome: TitleBar + 边缘缩放热区 + 圆角高光边框)
        ──▶ SYS_GUI_SUBMIT
          │
          ▼
  [5] 事件调度与休眠:
        有活跃动画 / Loading / Toast ──▶ SYS_GUI_POLL_EVENTS(timeout = 16ms)
        完全静止 ──────────────────────▶ SYS_GUI_POLL_EVENTS(timeout = -1) 零功耗阻塞等待
          │
          ▼
  [6] Hit-Test 与事件冒泡:
        按 Layer 逆序 Hit-Test ──▶ Capture → Target → Bubble ──▶ 更新保留态 / 触发 app.on_event()
```

### 3.3 核心类型与 API 契约（Tril）

> 以下均为**非泛型具体类型**，直接由 `btvm_ui.dyna` 导出。

```tril
pub struct Color {
    pub val r: i27
    pub val g: i27
    pub val b: i27
    pub val a: i27
    pub func rgba(r: i27, g: i27, b: i27, a: i27) -> Color
    pub func from_hex(hex_rgba: i27) -> Color
    pub func with_alpha(self, alpha: i27) -> Color
    pub func to_u32(self) -> i27
}

pub struct Edges {
    pub val top: i27
    pub val right: i27
    pub val bottom: i27
    pub val left: i27
    pub func all(v: i27) -> Edges
    pub func symmetric(vertical: i27, horizontal: i27) -> Edges
}

pub struct Widget {
    // 内部存储 kind, stable_key, action_id, layout_spec, style_spec, props, children: list<Widget>
    pub func key(move self, k: string) -> Widget
    pub func padding(move self, p: Edges) -> Widget
    pub func pad(move self, v: i27) -> Widget
    pub func margin(move self, m: Edges) -> Widget
    pub func gap(move self, g: i27) -> Widget
    pub func width(move self, w: i27) -> Widget
    pub func height(move self, h: i27) -> Widget
    pub func size(move self, w: i27, h: i27) -> Widget
    pub func min_size(move self, w: i27, h: i27) -> Widget
    pub func max_size(move self, w: i27, h: i27) -> Widget
    pub func fill_width(move self) -> Widget
    pub func fill_height(move self) -> Widget
    pub func flex(move self, grow: i27) -> Widget
    pub func align(move self, h: Align, v: Align) -> Widget
    pub func radius(move self, r: i27) -> Widget
    pub func bg(move self, c: Color) -> Widget
    pub func border(move self, width: i27, c: Color) -> Widget
    pub func acrylic(move self, preset: AcrylicPreset) -> Widget
    pub func shadow(move self, level: Elevation) -> Widget
    pub func disabled(move self, flag: bool) -> Widget
    pub func tooltip(move self, text: string) -> Widget
    pub func on_click(move self, action: string) -> Widget
    pub func on_change(move self, action: string) -> Widget
    pub func on_submit(move self, action: string) -> Widget
}
```

#### 内部保留态数据结构（Arena 与 Store）

- **`ElementNode`**：`id: i27`, `parent: i27`（`-1` 为根）, `first_child: i27`, `next_sibling: i27`, `kind: WidgetKind`, `stable_key: string`, `action_id: string`, `rect: Rect`, `clip: Rect`, `scroll_view_h: i27`, `content_h: i27`。
- **`RetainedStateStore`**（以 `stable_key` 为键存于 `std.collections.Map`）：
  - `MotionTrack`：当前值、目标值、起始值、起始时间戳 `ms`、时长 `ms`、三次贝塞尔控制点；
  - `TextEditState`：光标字节/字符索引、选区范围、水平滚动偏移、IME 组合串；
  - `ScrollState`：当前滚动偏移 `(sx, sy)`、拖拽中标志、滚动条悬停态；
  - `FocusState`：当前获焦 `stable_key`、键盘焦点可见环标志（鼠标点击不显示，Tab 导航显示 `primary` 焦点环）；
  - `OverlayState`：当前打开的 `Menu` / `Popover` 锚点节点与矩形、活跃 `Toast` 队列及到期时间戳。

#### 统一语义事件与应用程序接口

```tril
pub enum UiEvent {
    Click(action: string),
    DoubleClick(action: string),
    Toggle(action: string, value: bool),
    CheckboxChanged(action: string, checked: bool),
    RadioSelected(action: string, value: string),
    TextChanged(action: string, value: string),
    TextSubmitted(action: string, value: string),
    SliderChanged(action: string, value_milli: i27),
    RangeChanged(action: string, start_milli: i27, end_milli: i27),
    MenuSelected(action: string, item_id: string),
    ListItemSelected(action: string, index: i27),
    WindowResized(width: i27, height: i27, scale_milli: i27),
    WindowCloseRequested,
    ThemeChanged(is_dark: bool),
    Tick(dt_ms: i27),
}

pub interface UiApp {
    func title(self) -> string
    func view(self, ctx: UiContext) -> Widget
    func on_event(var self, move ev: UiEvent, var ctx: UiContext) -> unit

    // 带默认实现的生命周期与外观钩子
    func theme_mode(self) -> ThemeMode { return ThemeMode.System }
    func chrome_style(self) -> ChromeConfig { return ChromeConfig.default() }
    func on_close_requested(var self, var ctx: UiContext) -> bool { return true }
}

pub struct AppConfig {
    pub val width: i27
    pub val height: i27
    pub val min_width: i27
    pub val min_height: i27
    pub val resizable: bool
    pub val transparent: bool
    pub val backdrop: BackdropMode
}

pub func run(var app: var UiApp, cfg: AppConfig) -> Result<i27, Error>
```

> 同时导出 `pub struct UiRuntime`（`new` / `step_events` / `render` / `close`），方便游戏或自定义主循环应用按需嵌入 `btvm_ui` 组件层。

#### 最小完整示例（Tril）

```tril
use btvm_ui.{AppConfig, Button, Column, Text, UiApp, UiContext, UiEvent, Widget, run}

struct CounterApp {
    var count: i27
}

extend CounterApp: UiApp {
    func title(self) -> string { return "M3 Expressive Counter" }

    func view(self, ctx: UiContext) -> Widget {
        return (Column.new()
            .pad(24)
            .gap(16)
            .child(Text.headline_md("Clicks: ${self.count}"))
            .child(Button.primary("Increment").on_click("inc")))
    }

    func on_event(var self, move ev: UiEvent, var ctx: UiContext) -> unit {
        match move ev {
            UiEvent.Click(act) -> {
                if act == "inc" { self.count += 1 }
            }
            _ -> {}
        }
    }
}

func main() -> Result<i27, Error> {
    var app = CounterApp { count: 0 }
    var ui_app = app as var UiApp
    return run(ui_app, AppConfig.default(640, 400))
}
```

---

## 4. 自定义窗体框架（Custom Window Chrome）设计

由于所有 Guest 窗口均禁用 OS 原生边框，`btvm_ui` 的 `UiRuntime` 默认以 `WindowFrame` 作为根容器包裹应用 `view()`：

```text
┌──────────────────────────────────────────────────────────────────────┐
│ ╭─ 16px 圆角外框 + 1px Specular Rim 边框 (最大化/全屏自动切换 0px) ─╮ │
│ │ [App Icon]  Title / Custom Center Slot   [User Actions] [─][□][×] │ │ ◀ TitleBar (44px / 36px 紧凑)
│ ├───────────────────────────────────────────────────────────────────┤ │
│ │                                                                   │ │
│ │                      App Content Area (Layer 1)                   │ │
│ │                   + Floating Overlays (Layer 2)                   │ │
│ │                                                                   │ │
│ ╰───────────────────────────────────────────────────────────────────╯ │
└──────────────────────────────────────────────────────────────────────┘
  ▲ 四周 6px 边缘热区 + 四角 12px 角落热区 (Hover 切换 8 向光标，按下触发 GUI_CTL_DRAG_RESIZE)
```

1. **标题栏（`TitleBar`）**：
   - 默认高度 `44px`（紧凑模式 `36px`），采用 `Acrylic` 半透明毛玻璃表面 + 底部分割线（`outline-variant` `45%` 透明度）。
   - 三槽位布局：`leading`（默认应用图标 + 标题，或用户自定义组件）、`center`（可选居中标题/搜索栏/分段切换器）、`trailing`（用户自定义工具栏按钮 + 系统三键：`Minimize`、`Maximize/Restore`、`Close`）。
   - 三枚窗口控制按钮均为 `9999px` 全圆角图标按钮（`32×32px`）；关闭按钮 Hover 时切换为 `error-container` / `error` 语义高亮。
   - **原生交互**：标题栏非交互空白区左键按下调用 `GUI_CTL_DRAG_WINDOW`（保留 Windows 贴边分屏）；双击标题栏切换 `GUI_CTL_SET_MAXIMIZED`。
2. **边缘缩放热区（Resize Hit-Zones）**：
   - 仅当 `resizable == true` 且非最大化/全屏时激活。
   - 四边 `6px`、四角 `12×12px` 优先参与 Hit-Test：指针移入自动调用 `GUI_CTL_SET_CURSOR` 切换为 `ResizeN..ResizeSW`，左键按下立即调用 `GUI_CTL_DRAG_RESIZE(dir)`。
3. **圆角裁切与失焦视觉反馈**：
   - 常规窗口态外层压入 `PushRoundedClip(0, 0, w, h, 16)` 并绘制 `1px` 内发光镜面边框；最大化或全屏态自动将外框圆角归零。
   - 窗口失焦（`focused == false`）时，标题栏文本与控制按钮透明度柔化至 `0.72` 并降低阴影强度，呈现清晰的 OS 级焦点反馈。
4. **可信弹窗协同**：当宿主内嵌 `TrustedDialog` 激活时，宿主全盘拦截所有输入并覆盖渲染，应用 Chrome 不会收到误点击也不会遮挡系统弹窗。

---

## 5. Material Design 3 Expressive 落地映射（Token、动效、图标与 17 类组件）

全面遵循 **Material Design 3 Expressive** 视觉语言（清晰动态色调表面层级 `#FEF7FF` / `#141218`、形变微交互、高对比表达性滑块/开关/进度条与圆角卡片）：

### 5.1 颜色系统（Material Design 3 Expressive Light & Dark 双色语义色板）

`ThemePalette` 内置 `light()` 与 `dark()` 两套完整语义角色（`Color` RGBA），并响应 `ThemeMode.System`（由 `WindowStateChanged` 的 `prefers_dark` 位自动切换）：

| 语义角色 | Light Mode Hex | Dark Mode Hex | 典型用途 |
|---|---|---|---|
| `accent` | `#6750A4` | `#D0BCFF` | 强调色、焦点环、品牌徽标点缀 |
| `primary` / `on-primary` | `#6750A4` / `#FFFFFF` | `#D0BCFF` / `#381E72` | 主按钮、激活开关、进度主条、焦点环 |
| `primary-container` / `on-primary-container` | `#EADDFF` / `#21005D` | `#4F378B` / `#EADDFF` | 主容器、高亮胶囊、图标徽标底色 |
| `secondary` / `on-secondary` | `#625B71` / `#FFFFFF` | `#CCC2DC` / `#332D41` | 次级按钮、辅助图标 |
| `secondary-container` / `on-secondary-container` | `#E8DEF8` / `#1D192B` | `#4A4458` / `#E8DEF8` | 次级胶囊容器、未激活进度轨道、选中态卡片 |
| `tertiary` / `on-tertiary` | `#7D5260` / `#FFFFFF` | `#EFB8C8` / `#492532` | 第三强调色、状态徽章 |
| `tertiary-container` / `on-tertiary-container` | `#FFD8E4` / `#31111D` | `#633B48` / `#FFD8E4` | 成功/健康状态徽章容器 |
| `error` / `on-error` | `#B3261E` / `#FFFFFF` | `#F2B8B5` / `#601410` | 破坏性按钮、错误边框、关闭悬浮 |
| `error-container` / `on-error-container` | `#F9DEDC` / `#410E0B` | `#8C1D18` / `#F9DEDC` | 错误提示容器 |
| `background` / `on-background` | `#FEF7FF` / `#1D1B20` | `#141218` / `#E6E0E9` | 应用不透明主画布底色 |
| `surface` / `surface-dim` / `surface-bright` | `#FEF7FF` / `#DED8E1` / `#FEF7FF` | `#141218` / `#141218` / `#3B383E` | 基础表面层级 |
| `surface-container-lowest` | `#FFFFFF` | `#0F0D13` | 抬升卡片（Elevated Card）、输入框底色 |
| `surface-container-low` | `#F7F2FA` | `#1D1B20` | 侧边栏/次级卡片 |
| `surface-container` | `#F3EDF7` | `#211F26` | 顶部标题栏、填充卡片（Filled Card） |
| `surface-container-high` | `#ECE6F0` | `#2B2930` | 搜索胶囊、悬浮弹出层、菜单 |
| `surface-container-highest` | `#E6E0E9` | `#36343B` | 关闭态开关轨道、最高交互层 |
| `on-surface` / `on-surface-variant` | `#1D1B20` / `#49454F` | `#E6E0E9` / `#CAC4D0` | 主/次正文文字与图标 |
| `surface-variant` | `#E7E0EC` | `#49454F` | 禁用底色 |
| `outline` / `outline-variant` | `#79747E` / `#CAC4D0` | `#938F99` / `#49454F` | 描边、分割线、卡片边框 |
| `inverse-surface` / `inverse-on-surface` / `inverse-primary` | `#322F35` / `#F5EFF7` / `#D0BCFF` | `#E6E0E9` / `#322F35` / `#6750A4` | Tooltip、Toast Snackbar 反色表面 |

### 5.2 排版系统（14 档精确 Token 与断点切换）

| Token | 字体族 | 字号 | 字重 | 行高 | 字距 | `style` 编码（`family/weight/ls`） |
|---|---|---:|---:|---:|---:|---|
| `display-lg` | Sora | `40px` | `700` | `48px` | `-0.50px` | `family=1, weight=3, ls=138` |
| `display-lg-mobile` | Sora | `30px` | `700` | `36px` | `-0.35px` | `family=1, weight=3, ls=135` |
| `headline-lg` | Sora | `32px` | `600` | `40px` | `-0.25px` | `family=1, weight=2, ls=133` |
| `headline-lg-mobile` | Sora | `24px` | `600` | `32px` | `-0.20px` | `family=1, weight=2, ls=132` |
| `headline-md` | Sora | `24px` | `600` | `32px` | `-0.15px` | `family=1, weight=2, ls=131` |
| `title-lg` | Sora | `20px` | `600` | `26px` | `0px` | `family=1, weight=2, ls=0` |
| `title-md` | Spline Sans | `16px` | `600` | `22px` | `0px` | `family=0, weight=2, ls=0` |
| `body-lg` | Spline Sans | `16px` | `400` | `24px` | `0px` | `family=0, weight=0, ls=0` |
| `body-md` | Spline Sans | `14px` | `400` | `20px` | `0px` | `family=0, weight=0, ls=0` |
| `label-lg` | Spline Sans | `14px` | `600` | `20px` | `+0.10px` | `family=0, weight=2, ls=2` |
| `label-md` | Spline Sans | `12px` | `500` | `16px` | `+0.20px` | `family=0, weight=1, ls=4` |
| `label-sm` | Spline Sans | `11px` | `500` | `16px` | `+0.25px` | `family=0, weight=1, ls=5` |
| `mono-md` | JetBrains Mono | `13px` | `500` | `18px` | `0px` | `family=2, weight=1, flags=8 (tabular)` |
| `mono-sm` | JetBrains Mono | `11px` | `500` | `16px` | `0px` | `family=2, weight=1, flags=8 (tabular)` |

- **响应式断点**：当窗口逻辑宽度 `< 768px`（Mobile 视口）时，`display-lg` 与 `headline-lg` 自动映射至 `-mobile` 档位，页面边距切换为 `16px`、卡片间距 `12px`、所有交互控件最小触控热区提升至 `44×44px`；`>= 1024px`（Desktop）启用 12 列流式网格（`max-width: 1280px`、`page-margin: 24px`、`gutter: 16–24px`）。

### 5.3 间距、圆角与高度层级（Elevation）

- **间距**：`gutter-xs=4px`、`gutter-sm=8px`、`gutter-md=16px`、`gutter-lg=24px`、`gutter-xl=32px`、`section=48px`、`page-margin=24px`。
- **圆角（M3 Expressive 形变曲线）**：`sm=8px`、`DEFAULT=12px`、`md=16px`、`lg=24px`、`xl=28px`、`full=9999px`（常态交互按钮为 `9999px` 胶囊形，按压态平滑形变为 `12px` 圆角矩形；卡片为 `24px`；弹窗为 `28px`）。
- **表面层级与阴影**：默认采用 M3 Expressive 不透明动态色调表面（`BackdropMode.None` + `surface-container-lowest` / `surface-container` 分层）配合低饱和柔和阴影（`Elevation.Low`: `blur=10, spread=-2, offset_y=2`；`Elevation.Medium`: `blur=16, spread=-3, offset_y=4`；`Elevation.High`: `blur=24, spread=-4, offset_y=8`）；应用仍可按需显式指定 `AcrylicPreset` 启用半透明模糊浮层。

### 5.4 动效引擎（Motion Tokens）

`MotionEngine` 在纯 Tril 内实现分段三次贝塞尔牛顿迭代求解，并遵循 `reduced_motion`（系统开启减弱动效时所有时长坍缩为 `0ms`）：

| Token | 时长 | 贝塞尔曲线 | 典型交互 |
|---|---:|---|---|
| `state-change` | `140ms` | `(0.2, 0.0, 0.0, 1.0)` | 按钮/开关 Hover（`1.02×` 微抬升）与 Press（`0.96×` 按压缩放） |
| `pill-morph` | `220ms` | `(0.34, 1.56, 0.64, 1.0)` | `Toggle` 滑块、`Radio` 选中点、分段胶囊弹簧过冲滑动 |
| `surface-enter` | `260ms` | `(0.16, 1.0, 0.3, 1.0)` | `Menu`、`Popover`、`Toast`、`Card` 入场减速展开 |
| `surface-exit` | `160ms` | `(0.3, 0.0, 1.0, 1.0)` | 浮层退出收起 |

### 5.5 内置圆角矢量图标体系（`Icon`）

基于 `Line`、`Arc`（`cap_round = 1`）与 `FillRect` 构建零外部资源依赖的纯 Tril 圆角图标集（默认 `16px`/`20px`/`24px` 三档及自定义尺寸，颜色默认继承父容器 `on-surface` 或显式指定 `primary`/`tertiary`/`error`）：
- **窗体控制**：`Minimize`、`Maximize`、`Restore`、`Close`
- **导航与操作**：`Search`、`Menu`、`ChevronDown`、`ChevronRight`、`ArrowLeft`、`ArrowRight`、`Plus`、`Minus`、`Edit`、`Trash`、`Copy`、`Settings`、`Refresh`
- **状态与语义**：`Check`、`Info`、`Warning`、`ErrorCircle`、`SuccessCircle`、`Eye`、`EyeOff`、`MoreVertical`

### 5.6 17 类官方组件详细规格

全部按 **Material Design 3 Expressive** 规格实现 17 类组件及全部变体：

| # | 组件 | 规范变体与构造器 | 保留态 | 触发事件 / 交互特性 |
|---:|---|---|---|---|
| 1 | **Layout** | `Row`, `Column`, `Wrap`, `InlineGroup`, `Grid(cols)`, `GridSpan`, `Split`, `Center`, `Overlay`, `Aspect(ratio)` | 无（纯布局容器） | 两趟 `BoxConstraints` 布局；支持 `gap`、`flex` 权重分配、自动换行与层叠覆盖。 |
| 2 | **Button** | `primary`, `secondary`, `destructive`, `icon`, `icon_acrylic`, `with_icon`, `tertiary_icon` + `.disabled()` | Hover/Press `MotionTrack` | 常态 `9999px` 全圆角胶囊，按压态形变为 `12px`；触发 `UiEvent.Click`。 |
| 3 | **Card** | `elevated`, `action`, `interactive` | Hover 阴影/边框插值 | `24px` 圆角（`surface-container-lowest` / `surface-container`）+ 柔和阴影；`interactive` 可点击触发 `Click`。 |
| 4 | **Checkbox** | `standard`, `checked`, `indeterminate`, `disabled`, `group` | 选中态过渡动画 | 圆角方框 + 平滑对勾/横杠 `Line` 绘制；支持 Space 键切换；触发 `CheckboxChanged`。 |
| 5 | **Icon** | `small(14)`, `decorative(16)`, `meaningful(20)`, `large(24)` + 语义色/继承色 | 无 | 基于圆角矢量原语绘制；不抢占焦点。 |
| 6 | **InputField** | `text`, `text_error`, `text_disabled`, `with_icon`, `search` | `TextEditState`（光标/选区/滚动/闪烁） | `9999px`（搜索/单行胶囊）或 `16px`；支持 `Ctrl+C/V/X/A` 剪贴板、IME 光标上报、错误红框；触发 `TextChanged` / `TextSubmitted`。 |
| 7 | **List** | `single`, `two_line`, `leading_icon`, `trailing_action`, `interactive` | 悬停/选中高亮动画 | 行高对齐 `4px/8px` 节奏，支持键盘上下键导航与 `ListItemSelected`。 |
| 8 | **Loading** | `circular`, `pill` | `started_at` 相位 | `circular` 使用 `Arc` 动态扫角旋转；`pill` 采用亚克力胶囊脉冲动画；请求 `16ms` 帧唤醒。 |
| 9 | **Menu** | `default`（锚定浮层菜单） | 开关态 + `surface-enter/exit` | 渲染在 Layer 2 Overlay Portal；支持点击外部自动关闭、键盘上下导航与 `MenuSelected`。 |
| 10 | **Popover** | `default`（任意 `Widget` 气泡浮层） | 开关态 + 锚点定位 | 渲染在 Layer 2；自动视口边界翻转避免溢出屏幕。 |
| 11 | **Progressbar** | `default`, `indeterminate`, `segmented`, `meter` | 进度平滑插值 / 不定态相位 | M3 Expressive `8px` 胶囊分段轨 + `4px` 间隙 + 末端停靠点 + 百分比数值标签。 |
| 12 | **Radio** | `standard`, `horizontal`, `card_group` | `pill-morph` 选中点动画 | `9999px` 圆形外环与内部弹性圆点；方向键组内切换；触发 `RadioSelected`。 |
| 13 | **Scrollbar** | `in_container`, `outer_viewport` | `ScrollState`（偏移/惯性/拖拽中/悬停加粗） | `9999px` 细长胶囊滑块；支持滚轮平滑滚动、滑块直接拖拽与轨道点击跳转。 |
| 14 | **Slider** | `continuous`, `disabled`, `discrete`, `range` | 拖拽态 + 拇指缩放动画 | M3 Expressive `16px` 粗轨 + `4px` 间隙 + `4×32px` 竖向胶囊手柄 + 端点指示点；触发 `SliderChanged` / `RangeChanged`。 |
| 15 | **Toast** | `success`（及 `info` / `warning` / `error` 语义扩展） | `OverlayState` Toast 队列 + 自动消失计时 | M3 `inverse-surface` 悬浮 Snackbar 胶囊，带 `surface-enter/exit` 动效与自动倒计时关闭。 |
| 16 | **Toggle** | `standard`, `disabled`, `with_label`, `with_description` | `pill-morph (220ms)` 拇指位置插值 | M3 `52×32px` 开关轨道：关闭 `16px` 描边拇指，开启 `24px` 拇指内嵌对勾图标；触发 `Toggle`。 |
| 17 | **Tooltip** | `standard`, `dismissible` | Hover 延迟计时（`450ms`）+ `surface-enter` | `inverse-surface` 反色高对比胶囊，支持可关闭按钮变体。 |

---

## 6. 工程组织、`.dyna` 分发与 `trit` 工具链集成

### 6.1 `libs/btvm_ui` 仓库目录与模块拆分

严格遵守单生产文件不超过 `700–800` 行及无上帝文件原则，在仓库根目录新增 `libs/btvm_ui/`：

```text
libs/btvm_ui/
  trit.toml                 # name = "btvm_ui", version = "0.1.0", kind = "dyna"
  src/
    lib.tril                # 包根与统一 pub use 重导出
    sys_gui.tril            # SYS_GUI_* / GUI_CTL_* 原始封装与 style 打包器
    tokens.tril             # Color / Typography / Spacing / Radius / Elevation tokens
    theme.tril              # ThemeMode / ThemePalette (M3 Expressive Light & Dark)
    motion.tril             # 三次贝塞尔求解与 MotionTrack
    icon.tril               # 24+ 内置圆角矢量图标绘制
    widget.tril             # Widget 结构与全部链式 Modifier
    arena.tril              # ElementArena 与 RetainedStateStore
    reconcile.tril          # Keyed / Indexed 差分协调器
    layout.tril             # 2-Pass BoxConstraints (Measure & Arrange)
    events.tril             # Hit-Test、Capture/Bubble 路由与 UiEvent
    render.tril             # Layer 0..3 绘制指令生成与 DrawCmd 打包
    chrome.tril             # Custom Window Chrome (TitleBar + 8向边缘热区)
    runtime.tril            # UiApp / AppConfig / UiRuntime / run() 主循环
    widgets/
      basic.tril            # Layout, Text, Icon, Button, Card, Progressbar, Loading
      inputs.tril           # InputField, Checkbox, Radio, Toggle, Slider, Scrollbar
      overlays.tril         # Menu, Popover, Tooltip, Toast
  tests/
    layout_test.tril        # 2-Pass 约束布局与断点单元测试
    reconcile_test.tril     # Keyed diff 与保留态复用测试
    chrome_test.tril        # 热区命中与状态机测试
```

### 6.2 `trit` 自动预置、Store 同步与 GUI 模板改造

1. **官方包识别与自动同步**：
   - `trit` 内置官方动态库注册表（`btvm_ui`）。在开发期由仓库 `libs/btvm_ui` 自动构建产出 `.dyna`，发行期由随工具链附带的预构建产物提供；
   - 执行 `trit new --template gui`、`trit build`/`run`/`test`（当依赖闭包包含 `btvm_ui` 时）或 `trit store sync-official` 时，`trit` 自动验证 SHA-256 并通过既有 `store::ingest_dyna` 写入 `TRIT_STORE`（`<hash16>-btvm_ui-0.1.0/btvm_ui.dyna`），随后正常参与 `trit.lock` 锁定与 `<target>/tril/dyna` 隔离视图链接。
2. **`trit new --template gui` 模板升级**：
   - `trit.toml` 自动包含 `btvm_ui = "^0.1.0"` 与 `[permissions] gui = ["window"]`；
   - `src/main.tril` 直接基于 `btvm_ui.{UiApp, AppConfig, run, ...}` 编写声明式计数器应用（彻底淘汰手写 `SYS_GUI_*` 循环与绘制命令拼接样板）；
   - `tests/` 生成无头自测用例，验证应用状态与 `btvm_ui` 导出接口在 `trit test` 下零窗口确定性通过。

---

## 7. 测试验收策略与分阶段实施路线

### 7.1 分阶段实施路线

1. **Phase 1：宿主协议与内嵌可信弹窗**
   - 扩展 `btvm` 核心 `src/gui.rs`、`src/host.rs`、`src/vm/syscall_gui.rs`（`MemoryDisplay` 同步支持全部新子命令、新事件与新绘制命令，保持 0 外部依赖、0 `unsafe`）；
   - 升级 `crates/btvm-gui`：`with_decorations(false)`、透明/DWM 亚克力协商、`app.rs` 拖拽/缩放/状态事件、`renderer/pipeline.rs` 新增阴影/Kawase 亚克力模糊/渐变/圆角裁切/圆弧管线、`font.rs` 多字体字重与字距、`trusted_dialog.rs` 迁移为宿主内嵌可信覆盖层。
2. **Phase 2：`btvm_ui.dyna` 声明式内核与自定义窗体**
   - 实现 `libs/btvm_ui` 核心模块（`sys_gui`、`tokens`、`theme`、`widget`、`arena`、`reconcile`、`layout`、`events`、`render`、`chrome`、`runtime`），通过 `talc build --kind dyna` 与无头确定性测试。
3. **Phase 3：17 类官方组件、动效引擎与圆角图标**
   - 实现 `motion.tril`、`icon.tril` 及 `widgets/*.tril` 全部 17 类组件与变体，完善键盘导航、IME 光标定位、剪贴板与无障碍减弱动效支持。
4. **Phase 4：`trit` 工具链集成、展厅应用与全量验收**
   - 落地 `trit` 官方包自动预置与 `gui` 模板升级；构建 `examples/projects/btvm_ui_gallery` 展厅应用；完成全 workspace 格式化、Clippy（`-F unsafe_code -D warnings`）、`--no-default-features`、`cargo test` 与 `--release` 验收。
