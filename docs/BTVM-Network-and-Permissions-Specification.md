# BTVM / Tril 网络编程与按需提权安全规范（P2-C）

**状态**：正式规范（P2-C / P2-C2 / P3-C / P3-C2 已实现并验收）  
**所属阶段**：BTVM P2-C / P2-C2（网络与 TLS 系统调用及按需提权能力模型）+ P3-C / P3-C2（Tril `std.net` / `std.url` / `std.http` / `std.ws` 标准库）  
**前置规范**：[docs/BTVM-Specification.md](BTVM-Specification.md) · [docs/BTVM-Library-Specification.md](BTVM-Library-Specification.md) · [docs/Tril-Specification.md](Tril-Specification.md)

---

## 1. 设计目标与架构红线

本规范定义 BTVM 运行时的 **「开发期声明 + 启动零预授 + 运行期按需提权」** 权限模型，以及基于纯平衡三进制与存算一体架构的原生网络栈（`SYS_NET_*`、`std.net`、`std.http`）：

1. **最终使用者零参数无感直跑，同时严守最小权限**：
   - **默认零权限**：任何 `.tef` 程序启动时默认不持有网络与敏感文件权限，不会在程序启动前一次性预授予全部能力。
   - **开发者显式声明**：所有程序可能申请的能力必须在工程 `trit.toml` `[permissions]` 中显式声明，并在构建期静态签入 `.tef` 清单（纳入 SHA-256 `content_hash` 防篡改）。未在清单中声明的能力，运行时**直接拒绝（`EACCES`）**，不触发提权询问。
   - **运行期按需提权（Just-In-Time Elevation）**：终端用户运行程序无需记忆或输入 `--net`/`--dir` 等复杂 CLI 开关，直接 `btvm run app.tef` 即可；只有当执行流**真正首次触达某项需授权系统调用**时，才触发提权裁决并由宿主记录授权粒度（**一直允许 / 使用时允许 / 本次允许 / 不允许**）。
2. **严禁“用途理由”诱导文案（Objective Scope Only）**：
   - 权限声明与提权请求**严格禁止包含开发者自定义的“用来干嘛 / 用途说明”文本字段**。无论是终端确认提示还是 `Host` 提权回调接口，只能客观陈述两项事实：**程序身份**（包名、版本、SHA-256 短哈希）与**精确权限标识**（如 `net:connect 127.0.0.1:8080`），不得附加任何自然语言说服文案，杜绝社会工程学诱导授权。
3. **依赖与安全红线不变**：
   - 核心执行库（`btvm --no-default-features` 下的 `core`、`btf`、`memory`、`tcim`、`isa`、`vm`、`tef`、`Host`、`MemoryHost`）、`crates/tasm` 与 `crates/tril` 严格保持 **0 外部依赖、0 `unsafe`**。
   - `StdHost` 原生 TCP/UDP/DNS 基于 Rust 标准库 `std::net` 实现，并通过独立零 `unsafe` crate `crates/btvm-tls`（默认特性 `tls` 启用，封装 `rustls` + `webpki-roots` + `rustls-native-certs`）提供主机侧 TLS 1.2/1.3 加密与证书链验证；全非加速 crate 源码继续保持 **0 `unsafe`**，`--no-default-features` 核心引擎保持 **0 外部依赖**。
4. **多控制器无死锁与 Byte/Trit 原生双模**：
   - 基于控制器级 `WaitingIo` 状态与非阻塞底层 Socket 实现多控制器协作调度，确保单 VM 内多线程并发（如服务端控制器 + 客户端控制器、或游戏逻辑循环 + 网络收发控制器）绝不因 `SYSCALL` 串行屏障互相锁死。
   - `TcpStream` 与既有 `fd` 表统一，同时支持 `IO_MODE_BYTE`（9T 宿主字节流）与 `IO_MODE_TRIT`（5T/Byte 原生三进制数据流）。

---

## 2. 权限清单与按需提权模型（Permission Manifest & JIT Elevation）

### 2.1 `trit.toml` 声明 Schema

开发者仅在二进制或动态库包的 `trit.toml` 中声明自身所需能力。Schema 严格采用简单字符串/数组规则，**不提供且拒绝解析任何 `reason` / `description` 字段**：

```toml
[permissions]
# 网络能力（缺省等价于空列表 []，即禁止一切网络）
# 支持写法：
#   - 简写："local"（127.0.0.1 / ::1 / localhost 全端口收发与解析）| "all"（完整联网）
#   - 规则数组（推荐最小化）：
#     * "connect:<host>:<port|range|*>"   出站 TCP/UDP 目标，如 "connect:127.0.0.1:8080"、"connect:api.example.com:80"
#     * "listen:<host>:<port|range|*>"    本地 TCP/UDP 绑定监听，如 "listen:127.0.0.1:8080"、"listen:127.0.0.1:0"
#     * "dns:<host|*>"                    DNS 主机名解析（connect 含域名时自动隐式允许该域名的解析）
net = ["connect:127.0.0.1:8080", "listen:127.0.0.1:9000"]

# 文件系统能力（按需提权声明；与 CLI 显式 `--dir` / `--ro-dir` 正交兼容）
#   - "read:<rel_or_app_path>"
#   - "rw:<rel_or_app_path>"
fs = ["read:assets", "rw:saves"]

# 图形界面能力（按需提权声明；详见 BTVM-GUI-Specification.md §2）
#   - "window" | "clipboard:read" | "clipboard:write" | "fullscreen"
gui = ["window"]
```

