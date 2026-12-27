# IfboardClipSync 局域网剪贴板同步：核心原理与功能说明（重构参考文档）

> **文档用途**：供未来使用其他语言（如 Rust、Go、C++ 等）重新实现 Windows 端「局域网剪贴板同步」时，按协议与行为逐字节、逐规则复刻。
> **源码基线**：仓库 `Ifboard` 的 `main` 分支提交 `e34886e`（`windows/IfboardClipSync`，独立版）。
> **范围说明（重要）**：本文只覆盖**局域网（LAN）内的剪贴板同步**。明确**不包含**：WebDAV / OneDrive / Cloudflare 中转通道（仅保留与局域网兼容所必需的消息字段）、手动跨设备大文件传输协议（`op=file`、`xfer-*`、`outbox`）、词库/输入法设置同步、GUI 布局。文中涉及的「复制文件同步」仅指在资源管理器里 Ctrl+C 一个文件后作为剪贴板内容同步的行为。
> **互通目标**：与 Android 端 `ClipSyncCrypto.kt` / 剪贴板同步 v3 协议保持字节级兼容。

---

## 1. 总体定位、角色与拓扑

### 1.1 核心模型

- **电脑是服务端（Server, S），手机是客户端（Client, C）**：电脑主动监听 TCP 端口接收连接；手机主动连接电脑。不存在电脑主动连接手机的逻辑。
- **配对码是唯一信任根**：所有认证密钥、加密密钥均由一个 15 字节的随机「配对秘密（secret）」派生，**不依赖任何云服务账号**。
- **多设备星型拓扑 + 中心转发**：同一配对码下可有多台手机同时连接电脑（最多 8 个会话）。电脑收到手机 A 的剪贴板内容后，会**保留原消息 `id` 和来源 `from`/`name` 转发给其他在线手机**，由所有设备按 `id` 去重。
- **单次复制，多通道语义统一到局域网**：在纯局域网实现中，每条剪贴板内容通过一条或多条加密 TCP 会话传输，接收方用 `_seenIds` 对 `id` 去重，保证同一条内容只生效一次。

### 1.2 线程与并发模型（Windows 实现要点）

| 工作 | 执行位置 / 约束 |
| --- | --- |
| 剪贴板监听窗口消息（`WM_CLIPBOARDUPDATE`）、OLE 读取剪贴板、写入剪贴板 | **必须在 STA / UI 线程**执行（WinForms `Clipboard` 对 STA 有要求，跨线程直接调用易抛 `ExternalException`） |
| 图片 PNG 编码、SHA-256 计算、文件读取、网络收发 | 后台线程 / `Task.Run`，避免大图编码卡 UI |
| 单条 TCP 会话读取 | 仅该会话的读取循环单线程串行读取、解密 |
| 单条 TCP 会话写入 | 多任务可并发调用，但必须通过会话级 `WriteLock`（信号量 1,1）串行化「加密 + 写长度 + 写密文」全过程 |
| 后台监听窗口 | 使用纯 Win32 消息专用窗口（`HWND_MESSAGE`），不创建 WPF `HwndSource`（避免初始化 Direct3D/显卡驱动，节省约 40 MB 常驻内存） |

---

## 2. 核心常量与阈值速查

| 常量 | 值 | 用途 / 说明 |
| --- | --- | --- |
| `TcpPort` | `47321`（`0xb8d9`） | 电脑 TCP 监听端口 |
| `UdpPort` | `47322` | UDP 发现监听端口（绑定 `0.0.0.0:47322`） |
| `MulticastGroup` | `239.255.73.21` | UDP 组播组（发现请求可发组播或局域网广播到 47322） |
| `SecretLen` | `15` 字节 | 配对秘密字节数（120 bit） |
| `MaxFrame` | `24 MB`（24 × 1024²） | 会话内单个加密帧密文长度上限（含 16 字节 tag） |
| `MaxLanItem` | `16 MB`（16 × 1024²） | 局域网单条剪贴板正文（文字 UTF-8 / 图片字节 / 单文件字节）上限 |
| `MaxSessions` | `8` | 最大并发已认证会话数 |
| `MaxPendingHandshakes` | `16` | 最大同时进行中的未完成握手数（超出拒绝新连接） |
| `MaxConnectsPerIpPerMinute` | `30` | 单个源 IP 每 60 秒窗口内最多发起的 TCP 连接数（防扫描/暴力连接） |
| 握手 + `hello` 总超时 | `5 秒` | 从收到 TCP 连接开始，到 ECDH 握手、双向 `hello` 交换全部完成须在 5 秒内 |
| 会话空闲超时 | `150 秒` | 读取循环 150 秒未收到任何解密后合法帧则判定连接死亡并关闭 |
| 发送 ACK 超时 | `2500 毫秒` | 电脑发给手机的 `clip`/`hist` 必须收到手机 `ack` 才算送达 |
| 补发缓存 `_history` 条数 | `5` 条 | 仅内存保存，供断线重连/同步请求补发 |
| 补发缓存 `_history` 正文总字节 | `16 MB` | 超出淘汰最旧记录，至少保留最新 1 条 |
| 补发间隔 | `60 毫秒` | 连续补发多条记录时每条之间的固定间隔 |
| 远端写入合并防抖 `RemoteApplyDelayMs` | `250 毫秒` | 收到远端连续内容时，只把 250ms 安静期后的最后一条写进系统剪贴板 |
| 本地剪贴板监听防抖 | `200 毫秒` | 合并连续 `WM_CLIPBOARDUPDATE` 通知后再读取 |
| 自写哈希兜底窗口 | `10 秒` | 除剪贴板序号外，额外在 10 秒内按内容哈希屏蔽自写回环 |
| 单次最多同步文件数 `MaxFilesPerCopy` | `5` 个 | 资源管理器一次复制多个文件时只取前 5 个尝试同步 |
| `seenIds` 去重缓存清理阈值 | `512` 条 | 达到 512 时按首次记录时间淘汰最旧的 256 条 |

---

## 3. 配对码、密钥派生与本地存储

### 3.1 配对码编码与解析（Crockford Base32）

- 秘密 `secret`：15 字节密码学安全随机数（120 bit）。
- 字母表（32 字符，无 `I, L, O, U`）：

```text
0123456789ABCDEFGHJKMNPQRSTVWXYZ
```

- **编码算法**：标准 5-bit 大端位流切片。维护累加器 `buf`（左移 8 位拼入字节）和位数 `bits`；每当 `bits >= 5`，`bits -= 5`，取 `(buf >> bits) & 31` 对应字母；随后 `buf &= (1 << bits) - 1`。15 字节 = 120 bit 恰好整除 5，得到 **24 个字符**，无填充余数。显示时按每 4 字符加 `-` 分为 6 组：`XXXX-XXXX-XXXX-XXXX-XXXX-XXXX`。
- **解析容错规则**（严格按此顺序处理）：
  1. 全部转大写，剔除所有 Unicode 空白字符和 `-`。
  2. 字符替换：`O → 0`，`I → 1`，`L → 1`。
  3. 必须恰好 24 个字符，且每个字符都在字母表内，否则判为非法。
  4. 按每字符 5 bit 累加（`buf = (buf << 5) | val; bits += 5`），每当 `bits >= 8` 时输出高 8 位 `buf >> bits`（低 8 位取 `(byte)`），`bits -= 8` 后清低位，恰好输出 15 字节。

### 3.2 密钥派生（HMAC-SHA256，32 字节密钥）

> **最易写错点**：`root` 的派生中，固定字符串 `"ifboard-pair-v3"` 是 **HMAC 的 key**，`secret` 是 **data**，不要颠倒。所有标签字符串（如 `"auth"`）直接 UTF-8 编码作为 HMAC data，无结尾 `\0`、无分隔符。

```text
root = HMAC-SHA256(key = "ifboard-pair-v3", data = secret)   // 32 字节

disc = HMAC-SHA256(key = root, data = "disc")                 // UDP 发现 HMAC 钥匙（32B）
auth = HMAC-SHA256(key = root, data = "auth")                 // TCP v3 握手认证与 PRK 派生钥匙（32B）
fp   = lowercase_hex( HMAC-SHA256(key = root, data = "fp")[0..4] )  // 前 4 字节 = 8 位小写 hex，仅用于界面核对
```

- 纯局域网实现只需要 `disc`、`auth` 和 `fp`（`enc`/`room`/`store`/`token` 仅服务于云端通道，可完全不实现）。
- 使用完毕后应立即清零（`zeroize` / `CryptographicOperations.ZeroMemory`）内存中的 `secret`、`root`、以及握手临时派生的 `prk`、`Z`、临时 `c2s`/`s2c` 副本。

### 3.3 配对秘密与设备号的本地持久化

