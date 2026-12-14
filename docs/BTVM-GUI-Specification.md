# BTVM / Tril 图形用户界面与可信提权规范（P2-G / P3-G）

**状态**：协议扩展冻结（阶段一/二基础已完成；随 `btvm_ui.dyna` 扩展无边框自定义窗体、内嵌可信弹窗与亚克力/多字体渲染原语）  
**前置与关联规范**：[docs/BTVM-Specification.md](BTVM-Specification.md) · [docs/BTVM-Network-and-Permissions-Specification.md](BTVM-Network-and-Permissions-Specification.md) · [docs/Tril-Specification.md](Tril-Specification.md) · [docs/BTVM-UI-Specification.md](BTVM-UI-Specification.md) · [docs/btvm_design_system.md](btvm_design_system.md)

---

## 1. 架构定位与依赖隔离红线

本规范定义 BTVM 运行时对 Tril 桌面应用与游戏的原生图形窗口支持，并严格遵守既有安全与依赖红线：

1. **宿主只做薄合成器，窗体框架与控件全部留在 Tril（`btvm_ui.dyna`）**：
   - 宿主不暴露 `CreateButton`/`CreateDialog` 等 OS 控件系统调用，且**强制禁用所有 Guest 窗口的 OS 原生装饰边框（`with_decorations(false)`）**；
   - 自定义标题栏、窗口控制按钮、边缘缩放热区、布局、控件状态与交互逻辑全部由官方动态共享库 **`btvm_ui.dyna`** 在 Tril 内执行，Guest 仅向宿主提交 **2D 命令缓冲（Display List）**、**像素纹理（Texture Upload）** 与原生窗口拖拽/缩放控制指令。
2. **核心零依赖与零 `unsafe` 红线不变**：
   - `btvm` 核心库（`--no-default-features`）仅在 `src/host.rs` 定义纯数据结构化的 GUI `Host` 能力接口，在 `src/vm/syscall.rs` 分发 `nr = 45..=52`，并在 `MemoryHost` 中提供 **无头虚拟显示器 `MemoryDisplay`**（记录帧命令、驱动文本度量与注入确定性输入事件），继续保持 **0 外部依赖、0 `unsafe`**。
   - 真实窗口与硬件加速合成放在独立可选 crate **`crates/btvm-gui`**（对应 Cargo feature `gui`），使用 `winit` 托管跨平台窗口/IME/剪贴板，并**直接复用 `crates/btvm-gpu` 已引入的 `wgpu 31`** 进行 2D 命令合成上屏，不引入第二套 GPU 栈；文本排版与光栅化由宿主字体引擎负责。
3. **主线程事件循环桥接**：
   - 操作系统要求窗口事件循环运行在进程主线程；而 `Vm::run()` 为独立阻塞调度循环。
   - 未声明 `gui` 权限的纯 CLI 程序不启动窗口事件循环，保持零开销。
   - 检测到 `.tef` 清单包含 `gui` 权限时，`btvm run` 在**主线程运行 `winit + wgpu` 事件循环**，在**工作线程运行 `Vm::run()`**，两者通过有界通道同步帧提交与输入事件。

---

## 2. 权限声明与可信提权 UI 防伪造红线（Trusted UI Anti-Spoofing）

### 2.1 `trit.toml` 与 TEF 清单声明

```toml
[permissions]
# 仅允许精确客观规则，严禁包含任何 reason / description 字段
gui = ["window", "clipboard:read", "clipboard:write", "fullscreen"]
```

规范化权限键：
- `gui:window`：打开与控制原生图形窗口、接收输入事件与提交渲染帧；
- `gui:clipboard:read`：读取系统剪贴板文本；
- `gui:clipboard:write`：写入系统剪贴板文本；
- `gui:fullscreen`：进入/切换全屏或无边框覆盖模式。

### 2.2 防伪造与防劫持安全铁律（强制）

Guest 程序拥有完整的自绘 2D 能力，因此**必须绝对防止恶意 Tril 程序在自绘画面中伪造 BTVM 系统提权弹窗、诱导点击或遮挡真实系统提示**：