- **路径依赖 / 库依赖传递审计**：若 `main` 包静态链接或 `.tlib` 链接调用了会触发系统调用的库，最终能否通过运行期检查以**入口二进制自身声明并签名的 `[permissions]` 为唯一准绳**；库作者可在库自身 `trit.toml` 中声明权限供 `trit check`/`trit ldd` 提示审计，库代码无法绕过应用自身清单私自扩展权限。

### 2.2 TEF v2 三态编码与 TASM 无损往返

为在不改变既有 TEF `v1` 布局、且 100% 兼容已有 TEF `v2` 的前提下存储权限清单，复用 TEF `v2` 元数据段中既有的 **1-Trit `has_meta` 字段**：

| `has_meta` Trit 值 | 语义 | 格式说明 |
|---:|---|---|
| `0` | 无包元数据，无权限清单 | 与既有 `TEF v2 (has_meta = 0)` 完全一致 |
| `+1` | 携带 `PackageMeta`，无权限清单 | 与既有 `TEF v2 (has_meta = +1)` 完全一致（默认视为未声明任何清单权限） |
| `-1` | 携带 `PackageMeta` + `PermissionManifest` | `PackageMeta` 之后紧跟 `perm_count (27T)` 及每条规范排序后的 UTF-8 权限规则字串 |

**防篡改哈希与汇编无损性**：
- `PackageMeta.content_hash`（SHA-256）计算覆盖 `segments + dyna_needs + dyna_imports + PermissionManifest`（清零 `content_hash` 本身后哈希）。任意篡改 `.tef` 中的某条权限，SHA-256 与宿主本地持久授权索引立即失配，强制失效并重新裁决。
- `crates/tasm` 支持 `.perm "<rule>"` 汇编指令，`tasm -d` 按规范顺序列出全部 `.perm`，严格保持 `assemble(disassemble(P)) == P` 无损往返特性。

### 2.3 四级授权粒度（Exact Four-Level Grant Policy）

对于每一次提权询问，宿主与用户仅在以下四种精确授权粒度中选择其一（并可应用于匹配的精确权限范围 `scope`，例如 `net:connect:127.0.0.1:8080`）：

| 粒度标识 | 中文显示名称 | 作用域与持久性 | 生效条件 | 失效条件 |
|---|---|---|---|---|
| `Always` | **一直允许** | **持久化**写入本地授权存储，跨进程长期有效 | 无论宿主处于前台交互态、后台服务还是非交互批处理态均自动放行 | `.tef` 的 `content_hash` 变更、程序包名变更、或用户执行撤权（`btvm perm revoke`） |
| `WhileInUse` | **使用时允许** | **持久化**写入本地授权存储，跨进程记住用户偏好 | **仅当宿主当前处于活跃使用态**（交互终端前台运行 / 宿主窗口获焦或显式声明 `HostSessionState::ActiveInUse`）时自动放行；当宿主处于后台挂起、无头后台守护或非交互环境时自动收紧并拒绝（返回 `EACCES`） | 同上，或宿主会话状态切换为非活跃/后台态 |
| `Once` | **本次允许** | **仅限当前 VM 会话内存**，严禁写入磁盘持久化 | 在当前这一次 `Vm` 生命周期内放行匹配该范围的后续调用；进程或 VM 实例结束后立即清零 | 当前 VM 实例终止即刻失效，下次启动重新询问 |
| `Deny` | **不允许** | **仅限本次或按宿主策略缓存为会话级拒绝**（CLI 默认视为本次拒绝） | 拒绝该次系统调用，向 `D_resp.status` 原子写入 `EACCES`（不触发控制器 `Fault`） | 下次运行或触发受控重试由用户重新决定 |

> **关键约束**：
> - `Always` 与 `WhileInUse` 的持久化索引主键为 `(pkg_name, content_hash_hex, canonical_permission_key)`。**同一程序只要重新编译导致代码/权限变化，哈希即变，旧授权自动作废**；若程序无 `PackageMeta`（例如匿名 TEF `v1` 散装汇编文件），不允许写入持久化授权（最高仅允许会话内 `Once`，或配合 CLI 显式沙箱参数运行）。
> - `WhileInUse` 在 `StdHost` CLI 中的判断标准为：**当前进程具备活跃控制终端交互前景（TTY foreground / 用户直调非守护态）**；在游戏引擎或 GUI 宿主嵌入场景下，由宿主实现 `Host::is_session_in_use(&self) -> bool` 精确反映窗口/应用活跃态。

### 2.4 去理由化提权请求格式与运行时裁决流

#### 提权请求结构体与禁止事项

```rust
pub enum PermissionKind {
    NetConnect, // 精确 scope 示例: "127.0.0.1:8080"
    NetListen,  // 精确 scope 示例: "127.0.0.1:9000"
    NetDns,     // 精确 scope 示例: "example.com"
    FsRead,     // 精确 scope 示例: "assets"
    FsRw,       // 精确 scope 示例: "saves"
    GuiWindow,
    GuiClipboardRead,
    GuiClipboardWrite,
    GuiFullscreen,
}

pub enum PermissionGrant {
    Always,     // 一直允许
    WhileInUse, // 使用时允许
    Once,       // 本次允许
    Deny,       // 不允许
}

pub struct PermissionRequest<'a> {
    pub pkg_name: Option<&'a str>,
    pub pkg_version: Option<&'a str>,
    pub content_hash_short: Option<&'a str>,
    pub kind: PermissionKind,
    pub target: &'a str, // 仅包含客体目标（IP:Port / 主机 / 相对路径），不含任何理由文本
}
```