- 数据目录：`%LOCALAPPDATA%\Ifboard\`（与完整版 Ifboard 共用，纯局域网实现可独立使用此目录以复用已有配对）。
- **配对秘密存储**：`secret`（15 字节）经 **Windows DPAPI `CryptProtectData`**（作用域：`CRYPTPROTECT_UI_FORBIDDEN` 可选，代码使用 `ProtectedData` 默认 **CurrentUser** 范围）加密后，Base64 编码存入 `settings.json` 的 `ClipPairProtected`。
  - 读取时：Base64 解码 → DPAPI `Unprotect` → 长度必须等于 15，否则视为未配对。若换了 Windows 用户导致 DPAPI 解不开，同样视为未配对（返回 null），不会崩溃。
  - 缓存：以 `ClipPairProtected` 密文字符串作为缓存键缓存「是否已配对」，避免每次复制都调 DPAPI。
  - 修改配对码（生成新码或输入新码）成功后：写盘，并重启同步服务使旧连接/旧钥匙失效。
- **本机设备号 `deviceId`**：首次需要时生成 `"pc" + lowercase_hex(5字节随机数)`（共 12 个字符，如 `pc8370b01f52`），写入 `settings.json` 的 `ClipSyncDeviceId` 长期保存。

---

## 4. UDP 局域网发现协议（端口 47322）

手机通过组播（`239.255.73.21:47322`）或子网广播向 UDP 47322 发送发现请求。电脑端行为如下：

1. **Socket 配置**：IPv4 `UdpClient`，`SO_REUSEADDR = true`，绑定 `0.0.0.0:47322`；遍历所有 `OperationalStatus.Up` 且类型非 Loopback/Tunnel、非 `169.254.x.x` 链路本地的 IPv4 网卡，逐个 `JoinMulticastGroup(239.255.73.21)`。UDP 监听启动失败不影响 TCP 直连（捕获异常继续运行）。
2. **请求报文（固定 37 字节，多 1 字节少 1 字节都忽略）**：

```text
偏移  长度  内容
0     5     ASCII "IFBD3"  (49 46 42 44 33)
5     16    随机数 nonce
21    16    HMAC-SHA256(disc, "q" || nonce) 的前 16 字节（截断！）
```

3. **响应报文（固定 23 字节，单播发回请求包的源 IP:源端口 `RemoteEndPoint`）**：

```text
偏移  长度  内容
0     5     ASCII "IFBR3"  (49 46 42 52 33)
5     16    HMAC-SHA256(disc, "r" || nonce) 的前 16 字节
21    2     大端 uint16 的 TCP 端口（固定 47321，即字节 B8 D9）
```

- 校验 MAC 必须使用常量时间比较（`FixedTimeEquals` / `subtle` 时间无关比较）；校验失败静默丢弃，不回复任何错误包（避免向未配对设备泄露电脑在线状态）。

---

## 5. TCP 接入控制与 v3 加密握手

### 5.1 连接准入与限流

- TCP 监听：`TcpListener(IPAddress.Any, 47321).Start()`，对每个接受的 `TcpClient` 设置 **`NoDelay = true`**（关闭 Nagle 算法，保证小消息和低延迟剪贴板操作即时发送）。
- 接受连接后先检查以下条件，任一不满足直接 `client.Dispose()` 关闭：
  1. 当前已认证会话数 `_sessions.Count >= 8`；
  2. 源 IP 限流：60 秒窗口内该 IP 连接次数 > 30（窗口过期则重置该 IP 计数与窗口起点；若 `_connectRate` 表大小超过 1024，顺手清理所有过期窗口记录）；
  3. 当前未完成认证握手计数 `Interlocked.Increment(_pendingHandshakes) > 16`（超额后立刻减回并拒绝）。
- 未认证握手在 `hello` 交换通过后才将 `_pendingHandshakes` 减 1（`handshaking = false`），防止恶意连接在完成握手前耗尽 16 个未认证名额。

### 5.2 握手帧封装与超时

- 握手阶段所有消息在线上的封装为：**`uint32_be(内容长度) || 内容字节`**。
- 接收方读取 4 字节大端长度后，**必须校验长度精确等于期望值**（A 为 85、B 为 117；电脑作为服务端只读 B，长度不是 117 立即断开），然后循环读取直到读满（处理 TCP 半包/粘包，不能用一次 `Read` 的结果直接当完整帧）。
- **5 秒总超时**：从开始握手起启动一个 5 秒取消令牌（CancellationToken），覆盖以下三步：
  1. 电脑发送 `A` 并接收校验 `B`；
  2. 电脑完成 ECDH 与派生后发送 `K`；
  3. 电脑发送加密的首条 `hello` 并收到校验客户端加密的首条 `hello`（见 6.2）。

### 5.3 握手内容格式（电脑 = 服务端 S，手机 = 客户端 C）

以下 `A`、`B` 均指**不含 4 字节长度前缀的内容本身**（计算 MAC 和哈希时不要拼入长度前缀）：

```text
A (S → C, 85 字节):
  offset 0:  4 字节  ASCII "IFS3"            (49 46 53 33)
  offset 4:  65 字节 服务端临时公钥 Qs（SEC1 未压缩点格式，见下）
  offset 69: 16 字节 服务端随机数 ns

B (C → S, 117 字节):
  offset 0:  4 字节  ASCII "IFC3"            (49 46 43 33)
  offset 4:  65 字节 客户端临时公钥 Qc（SEC1 未压缩点格式）
  offset 69: 16 字节 客户端随机数 nc
  offset 85: 32 字节 mac_C = HMAC-SHA256(key=auth, data="C" || A || B[0..85])
             // 注意："C" 是 1 字节 ASCII (0x43)，与 A 全部 85 字节、B 的前 85 字节直接拼接，无分隔符

K (S → C, 36 字节):
  offset 0:  4 字节  ASCII "IFK3"            (49 46 4B 33)
  offset 4:  32 字节 mac_S = HMAC-SHA256(key=auth, data="S" || A || B)
             // 注意：这里拼的是完整 B（全部 117 字节，含 mac_C）