1. **零 Guest 可调用提权接口**：
   - BTVM **绝不向 Guest 提供**任何触发、绘制、自定义样式、传入说明文案或静默确认权限弹窗的 `SYSCALL` 或标准库 API。
   - 权限询问**仅能由 BTVM 宿主在拦截到受控系统调用时内部被动触发**，且必须首先通过 `.tef` 内置且纳入 SHA-256 签名的 `PermissionManifest` 边界校验。
2. **宿主内嵌可信覆盖层（Host-Composited In-Window Trusted Overlay）**：
   - 图形态下的提权弹窗不再另起独立 OS 模态窗体，而是作为 **BTVM 原生宿主内嵌覆盖层** 附加在目标应用窗体内部：由宿主 `Wgpu2dRenderer` 在目标窗口 SwapChain Frame 的**独立末端渲染通道（Post-Guest Host Overlay Pass）**中直接合成全窗磨砂 Scrim 与居中的可信模态卡片；
   - **严禁经过 Guest 命令缓冲或 `btvm_ui.dyna`**，确保 Guest 无法截屏、覆盖、篡改或模拟其任何像素。
   - **无窗体或过小窗体兜底**：若触发提权时尚无 Guest 窗口（如首次 `SYS_GUI_OPEN_WINDOW` 触发 `gui:window` 裁决，或开窗前触发 `fs`/`net` 权限），宿主以目标尺寸（钳制至最小 `540×340`）创建无原生边框的待授权宿主窗体并挂载该内嵌弹窗（用户允许 `OPEN_WINDOW` 后直接解锁交付同一句柄；拒绝则关闭窗体）；若目标窗体已最小化或逻辑尺寸小于 `520×320`，宿主自动还原/临时扩展至最小可读尺寸承载弹窗，裁决后恢复原状。
3. **弹窗期间的输入全拦截与反点击劫持（Anti-Clickjacking）**：
   - 宿主内嵌可信对话框弹出期间，在 `winit` 事件分发前直接拦截消费全部键鼠、滚轮与文本输入，**立即冻结/丢弃发往所有 Guest 窗口（含应用自定义标题栏拖拽与关闭按钮）的全部输入事件**；
   - 若目标 Guest 窗口当前处于全屏或置顶状态，宿主**强制退出全屏并取消置顶**后再显示内嵌可信覆盖层，保证系统弹窗永远不可被遮挡；
   - 可信对话框默认焦点固定在 **「不允许（Deny）」**；允许类按钮（「一直允许」「使用时允许」「本次允许」）在弹窗展示后经过短延迟（`400ms`）才解除点击防误触锁。
4. **严格去理由化与可信身份展示**：
   - 弹窗仅允许展示**由 `.tef` 校验过的包元数据**（`pkg_name`、`version`、`sha256` 短哈希）以及**宿主映射后的客观权限标识**（如 `gui:clipboard:read`、`net:connect 127.0.0.1:8080`）；
   - **严禁展示 Guest 通过 `SYS_GUI_OPEN_WINDOW` 或 `SYS_GUI_WINDOW_CTL` 设置的窗口标题**，严禁展示任何开发者可控文本，杜绝视觉社工诱导。
5. **焦点绑定 `WhileInUse`（「使用时允许」）**：
   - 在图形模式下，Guest 窗口处于获焦/用户交互活跃态时，`Host::is_session_in_use()` 返回 `true`；当窗口最小化、失焦退入后台或被遮挡非活跃时，返回 `false`，后台静默尝试需 `WhileInUse` 授权的系统调用直接返回 `EACCES`（不弹框）。

---

## 3. 原生图形系统调用规范（9 进制分组 `45..=52`）

沿用 P2 `SYSCALL [D_resp], [A_req]` 规范与 P2-C `WaitingIo` 协作调度机制（所有写入 Guest 内存的输出区均须先检查 `W` 权限并禁止与 `D_resp (81T)` 重叠，分别报 `EFAULT` / `EINVAL`）：

### 3.1 系统调用总表