> 图形态下的带外可信提权窗口防伪造与反点击劫持约束，详见 [docs/BTVM-GUI-Specification.md §2](BTVM-GUI-Specification.md)。

终端标准提权提示必须遵循固定客观模板（**绝不打印任何用途解释**）：

```text
[btvm] 程序 demo (0.1.0, sha256:a1b2c3d4) 请求权限：
  权限：net:connect 127.0.0.1:8080
选择操作：[1] 一直允许  [2] 使用时允许  [3] 本次允许  [4] 不允许 (默认):
```

#### 运行期三阶段裁决流（Zero Pre-Grant at Startup）

1. **阶段 0（启动期）**：`Vm::load` 仅解析 `.tef` 清单，**授予列表完全为空**。若宿主在命令行上显式传入了 `--sandbox` 或 `--net` / `--dir` 强制约束，则 CLI 显式策略优先裁决（`--sandbox` 可强制关闭运行期交互提权，使其严格退化为纯显式授权沙箱）。
2. **阶段 1（清单边界校验）**：Guest 触发需授权调用（如 `SYS_NET_TCP_CONNECT`、`SYS_OPEN` 等）时，先检查目标客体是否被 `.tef` 内置的 `PermissionManifest` 覆盖：
   - 未声明清单且未启用交互提权/CLI 放行 → 直接原子返回 `EACCES`；
   - 声明了清单但请求目标超出声明范围（如清单只声明 `connect:127.0.0.1:8080`，代码却连 `9.9.9.9:53`） → **直接原子返回 `EACCES`，绝不弹窗/询问用户**。
3. **阶段 2（四级授权与会话缓存查找）**：
   - 先查当前 VM 会话表：若已有对应权限的 `Once` / `WhileInUse`（且 `is_session_in_use() == true`） / `Always` → 直接放行；
   - 再查本地持久化授权存储（默认位于用户配置/数据目录 `~/.btvm/permissions.db` 纯文本记录，受文件锁保护）：
     - 命中 `Always` → 放行并缓存入会话；
     - 命中 `WhileInUse` → 检查 `host.is_session_in_use()`：为 `true` 则放行，为 `false` 则返回 `EACCES`（不弹框降级静默拒绝）。
4. **阶段 3（按需即时提权）**：
   - 仅当阶段 2 未命中且当前宿主支持交互/回调（有可用交互控制终端，或嵌入式 `Host` 注册了自定义提权处理器）时，调用 `host.request_permission(&req)` 获取四态结果之一：
     - `Always` → 持久化落盘 + 放行；
     - `WhileInUse` → 持久化落盘；若当前 `is_session_in_use() == true` 则放行，否则返回 `EACCES`；
     - `Once` → 写入当前 VM 会话内存表 + 放行；
     - `Deny` → 本次系统调用返回 `EACCES`。
   - 若处于无终端的非交互环境 / CI 管道 / `--non-interactive`，默认回退为 `Deny`（绝不阻塞挂起等待标准输入）。

#### 本地授权管理命令

- `btvm perm list`：列出已持久化的 `(pkg_name, version, hash, permission, Always|WhileInUse)` 条目；
- `btvm perm revoke <pkg_or_hash> [perm]`：撤销指定程序或单项权限的持久化授权；
- `btvm perm clear`：清空全部持久化授权记录；
- `btvm run --sandbox ...`：显式锁定运行期沙箱，禁止即时交互提权，仅使用 CLI 显式指定的 `--dir` / `--ro-dir` / `--net` 能力。

---

## 3. 原生网络系统调用规范（P2-C，9 进制分组 `36..=44`）

### 3.1 新增标准错误码（`D_resp.status`）

沿用 [docs/BTVM-Specification.md §12.2](BTVM-Specification.md) 负整数错误码体系，追加网络相关标准错误码：

| 数值 | 名称 | 语义 |
|---:|---|---|
| `-12` | `EAGAIN` | 非阻塞模式（或零超时）下操作将阻塞，当前无就绪数据或连接 |
| `-13` | `ETIMEDOUT` | 连接、接收或发送操作超过指定时限 |
| `-14` | `ECONNREFUSED` | 目标端口/服务拒绝连接 |
| `-15` | `ECONNRESET` | 连接被对端重置或中止 |
| `-16` | `EADDRINUSE` | 本地地址或端口已被占用 |
| `-17` | `ENOTCONN` | 对未连接的流执行读写、关闭或查询对端地址 |
| `-18` | `ETLS` | TLS 握手失败、证书链/SNI 验证拒绝或记录层协议错误 |

### 3.2 `fd` 统一资源模型与既有 syscall 交互

网络句柄统一分配到 VM 现有 `fd ≥ 3` 文件描述符空间中，避免引入平行销毁指令：

- **`TcpStream`（流式描述符，`FileKind::Stream = 1`）与 `QuicStream`**：
  - 直接支持 `SYS_READ (9)`、`SYS_WRITE (10)`、`SYS_CLOSE (12)`、`SYS_STAT (14)`；
  - 执行 `SYS_SEEK (13)` 返回 `ESPIPE`；
  - `SYS_READ` / `SYS_WRITE` 完整支持 `IO_MODE_BYTE (0)` 与 `IO_MODE_TRIT (+1)`：
    - `IO_MODE_BYTE`：`count` 为 Tryte 数（`0..=255`），对应字节传输；
    - `IO_MODE_TRIT`：`count` 为 `5` 的倍数 Trit 数，遵循 `5T/Byte` 压缩编码直传；若对端发来非法压缩字节 `243..=255` 且完整解包校验失败，返回 `EIO` 且不污染目标缓冲区（半包/断帧边界上，流式读取仅接收 `5` 的倍数个底层字节或先缓存在内核读缓冲，保证解包语义完整）。