```

**公钥与 ECDH 规则**：

- 曲线：**NIST P-256（secp256r1 / prime256v1）**。
- 公钥编码（65 字节）：`0x04 || X(32字节大端，不足左侧补0) || Y(32字节大端，不足左侧补0)`。
- 公钥校验：长度必须为 65、首字节必须为 `0x04`，且点 `(X, Y)` 必须在 P-256 曲线上（椭圆曲线方程校验，拒绝小阶/无效点攻击），否则握手失败断开。
- 共享秘密 `Z`：`ECDH(本方临时私钥, 对方公钥)` 的 **原始输出（原始 X 坐标，32 字节大端）**，不要先做一次 SHA256 再参与下一步。

**会话密钥派生**：

```text
prk  = HMAC-SHA256(key = auth, data = Z)
th   = SHA-256(A || B)                       // 对完整 A(85B) 与完整 B(117B) 拼接做 SHA256，32 字节
c2s  = HMAC-SHA256(key = prk, data = "c2s" || th)   // "c2s" 为 3 字节 ASCII (63 32 73)
s2c  = HMAC-SHA256(key = prk, data = "s2c" || th)   // "s2c" 为 3 字节 ASCII (73 32 73)
```

- **方向绑定（非常重要）**：
  - 电脑（服务端 S）：**发送密钥 = `s2c`，接收密钥 = `c2s`**。
  - 手机（客户端 C）：**发送密钥 = `c2s`，接收密钥 = `s2c`**。

---

## 6. 会话加密信道（SecureChannel）与 `hello` 交换

### 6.1 SecureChannel（AES-256-GCM，隐式计数器 nonce）

握手完成后，连接上的一切应用层消息均通过该信道加密。

- 算法：AES-256-GCM，密钥 32 字节（`c2s` 或 `s2c`），认证标签 `tag` 固定 **16 字节**，附加认证数据 **AAD = ASCII `"IFBS3"`**（5 字节：`49 46 42 53 33`）。
- **Nonce（12 字节）**：`00 00 00 00 || uint64_be(ctr)`（前 4 字节全 0，后 8 字节为 64 位无符号整数的大端表示）。
  - 发送方向维护独立计数器 `sendCtr`（初值 `0`），接收方向维护独立计数器 `recvCtr`（初值 `0`）。
  - **Nonce 不随帧发送**（通信双方靠相同的隐式计数器约定同步）。
  - 每次成功 `Seal` 后 `sendCtr++`。每次 `Open` **只有认证标签校验成功**后才执行 `recvCtr++`；解密失败时 `recvCtr` 不变并返回失败（本实现收到解密失败直接断开整个 TCP 连接）。
  - 推论：该信道**不允许丢帧、乱序、重放或插入任何未加密帧**，任何一帧出错即整条连接作废。
- **线上字节布局**：
  - `Seal` 输出：`ciphertext || tag(16)`（与 Java/Android `AES/GCM/NoPadding` 的密文后接 tag 布局一致）。
  - TCP 帧：`uint32_be(Seal输出长度) || Seal输出`，其中 `Seal输出长度 = 明文长度 + 16`。
  - 读取限制：长度字段 `n` 必须满足 `16 <= n <= 24MB`（`MaxFrame`），否则关闭连接。长度前缀本身是**明文未加密**的。
- **并发铁律**：发送时必须将「读取 `sendCtr` → AES-GCM 加密 → 递增 `sendCtr` → 写入 4 字节长度 → 写入密文 → Flush」放在**同一把写锁内**完成。否则两个并发发送任务会出现计数器与 TCP 字节序错位，导致对方 GCM 校验立刻失败断线。

### 6.2 加密信道内的 `hello` 握手（证明钥匙归属 + 绑定会话随机数）

> **注意区分两组随机数**：帧 `A`/`B` 里的 `ns`/`nc` 是 ECDH 握手的随机数，只参与抗重放；下面 `hello` 里的 `s`/`c` 是**另外生成**的 Base64 会话随机数，用于后续每一帧的身份绑定检查。

1. 电脑在接受 TCP 时生成 `SNonce = Base64(16字节随机数)`（24 字符字符串）。
2. ECDH 握手完成后（5 秒超时窗口内），电脑通过**加密信道**发送第一条消息（明文编码规则见第 7 节）：

```json
{
  "op": "hello",
  "s": "<SNonce，Base64字符串>",
  "from": "<电脑deviceId，如 pc8370b01f52>",
  "name": "<电脑显示名>",
  "plat": "windows",
  "ver": 2,
  "hist": 1,
  "pins": "<置顶摘要Digest字符串，未开启/无则为 null>"
}
```

3. 手机收到后通过加密信道回复它的首条消息，也必须是 `op = "hello"`，典型字段：

| 字段 | 类型 | 含义与电脑端处理规则 |
| --- | --- | --- |
| `s` | string | **必须严格等于**电脑的 `SNonce`（证明对方确实持有刚协商出的会话钥匙且读对了流），不等立即断开 |
| `c` | string | 手机生成的会话随机数（Base64），必须非空，电脑存为 `CNonce` |
| `name` | string | 手机显示名，缺失默认 `"手机"`（若名册里已有改名记录，优先用名册名） |
| `from` | string | **连接号 `ConnId`**（这条连接的标识） |
| `host` | string? | 可选主设备号（iOS 主 App 与键盘扩展区分用）。仅当 `host` 非空、不等于 `ConnId`、长度 `<= 32`、且全为 ASCII 字母或数字时，设备号 `DeviceId = host`；否则 `DeviceId = ConnId` |
| `ver` | int | 协议版本：`ver >= 2` 表示支持 `peers` 设备表消息 |
| `plat` | string | 平台标识，默认 `"android"` |
| `hist` | int | `hist >= 1` 表示对方认识 `op = "hist"`（只进历史不强制换剪贴板的消息）；不支持时电脑不给它发 `hist` |
| `pins` | string? | 手机端置顶文档摘要（`null` 表示未启用/不支持置顶同步） |

4. 双向 `hello` 校验通过后：
   - 标记握手完成（释放未认证握手名额），将会话加入 `_sessions`。
   - 更新设备名册（`DeviceRegistry.Upsert(DeviceId, PeerName, plat)`；若 `ConnId != DeviceId`，删除名册中旧的 `ConnId` 条目）。
   - 关闭同一 `ConnId` 的旧连接（手机切网重连时，避免向已死的半开旧连接发送而白等 ACK 超时；原代码对正在收发大文件的旧连接除外，纯剪贴板实现可直接关闭同 `ConnId` 旧连接）。
   - 检查 `pins`：若 `s.Pins != null` 且电脑置顶同步开启且 `s.Pins != 电脑PinDoc.Digest`，先向该会话发送一次 `pins`（见第 11 节）。
   - 执行连接补发（见第 10.4 节）与 `peers` 设备表广播。
5. **稳态读循环**（直到断开）：
   - 每读出一帧解密后的消息 `m`，首先检查 `m.Str("s") == ss.SNonce && m.Str("c") == ss.CNonce`（即**每一条业务消息都必须带 `s` 和 `c` 字段**），不相等立即断开连接。
   - 任何合法消息都会刷新该设备的局域网活跃时间。
   - 单条消息读取设置 **150 秒超时**：150 秒内没有任何完整帧到达则断开（手机正常每 25 秒打字时 / 90 秒键盘收起时发心跳 `ping` 或业务消息）。
   - 会话结束时：从 `_sessions` 移除、关闭 `TcpClient`、释放加密信道资源、更新名册 `LastSeenMs`、向其余 `ver >= 2` 会话广播新的 `peers`。

---

## 7. 应用层明文消息格式（ClipMessage）

### 7.1 单条消息编码

```text
明文 = UTF8编码的JSON对象字符串 || 0x0A ('\n' 换行符) || Body 原始字节
```

- JSON 至少包含 `"op"` 字段。JSON 内键顺序不影响互操作（握手 MAC 只覆盖二进制 `A`/`B`，不覆盖 JSON）。
- 编码时值为 `null` 的字段在 C# 中写为 JSON `null`（例如 `"file":null`、`"pins":null`）；其他语言实现写 `null` 或直接省略该键均可被接收方正确解析（读取约定见下）。
- **解码规则**：
  - 在字节数组中查找**第一个** `0x0A` 字节的位置 `nl`；若 `nl <= 0`（没有换行或换行在第 0 字节）则解析失败。
  - `plain[0..nl]` 按 UTF-8 解码并解析为 JSON 对象（解析失败返回 null）。
  - `plain[nl+1..]` **全部**作为 Body 字节（Body 内可以包含任意二进制字节与换行，绝不能按多行拆分或按最后一个换行拆）。
- **类型读取容错**：
  - `Str(key)`：仅当该键存在、且 JSON 值是字符串时返回该字符串，否则返回 null（因此 `null` 或非字符串都会被当成 null）。
  - `Long(key)`：仅当该键存在、且 JSON 值是整数数字时返回该整数，否则返回 `0`（字符串形式的数字不会被自动转换）。

### 7.2 局域网消息类型全集（仅剪贴板同步相关）

除第一条 `hello` 外，服务端发出的每条消息（及手机发来的每条消息）都会自动注入 `"s": SNonce, "c": CNonce` 两个字段。

| `op` | 方向 | 关键 JSON 字段 | Body | 行为说明 |
| --- | --- | --- | --- | --- |
| `hello` | 双向各一次 | 服务端：`s, from, name, plat="windows", ver=2, hist=1, pins`；客户端：`s(回显SNonce), c(CNonce), from(ConnId), host?, name, ver, plat, hist, pins` | 空 | 会话建立与能力协商，见 6.2 |
| `clip` | 双向 | `id, mime, ts, from, name, file?(null或文件名), quiet?(可选整数1), s, c` | 文字 UTF-8 / 图片字节 / 文件字节 | 剪贴板内容，默认应写入对方系统剪贴板并记入历史 |
| `hist` | 双向 | 同 `clip` | 同 `clip` | **只进对方剪贴板历史**（手机截图用此语义）；只有对方在 `hello` 中声明 `hist>=1` 时才可以发送；在本机电脑端是否写剪贴板还受 `ClipScreenshotToClipboard` 开关控制 |
| `ack` | 双向 | `id`（收到内容的 id）, `s, c` | 空 | 收到 `clip` 或 `hist` 时，接收方**先回 `ack`** 再执行本地应用逻辑（见源码：`await SendAsync(...ack...)` 后才 `ApplyRemoteClip`）。电脑收到匹配 `id` 的 `ack` 会完成对应的待确认任务 |
| `ping` | 双向 | `s, c` | 空 | 收到后回复 `op="pong"` |
| `pong` | 双向 | `s, c` | 空 | 心跳响应；收到后只需满足 `s/c` 校验并刷新活跃时间，无额外动作 |
| `bye` | 双向 | `s, c` | 空 | 收到后优雅关闭连接并进入清理流程 |
| `syncreq` | 手机 → 电脑 | `last`（手机最后收到的内容 id）, `latest`（可选整数，=1 有特殊含义）, `s, c` | 空 | 手机请求重发错过的历史，详见 10.4 |
| `peers` | 电脑 → 手机 | `op, s, c`（无其他头字段） | UTF-8 JSON 数组字符串 | 设备表广播，仅发给 `ver >= 2` 会话，见第 12 节 |
| `rename` | 手机 → 电脑 | `id`（要改名的设备 id）, `name`（新名字）, `s, c` | 空 | 修改指定设备（手机自身、电脑或其他手机）的显示别名，更新名册并广播 `peers`，见第 12 节 |
| `pins` | 双向 | `s, c` | `PinDoc` 的 UTF-8 JSON | 剪贴板置顶文字同步文档，见第 11 节 |

> 未列出的 `op`（如文件传输相关 `op`）在纯剪贴板实现中直接忽略即可，不影响会话存活（仍需满足 `s`/`c` 校验）。

---

## 8. Windows 剪贴板监听、读取与写入（平台层核心）

### 8.1 剪贴板变更监听

- **消息窗口**：创建纯消息窗口（WinForms `NativeWindow`，`CreateParams { Caption = "IfboardClipSync", Parent = new IntPtr(-3) }`，`Parent = -3` 即 Win32 `HWND_MESSAGE`），调用 Win32 `AddClipboardFormatListener(hwnd)` 订阅剪贴板格式更新。
- **消息处理**：窗口过程拦截 `WM_CLIPBOARDUPDATE`（消息号 `0x031D`）。
- **防抖合并**：收到通知后在 UI 线程重置一个 200ms 的 `DispatcherTimer`（Background 优先级，`Tick` 触发时先 `Stop` 再执行 `ReadLocalClipboard()`），实现连续通知合并。窗口销毁前调用 `RemoveClipboardFormatListener(hwnd)` 并销毁句柄。

### 8.2 自写抑制与防回环（三层防护，缺一不可）

Windows 把程序自己写入的内容也会通过 `WM_CLIPBOARDUPDATE` 通知回来，而且**图片从剪贴板读回时会重新编码，直接比对字节/像素不可靠**。代码采用以下三层机制：

1. **剪贴板序号精确匹配（主防线）**：
   - 每次本程序写剪贴板（含敏感文本、历史面板选中写回）后，立刻调用 Win32 `GetClipboardSequenceNumber()`，把当前全局剪贴板序号存入静态变量 `_ownSequence`。
   - 每次监听到变化准备读取时，第一步先检查：`GetClipboardSequenceNumber() == _ownSequence` → 直接返回，不读不写不发送。
2. **内容哈希 10 秒兜底（防第三方剪贴板工具原样重写）**：
   - 定义内容哈希 `HashOf(mime, data)` = `SHA256( UTF8(mime + "\n") || data )` 的**大写十六进制字符串**（`Convert.ToHexString` 默认输出大写；只要全程序统一函数生成与比较即可自洽）。
   - `MarkOwnWrite(hash)` 同时设置 `_ownHash = (hash, UtcNow + 10秒)`。
   - 读取并编码得到内容后，若 `hash == _ownHash` 且当前 UTC 时间还在 10 秒有效期内 → 跳过。作用：当其他剪贴板管理软件在我们写入后立刻原样重写一遍剪贴板（序号变了但内容没变）时，不再触发外发；超过 10 秒后用户主动复制相同内容则正常同步。
3. **最近一次写入指纹 `_lastWriteSeq` + `_lastWriteHash`**：
   - 每次写入成功时也记录 `_lastWriteSeq = _ownSequence`、`_lastWriteHash = hash`。
   - 在远端内容真正落剪贴板前（`ApplyClipboardNow`），若当前系统剪贴板序号 `seq == _lastWriteSeq` 且算出的内容 `hash == _lastWriteHash`，直接跳过本次写入（日志记 `skip apply ...: already on clipboard`），防止同一内容被重复贴进剪贴板。

> **已废弃方案警示**：早期曾试图用「远端图片按解码后像素内容去重」来消除重复写入现象，后来已彻底移除。原因：那会误伤用户真的再次复制同一张图的正常需求，且没有触及根因。真正的重复通知根因是下一节的 `SetDataObject(copy: true)`。

### 8.3 单次剪贴板写入与内存持有（重点踩坑与最终方案）

**根因复盘**：WinForms 的 `Clipboard.SetDataObject(dobj, true)`（`copy: true`）内部先执行 `OleSetClipboard`，紧接着执行 `OleFlushClipboard`。这一组合在 Windows 上会**连续发出两次 `WM_CLIPBOARDUPDATE`**——尽管只写入了一次数据，任何监听剪贴板的程序（包括本程序自己的监听器，以及观察系统剪贴板的外部工具）都会看到两次剪贴板更新。

**最终方案（重构时必须照做）**：

1. 运行时写入一律调用 **`Clipboard.SetDataObject(dobj, false)`（`copy: false`）**：只调用 `OleSetClipboard`，只产生一次通知，且剪贴板数据的所有权归本进程，因此**必须由本进程在内存里长期持有数据对象**。
2. 用静态字段持有最近一次写入的资源：`_heldClipObject (DataObject)`、`_heldClipBitmap (Bitmap)`、`_heldClipPng (MemoryStream)`。每次写入新内容后，替换静态引用并 **Dispose 旧的 `Bitmap` 和 `MemoryStream`**（防止 GDI 句柄与非托管位图内存泄漏）。
3. 进程完全退出前（`OnExit`），调用 `FlushHeldClipboard()`：对持有的 `_heldClipObject` 执行一次 `Clipboard.SetDataObject(obj, true)`（触发 `OleFlushClipboard` 把数据真正拷贝交给 Windows 系统剪贴板），随后清空静态引用并释放 `Bitmap` 和流。**漏掉这一步会导致：只要进程退出，用户还没粘贴的剪贴板内容就随之消失了！**

### 8.4 各数据类型的剪贴板读写映射

**读取本地剪贴板 `ReadLocalClipboard()`（在 UI 线程读取对象，后台线程编码/哈希/发送）**：

- 最多重试 4 次：捕获 OLE `ExternalException`（剪贴板正被其他程序占用）时 `Thread.Sleep(50)` 后重试；其他异常直接放弃本次读取。
- 格式判定优先级（自上而下，命中即停）：
  1. `DataFormats.UnicodeText`：取 `string t`，非空则 `UTF8.GetBytes(t)`，`mime = "text/plain"`；空字符串直接忽略。
  2. 自定义格式 `"PNG"`：取 `MemoryStream` 得到原始 PNG 字节，`mime = "image/png"`（优先于通用位图，保留无损原始字节避免重编码）。
  3. `Clipboard.ContainsImage()` 为 true：`Clipboard.GetImage()` 取出图像，复制成独立 `new Bitmap(img)`，后台用 `ImageFormat.Png` 编码成字节流，`mime = "image/png"`。
  4. `DataFormats.FileDrop`：取 `string[] paths`（非空数组），转后台文件复制处理（见 8.6）。
  5. 其他格式：直接忽略（如纯 HTML、RTF、音频流等未支持格式）。

**写入剪贴板（必须在 UI 线程）**：

- **文字**：新建 `DataObject`，`SetData(DataFormats.UnicodeText, false, text)` → `SetClipboardObject(dobj)`。
- **图片**（`mime.StartsWith("image/")`）：先用 `MemoryStream(data)` 创建 `Image.FromStream` 再克隆为独立 `Bitmap`（避免 `Stream` 释放后 `Image` 失效）。`dobj.SetData(DataFormats.Bitmap, true, bmp)`（第三个/第二个参数 `autoConvert: true`）；若 `mime == "image/png"`，额外执行 `dobj.SetData("PNG", false, pngMemoryStream)` 把未重编码的原始 PNG 字节一并放入剪贴板。调用 `SetClipboardObject(dobj, bmp, png)`。
- **文件路径**：`dobj.SetData(DataFormats.FileDrop, false, new string[]{ savedPath })` → `SetClipboardObject(dobj)`。写入的是保存到电脑磁盘后的本地路径字符串，而不是远端原始路径。
- 所有写入同样最多 4 次尝试，遇 `ExternalException` 间隔 50ms 重试。

### 8.5 敏感剪贴板内容隔离（配对码等）

Windows 定义了三个剪贴板元数据格式，用来告知监听工具/系统历史「不要收录我」：

| 格式名 | 数据内容（`MemoryStream`） | 作用 |
| --- | --- | --- |
| `ExcludeClipboardContentFromMonitorProcessing` | 空字节数组（`Length = 0`） | 剪贴板监听工具忽略此项（本程序遇到也跳过） |
| `CanIncludeInClipboardHistory` | 4 字节小端整数 `0`（`BitConverter.GetBytes(0)`） | 不进入 Windows Win+V 剪贴板历史 |
| `CanUploadToCloudClipboard` | 4 字节小端整数 `0` | 不上传到微软云剪贴板 |

- **读取时**：检查 `IsSensitiveClipboardObject(dobj)`——只要 `ExcludeClipboardContentFromMonitorProcessing` 存在，或者后两者存在且其 `MemoryStream` 长度 ≥4 且前 4 字节读出的 Int32 等于 0，即判定为敏感内容，**不记录历史、不外发同步**。探测自定义格式时若抛 COM 异常，捕获后按普通内容处理。
- **复制配对码时（`CopySensitiveText`）**：同时写入 `UnicodeText`（`autoConvert: true`）与上述三个格式（后两个 `autoConvert: false`），用 `SetClipboardObject`（copy:false）写入，并调用 `MarkOwnWrite(HashOf("text/plain", utf8(text)))`。因此配对码既不会进系统 Win+V 历史，也不会触发本机历史记录或同步到手机。

### 8.6 复制文件（`FileDrop`）的局域网处理（剪贴板内容维度）

当用户在资源管理器复制文件时：

- 若剪贴板同步当前处于激活状态（`ClipSyncActive`）：
  - 只处理传入路径的**前 5 个**（`MaxFilesPerCopy`）。其余超出 5 个的部分计入跳过数量。
  - 对每个路径取 `FileInfo`：文件夹（`fi.Exists == false`）、0 字节文件、或大小 `> 16MB`（`MaxLanItem`）的文件**不发送文件字节**；但若是真实存在的超限文件（`fi.Exists && fi.Length > MaxLanItem`），仍会向本地 `ClipHistory` 添加一条只含路径（`Data = []`, `FilePath = fi.FullName`）的历史条目。
  - 合规文件读取全部字节 `bytes`：计算 `hash = HashOf("file", bytes)`，若命中 10 秒内的 `IsOwnHash(hash)` 则跳过（防止刚从手机接收保存并放进剪贴板的文件又被当成新复制发回手机）。
  - 加入本地 `ClipHistory`（记路径与文件名映射出的 mime），并构造消息项 `ClipItem`：
    - `op = "clip"`（普通文件按剪贴板内容同步，手机端会接收处理）
    - `file` = `SafeFileName(fi.Name)`（净化后的纯文件名）
    - `mime` = `MimeOfFile(fi.Name)`（按扩展名小写匹配，见下表）
    - `Data` = 文件完整字节，`From` = 本机 `deviceId`
  - 进入普通发布流程（加入 `_history` 补发缓存并发送给在线手机）。若 `_latest` 已是本机刚发的同文件（`From == 本机 && File != null && HashOf("file", Data) == hash`）则不重复外发。
- 若同步未激活：只把前 5 个真实存在的文件按路径记入本地历史面板，不外发。
- `SafeFileName(raw)` 净化规则（防 `..\` 路径穿越）：
  1. 把 `\` 全部替换为 `/`，只取最后一个 `/` 之后的部分；
  2. 将 Windows 文件名非法字符及 ASCII `< 32` 的控制字符替换为 `_`；
  3. 整体 `.Trim()`，再去掉开头的 `.`（`TrimStart('.')`）以及末尾的 `.` 和空格（`TrimEnd('.', ' ')`）；
  4. 截断到最长 **120 个字符**；若结果为空字符串，返回 `"file"`。
- `MimeOfFile(name)` 扩展名映射：

| 扩展名（小写） | MIME |
| --- | --- |
| `.txt` `.log` `.md` | `text/plain` |
| `.pdf` | `application/pdf` |
| `.zip` | `application/zip` |
| `.png` | `image/png` |
| `.jpg` `.jpeg` | `image/jpeg` |
| `.gif` | `image/gif` |
| `.webp` | `image/webp` |
| `.mp3` | `audio/mpeg` |
| `.mp4` | `video/mp4` |
| `.apk` | `application/vnd.android.package-archive` |
| `.doc` | `application/msword` |
| `.docx` | `application/vnd.openxmlformats-officedocument.wordprocessingml.document` |
| `.xls` | `application/vnd.ms-excel` |
| `.xlsx` | `application/vnd.openxmlformats-officedocument.spreadsheetml.sheet` |
| `.ppt` | `application/vnd.ms-powerpoint` |
| `.pptx` | `application/vnd.openxmlformats-officedocument.presentationml.presentation` |
| 其他 | `application/octet-stream` |

---

## 9. 开关语义与内容过滤规则

### 9.1 开关层级与实际生效公式

`Features.ClipSyncActive(settings)`（剪贴板同步是否实际激活，决定本机复制是否外发、收到的远端内容是否写入）：

```text
ClipSyncActive = settings.SyncFeatureEnabled
              && settings.ClipboardFeatureEnabled
              && settings.ClipboardSyncEnabled
              && IsPaired                     // ClipPairProtected 能被本机 DPAPI 解开