| `nr` | 名称 | 参数 `[a0, a1, a2, a3]` | 返回 `[r0, r1]` 与语义 |
|---:|---|---|---|
| `45` | `SYS_GUI_OPEN_WINDOW` | `[desc_addr, 0, 0, 0]` | 读取 `desc_addr` 处的 **6×27T (162T) 描述符块** `[title_ptr, title_len, width, height, flags, reserved]`。`title_len` 须在 `0..=1024`，`width`/`height` 在 `1..=4096`，`reserved == 0`；宿主强制禁用 OS 原生装饰边框；`flags` 采用三进制 `3^k` 位（`1`=RESIZABLE、`3`=VSYNC、`9`=FULLSCREEN、`27`=BORDERLESS[向后兼容恒生效]、`81`=TRANSPARENT、`243`=BACKDROP_ACRYLIC）。触发 **`gui:window`** 裁决（含 `FULLSCREEN` 时额外触发 **`gui:fullscreen`**）。成功返回 `r0 = win_id (>= 1), r1 = 0`。 |
| `46` | `SYS_GUI_CLOSE_WINDOW` | `[win_id, 0, 0, 0]` | 关闭并释放指定窗口及其纹理资源；无效 `win_id` 返回 `EBADF`。返回 `0, 0`。 |
| `47` | `SYS_GUI_POLL_EVENTS` | `[win_id, events_buf, max_events, timeout_ms]` | 批量拉取窗口事件，每条事件占 **8×27T (216T)**。`max_events < 0` 或 `timeout_ms < -1` 报 `EINVAL`。`timeout_ms == 0` 且当前无事件时立即返回 `r0 = 0, r1 = 0`；`timeout_ms == -1`（无限）或 `> 0`（毫秒超时）且当前无事件时**直接通过 `WaitingIo` 协作让出**（不写 `D_resp`、不推进 `PC`），超时返回 `ETIMEDOUT`。成功写入后返回 `r0 = count, r1 = remaining`。 |
| `48` | `SYS_GUI_SUBMIT` | `[win_id, cmd_buf, cmd_count, flags]` | 提交 `cmd_count` 条定长 **10×27T (270T)** 2D 绘制命令并合成上屏（`cmd_count` 上限 `65536`）。先完整校验所有命令合法性与字符串指针后再提交渲染。返回 `r0 = frame_seq, r1 = 0`。 |
| `49` | `SYS_GUI_TEXTURE_UPLOAD` | `[win_id, desc_addr, 0, 0]` | 读取 `desc_addr` 处的 **6×27T (162T) 描述符块** `[tex_id, width, height, pixel_ptr, pixel_len, format]`。`tex_id == 0` 新建纹理，`< 0` 无效，`> 0` 更新已有纹理。`width`/`height` 在 `1..=4096`。`format = 0` 为 `width*height*4` 个 9T RGBA8 Tryte；`format = 1` 为 `width*height` 个 27T 打包 `0xRRGGBBAA` 字（`0..=0xFFFF_FFFF`）。返回 `r0 = tex_id, r1 = 0`。 |
| `50` | `SYS_GUI_TEXTURE_FREE` | `[win_id, tex_id, 0, 0]` | 释放窗口下的纹理句柄 `tex_id`；无效句柄返回 `EBADF`。返回 `0, 0`。 |
| `51` | `SYS_GUI_MEASURE_TEXT` | `[win_id, text_ptr, text_len, size_and_style]` | 查询 UTF-8 文本（`text_len` 上限 `65536`）在逻辑像素下的测量包围盒。`size_px = a3 % 65536`（须在 `1..=512`），`style = a3 / 65536`（`>= 0`）。返回 `r0 = width_px, r1 = height_px`。 |
| `52` | `SYS_GUI_WINDOW_CTL` | `[win_id, cmd, arg0, arg1]` | 窗口控制与剪贴板子命令（详见 §3.4）。 |

### 3.2 事件结构布局（`8 × 27T = 216T`）