- **`TcpListener`、`QuicListener` 与 `QuicConn` 描述符**：
  - 支持 `SYS_CLOSE (12)`；不支持直接作为普通字节流调用 `SYS_READ` / `SYS_WRITE` / `SYS_SEEK`（返回 `EBADF` 或 `ESPIPE`）。
- **`UdpSocket` 描述符**：
  - 支持 `SYS_NET_UDP_SENDTO (40)` / `SYS_NET_UDP_RECVFROM (41)` 无连接数据报收发；
  - 通过 `SYS_NET_CTL(NET_CTL_UDP_CONNECT = 9)` 绑定默认对端后，亦可直接调用 `SYS_READ (9)` / `SYS_WRITE (10)` / `NET_CTL_PEER_ADDR (6)`（未调用 `connect` 时返回 `ENOTCONN`）。

### 3.3 网络系统调用总表（`nr = 36..=44`）

> 所有涉及写回内存缓冲区（`peer_buf`、`out_buf`、`poll_array`、`res_buf`）的调用均严格遵循 §12.1 校验规则：**先读完 5×27T 请求块并检验输出区间 `W` 权限（失败报 `EFAULT`）以及禁止与 `D_resp (81T)` 重叠（重叠报 `EINVAL`），全部合法后方可执行宿主网络操作**。

| `nr` | 名称 | 参数 `[a0, a1, a2, a3]` | 返回 `[r0, r1]` 与语义 |
|---:|---|---|---|
| `36` | `SYS_NET_TCP_LISTEN` | `[addr_buf, addr_len, backlog, flags]` | 解析 `addr_buf[0..addr_len×9T]` UTF-8 地址字符串（如 `"127.0.0.1:8080"` 或 `"127.0.0.1:0"`）。触发 **`NetListen`** 权限裁决。`backlog <= 0` 使用宿主默认队列（≥128）。绑定监听并分配 `listener_fd`；支持 `:0` 动态分配临时端口。返回 `r0 = listener_fd, r1 = bound_port (0..=65535)`。 |
| `37` | `SYS_NET_TCP_ACCEPT` | `[listener_fd, peer_buf, peer_cap, timeout_ms]` | 等待接收入站连接。`timeout_ms < -1` 或 `peer_cap < 0` 报 `EINVAL`；`timeout_ms = -1` 表示协作等待直至连接到达（或中断），`0` 表示非阻塞轮询（无连接即返回 `EAGAIN`），`> 0` 表示超时毫秒（超时返回 `ETIMEDOUT`）。对端地址格式化为 UTF-8（`"ip:port"`）并按 `9T` 写入 `peer_buf`（最多 `min(peer_cap, actual_len)` Tryte）。返回 `r0 = stream_fd, r1 = actual_peer_addr_len`。 |
| `38` | `SYS_NET_TCP_CONNECT` | `[addr_buf, addr_len, timeout_ms, flags]` | 解析目标地址（`"host:port"`）。若 `host` 为域名则先检查/提权 `NetDns`（若已声明含该域名的 `NetConnect` 清单可一并按 `NetConnect` 裁决），随后触发 **`NetConnect`** 权限裁决。按 `timeout_ms` 规则建立连接并分配 `stream_fd`。返回 `r0 = stream_fd, r1 = 0`。 |
| `39` | `SYS_NET_UDP_BIND` | `[addr_buf, addr_len, flags, -]` | 解析本地绑定地址字符串并触发 **`NetListen`** 权限裁决。绑定 UDP Socket，分配 `udp_fd`。返回 `r0 = udp_fd, r1 = bound_port`。 |
| `40` | `SYS_NET_UDP_SENDTO` | `[udp_fd, desc_addr, mode, flags]` | 读取 `desc_addr` 处的 **UDP 发送描述符块（4×27T = 108T，`R` 权限）**：`[addr_buf, addr_len, data_buf, data_count]`。解析目标地址并触发对应目标的 **`NetConnect`** 权限裁决。`mode = 0`（Tryte 字节）或 `+1`（Trit，须为 `5` 的倍数）。发送单个完整数据报，返回 `r0 = sent_units, r1 = 0`（单位与 `SYS_WRITE` 一致：Byte 模为 Tryte 数，Trit 模为 Trit 数）。 |
| `41` | `SYS_NET_UDP_RECVFROM` | `[udp_fd, desc_addr, mode, timeout_ms]` | 读取 `desc_addr` 处的 **UDP 接收描述符块（6×27T = 162T，`W/R`：**前 4 字只读，最后 2 字回写对端地址信息或独立输出）：布局 `[peer_buf, peer_cap, data_buf, data_cap, out_peer_len_dummy, _reserved]`（禁止任何输出区与 `D_resp` 重叠）。按 `mode` 写入载荷、按 9T Tryte 写入对端 `"ip:port"`。返回 `r0 = recv_units, r1 = actual_peer_addr_len`。 |
| `42` | `SYS_NET_CTL` | `[fd, cmd, arg0, arg1]` | 统一套接字选项与控制（详见 §3.4）。 |
| `43` | `SYS_NET_POLL` | `[entries_buf, count, timeout_ms, -]` | 多路复用等待多个 `fd`。每个条目占 **3×27T = 81T**（`[fd, events, revents]`，`RW` 权限，且禁止与 `D_resp` 重叠）。`events`/`revents` 采用三进制独立位（`3^0=1` 可读、`3^1=3` 可写、`3^2=9` 错误/挂断）。`timeout_ms = -1` 阻塞协作等待、`0` 立即返回、`> 0` 超时毫秒。就绪时返回 `r0 = ready_count, r1 = 0` 并就地写入各条 `revents`。 |
| `44` | `SYS_NET_RESOLVE` | `[host_buf, host_len, out_buf, out_cap]` | 解析 UTF-8 主机名（或 IP 字符串）。触发 **`NetDns`** 权限裁决。将解析得到的一个或多个 IP 字符串（以 `\n` 分隔的 UTF-8，9T Tryte 编码）写入 `out_buf`（最多 `min(out_cap, total_len)`）。返回 `r0 = written_len, r1 = total_len`。 |