```

> **独立版特有的启动行为**：`App.InitSync()` 在每次程序启动时会强制把 `SyncFeatureEnabled`、`ClipboardFeatureEnabled`、`ClipboardSyncEnabled` 三项都设为 `true` 并写回 `settings.json`。因此：
> - 用户在界面里关掉 `ClipboardSyncEnabled` 或用快捷键关闭同步后，**本次进程生命周期内有效**（网络服务停止、本机剪贴板监听停止）；
> - 但如果用户**完全退出并重新启动应用**（包括重启系统后自启），剪贴板同步会被强制重新开启。重构时如果不想保留这一「重启强制开启」行为，可改为尊重持久化的 `ClipboardSyncEnabled`，但这是原独立版的真实行为，特此标明。

### 9.2 两个专用剪贴板开关的精确语义

这两个开关**都必须保留**，语义互不重叠：

| 配置字段 | 界面语义 | 默认值 | 精确生效位置与行为 |
| --- | --- | --- | --- |
| `ClipScreenshotToClipboard` | 手机截图是否写进电脑剪贴板 | `true`（开启） | 收到远端消息时判断 `hist = (op == "hist")`；`shotToClipboard = hist && ClipScreenshotToClipboard`。当 `op == "hist"` 且该开关为 `false` 时，截图**仍进入电脑剪贴板历史（`ClipHistory`）**，但**不写入 Windows 当前剪贴板**，状态栏提示「已收到XX的截图，在剪贴板面板里」。若开关为 `true`，截图按普通内容走写入流程。注意：此开关只影响 `op="hist"`，普通 `op="clip"` 图片消息不受它控制 |
| `ClipConnectLatestOnly` | 手机连接电脑时仅同步最新一条剪贴板历史 | `true`（开启） | 作用于电脑**向手机**补发错过的历史的场景（连接建立后的补发、以及非 `latest=1` 的 `syncreq` 补发）。当待补发过滤列表条数 `> 1` 时，只取最后一条（最新的一条）发送；关闭时把过滤后的全部错过记录按 60ms 间隔逐条补发给手机。**不影响手机主动点「同步剪贴板」（`syncreq` 且 `latest=1`）拉取最近几条非截图内容的行为** |

> **关于「复制图片文件是否同步到手机」的口径说明**：历史上曾加过一个拦截 `FileDrop` 图片文件的开关，后来已按用户要求删除（上游手机端已自行处理该能力）。当前代码中**没有**单独的「图片文件同步开关」。纯局域网文档以第 9.2 节的两个开关为准，不要再实现第三个图片文件开关。

### 9.3 同步总开关切换时的副作用（源码真实行为）

`App.SetClipboardSyncEnabledAsync(enabled, notify)` 是界面复选框与全局切换快捷键的统一入口：

- 修改 `settings.ClipboardSyncEnabled` 并保存。
- 开启（`true`）：调用 `SetLocalMonitor(true)` 开启本机剪贴板监听；若已配对且 `ClipSyncActive` 为真，先 `ClipboardSyncService.Stop()` 再 `await ClipboardSyncService.StartAsync()` 重启整个同步网络服务。
- 关闭（`false`）：调用 `ClipboardSyncService.Stop()` 停止 TCP/UDP/所有会话，并调用 `SetLocalMonitor(false)` **停掉本机剪贴板监听**。
  - 注意：源码中 `SetLocalMonitor` 的注释写着「本机剪贴板监听只跟剪贴板总开关走」，但 `SetClipboardSyncEnabledAsync(false)` 实际上把监听也关了。重构时建议明确选择：若希望关掉同步后仍能本地查看复制历史，关闭同步开关时只停网络服务、保留本地监听（与注释一致）；若要 100% 复刻当前 exe 行为，则同步关闭即停监听。
- 若 `notify = true`（快捷键触发时传 true，界面勾选也可触发），弹出 **Windows 系统 Toast 通知**（标题固定 `"Ifboard 剪贴板同步"`）：
  - 开启且已配对：`剪贴板同步已开启`
  - 开启但未配对：`剪贴板同步已开启（尚未配对）`
  - 关闭：`剪贴板同步已关闭`

---

## 10. 局域网收发流程、防重复与补发策略

### 10.1 数据结构

**`ClipItem`（网络与重发缓存中的内容项）**：

```text
Id   : string        // 内容编号：RandomNumberGenerator.GetBytes(8) 转小写 hex，即 16 个 hex 字符
Mime : string        // "text/plain"、"image/png" 或文件映射 MIME
Data : byte[]        // 正文原始字节
Ts   : long          // Unix 毫秒时间戳
From : string        // 最初来源设备的 deviceId
Name : string?       // 来源设备显示名（转发时保留原手机的名字）
File : string?       // 文件名（仅 FileDrop 或远端带 file 字段的消息有值，否则 null）
Hist : bool          // true 时对外发送 op = "hist"，否则 op = "clip"
```

> 更正记号：`NewId()` 的实现是 `RandomNumberGenerator.GetBytes(8)` 转小写 hex，即 **16 个 hex 字符**。每次本机新生成复制内容用 `NewId()`；**转发其他设备内容时必须沿用原 `id`**。

**会话 `Session`（与纯局域网剪贴板相关的字段）**：

- `Client (TcpClient)`、`Stream (NetworkStream, NoDelay=true)`、`Channel (SecureChannel)`
- `SNonce`、`CNonce`（Base64 字符串，后续每帧校验用）
- `PeerName`（默认 `"手机"`）、`DeviceId`、`ConnId`（见 6.2 `host` 归并规则）
- `Ver`（`hello.ver`，默认 0）、`Plat`（默认 `"android"`）、`Hist`（`hello.hist >= 1`）、`Pins`（`hello.pins`，可空）
- `WriteLock`（信号量 1,1，序列化加密与发送）
- `PendingAcks`：`ConcurrentDictionary<string, TaskCompletionSource>`，键为内容 `id`，值为等待回执的异步任务源。

### 10.2 本机复制 → 外发流程

在 `ReadLocalClipboard()` 的后台任务里（已通过序号与 10 秒 hash 自写检查）：

1. 若字节长度为 0 或 > 16MB（`MaxLanItem`），直接丢弃。
2. 计算 `hash = HashOf(mime, bytes)`，检查 `IsOwnHash(hash)` 跳过。
3. 调用 `CancelPendingClipboardApply()`（递增 `_pendingApplyVersion`）：**用户刚在本机复制了新内容，立刻作废所有正在 250ms 安静期里排队等待写入剪贴板的远端内容**，防止本机新复制被晚到的远端历史覆盖。
4. 创建 `item = ClipItem(NewId(), mime, bytes, NowMs(), 本机deviceId)`，并加入本地历史 `ClipHistory.Add(...)`（此时历史面板立即可见，无论同步开关是否打开，只要监听开着就会记）。
5. 若 `Current == null` 或 `!Features.ClipSyncActive()`：到此为止，只记本地历史，不外发。
6. 若 `_latest != null && _latest.From == 本机deviceId && HashOf(_latest.Mime, _latest.Data) == hash`：内容与刚发过的本机最新内容完全相同，不重复外发（但仍已更新到历史列表）。
7. 更新 `_latest = item`，加入重发缓存 `AddHistory(item)`（规则见 10.4），执行 `PublishLocalAsync` 纯局域网版：
   - 向所有当前 `_sessions` 中的会话调用 `SendToSessionsAsync(item, excludeDevice: null)`。

**`SendToSessionsAsync`（向在线会话发送并等待 ACK）**：

- 遍历会话快照，跳过条件：
  - `excludeDevice != null` 且 `(s.DeviceId == excludeDevice || s.ConnId == excludeDevice)`（排除来源手机，防止回环发回给来源设备本身）；
  - `item.Hist && !s.Hist`（对方不支持只进历史的消息格式，绝不发送 `hist`）。
- 对每台目标会话：
  - 创建 `TaskCompletionSource` 并存入 `s.PendingAcks[item.Id]`（注意：若同一 `id` 并发重发会覆盖同键，单条发布路径是顺序 await 的，重连补发不登记 `PendingAcks`——补发走的是只发不等 ack 的 `SendClipAsync`）。
  - 构造 `SessionMsg`：`op = item.Op`，字段 `id, mime, ts, from, name (item.Name ?? 电脑DeviceName), file (item.File)`，Body = `item.Data`，并自动带上 `s = s.SNonce, c = s.CNonce`。通过 `SendAsync`（加 `WriteLock` 加密发送）发出。
  - 等待 ACK 任务完成，超时 **2500ms**。
  - 收到 `op="ack"` 且 `m.Str("id")` 匹配：从 `s.PendingAcks` 找到对应 `TaskCompletionSource` 并 `TrySetResult()`，视为送达（`sent++`）。
  - 超时或发送抛异常：记录日志（超时记 `no ack`），直接 `s.Client.Dispose()` 关闭该连接（触发读循环退出清理），保证下次不再往这条疑似切网/死掉的半开连接发送。**这就是「为什么手机切到流量后必须靠 ACK 超时判断断线，而不能只看 TCP Write 成功」**——TCP 写进内核缓冲区不会立刻报错。

### 10.3 远端内容接收与落地判定树（`ApplyRemoteClip`）

收到 `op == "clip"` 或 `"hist"` 时，会话循环**先发送 `ack`**（字段 `id = m.Str("id")`，仅当 `id` 非空），然后调用 `ApplyRemoteClip(m, s.PeerName, viaDav: false, viaRelay: false, applyToClipboard: true)`：

精确伪代码如下（纯局域网版，`applyToClipboard` 来自上层批量入口，局域网会话内调用恒为 `true`）：

```text
1. if (!Features.ClipSyncActive()) return                     // 同步开关关了：直接丢弃，连本地历史也不加
2. id   = m.Str("id")
   mime = m.Str("mime") ?? "text/plain"
   body = m.Body
   if (id 为空 || body.Length == 0 || body.Length > 16MB) return