每条事件固定 `[kind, p0, p1, p2, p3, p4, p5, timestamp_ms]`：
- `1` `CloseRequested`：`p0..=p5 = 0`
- `2` `Resized`：`p0 = width, p1 = height, p2 = scale_milli`（DPI 缩放千分比，如 `1000` = `1.0x`）
- `3` `FocusChanged`：`p0 = focused`（`1` 获焦，`0` 失焦）
- `4` `PointerMove`：`p0 = x, p1 = y`
- `5` `PointerButton`：`p0 = button`（`0`=Left, `1`=Right, `2`=Middle, 其他=`3..`）、`p1 = pressed (1|0)`、`p2 = x, p3 = y, p4 = mods`
- `6` `Scroll`：`p0 = dx_milli, p1 = dy_milli, p2 = x, p3 = y`
- `7` `Key`：`p0 = key_code, p1 = pressed (1|0), p2 = repeat (1|0), p3 = mods`
- `8` `TextInput`：`p0 = unicode_scalar, p1 = mods`
- `9` `CursorLeft`：`p0..=p5 = 0`（指针离开窗口表面）
- `10` `WindowStateChanged`：`p0 = state_bits`（`3^k` 编码：`1=maximized`、`3=minimized`、`9=fullscreen`、`27=focused`、`81=prefers_dark`、`243=reduced_motion`）
- `11` `ImeStatus`：`p0 = active (1|0)`

### 3.3 2D 绘制命令布局（`10 × 27T = 270T`）