### 3.4 `SYS_NET_CTL (42)` 控制子命令表

| `cmd` | 名称 | 参数 `[arg0, arg1]` | 返回 `[r0, r1]` 与语义 |
|---:|---|---|---|
| `0` | `NET_CTL_SHUTDOWN` | `[how, -]` | 半关闭 TCP 连接：`how = -1`（关闭读端）、`+1`（关闭写端）、`0`（双向关闭）。返回 `0, 0`。 |
| `1` | `NET_CTL_SET_NONBLOCK` | `[enable, -]` | `enable = 1` 开启非阻塞（读/写/accept 无数据时立即返回 `EAGAIN`），`0`（或 `-1`）设为协作阻塞模式。返回 `0, 0`。 |
| `2` | `NET_CTL_SET_READ_TIMEOUT` | `[timeout_ms, -]` | 设置后续 `SYS_READ`（及 `accept`/`recvfrom` 未显式指定时的默认行为）读超时：`<= 0`（`-1`）表示无限协作等待，`> 0` 表示毫秒超时。返回 `0, 0`。 |
| `3` | `NET_CTL_SET_WRITE_TIMEOUT` | `[timeout_ms, -]` | 设置后续 `SYS_WRITE` 写超时（语义同上）。返回 `0, 0`。 |
| `4` | `NET_CTL_SET_NODELAY` | `[enable, -]` | 对 `TcpStream` 开关 Nagle 算法（`enable != 0` 开启 `TCP_NODELAY`）。返回 `0, 0`。 |
| `5` | `NET_CTL_LOCAL_ADDR` | `[buf, cap]` | 查询本地绑定地址 `"ip:port"` 按 9T Tryte 写入 `buf`。返回 `r0 = written, r1 = total_len`。 |
| `6` | `NET_CTL_PEER_ADDR` | `[buf, cap]` | 查询远端对等地址 `"ip:port"` 按 9T Tryte 写入 `buf`（未连接返回 `ENOTCONN`）。返回 `r0 = written, r1 = total_len`。 |
| `7` | `NET_CTL_TLS_UPGRADE` | `[sni_buf, sni_len]` | 对已连接 `TcpStream` 执行 TLS 客户端握手升级（校验主机名/SNI 与 CA 证书链，支持 `WaitingIo` 非阻塞协作；禁止重复升级）。成功返回 `0, 0`，证书或握手失败返回 `ETLS (-18)`，未开启 TLS 宿主支持返回 `ENOSYS`。 |
| `8` | `NET_CTL_SET_BROADCAST` | `[enable, -]` | 对 `UdpSocket` 开关广播权限（`SO_BROADCAST`，`enable != 0` 开启）。返回 `0, 0`。 |
| `9` | `NET_CTL_UDP_CONNECT` | `[addr_buf, addr_len]` | 为 `UdpSocket` 设置默认远端对等地址 `"host:port"`（触发 `NetDns` + `NetConnect` 权限裁决），后续可直接使用 `SYS_READ`/`SYS_WRITE`/`NET_CTL_PEER_ADDR`。返回 `0, 0`。 |

### 3.5 原生 QUIC 系统调用组（9 进制分组 `54..=61`）

`crates/btvm-quic`（默认特性 `quic` 启用，`#![forbid(unsafe_code)]`，基于 `quinn-proto + rustls + ring` 无 `tokio` 异步驱动）在 `StdHost` 非阻塞 UDP Socket 上协作执行 QUIC v1（TLS 1.3 over UDP）握手、多路流与 RFC 9221 数据报；`MemoryHost` 内置确定性 `MemoryQuic` 模拟实现，保持 `--no-default-features` 零外部依赖。