3. if (!_seenIds.TryAdd(id, NowMs())) return                  // id 已见过（另一通道/重连/其他手机转发来过）：直接丢弃
   TrimSeen()                                                 // _seenIds.Count >= 512 时按值(首次记录时间戳)升序删除前 256 条

4. hist   = (m.Op == "hist")
   quiet  = (m.Long("quiet") == 1)                            // 发送方标记「同一次复制多条里的非最后一条」，只进历史
   shotToClipboard = hist && AppSettings.ClipScreenshotToClipboard
   takeClipboard   = (!quiet) && applyToClipboard && (!hist || shotToClipboard)
   _lastRemoteChangeUtc = UtcNow

5. from = m.Str("from") ?? ""
   file = (m.Str("file") != null) ? SafeFileName(m.Str("file")) : null
   relay = ClipItem(id, mime, body, m.Long("ts"), from, DeviceRegistry.NameOf(from) ?? m.Str("name"), file, hist)

6. savedPath = null
   if (file != null):
       try savedPath = SaveReceivedFile(file, body)           // 落盘到 下载\Ifboard，规则见 8.6 补充
       catch 记录日志并提示保存失败
   AddHistory(relay)                                          // 加入内存重发缓存 _history（含转发来的内容，方便新上线的其他手机补收）
   if (file == null || savedPath != null):                     // 文件必须成功落盘才记入本地历史；文字/图片直接记
       ClipHistory.Add(id, mime, file != null ? [] : body, savedPath, from, relay.Name ?? peer, m.Long("ts") > 0 ? m.Long("ts") : NowMs())

7. 后台异步执行多设备转发（不阻塞当前处理）：
       SendToSessionsAsync(relay, excludeDevice: from)        // 发给除来源 from 之外的所有在线手机，保留原 id、from、ts
       // 纯局域网实现无需任何云端上传分支

8. if (hist && !takeClipboard):
       状态提示「已收到{peer}的截图，在剪贴板面板里」；return     // 只进历史，不动当前剪贴板
   if (!takeClipboard):                                       // quiet == 1 或上层指定只进历史
       return
