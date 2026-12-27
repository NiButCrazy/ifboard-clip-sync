# Ifboard 剪贴板同步（Rust + CPUI 独立版）

纯局域网剪贴板同步工具，与手机端 Ifboard（v3 协议）直接互通，不依赖任何公网中继或云盘。
界面使用 **CPUI 0.4.3**（`cpui`、`cpui-desktop`、`cpui-notify`）构建，布局与主题**照抄移植自 [FeatherKit](https://github.com/Mystic-Stars/FeatherKit)**（Winc 同源设计）：无边框岛式布局、圆角卡片浮在 `frame` 底色上、侧栏动画收起、上方居中设置弹窗卡片（`group` + `option_row` 分组行）、四套内置配色与深浅色跟随系统。

## 软件截图

![软件截图](docs/assets/p1.png)

## 运行产物

- 单文件可执行程序（已内嵌 `assets/logo.ico` 图标），标准 Cargo 构建输出：`target/release/ifboard-clip-sync.exe`（项目内不额外维护 `release/` 副本目录）
- 命令行参数：
  - 无参数：按设置中的「静默启动」决定是弹主窗口还是直接后台运行。
  - `--silent` 或 `--background`：强制静默启动进后台。
  - 再次双击 exe：通过单实例转发把首实例唤出到前台（若第二次启动带 `--silent` 参数则不弹窗）。

## 重要：与旧版 C# 程序的关系

- **直接复用配置**：读取并保留 `%LOCALAPPDATA%\Ifboard\settings.json`（保留所有未知字段）与 `devices.json`。
- 配对码使用 Windows DPAPI 加密保存（键 `ClipPairProtected`），与 C# 版完全一致，已配对的手机**无需重新配对**。
- **不要同时运行 C# 版和 Rust 版**：两者默认都绑定 TCP `47321`、UDP `47322` 并使用同一 `ClipSyncDeviceId`。切换版本前先退出另一版（包括 C# 版的后台常驻进程）。

## 界面布局与功能

### 1. 顶部标题栏与左侧栏（FeatherKit `titlebar` + `sidebar`）

- 顶部 40px 标题栏铺在窗口 `frame` 底色上：
  - 左侧：侧栏折叠/展开按钮 + 18×18 应用图标 + 产品名。
  - 中间：搜索触发条（宽 `window_w * 0.32` 限制在 220–420），右侧显示当前热键或已筛选提示；点击跳到历史页。
  - 右侧：最小化、最大化/还原、关闭按钮（hover 红底白字，关闭进后台）。
- 侧栏（默认宽 260，选中项为中性灰 `muted` 底色，带徽标计数）：
  - **剪贴板历史**：带条目数徽标。
  - **连接与同步** 分组标题（灰字小标题 + 12px chevron，可折叠/展开，折叠时选中该页会在右侧显示圆点标记）：
    - **连接与设备**：带在线设备数徽标。
- 侧栏收起时通过 `ui.animate` 平滑动画收起到宽度 `0`（不是窄图标栏），主内容卡片自动补满。

### 2. 右侧内容卡片（无边框圆角 10 + 顶部紧凑胶囊标签 + `tool_header`）

- 顶部 44px 胶囊标签栏（历史记录 / 连接与状态），活动胶囊为 `tab_fill` 浅强调色；右侧快捷「立即同步」。
- **历史记录视图**：
  - `tool_header`（16px 标题 + 12px 灰字说明）+ 固定位置的搜索输入框（不随列表跳动）。
  - 使用 CPUI 原生虚拟列表 `ui.list` + `.row_key`（固定行高 96，平滑滚轮惯性），卡片为 `group_bg` 无边框圆角 12 面板。
  - 支持按文本内容、来源名、文件名搜索筛选。
  - 图片卡片显示缩略图（内存缓存上限 32 张自动重建；退到后台立即清空）。
  - 操作按钮：
    - 单击文字/文件卡片或双击任意卡片：复制回剪贴板（走 `PutLocalHistory` 自写标记，不触发外发）。
    - 单击图片卡片或点「眼睛」图标：打开随照片尺寸自适应的居中浮层（默认 1:1 像素显示，仅在超出窗口四周 32px 边距可用区域时等比缩小，整图完整显示；支持 Esc 或点遮罩关闭，关闭即释放大图位图）。
    - 图钉：置顶/取消置顶；垃圾桶：删除单条；顶部垃圾桶：清空未置顶（二次确认）。
  - 历史仅存内存，退出进程后清空。图片不做像素级内容去重。
- **连接与状态视图**：使用 `group_section` + `option_row`（左 15px 图标 + 标题/灰字描述 + 右侧控件，行间缩进分割线）展示：
  - 运行详情（局域网 TCP/UDP 端口、钥匙指纹、立即同步按钮、剪贴板同步开关按钮、未配对时去配对入口）。
  - 已连接设备（可设置备注）与设备名册（离线设备支持备注与移除）。

### 3. 底部状态栏（FeatherKit `status_bar`，28px）

- 左侧：面包屑（`剪贴板同步 › 当前页`）+ 可点击状态文本（点击切换剪贴板同步开关）+ 在线设备数。
- 右侧：
  - 图钉切换按钮：窗口置顶（持久化到 `UiAlwaysOnTop`）。
  - 外观模式循环按钮：`Monitor`（跟随系统）→ `Sun`（浅色）→ `Moon`（深色），点击即切即存。
  - 设置齿轮按钮：打开居中设置弹窗。

### 4. 居中设置弹窗（方案 A：FeatherKit `settings_page`）

- 尺寸 `820×580`（随窗口大小自动限制在 24px 边距内），带淡入上移动画与遮罩（按 `Esc` 或点击遮罩外区域关闭）。
- 左侧 196px 分类导航（`group_bg` 底色）：顶部搜索框（支持跨分类搜索设置项）+ 5 个 `sidebar_item` 分类：**常规 / 外观 / 配对码 / 快捷键 / 关于**。
- 右侧 52px 标题栏 `设置 › 分类` + 关闭按钮；下方滚动区为 `group_section` 分组卡片与 `option_row` 行。
- **外观分类**：
  - 外观模式三档标签（跟随系统 / 浅色 / 深色）。
  - 4 个 72×48 迷你窗口色板选择器（FeatherKit 原版 `theme_tile` 样式）：
    - 浅色：**晴昼**（`#E9EBEF` 外框 / `#FBFBFC` 卡片）、**宣纸**（`#EAE6DE` 米色纸感）。
    - 深色：**夜航**（`#15171C` 深炭蓝）、**远山**（`#1E2127` 石板灰）。
  - 紧凑控件密度开关（`Theme::compact()`）。
  - 偏好持久化在 `settings.json` 的 `UiAppearance`（`system/light/dark`）、`UiLightTheme`（`daylight/paper`）、`UiDarkTheme`（`night/slate`）、`UiCompact` 中，C# 版忽略这些未知字段。
- **常规分类**：`SyncFeatureEnabled`、`ClipboardFeatureEnabled`、`ClipboardSyncEnabled`（关闭后本机历史仍记录）、`ClipScreenshotToClipboard`（手机截图写进剪贴板）、`ClipConnectLatestOnly`（连接仅同步最新）、`ShowTrayIcon`（显示托盘图标，默认开启）、`SilentStart`（静默启动）、`UiAlwaysOnTop`、隐藏窗口到后台、完全退出软件。
- **配对码分类**：钥匙指纹、配对码遮罩/显示、「复制配对码」走 `CopySensitive` 标记自写不外发、输入配对码、生成新配对码、解除配对（二次确认）。
- **快捷键分类**：默认 `Alt+V` 唤出、`Ctrl+Alt+S` 开关同步，均可自定义：
  - 点「修改」后按下新组合键，`Esc` 取消；必须含 Ctrl/Alt/Shift，不支持 Win 键，两个快捷键不能相同。
  - 占用冲突自动回滚旧快捷键（注销旧 → 注册新失败 → 恢复旧）。
  - 持久化到 `HotkeyShow` / `HotkeyToggleSync`；切换同步时弹 **Windows 系统 Toast 通知**（`.show_in_front(true)`，前台有窗口也能弹出），点击通知唤出主窗口。
- **更新分类**（参考 FeatherKit `Updates`）：
  - 「检查更新」：使用 `reqwest 0.12`（`blocking` + `rustls-tls`）在独立后台线程查询 GitHub `releases/latest`，显示当前版本与检查状态（loading / 最新 / 新版 / 错误）。手动检查发现新版直接弹出 FeatherKit 风格更新说明弹窗（版本对比、可滚动 Markdown 更新说明、「在 GitHub 查看」「跳过此版本」「稍后」「前往下载」按钮，跳浏览器打开发布页下载）；后台自动检查发现新版仅弹出轻量提示，跳过版本记录在 `SkippedVersion`。
  - 「启动时自动检查更新」开关：默认开启，持久化到共享 `settings.json` 的 `CheckUpdatesOnStartup`（自动检查失败如断网仅写日志，不弹窗打扰）。
- **关于分类**（照抄 FeatherKit `About`）：居中 `product` 卡片（64×64 图标 + 大号标题 + 版本号）、「更多」分组里的三个链接按钮（GitHub 仓库 / 发布版本 / CPUI 官网，带 `ExternalLink` 图标，统一用 `opener` 打开默认浏览器）以及底部居中说明文字。
- 设置弹窗采用 FeatherKit 原版动画机制：每帧渲染模态层，由内部 `ui.animate` 驱动打开淡入上浮、关闭淡出下沉并在透明度归零后停止绘制（淡出期间内部输入禁用）。

## 后台与内存策略（托盘图标可配置，默认显示）

- **托盘图标通过设置项控制显示/隐藏，默认显示**（使用官方 `cpui-desktop::Tray`，关闭设置开关后即时 Drop 移除图标）：
  - 开启时：左键点击托盘图标或右键菜单「显示主窗口」均可唤回主窗口；右键菜单还包含「开启/关闭剪贴板同步」「立即同步」「设置」「完全退出」。悬停提示随同步开关状态更新。
  - 关闭时：不显示托盘图标，但进程仍在后台低占用常驻，可用全局快捷键（默认 `Alt+V`）或再次双击 exe 唤出窗口。
- 关闭主窗口（右上 `×` 或 Alt+F4）调用 `AppControl::close_window(Window::MAIN)` 真正销毁原生窗口与渲染器，而不是仅隐藏窗口（托盘图标不受影响）。
- 进入后台时：
  - 清空缩略图缓存与大图预览位图；
  - 进程优先级降为 `BELOW_NORMAL_PRIORITY_CLASS`；
  - 调用一次 `SetProcessWorkingSetSize` 修剪工作集。
- 后台期间全局快捷键线程、单实例监听、局域网同步线程与本地剪贴板历史记录继续运行，空闲 CPU 占用极低。
- 通过快捷键或再次点击 exe 唤出主窗口时自动恢复 `NORMAL_PRIORITY_CLASS`。
- 无边框窗口支持 4 套配色与跟随系统深浅色（`Appearance::System`），窗口类背景刷随当前 `frame` 色动态更新避免切换主题闪屏。
- 普通卡片/容器区域不主动修改鼠标指针形状，保持默认箭头光标。

## 纯局域网范围说明

仅实现局域网同步：UDP 发现（`239.255.73.21` / 广播，端口 `47322`）、TCP 握手与加密传输（端口 `47321`）、文本/截图/剪贴板图片/手机图片文件/文件路径项、ACK、历史重发（`history_ids` / `syncreq`）与转发。不做 WebDAV/OneDrive/Cloudflare 云同步、不做手动 `op=file` 大文件传输与跨设备 PinDoc 置顶同步（本地置顶仅内存内有效）。手机传入的非剪贴板图片文件会落到 `%LOCALAPPDATA%\Ifboard\Received\<设备名>\` 并写文件名列表（未开启「手机截图写进剪贴板」时图片二进制只进历史）。

## 技术栈与第三方库

- 网络/加密：`tokio`、`socket2`、`if-addrs`、`aes-gcm`、`p256`、`sha2`、`hmac`、`subtle`、`zeroize`、`base64`、`serde` / `serde_json`
- Windows 集成：`windows` 0.62（Win32 剪贴板/DIB、消息窗口、DPAPI、进程优先级与工作集）、`cpui-desktop`（单实例 `SingleInstance`、全局快捷键 `GlobalShortcuts`）、`cpui-notify`（Toast）
- UI 与图像：`cpui` 0.4.3（开启 `png`/`jpeg` feature）、`image` 0.25、`embed-resource`（编译期嵌入 ICO）；界面布局、主题配色与设计 token 移植自 `FeatherKit`（`src/theme.rs`）。

## 构建与自动化测试

```powershell
cargo test
cargo clippy --lib --bins
cargo build --release
```

自动化测试包括 15 个单元测试（密钥派生、握手与 AES-GCM 通道向量、UDP 发现、DPAPI、配置保留字段、热键解析往返、历史淘汰与去重、DIB 转换、文件名净化与落盘冲突、FeatherKit 4 套配色对比度与字号推导）以及 `tests/lan_loopback.rs` 局域网端到端回环测试（两台模拟手机完整走 UDP 发现 + TCP + 握手 + 剪贴板/截图/历史同步 + 开关停启 + Toast 回调，不读写系统真实剪贴板）。所有自动化测试均不修改你的真实 `settings.json` 与系统剪贴板。