| `nr` | 名称 | 参数 `[a0, a1, a2, a3]` | 返回 `[r0, r1]` 与语义 |
|---:|---|---|---|
| `54` | `SYS_NET_QUIC_CONNECT` | `[desc_addr, timeout_ms, flags, -]` | 读取 6×27T 描述符 `[addr_buf, addr_len, sni_buf, sni_len, alpn_buf, alpn_len]`（`alpn` 支持逗号分隔列表）。触发 `NetDns` + `NetConnect` 权限裁决并协作推进 QUIC TLS 1.3 握手。返回 `r0 = conn_fd, r1 = 0`（证书/SNI/ALPN 失败返回 `ETLS`）。 |
| `55` | `SYS_NET_QUIC_LISTEN` | `[desc_addr, flags, -, -]` | 读取 8×27T 描述符 `[addr_buf, addr_len, cert_buf, cert_len, key_buf, key_len, alpn_buf, alpn_len]`（X.509/PKCS#8 DER）。触发 `NetListen` 权限裁决并绑定服务端端点。返回 `r0 = listener_fd, r1 = bound_port`。 |
| `56` | `SYS_NET_QUIC_ACCEPT` | `[listener_fd, peer_buf, peer_cap, timeout_ms]` | 等待并接收入站 QUIC 连接（语义与 `SYS_NET_TCP_ACCEPT` 一致）。返回 `r0 = conn_fd, r1 = actual_peer_addr_len`。 |
| `57` | `SYS_NET_QUIC_OPEN_STREAM` | `[conn_fd, dir_flags, -, -]` | 在连接上打开新流：`dir_flags = 0`（双向 `QUIC_STREAM_BIDI`）或 `1`（单向 `QUIC_STREAM_UNI`）。返回 `r0 = stream_fd, r1 = 0`。 |
| `58` | `SYS_NET_QUIC_ACCEPT_STREAM` | `[conn_fd, timeout_ms, -, -]` | 协作等待对端打开的新流。返回 `r0 = stream_fd, r1 = is_bidi (1/0)`。 |
| `59` | `SYS_NET_QUIC_SEND_DATAGRAM` | `[conn_fd, buf, count, mode]` | 发送 RFC 9221 不可靠 QUIC 数据报，支持 `IO_MODE_BYTE (0)` 与 `IO_MODE_TRIT (+1)`。返回 `r0 = sent_units, r1 = 0`。 |
| `60` | `SYS_NET_QUIC_RECV_DATAGRAM` | `[conn_fd, desc_addr, mode, timeout_ms]` | 读取 2×27T 描述符 `[data_buf, data_cap]`，支持 Byte/Trit 双模与 `WaitingIo` 超时。返回 `r0 = recv_units, r1 = 0`。 |
| `61` | `SYS_NET_QUIC_CTL` | `[fd, cmd, arg0, arg1]` | QUIC 连接/监听控制：`0=CLOSE(code)`、`1=LOCAL_ADDR`、`2=PEER_ADDR`、`3=ALPN`、`4=SET_NONBLOCK`、`5=SET_READ_TIMEOUT`、`6=SET_WRITE_TIMEOUT`、`7=MAX_DATAGRAM_SIZE`。 |

---

## 4. 多控制器非阻塞协作调度与 `MemoryNet`

### 4.1 控制器状态机与 `WaitingIo`

在既有 `ExecState::{Running, Halted, Faulted}` 及等待连接机制 `joining` 之上，VM 调度器引入内部协作等待状态 `waiting_io`（不改变对 Guest 暴露的 `EXEC` 状态字语义，控制器处于 `Running` 但暂不可就绪调度）：

1. **零内核阻塞实现**：
   - `StdHost` 对所有原生 `TcpListener` / `TcpStream` / `UdpSocket` 在创建时统一强制设定 `set_nonblocking(true)`；非阻塞 TCP 发起 `connect` 亦通过轮询写就绪与 `take_error()` 推进，不在单次 `SYSCALL` 内部长时间 `sleep`。
2. **调度器让出（Yield & Retry）**：
   - 当控制器 $C_i$ 执行带阻塞语义的 `SYS_READ`、`SYS_WRITE`、`SYS_NET_TCP_ACCEPT`、`SYS_NET_TCP_CONNECT`、`SYS_NET_UDP_RECVFROM` 或 `SYS_NET_POLL` 时，若底层即时探测结果为 `WouldBlock` 且未超过 deadline：
     - $C_i$ **不写 `D_resp`，也不推进 `PC`**；调度器记录其 `WaitingIo { deadline }`（及唤醒后重新重放同一 `SYSCALL` 指令）；
     - 在此期间，其他就绪控制器（游戏渲染/物理循环、同一 VM 内的客户端控制器等）**继续以完整速度正常调度与并行执行**；
     - 在每次调度轮次（或仅剩 `WaitingIo` 控制器时），VM 以最短到期时刻与上限步进（如 `1 ms`）轮询宿主网络就绪状态：一旦对应操作成功或超时到达，立即完成 `D_resp` 回写并推进 `PC = PC + L`，$C_i$ 重新变为就绪态。
   - 仅当所有控制器永久挂起且全部 `WaitingIo` 均无任何 I/O 就绪推进、也无超时期限或超时后无进展（如在 `MemoryHost` 中无外部驱动的纯死等）时，才遵循死锁检测准则报 `ControllerDeadlock`（真实系统 I/O 在设定超时的情况下按 `ETIMEDOUT` 正常返回，不触发 Fault）。

### 4.2 `MemoryHost` 与确定性 `MemoryNet`