9. QueueClipboardApply(PendingClipApply(mime, body, file, savedPath, peer, hist, m.Long("ts"), relay))
```

**收到文件落盘目录与重名规则（`SaveReceivedFile`）**：

- 目录：调用 Win32 `SHGetKnownFolderPath(FOLDERID_Downloads = 374DE290-123F-4565-9164-39C4925E467B, ...)` 获取系统真实「下载」目录（支持用户改过下载目录的情况），失败回退 `%USERPROFILE%\Downloads`；最终保存目录为该目录下的 `Ifboard\` 子文件夹（自动 `CreateDirectory`）。
- 文件名冲突循环（最多尝试 1000 次，索引 `i` 从 0 到 999）：
  - `i == 0` 候选路径为 `Ifboard\<name>`，否则为 `Ifboard\<stem> (<i>)<ext>`（例如 `a (1).png`）。
  - 若候选文件已存在：比较其文件长度是否等于 `body.Length` 且逐字节内容完全相同——**若完全相同则直接复用该路径返回**（不重复写盘），否则继续试下一个 `i`。
  - 若候选文件不存在：写入字节并返回该路径。
- 由于本地历史里存的是 `savedPath`，且写入剪贴板用的是 `FileDrop`（`savedPath`），用户在电脑粘贴的就是落盘后的真实文件。

### 10.4 250ms 合并防抖与写入执行

- `QueueClipboardApply(pending)`：在 `_pendingApplyLock` 锁内执行 `version = ++_pendingApplyVersion`，然后后台任务 `await Task.Delay(250ms, _cts.Token)`：
  - 醒来后再次进锁检查 `version != _pendingApplyVersion`：若不相等（说明这 250ms 内又收到了更新的远端内容，或者本机用户复制了新内容触发了取消），直接放弃，不写剪贴板。
  - 若仍是当前最新版本且服务未释放，通过 `_ui.BeginInvoke(...)` 切回 UI 线程执行 `ApplyClipboardNow(pending)`。
- **为什么这样设计**：手机端主动发起「同步剪贴板」时，会把多条历史以约 60ms 一条的速度连续推过来。250ms 的安静窗口可以把这一串突发消息聚成一批：它们**全部进入 `ClipHistory` 历史面板**（第 10.3 节第 6 步已完成），但只有**最后（最新）那一条**在 250ms 后真正写入 Windows 系统剪贴板。
- `ApplyClipboardNow(p)`：
  - 计算 `hash = HashOf(p.File != null ? "file" : p.Mime, p.Body)`；若当前剪贴板序号 `GetClipboardSequenceNumber() == _lastWriteSeq` 且 `_lastWriteHash == hash` → 跳过并记日志。
  - 按类型写入：`p.File != null` → `SetClipboardFile(p.SavedPath)`（若 `SavedPath == null` 直接返回）；否则 `p.Mime` 以 `"image/"` 开头 → `SetClipboardImage`；否则 `SetClipboardText(UTF8.GetString(p.Body))`。
  - 若 `p.Ts > 0` 记录内容时间戳（纯局域网可省 `_lastClipTs`，该值主要服务于云中转重放比较）；若 `!p.Hist` 更新 `_latest = p.Relay`（截图 `hist` 不会覆盖 `_latest` 里本机最近复制的普通内容）。
  - 调用 `MarkOwnWrite(hash)`（记录新序号和 10 秒 hash），更新状态文案（`已收到{peer}的文件 {file}（已存到 下载\Ifboard）` / `已收到{peer}的截图并写入剪贴板` / `已收到{peer}的图片` 或 `文字`）。

### 10.5 重发缓存 `_history` 与补发规则（精确版）

- **重发缓存 `_history`（纯内存，重启清空）**：列表顺序为从旧到新，锁保护。
  - `AddHistory(item)`：先移除列表中 `Id == item.Id` 的旧项，再追加到末尾（最新位置）。
  - 条数上限 `HistorySize = 5`：超过 5 条时循环 `RemoveAt(0)` 删最旧。
  - 字节上限 `MaxHistoryBytes = 16MB`：当 `_history.Count > 1` 且所有项 `Data.Length` 之和 `> 16MB` 时循环 `RemoveAt(0)`，**保底至少留最新 1 条**。
- **手机刚连接时的自动补发**（握手 `hello` 完成后）：
  - 客户端 `hello` 可带 `last`（它最后收到过的内容 `id`）。
  - 在 `_history` 中查找 `Id == last` 的下标 `idx`：
    - `idx >= 0`：`pending = _history.Skip(idx + 1)`（它没收到的后续所有缓存项）；
    - 未找到 `last`，但 `_history` 非空且 `_history` 最后一条的 `Id != last`：`pending = [最后一条]`（不认识对方的进度时只给最新一条兜底）；
    - 其他情况：`pending = []`。
  - 过滤：`toSend = pending.Where(it => it.From != peerFrom && it.From != ss.DeviceId && (!it.Hist || ss.Hist))`（排除来源就是这台手机自己的内容，以及对方不支持的历史项）。
  - **应用开关 `ClipConnectLatestOnly`**：若开启且 `toSend.Count > 1`，只保留 `[toSend[^1]]`（最新一条）。
  - 发送：直接 `await SendClipAsync(ss, it)`（不登记 `PendingAcks` 不等 ack），每发完一条 `Task.Delay(60ms)` 再发下一条，方便手机逐条写入它的历史而不触发它自己的连续刷屏。
- **收到手机发来的 `syncreq`（手动同步请求）**：
  - 读取 `lastId = m.Str("last")`，`isLatest = (m.Long("latest") == 1)`。
  - `missed` 候选：
    - 若 `isLatest`（手机点了「同步剪贴板」主动拉取最近内容）：`_history` 中满足 `!h.Hist && h.From != ss.DeviceId && h.From != ss.ConnId` 的项取**最后 5 条**（`TakeLast(5)`）。
    - 否则（`latest != 1`）：`_history` 中找到 `lastId` 则取其后所有；找不到则取 `_history.TakeLast(1)`。
  - 对非 `isLatest` 的候选继续做过滤：`From != ss.DeviceId && From != ss.ConnId && (!it.Hist || ss.Hist)`；若此时 `ClipConnectLatestOnly` 为 true 且条数 > 1，只留最后一条。（`latest=1` 的分支**不应用** `ClipConnectLatestOnly` 截断，因为它本来就已排除 `hist` 且是给主动拉取的手机挑最近几条。）
  - 逐条 `SendClipAsync` 发送，每条间隔 60ms。
- **电脑端手动「立即同步」（`SyncNowAsync` 局域网部分）**：向所有 `Ver >= 2` 会话发送不带额外字段的 `syncreq`（请手机把最近内容回传给电脑）；若本机 `_latest` 存在且 `_latest.From == 本机deviceId`，重新通过 `SendToSessionsAsync` 推送一次本机最新内容给所有手机。

---

## 11. 剪贴板历史（ClipHistory）与置顶文字同步（PinDoc / PinSync）

### 11.1 本地历史 `ClipHistory`（内存型）

- **只存在内存里，进程退出即清空**（与 Windows Win+V 的历史隐私取舍一致：不把密码等复制过的文本写进硬盘日志/文件）；**唯一例外是置顶的文字**，由 `PinDoc` 加密落盘并跨设备同步。
- 条目 `ClipEntry` 字段：`Id, Mime, Data(byte[]，文字为UTF-8或图片字节), FilePath(string?，文件条目专用), FromId, FromName, Ts(Unix毫秒), Pinned(bool), Hash(string)`。判断属性：`IsText = FilePath==null && Mime.StartsWith("text/")`；`IsImage = FilePath==null && Mime.StartsWith("image/")`；`IsFile = FilePath != null`。
- 快照排序：`Pinned` 降序优先，再按 `Ts` 降序。
- 去重键 `Hash`：文件项为 `"file:" + FilePath.ToLowerInvariant()`；非文件项为 `HashOf(mime, data)`（即 `SHA256_hex大写(UTF8(mime + "\n") || data)`）。
- `Add(id, mime, data, filePath, fromId, fromName, ts)` 规则：
  1. 非文件且 `data` 为空 → 忽略。
  2. 非文件且是 `image/` 且 **`data.Length > 8MB`（`MaxImageBytes`）→ 直接 `return`，整条不记入历史**。（注意：源码该行的注释写着「只记录不保留原图」，但实际代码是直接 `return` 不记录，重构请以代码行为为准。）
  3. 若列表中已存在相同 `Hash` 的条目：移除旧条目，**复用旧条目的 `Id`、`Mime`、`Data`、`FilePath` 和 `Pinned` 状态**，但更新 `FromId`、`FromName`、`Ts` 为新值重新插入（效果：同内容再次复制会移到最新位置而不是多一条，且置顶不丢失）。若是全新内容则直接插入新 `ClipEntry`。
  4. 三条容量/内存淘汰规则（依次执行，全程加锁）：
     - **条数**：未置顶条目数 `> 60`（`MaxItems`）时，每次挑出未置顶项中 `Ts` 最小的删掉，直到 `<= 60`（置顶项不占这 60 条名额）。
     - **未置顶图片总字节**：所有未置顶图片的 `Data.Length` 之和 `> 16MB`（`MaxImageTotalBytes`）时，按 `Ts` 从旧到新逐个删除未置顶图片直到 `<= 16MB`（若已经没有未置顶图片可删则停止）。
     - **未置顶正文总字节**：未置顶项的 `sum(Data.Length + (FilePath?.Length ?? 0))` `> 24MB`（`MaxTotalDataBytes`）时，当未置顶条数 `> 1` 才按最旧 `Ts` 淘汰（**保底至少留最新 1 条未置顶项**）。
  5. 触发 `Changed` 事件通知界面刷新。
- 其他操作：从历史面板选中写回电脑剪贴板用 `PutOnClipboard(ClipEntry)`（复用 8.4 的三种写入方式，成功后 `MarkOwnWrite`——文件项传 `hash = null` 只记序号防回环，文字/图片传 hash），并调用 `Touch` 把该历史条目的 `Ts` 更新为当前时间移到最前。`ClearUnpinned()` 只清空未置顶项，保留所有置顶文字。

### 11.2 置顶同步文档 `PinDoc`（跨语言格式需完全一致）

- **JSON 编码格式**（UTF-8，JSON 标准，非 ASCII 字符可直接输出原字符无需 `\u` 转义）：

```json
{
  "v": 1,
  "items": {
    "<32位小写hex键>": { "t": "文字原文", "p": true, "ts": 1735000000000 },
    "<另一个键>": { "p": false, "d": true, "ts": 1735000001000 }
  }
}
```

- 每条记录字段：`t`（文字，仅 `p=true` 时必填且非空，解析时 `p=true` 却没有非空 `t` 的记录直接跳过）、`p`（bool，是否当前置顶，必填）、`d`（bool，是否已删除，可选，false 时可省略不写）、`ts`（long 毫秒时间戳，必填）。
- **键（key）计算**：`key = lowercase_hex( SHA256( UTF8(text) ) )` 字符串的**前 32 个字符**（即 16 字节哈希值的 hex）。
- **容量与长度限制**：
  - 单条文字 UTF-8 字节数 `<= 64KB`（`MaxTextBytes`）才允许进入可同步文档（超长文字只留在本机内存历史，不置顶同步）。
  - 当前处于置顶状态的条目数上限 `MaxLive = 500` 条（已满 500 再 Pin 新内容直接忽略）。
  - 墓碑（取消置顶 / 删除的记号）保留时间 `TombstoneMs = 180 天`（`180*24*3600*1000` 毫秒），过期墓碑在 `Merge` 时丢弃。
- **修改规则（时间戳单调递增保护）**：
  - `Pin(text, nowMs)`：写入 `{ t: text, p: true, d: false, ts: max(nowMs, 该key旧ts + 1) }`。
  - `Unpin(text, deleted, nowMs)`：只有当该 key 当前处于 `p=true` 状态时才生成墓碑 `{ t: null(不写t), p: false, d: deleted, ts: max(nowMs, 旧ts + 1) }`；没置顶的 key 不记墓碑（直接返回原文档对象）。
  - `Merge(a, b, nowMs)`：以 `a` 为基础遍历 `b` 的键值：若 `a` 无此 key，或 `b.ts > a.ts`，或 **`b.ts == a.ts` 且 `b.pinned == true && a.pinned == false`**，则用 `b` 覆盖 `a`；合并后删除所有 `Pinned == false` 且 `nowMs - ts >= 180天` 的过期墓碑。合并结果与合并前 `a` 的 `Digest` 相同则视为「本机无变化」。
- **摘要 `Digest`（用于握手时免传整份文档）**：
  - 把所有 key 按 **Ordinal（字节码/字典序不区分文化）升序**排序，每行格式化为 `"{key}|{(Pinned?1:0)}|{(Deleted?1:0)}|{Ts}"`（注意字段间是 ASCII 竖线 `|`，数字为十进制无填充，行间用 `\n` 连接，末尾无额外换行）。
  - 对上述拼接字符串的 UTF-8 字节做 SHA-256，取小写 hex 字符串的**前 16 个字符**作为 `Digest`。
- **本地加密持久化**：保存到 `%LOCALAPPDATA%\Ifboard\clip-pins.dat`：内容是 `DPAPI(CurrentUser).Protect(PinDoc.Encode())`。写入方式：先写 `clip-pins.dat.tmp` 再覆盖移动到正式文件（原子替换）。读取时 DPAPI 解密失败（换用户等）当作空 `PinDoc`。启动时用 `ApplyPins(Doc)` 恢复到内存 `ClipHistory`：
  - `ApplyPins(doc)`：遍历当前内存历史中的文字项，按 `PinDoc.Key(text)` 匹配文档——文档里有该 key 则 `p=true` 置为置顶；若 `p=false` 且条目当前是置顶的，`d=true` 则从列表删除，`d=false` 则只取消 `Pinned` 标记。然后遍历文档里所有 `p=true` 的项，凡是不在内存历史中出现过的 key，补一条新历史：`Id = "pin" + key[..12]`、`Mime = "text/plain"`、`Data = UTF8(t)`、`FromName = "已置顶"`、`Ts = r.ts`、`Pinned = true`。

### 11.3 局域网 `pins` 消息同步流

- 启用条件 `PinSync.On`：`Features.ClipSyncActive() && IsPaired`。
- 本机用户在历史面板置顶 / 取消置顶 / 删除一条置顶文字 → 修改 `PinDoc` 并本地落盘 → 若 `PinSync.On` 为真，**防抖 1500ms**（连续操作只触发最后一次）向所有 `s.Pins != null` 的在线会话发送 `op="pins"` 消息（`s`/`c` 自动带上，**Body = `PinDoc.Encode()` 的 UTF-8 JSON 字节**）。
- 收到远端 `op="pins"`：用 `PinDoc.Decode(m.Body)` 解析（Body 即整段 JSON），执行 `Merge`：若本机文档因此发生变化（`Digest` 改变），更新本地持久化、执行 `ClipHistory.ApplyPins` 刷新历史面板，并**作为中心中转站把这份合并后的 `pins` 发给其他支持置顶同步的在线会话（排除来源会话 `except: ss`）**，使多台手机之间经电脑互通置顶状态。
- 连接握手 `hello` 阶段互带 `pins` 摘要，两端摘要不一致且电脑端 `PinSync.On` 时，电脑先推一份自己的 `PinDoc` 给手机。

---

## 12. 设备名册与改名（消息 `name` 展示与 `peers`/`rename`）

为保证与官方手机端多设备界面兼容，局域网协议里还包含以下轻量机制：

- **设备名册持久化**：`%LOCALAPPDATA%\Ifboard\devices.json`，JSON 数组，每项字段：`Id, Name, Plat, LastSeenMs(Unix毫秒), Alias(可选改名)`。显示名 `DisplayName = Alias 非空 ? Alias : Name`。文件损坏解析失败时静默从空表开始（不影响同步）。
  - 本机名称 `DeviceName`：名册里本机 `deviceId` 的 `Alias` 非空则用 `Alias`，否则用计算机名 `Environment.MachineName`。
- **改名（`RenameDevice(id, name)`）**：`name` 去首尾空白，最长截断到 **40 字符**（空字符串恢复默认上报名），写入 `Alias` 保存名册；更新所有匹配 `s.DeviceId == id` 的在线会话的 `s.PeerName`；触发 `OnDevicesChanged` 广播最新 `peers` 给所有 `Ver >= 2` 会话。
- **`peers` 消息**：头仅含 `op="peers"` 和 `s`、`c`；Body 为 UTF-8 JSON 数组字符串，每项字段严格为：

```json
{ "id": "设备deviceId", "name": "显示名", "plat": "android/windows/...", "online": true, "seen": 1735000000000, "hub": false }
```

  数组排序：本机（`hub: true, IsSelf: true`）在最前，其次按 `online` 降序，再按 `LastSeenMs` 降序。触发时机：新会话认证上线、已有会话断开下线、改名后。
- **收到 `rename` 消息**：若 `m.Str("id")` 非空字符串，调用 `RenameDevice(id, m.Str("name"))`。
- **设备表展示顺序**：本机排第一，其次在线设备，最后离线设备按 `LastSeenMs` 降序。

---

## 13. 配置、日志、进程与生命周期

### 13.1 本地文件清单（纯局域网剪贴板同步涉及）

目录：`%LOCALAPPDATA%\Ifboard\`

| 文件 | 格式 / 加密 | 内容 |
| --- | --- | --- |
| `settings.json` | UTF-8 JSON（缩进格式化） | 配置项，见下表。写入用原子替换（写临时文件再 Move 替换）；读取遇文件被占用重试 3 次（间隔 30ms），仍失败回退用上一次成功读到的 JSON，**防止把配对信息误清空**；若 JSON 语法损坏，复制一份 `.json.broken` 备份 |
| `webdav.dat` | — | 纯局域网实现**不需要**（仅 WebDAV 账号 DPAPI 文件） |
| `devices.json` | UTF-8 JSON 数组 | 已知设备名册（见第 12 节） |
| `clip-pins.dat` | DPAPI(CurrentUser) 加密的 `PinDoc` JSON | 本地持久化的置顶文字与墓碑（见 11.2） |
| `clipsync.log` | UTF-8 文本日志 | 每行 `MM-dd HH:mm:ss 内容`；写入前检查若文件大小 **> 256KB 则直接删除旧文件重新写**（简单截断式滚动）。日志只记事件类型、字节尺寸、设备名/错误类型与消息，**绝不记录剪贴板正文、密码或配对码明文** |

**`settings.json` 中与纯局域网剪贴板同步相关的字段**：

| JSON 字段 | 类型 / 默认值 | 说明 |
| --- | --- | --- |
| `ClipPairProtected` | string? / null | DPAPI 加密后的 15 字节配对秘密的 Base64；null 表示未配对 |
| `ClipSyncDeviceId` | string? / null | 本机设备号（`pc` + 10 位小写 hex），首次使用自动生成并写回 |
| `SyncFeatureEnabled` | bool / true | 同步总开关；独立版启动时强制设为 true |
| `ClipboardFeatureEnabled` | bool / true | 剪贴板总开关；独立版启动时强制设为 true |
| `ClipboardSyncEnabled` | bool / 模型默认 `false` | 剪贴板同步开关（用户可通过界面或快捷键切换）；**独立版启动时强制设为 true** |
| `ClipScreenshotToClipboard` | bool / `true` | 手机截图（`op=hist`）是否写入电脑剪贴板（见 9.2） |
| `ClipConnectLatestOnly` | bool / `true` | 手机连接时仅同步最新一条剪贴板历史（见 9.2） |
| `SilentStart` | bool / `false` | 启动时不显示主窗口，直接后台驻留 |
| `HotkeyShow` | string / `"Alt+V"` | 全局唤出主窗口快捷键 |
| `HotkeyToggleSync` | string / `"Ctrl+Alt+S"` | 全局切换剪贴板同步开关的快捷键 |

### 13.2 服务启停与配对变更

- `StartAsync` 启动顺序：先调 `Stop()` 停掉已有实例 → 读取配置检查 `SyncFeatureEnabled`（false 则状态置「同步已关闭」并返回）→ 检查 `ClipboardFeatureEnabled && ClipboardSyncEnabled` → 读取并解密配对秘密（无配对则状态置「需要先设置配对码」并返回）→ 读取/生成本机 `deviceId` → 派生 `ClipSyncKeys` 并清零明文 secret → 创建服务实例 → 启动网络（UDP 发现、TCP 47321 监听接收循环、定时器、加密中转如未启用则不启动）→ 状态置为 `等待手机连接（钥匙 {fp}）` 并写日志。
- `Stop()` / `Dispose()`：设置 `_disposed`、取消 `_cts` 令牌、停止 TCP Listener、释放 UDP Client、遍历关闭所有在线会话的 `TcpClient`（各会话读循环捕获异常退出并执行清理）、Dispose 所有 Timer 与 HttpClient、注销网络地址变化事件。
- `SyncMethod`（字符串）：独立版网络设置界面保存时按「填了 `RelayUrl` → `"cloudflare"`；配了 WebDAV 账号 → `"webdav"`；否则 → `"lan"`」写入。纯局域网实现若不接入云端，`SyncMethod` 可固定为 `"lan"` 或忽略该字段（不影响局域网服务启动，因为 `StartAsync` 本身不检查 `SyncMethod`）。

### 13.3 后台常驻、低占用与完全退出

- **关窗不退出**：WPF `ShutdownMode = ShutdownMode.OnExplicitShutdown`，用户点窗口 X 只销毁/释放窗口对象（`_window = null`），进程继续后台跑剪贴板同步与全局热键。
- **后台低占用模式**（GUI 用 Rust/原生重写时同样适用的思路）：
  - 关窗进入后台：进程优先级降为 `BelowNormal`；延迟 400ms（等 UI 框架释放渲染资源后）做强制全代压缩 GC（开启 LOH 压缩 `CompactOnce`）+ 终结器等待 + 调 Win32 `SetProcessWorkingSetSize(GetCurrentProcess(), -1, -1)` 把工作集物理页交还给系统。
  - 后台驻留期间若 `ClipHistory.Changed` 触发（例如收到一张大图历史）：由于窗口未打开，延迟 **1200ms**（可被取消合并，连续变动只执行最后一次）再做一次完整压缩 GC 与工作集回收，防止大图字节数组在 LOH 堆积导致「内存越用越大」。
  - 唤回窗口时：重建窗口、置前激活（`Topmost` 先 true 再 false 闪烁置前法），进程优先级恢复 `Normal`。
- **单实例与再次点击 exe 唤回**：
  - 全局命名互斥体 `Mutex("IfboardClipSync.SingleInstance")` 判断首实例。
  - 非首实例：打开已存在的命名自动重置事件 `EventWaitHandle("IfboardClipSync.ShowWindow")` 并 `.Set()` 发信号，随后立即 `Shutdown()` 退出自身。
  - 首实例：后台线程阻塞等待 `[showEvent, 取消令牌]`，收到信号后 `Dispatcher.BeginInvoke(ShowMainWindow)` 把后台窗口唤出到前台。
- **静默启动**：`settings.SilentStart == true` 或命令行参数包含 `--silent` / `--tray`（忽略大小写；保留 `--tray` 是为了兼容开机启动注册表写入的旧参数，实际**没有任何系统托盘图标**，纯局域网重构不要再加托盘）时，初始化完同步与热键后不调用 `ShowMainWindow()`。
- **全局快捷键（与窗口存活解耦）**：独立用 Win32 `NativeWindow` 创建消息专用窗口接收 `WM_HOTKEY`（`0x0312`），`RegisterHotKey` 时修饰键必须附带 `MOD_NOREPEAT`（`0x4000`，防止按住不放疯狂触发开关切换）。默认两个快捷键：唤出 `Alt+V`，切换同步 `Ctrl+Alt+S`。
  - 自定义改键（`TryApplyHotkeys`）：解析格式如 `"Ctrl+Alt+S"`（修饰键位掩码：Alt=1, Ctrl=2, Shift=4, Win=8，序列化顺序 Ctrl→Alt→Shift→Win），要求至少含一个修饰键且主键不能是修饰键本身；两个快捷键不允许相同。修改时先注销旧键 → 注册两个新键，**任意一个注册失败（如被其他软件占用）立即注销已注册的新键并恢复旧键，且不写盘**；全部成功才更新内存手势并保存 `HotkeyShow` / `HotkeyToggleSync`。
  - 切换同步快捷键触发时，读取当前 `ClipboardSyncEnabled` 取反，调用 `SetClipboardSyncEnabledAsync(!current, notify: true)`（触发系统 Toast 通知）。
- **完全退出（结束进程）**顺序：
  1. `ExitApplication()` 置 `_exiting = true`（阻止后台清理任务和迟到的窗口操作继续跑）；
  2. `ClipboardSyncService.Stop()`（取消所有网络与定时器、关闭连接）；
  3. `SetLocalMonitor(false)`（移除剪贴板格式监听并销毁消息窗口）；
  4. 取消后台单实例信号监听线程、注销全局热键并销毁 `HotkeyWindow`、释放事件句柄与互斥体；
  5. `Shutdown()` 触发退出，在 `OnExit` 中调用 **`ClipboardSyncService.FlushHeldClipboard()`**（把内存持有的剪贴板数据 flush 给 Windows 系统，确保进程死后用户仍能 Ctrl+V 粘贴）。

---

## 14. 重构实现指南（以 Rust 为例）与验收测试向量

### 14.1 模块划分建议（与语言无关）

| 模块 | 职责 | Rust 生态对应参考（可选） |
| --- | --- | --- |
| `pairing` | 15B secret 生成、Crockford Base32 编解码与容错、DPAPI 存取、deviceId 持久化 | `rand`、`hmac`+`sha2`、`windows` crate (`CryptProtectData`) |
| `crypto` | 密钥派生、`SecureChannel`（AES-256-GCM 计数器 nonce + IFBS3 AAD）、v3 P-256 ECDH 与 HMAC MAC 计算 | `aes-gcm`、`p256`（`ecdh` feature）、`sha2`、`hmac`（常数时间比较用 `subtle`） |
| `discovery` | UDP 47322 绑定与组播加入、`IFBD3`/`IFBR3` 报文校验与应答 | `tokio::net::UdpSocket` / `socket2`（设置 SO_REUSEADDR） |
| `protocol` | 帧长度前缀读写、`ClipMessage`（JSON 头 + 首 `\n` + Body）编解码、字段容错读取、`SessionMsg` 注入 `s`/`c` | `serde_json`、`bytes`（`BufMut`/`Buf`） |
| `session` / `server` | TCP 47321 监听、限流、5s 握手+hello 超时、单会话读写循环（写锁内加密+写帧）、150s 空闲超时、ACK 表与 2.5s 超时、重连补发与转发 | `tokio`、`tokio::sync::{Mutex, Semaphore, oneshot}`、`tokio_util::codec::LengthDelimitedCodec`（配自定义校验） |
| `clipboard_win` | STA/UI 线程消息窗口监听、200ms 防抖、读取优先级与格式转换、`copy:false` 写入与资源持有、退出 Flush、序号+hash 自写抑制、敏感三标记、文件落盘与 `FileDrop` | `windows-rs`（`OpenClipboard`/`GetClipboardData`/`CF_UNICODETEXT`/`CF_DIB`/`CF_HDROP` 或 OLE `OleGetClipboard`） |
| `history` / `pins` | 内存 `ClipHistory`（60条/8MB/16MB/24MB 淘汰规则、hash 去重）、`PinDoc` 合并/Digest/墓碑、DPAPI `clip-pins.dat` | `parking_lot::Mutex`、手写确定性 Digest 字符串拼接 |
| `config` / `lifecycle` | `settings.json` 原子写与容错读、开关公式与切换、单实例 Mutex/Event、热键 `WM_HOTKEY`、后台内存压缩、退出 Flush 顺序 | `windows-rs`、自实现 `.tmp` + `MoveFileEx` 原子替换 |

### 14.2 最容易写错的 14 个坑（重构自查清单）

1. **HMAC key 与 data 颠倒**：`HMAC(key="ifboard-pair-v3", data=secret)`；标签（`"cloud"`, `"disc"`, `"auth"`, `"c2s"`, `"s2c"` 等）都在 **data** 侧且无前缀分隔符。
2. **UDP 发现 MAC 截断 vs 握手 MAC 不截断**：发现包用 HMAC 的**前 16 字节**；握手 B 里的 `mac_C`、K 里的 `mac_S` 都是**完整 32 字节**。
3. **握手 MAC 覆盖范围**：`mac_C` 拼的是 `"C" || A || B的前85字节`（`A` 不含长度前缀）；`mac_S` 拼的是 `"S" || A || 完整B(117字节)`；`th = SHA256(A || B完整117字节)`。
4. **ECDH Z 的取值**：P-256 ECDH 原始共享秘密（X 坐标 32 字节大端）直接作为 `HMAC(key=auth, data=Z)` 的 data，不要先 hex/base64 编码也不要先 SHA256。
5. **公钥补零与曲线校验**：X、Y 各 32 字节左补零、前缀 `0x04` 共 65 字节；接收对方公钥必须验证在曲线上，防无效点攻击。
6. **收发密钥方向别配反**：电脑发送用 `s2c`、接收用 `c2s`；手机发送用 `c2s`、接收用 `s2c`。
7. **SecureChannel nonce 与失败处理**：12B nonce = `4B零 + 8B大端计数器`，从 0 起双向各自独立计数，AAD = `"IFBS3"`；nonce 不上线；解密失败计数器不自增并直接断开；线上密文是 `ct || tag` 再加 4 字节大端长度前缀。
8. **加密与网络写必须同锁**：不要在锁外加密再在锁内写 socket，否则并发写时计数器顺序和线上帧顺序不一致。
9. **JSON 与 Body 分隔符**：按第一个 `\n`（`0x0A`）切分，Body 是任意二进制；后续每条业务消息都必须检查 `s == SNonce && c == CNonce`（首次 `hello` 客户端只要求回显 `s == SNonce` 且 `c` 非空，因为此时服务端还没拿到客户端的 `c`）。
10. **`copy:false` 与静态持有/退出 Flush**：Windows 下写剪贴板若用 copy:true 会发两次通知；用 copy:false 就必须自己持有 `Bitmap`/`Stream`/`DataObject` 并在释放旧引用时 Dispose，退出前必须 `SetDataObject(obj, true)` flush 给系统，否则退出后无法粘贴。
11. **自写抑制靠序号+10s hash，不靠图片像素去重**：图片读回会重新编码，像素去重既不可靠又会误杀用户真实复制。
12. **远端连续到达只落最新一条**：所有条都进 `ClipHistory`（`hist` 受截图开关控制），250ms 防抖只把最后一条写进系统剪贴板，本机复制新内容立即取消待写入任务；补发给手机时按 `ClipConnectLatestOnly` 截断并留 60ms 间隔。
13. **重发与转发保留原 `id`**：转发其他手机的内容不能换 `id`（否则其他手机收到后会当成新内容回传，形成无限转发风暴）；排除来源设备时用 `DeviceId` 和 `ConnId` 双重比较。
14. **`ClipHistory.Add` 图片超 8MB 直接丢弃**（不是只丢原图留文字），以及 `settings.json` 独立版启动强制把三个开关写为 `true` 的固有行为（按需保留或修正）。

### 14.3 确定性测试向量（已用 .NET 实算并双向验证）

以下向量均在 PowerShell/.NET 8 上用与源码相同的 `HMACSHA256`、`ECDiffieHellman(nistP256)`、`AesGcm(key, 16)` 计算生成，并验证了编码往返与双端 ECDH 一致性。可直接写入 Rust `#[test]` 断言。