每条命令固定 `[op, a0, a1, a2, a3, a4, a5, a6, a7, a8]`，颜色统一为无符号 `0xRRGGBBAA`（`0..=0xFFFF_FFFF`，可无损装入 27T 范围 `[-3_812_798_742_493, +3_812_798_742_493]`）：
- `0` `Clear(rgba, ...)`：`a0 = rgba`
- `1` `FillRect(x, y, w, h, rgba, radius)`：`a0..=a5`
- `2` `StrokeRect(x, y, w, h, rgba, thickness, radius)`：`a0..=a6`
- `3` `Line(x1, y1, x2, y2, rgba, thickness)`：`a0..=a5`
- `4` `PushClip(x, y, w, h)`：`a0..=a3`
- `5` `PopClip`：无参数
- `6` `DrawText(x, y, text_ptr, text_len, size_px, rgba, style)`：`a0..=a6`（`size_px` 在 `1..=512`；`style` 为 24 位无损打包：`family + weight * 8 + flags * 64 + letter_spacing_code * 1024`，`style == 0` 兼容默认字体，详见 [BTVM-UI-Specification.md §2.5](BTVM-UI-Specification.md#25-字体与-style-24-位无损打包编码)）
- `7` `BlitTexture(tex_id, dst_x, dst_y, dst_w, dst_h, src_x, src_y, src_w, src_h)`：`a0..=a8`（`src_w/src_h == 0` 表示整张纹理，`a8` 若超出 `0` 区间外不解释为 tint；默认完整源区域整图拉伸）
- `8` `BoxShadow(x, y, w, h, rgba, radius, blur_px, spread_px, offset_y)`：`a0..=a8`（WGSL SDF 柔和阴影）
- `9` `BackdropBlurRect(x, y, w, h, radius, blur_px, saturate_milli, tint_rgba, border_rgba)`：`a0..=a8`（亚克力毛玻璃模糊与镜面高光边）
- `10` `FillLinearGradient(x, y, w, h, rgba_start, rgba_end, angle_deg_milli, radius)`：`a0..=a7`
- `11` `PushRoundedClip(x, y, w, h, radius)`：`a0..=a4`（与 `PopClip (5)` 配对）
- `12` `Arc(cx, cy, radius, start_deg_milli, sweep_deg_milli, rgba, thickness, cap_round)`：`a0..=a7`

### 3.4 `SYS_GUI_WINDOW_CTL (52)` 子命令表

| `cmd` | 名称 | 参数 `[arg0, arg1]` | 返回 `[r0, r1]` 与权限 |
|---:|---|---|---|
| `0` | `GUI_CTL_GET_SIZE` | `[0, 0]` | `r0 = width, r1 = height` |
| `1` | `GUI_CTL_GET_SCALE_AND_FOCUS` | `[0, 0]` | `r0 = scale_milli, r1 = focused (1\|0)` |
| `2` | `GUI_CTL_SET_TITLE` | `[title_ptr, title_len]` | 更新窗口标题（`0..=1024` 字节 UTF-8），返回 `0, 0` |
| `3` | `GUI_CTL_SET_CURSOR` | `[cursor_kind, 0]` | `0`=Default、`1`=Pointer、`2`=Text、`3`=Crosshair、`4`=NotAllowed、`5`=Move、`6`=Grab、`7`=Grabbing、`8..=15`=Resize(N/S/E/W/NE/NW/SE/SW)、`16`=Wait，返回 `0, 0` |
| `4` | `GUI_CTL_SET_FULLSCREEN` | `[enable (1\|0), 0]` | `enable = 1` 触发 **`gui:fullscreen`** 裁决；返回 `0, 0` |
| `5` | `GUI_CTL_CLIPBOARD_GET` | `[out_buf, out_cap]` | 触发 **`gui:clipboard:read`** 裁决；按 9T Tryte 写入 UTF-8，返回 `r0 = written, r1 = total` |
| `6` | `GUI_CTL_CLIPBOARD_SET` | `[text_ptr, text_len]` | 触发 **`gui:clipboard:write`** 裁决（上限 `1 MiB`）；返回 `0, 0` |
| `7` | `GUI_CTL_DRAG_WINDOW` | `[0, 0]` | 触发 OS 原生窗口拖拽移动（保留贴边分屏），返回 `0, 0` |
| `8` | `GUI_CTL_DRAG_RESIZE` | `[dir, 0]` | 触发 OS 原生边缘缩放（`dir ∈ 0..=7`: `N, S, E, W, NE, NW, SE, SW`），返回 `0, 0` |
| `9` | `GUI_CTL_SET_MINIMIZED` | `[enable (1\|0), 0]` | 最小化或还原窗口，返回 `0, 0` |
| `10` | `GUI_CTL_SET_MAXIMIZED` | `[enable (1\|0), 0]` | 最大化或还原窗口，返回 `0, 0` |
| `11` | `GUI_CTL_GET_WINDOW_STATE` | `[0, 0]` | `r0 = state_bits`（`3^k`：`1=maximized, 3=minimized, 9=fullscreen, 27=focused, 81=prefers_dark, 243=reduced_motion`），`r1 = 0` |
| `12` | `GUI_CTL_SET_MIN_SIZE` | `[min_w, min_h]` | 设置逻辑像素最小尺寸（`0, 0` 清除；否则 `1..=4096`），返回 `0, 0` |
| `13` | `GUI_CTL_SET_MAX_SIZE` | `[max_w, max_h]` | 设置逻辑像素最大尺寸（`0, 0` 清除；否则 `1..=4096`），返回 `0, 0` |
| `14` | `GUI_CTL_SET_BACKDROP` | `[mode, corner_radius]` | 设置背景材质与圆角提示（`mode`: `0=None, 1=Acrylic, 2=Mica`；`corner_radius: 0..=64`），返回 `0, 0` |
| `15` | `GUI_CTL_SET_IME_CURSOR` | `[x, y]` | 上报逻辑像素 IME 光标位置，返回 `0, 0` |

---

## 4. 官方 UI 动态库（`btvm_ui.dyna`）

Tril 桌面应用的官方窗体框架、声明式组件树与设计系统实现不再放在内置零依赖 `std` 中，而是作为独立运行时动态共享库 **`btvm_ui.dyna`** 分发，所有 GUI 项目通过 `trit.toml` 显式依赖并在运行期由 BTVM 原生装载器动态链接。

详细架构、声明式 `Widget` / `ElementArena` / 2-Pass 布局 / 事件冒泡、自定义窗体 Chrome、Sakura Pink 亚克力设计系统与 17 类组件规范见 **[docs/BTVM-UI-Specification.md](BTVM-UI-Specification.md)**。