为保障 `cargo test --no-default-features --lib` 在无真实 OS 端口、无网络环境下 100% 确定性测试全部网络与权限逻辑：
- `MemoryHost` 内置轻量 **内存环回虚拟网络 `MemoryNet`**（全 0 外部依赖、0 `unsafe`）：
  - 支持环回地址绑定监听（含 `:0` 分配确定性端口）、`connect <-> accept` 双向字节队列、半关闭 EOF 传播、TCP 粘包/分片控制、UDP 数据报独立队列、多路 `poll` 就绪掩码与虚拟主机名解析表；
  - `MemoryHost` 同时暴露可编程的 **四级提权决策钩子（Test Policy / Handler）**，使单元测试能够精确断言：
    - 未在 `.tef` 清单声明的请求直接失败且不触发回调；
    - 提权 `Once` 只在单次会话生效；
    - `WhileInUse` 在 `in_use = true` 时放行、`in_use = false` 时返回 `EACCES`；
    - `Always` 与 `Deny` 语义准确无误；
    - 多控制器同 VM 内 `Server` 与 `Client` 通过 `MemoryNet` + `WaitingIo` 并发互通零死锁。

---

## 5. Tril 标准库（`std.net` 与纯 Tril `std.http`）

新增标准库模块自动集成于 `STD_MODULES` 与预编译 `std.tlib`：

### 5.1 `std.net` & `std.url`（系统原语封装、TLS 升级与 URL 解析）

- **`SocketAddr`**：`host: string`, `port: i27`；提供 `SocketAddr.new(host, port)`、`SocketAddr.parse(s) -> Result<SocketAddr, Error>`、`to_string(self) -> string`（实现 `Display`）。
- **`Shutdown`（`enum`）**：`Read`（`-1`）、`Write`（`+1`）、`Both`（`0`）。
- **`TcpListener`**：
  - `bind(addr: string) -> Result<TcpListener, Error>`
  - `local_port(self) -> i27`、`local_addr(self) -> Result<string, Error>`
  - `accept(self) -> Result<(TcpStream, string), Error>`
  - `accept_timeout(self, timeout_ms: i27) -> Result<(TcpStream, string), Error>`
  - `set_nonblocking(self, enabled: bool) -> Result<unit, Error>`
  - `close(var self)` + `drop(var self)`（RAII 自动关闭未显式关闭的 `fd`）
- **`TcpStream`（实现 `std.io.Read + std.io.Write`）**：
  - `detached() -> TcpStream`、`is_open(self) -> bool`
  - `connect(addr: string) -> Result<TcpStream, Error>`、`connect_timeout(addr: string, timeout_ms: i27) -> Result<TcpStream, Error>`
  - `upgrade_tls(self, server_name: string) -> Result<unit, Error>`、`connect_tls(addr: string, server_name: string)`、`connect_tls_timeout(addr: string, server_name: string, timeout_ms: i27)`
  - `read_bytes(var self, max_bytes: i27) -> Result<list<i9>, Error>`
  - `write_bytes(var self, data: list<i9>) -> Result<i27, Error>`
  - `read_trits(var self, max_trits: i27) -> Result<list<trit>, Error>`（5T 压缩原生流模式）
  - `write_trits(var self, data: list<trit>) -> Result<i27, Error>`
  - `read_str(var self, max_bytes: i27) -> Result<string, Error>`、`write_str(self, s: string) -> Result<unit, Error>`
  - `shutdown(self, how: Shutdown) -> Result<unit, Error>`
  - `set_nonblocking(self, enabled: bool)`、`set_read_timeout(self, ms: i27)`、`set_write_timeout(self, ms: i27)`、`set_nodelay(self, enabled: bool)`
  - `peer_addr(self) -> Result<string, Error>`、`local_addr(self) -> Result<string, Error>`
  - `raw_fd(self) -> i27`、`flush(var self)`、`close(var self)` + `drop(var self)`
- **`UdpSocket`**：
  - `bind(addr: string) -> Result<UdpSocket, Error>`
  - `local_port(self) -> i27`、`local_addr(self) -> Result<string, Error>`
  - `send_to(self, addr: string, data: list<i9>) -> Result<i27, Error>`、`send_str_to(self, addr: string, s: string) -> Result<i27, Error>`
  - `recv_from(self, max_bytes: i27, timeout_ms: i27) -> Result<(list<i9>, string), Error>`
  - `send_trits_to` / `recv_trits_from`（5T 原生三进制数据报）、`recv_str_from`
  - `connect(addr)`、`peer_addr()`、`send`、`send_str`、`recv`、`recv_str`、`set_broadcast`、`set_read_timeout`、`set_write_timeout`、`set_nonblocking`、`close(var self)` + `drop(var self)`
- **`PollFd` 与多路复用**：
  - 事件常量 `POLL_READ = 1`、`POLL_WRITE = 3`、`POLL_ERR = 9`
  - `poll(var fds: list<PollFd>, timeout_ms: i27) -> Result<i27, Error>`
- **`resolve(host: string) -> Result<list<string>, Error>`**
- **`std.url`**：`Url`（支持 `http`/`https`/`ws`/`wss`、IPv6、`#fragment`、`resolve` 相对路径与点段规范化、`origin_key`、`host_header`）、`encode_component` / `decode_component` / `decode_form_component` 及 `QueryParams`。

### 5.2 `std.http` 与 `std.ws`（纯 Tril HTTP/1.1 + HTTPS 与 WebSocket）

- **`std.http`**（通过 `pub use std.url.Url` 保持向后兼容）：
  - **`Headers`**：大小写不敏感请求/响应头（`get`, `set`, `append`, `remove`, `serialize`）。
  - **`Request` & `Response`**：支持 `Content-Length`、`Transfer-Encoding: chunked`、`HEAD`/`204`/`304` 无体响应及 JSON 辅助（`json_body`）。
  - **`Client` & `Session`**：同时支持 `http://` 与 `https://`（经 `upgrade_tls` 发起真实 TLS 1.2/1.3 加密会话），默认开启重定向追踪（`301`/`302`/`303`/`307`/`308`，`303` 及 `301`/`302` `POST` 自动降级为 `GET`，跨源跳转自动剥离 `Authorization`/`Cookie`；支持 `with_max_redirects`/`no_redirects`）。`Session` 额外提供同源 HTTP/1.1 Keep-Alive 连接复用及空闲断链单次透明重连。
  - **`Server` / `ServerConn` / `ResponseWriter`**：支持单次响应 `Server.accept()` 与长连接多请求复用 `Server.accept_conn()`。