#### 向量 A：配对码与密钥派生

输入 15 字节 secret：

```text
secret_hex = 00102030405060708090a0b0c0d0e0
```

预期结果：

```text
pairing_code = 0082-0C20-A1G7-104G-M2RC-1M70
（该配对码解析后必须还原出 secret_hex；O→0、i/l→1、去空格/横线规则也可单独测试）

root_hex = 746c94a5f2c13e6521fc0cfa18f32fe4d239f71b76f36d41d9a1872df5a3f23f
disc_hex = 4ff82c17cd73a4949b09fd00ec9692bd634a1391736058d222a7519608ce15dc
auth_hex = 745783f3f10b1208d8a147844900f03ae512b1258527a08ca974fd0e7cc5479a
fp       = a5143143
```

#### 向量 B：UDP 发现报文

使用向量 A 的 `disc` 密钥，假设收到请求中的 `nonce = 000102030405060708090a0b0c0d0e0f`：

```text
请求（37字节，hex）：
4946424433000102030405060708090a0b0c0d0e0fe779d39dd10788103127f8b2f938eaaa

期望响应（23字节，hex，末尾 B8 D9 = 47321）：
494642523391098e15e32244aedd18ae678afb3dc9b8d9
```

#### 向量 C：完整 v3 握手（固定 ECDH 私钥标量）

测试时可跳过随机数生成，直接把下列 32 字节私钥标量 `D` 导入 P-256 密钥对象（由该私钥导出的公钥必须与下列 `Qs` / `Qc` 完全一致）：

```text
priv_s_hex = 611d11a1b0a0581211b8b15174b34db06d95214dc3e09cd8d0a89a59c8cbcb2b
priv_c_hex = 24612437c6f3300c06e8862b911e0f4386aa0c30c14fc67ab53c5e856f35329e

Qs_hex = 04625d03cc29cd40bc233071e83cb34880a3bd30b135107f7e517304baaddd0e590ac4efe80ba5a4668b756d422a2cac6ac0e7dc4481cbb56f77d0c54b17caf5ac
Qc_hex = 045d6ea86b2926fe5397ec11d44980738fa3b09897db918280b0bb8d5ba22d765cb1a2a60890b96864a9d50f4f36d323c2fb56a710b7a2e72dfde80fc7ee980b0a

ns_hex = a0a1a2a3a4a5a6a7a8a9aaabacadaeaf
nc_hex = b0b1b2b3b4b5b6b7b8b9babbbcbdbebf
```

使用向量 A 的 `auth` 密钥（`745783f3...7cc5479a`），预期中间量与输出：

```text
# A 内容（85字节；线上发送时前面再加 4 字节长度前缀 00000055）
A_hex = 4946533304625d03cc29cd40bc233071e83cb34880a3bd30b135107f7e517304baaddd0e590ac4efe80ba5a4668b756d422a2cac6ac0e7dc4481cbb56f77d0c54b17caf5aca0a1a2a3a4a5a6a7a8a9aaabacadaeaf

mac_C_hex = 7a8850788848d4818a03e1c8de18292093b28da271ce35fb635a2c0f7e6cbb06

# B 内容（117字节；线上发送时前面再加 4 字节长度前缀 00000075）
B_hex = 49464333045d6ea86b2926fe5397ec11d44980738fa3b09897db918280b0bb8d5ba22d765cb1a2a60890b96864a9d50f4f36d323c2fb56a710b7a2e72dfde80fc7ee980b0ab0b1b2b3b4b5b6b7b8b9babbbcbdbebf7a8850788848d4818a03e1c8de18292093b28da271ce35fb635a2c0f7e6cbb06

Z_hex  (ECDH 原始共享秘密) = ea07ca8e4368bacaa0c1a4d5782a03c45a06d452f7c248cdf55a7c9957d58076
mac_S_hex                  = 1fbaa978f6800a5eacd0928f4dbc1e6039c29df7257cd310b9b58485a8b60a47

# K 内容（36字节；线上发送时前面再加 4 字节长度前缀 00000024）
K_hex = 49464b331fbaa978f6800a5eacd0928f4dbc1e6039c29df7257cd310b9b58485a8b60a47

th_hex  (SHA256(A || B)) = 7272033a5c858c475d7039efcfe2e2fbd568f635cc1cc8da95a94af6df02b738
c2s_hex                  = 8ea27a112fed933b1ebcf57482421ec8774612bca908c4d59bd6f351399b79fc
s2c_hex                  = 5acc401a2f7e583cae4b4954bbcaa23a6b9d7e82f3110ade5a2c90c491e89210
```

#### 向量 D：SecureChannel 首帧加密与线上帧封装

紧接向量 C，电脑（发送方，密钥取 `s2c_hex`，发送计数器 `sendCtr = 0`）发送第一条 `hello`：

```text
# 明文消息（UTF-8(JSON) + 0x0A + 空Body，共 126 字节）：
plain_text = {"op":"hello","s":"AAAAAAAAAAAAAAAAAAAAAA==","from":"pc0123456789","name":"PC","plat":"windows","ver":2,"hist":1,"pins":null}\n

# 加密参数：key = s2c（见向量C），nonce = 000000000000000000000000（ctr=0），AAD = ASCII "IFBS3"（hex: 4946425333）
# 输出的完整 TCP 线上帧（4字节大端长度 0000008e = 142，后跟 126字节密文 + 16字节tag，共 146 字节 hex）：
wire_frame_hex = 0000008e1c2f5d9c3ba9bab9e13faa16c06ce4662acf4dca8f0d6f70f42bcd7686ef615192558b082ba61fb73998b0629a1529709c30632d01532cb68a4f642894788499684162dc97b2a458c2f732eebf6894f50d6d3251ccc3dce0e3003c3f58d68f6b56b89185fbd8bdc8141ccef43a7b15db65548e63528c881c37cc2e75ffc4a600304f498f47cb9883bfa3c5c03423
```

> **测试向量 D 校验提示**：接收方（电脑对端手机，接收密钥 = `s2c`，接收计数器初值 0）读取前 4 字节得到 `n = 142`，随后读满 142 字节送入 `AES-256-GCM-Open(key=s2c, nonce=全0, ct=前126字节, tag=后16字节, aad="IFBS3")`，必须恰好解出上述 126 字节明文（以 `7b 22 6f 70 ...` 开头，以单个 `0a` 结尾，无多余字节）。同时如果故意篡改 `wire_frame_hex` 中任意一个密文字节，`Open` 必须返回认证失败且接收计数器保持为 0。