- **`std.ws`**：
  - 纯 Tril 实现 RFC 6455（内置 32-bit 安全 SHA-1 与 Base64 编码 `accept_key`）、帧掩码与分片重组、控制帧自动 `Pong` 应答与 `Close` 握手；
  - `WebSocket.connect` / `connect_timeout`（支持 `ws://` 与 `wss://`）及 `WebSocket.accept` 服务端握手升级。
- **`std.quic`**：
  - **`QuicServer`**：`bind(addr, cert_der, key_der, alpn)`、`bind_mem(addr, alpn)`（`MemoryHost` 确定性测试）、`accept` / `accept_timeout`、`local_port` / `local_addr`、`set_nonblocking` / `set_read_timeout`、`close`。
  - **`QuicConn`**：`connect` / `connect_alpn` / `connect_timeout`、`open_bi` / `open_uni`、`accept_stream` / `accept_stream_timeout`、`send_datagram` / `send_datagram_str` / `recv_datagram` / `recv_datagram_str`、`send_trit_datagram` / `recv_trit_datagram`、`max_datagram_size`、`alpn`、`local_addr` / `peer_addr`、`close_with_code` / `close`。
  - **`QuicStream`（实现 `std.io.Read + std.io.Write`）**：`is_bidi`、`read_bytes` / `write_bytes` / `write_all_bytes` / `read_str` / `write_str` / `read_to_end` / `read_to_string`、`read_trits` / `write_trits`、`finish()` / `stop()`、`set_nonblocking` / `set_read_timeout` / `set_write_timeout`、`flush` / `close`。

### 5.3 TLS / HTTPS 分层边界

为严守核心零依赖与零 `unsafe` 边界，TLS 能力与核心引擎解耦分层：
- 核心执行库（`btvm --no-default-features`、`tasm`、`tril`）保持 0 外部依赖；
- `crates/btvm-tls`（默认通过 `btvm` 的 `tls` feature 开启，启用 `#![forbid(unsafe_code)]`）封装 `rustls` + `ring` + `webpki-roots` + `rustls-native-certs` 实现标准 TLS 1.2/1.3 客户端握手、`WantRead`/`WantWrite` 精确一次非阻塞流控、`has_buffered_plaintext` 与 `close_notify`；`StdHost::with_extra_tls_root_ders` 支持测试/私有根证书注入；
- `MemoryHost` / `MemoryNet` 提供确定性 `reject_tls_sni` 与 `tls_upgrade` 模拟，保障 `--no-default-features` 无真实网络环境下全套上层 `std.http` (`https://`) 与 `std.ws` (`wss://`) 确定性验收。

---

## 6. 分阶段实施路线与验收标准

1. **Phase 1：权限清单与四级按需提权框架**
   - 在 `src/pkg_meta.rs` + `src/tef` + `crates/tasm` 增加 `PermissionManifest` 与 `has_meta = -1` 编解码、SHA-256 哈希纳入与 `.perm` 无损往返。
   - 在 `crates/trit` 解析 `trit.toml` `[permissions]`（拒绝未知说明/理由字段）并在构建 `.tef` 时写入清单。
   - 在 `src/host.rs` + `StdHost` + `src/cli.rs` 实现严格去理由化的四级裁决器（`Always`/`WhileInUse`/`Once`/`Deny`）、本地持久存储、`btvm perm list|revoke|clear` 及 `--sandbox` 模式。
   - 验收：无清单禁止提权、哈希篡改自动失效、`Always`/`WhileInUse`（前后台切换）/`Once`（单会话）/`Deny` 全矩阵单测通过，且原有 `--dir`/`--ro-dir` P2-B 测试全数兼容。
2. **Phase 2：`SYS_NET_* (36..=44)`、VM `WaitingIo` 与 `MemoryNet` / `StdHost`**
   - 在 `src/host.rs`、`src/vm/syscall.rs`、`src/vm/scheduler.rs` 实现 9 条网络系统调用、新增错误码 `-12..-17`、控制器 `WaitingIo` 协作调度、非阻塞 `StdHost` 网络后端与 `MemoryHost` `MemoryNet`。
   - 验收：`cargo test --no-default-features --lib` 下确定性覆盖 TCP/UDP/Poll/Resolve/Half-Close/Timeout/Byte&Trit 双模/多控制器并发收发无死锁；`StdHost` 本机回环实测通过。
3. **Phase 3：`std.net` + `std.http` + `std.tlib` 与端到端验收**
   - 在 `crates/tril/std/` 新增 `net.tril`、`http.tril`，纳入 `STD_MODULES` 与预编译 `std.tlib`，刷新相关编译/LSP/格式测试。
   - 验收：端到端 Tril 工程测试（包含 `[permissions]` 声明、`std.net` TCP Echo 与 UDP 通信、多线程 Server+Client 并发测试、`std.http` Client/Server 请求响应），全部 Clippy/Fmt/Release Gates 通过。
