use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, mpsc as std_mpsc};
use std::time::Duration;

use chrono::TimeZone;
use cpui::{
    Appearance, App, AppControl, Bitmap, Color, IconName, Key, KeyCode, Locale, Options, Place,
    Shortcut, Style, Theme, Ui, Waker, Window, run, run_in_background,
};
use cpui_desktop::Event as GsEvent;
use cpui_desktop::{Acquired, GlobalShortcuts, SingleInstance, Tray, TrayEvent, TrayItem, TrayMenu};
use cpui_notify::{Notification, Notifications};
use serde_json::Value;
use tokio::sync::oneshot;
use windows::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, NORMAL_PRIORITY_CLASS, SetPriorityClass,
    SetProcessWorkingSetSize,
};

use crate::clip_worker::{ClipWorkerHandle, WorkerJob};
use crate::config::{SettingsStore, parse_hotkey_text, shortcut_to_csharp};
use crate::devices::DeviceRegistry;
use crate::history::{ClipEntry, ClipHistory};
use crate::join::{self, JoinPairPhase, render_qr_rgba};
use crate::logger;
use crate::protocol::now_ms;
use crate::sync_engine::{EngineCommand, EngineHandle, NetPorts, Win32ClipboardSink};
use crate::theme::{
    self, AppearancePref, DarkTheme, LightTheme, ThemeSettings, ISLAND_GAP, RADIUS_CARD, RADIUS_PANEL,
    RADIUS_ROW,
};
use crate::update::{self, UpdateChecker, UpdateEvent, UpdateState};

const APP_TITLE: &str = "Ifboard 剪贴板同步";
const INSTANCE_ID: &str = "ifboard-clip-sync-lan-v1";

const TITLEBAR_HEIGHT: f32 = 40.0;
const CAPTION: f32 = 28.0;
const SEARCH_MIN_W: f32 = 220.0;
const SEARCH_MAX_W: f32 = 420.0;
const SIDEBAR_WIDTH: f32 = 260.0;
const STATUS_H: f32 = 28.0;

// 设置弹窗尺寸（FeatherKit CARD_W/CARD_H）
const SETTINGS_CARD_W: f32 = 820.0;
const SETTINGS_CARD_H: f32 = 580.0;
const SETTINGS_NAV_W: f32 = 196.0;
const SETTINGS_HEADER_H: f32 = 52.0;
const SETTINGS_PAD: f32 = 20.0;

pub fn run_app() -> Result<(), cpui::Error> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg_silent = args.iter().any(|a| a == "--silent" || a == "--background");

    let instance = match SingleInstance::acquire(INSTANCE_ID) {
        Ok(Acquired::Held(inst)) => Some(inst),
        Ok(Acquired::Forwarded) => return Ok(()),
        Err(e) => {
            logger::log(format!("single instance acquire failed: {e}"));
            None
        }
    };

    let settings = Arc::new(SettingsStore::open_default());
    let snap = settings.snapshot();
    let devices = Arc::new(DeviceRegistry::open_default());
    let history = Arc::new(StdMutex::new(ClipHistory::new()));

    let theme_cfg = ThemeSettings::load(&settings);
    let (light_theme, dark_theme) = theme_cfg.pair();
    let appearance: Appearance = theme_cfg.appearance.into();
    let always_on_top = settings.get_bool("UiAlwaysOnTop", false);

    let (worker_raw, worker_ev_rx, _apply_ver) =
        match ClipWorkerHandle::spawn(snap.clipboard_feature_enabled) {
            Ok(v) => v,
            Err(e) => {
                logger::log(format!("failed to start clipboard worker: {e}"));
                return Ok(());
            }
        };
    let worker = Arc::new(worker_raw);
    let sink = Arc::new(Win32ClipboardSink {
        worker: worker.clone(),
    });
    let engine = Arc::new(EngineHandle::spawn(
        settings.clone(),
        devices.clone(),
        history.clone(),
        sink,
        NetPorts::default(),
        worker_ev_rx,
    ));

    let gs = GlobalShortcuts::new(INSTANCE_ID).ok();
    if gs.is_none() {
        logger::log("global shortcuts backend unavailable");
    }

    let waker_slot: Arc<StdMutex<Option<Waker>>> = Arc::new(StdMutex::new(None));
    {
        let slot = waker_slot.clone();
        std::thread::Builder::new()
            .name("ifboard-ui-tick".into())
            .spawn(move || loop {
                std::thread::sleep(Duration::from_millis(300));
                let w = slot.lock().ok().and_then(|s| s.clone());
                if let Some(w) = w {
                    w.wake();
                }
            })
            .ok();
    }

    let silent_start = snap.silent_start || arg_silent;

    let update_checker = UpdateChecker::new(&settings);

    let app = ClipSyncApp {
        settings,
        devices,
        history,
        worker,
        engine,
        instance,
        gs,
        tray: None,
        tray_icon_bmp: None,
        tray_last_sync_on: None,
        tray_last_tip: None,
        notifications: None,
        hotkey_show_sc: parse_hotkey_text(&snap.hotkey_show)
            .unwrap_or_else(|_| parse_hotkey_text("Alt+V").unwrap()),
        hotkey_toggle_sc: parse_hotkey_text(&snap.hotkey_toggle_sync)
            .unwrap_or_else(|_| parse_hotkey_text("Ctrl+Alt+S").unwrap()),
        shortcuts_initialized: false,
        waker_slot,

        theme_cfg,
        theme_dirty: false,
        always_on_top,

        page: Page::History,
        sidebar_collapsed: false,
        group_nav_open: true,

        search_query: String::new(),
        settings_open: false,
        join_modal_open: false,
        join_qr_cache: None,
        settings_section: SettingsSection::General,
        settings_query: String::new(),
        update_checker,
        startup_update_checked: false,

        exiting: false,
        in_background: silent_start,
        close_hover: false,
        applied_dark_mode: None,
        first_ui_frame: true,

        thumb_cache: HashMap::new(),
        preview_bitmap: None,
        preview_entry_id: None,
        preview_open: false,
        focus_history_search: false,

        recording_hotkey: None,
        pending_replies: Vec::new(),
        pending_copy_rx: Vec::new(),
        pending_toasts: VecDeque::new(),

        pair_input: String::new(),
        show_pair_code: false,
        new_pair_code: None,
        confirm_unpair: false,

        rename_target: String::new(),
        rename_input: String::new(),
        confirm_clear: false,
    };

    let opts = window_options(light_theme, dark_theme, appearance);
    if silent_start {
        run_in_background(opts, app)
    } else {
        run(opts, app)
    }
}

fn window_options(light: Theme, dark: Theme, appearance: Appearance) -> Options {
    let mut opts = Options::new(APP_TITLE)
        .size(1080, 720)
        .min_size(860, 560)
        .centered()
        .decorations(false)
        .themes(light, dark)
        .appearance(appearance)
        .locale(Locale::zh_cn());
    if let Some(bmp) = brand_bitmap() {
        opts = opts.icon(bmp.clone());
    }
    opts
}

fn brand_bitmap() -> Option<&'static Bitmap> {
    static ICON: OnceLock<Option<Bitmap>> = OnceLock::new();
    ICON.get_or_init(|| Bitmap::from_png(include_bytes!("../assets/logo.png")).ok())
        .as_ref()
}

fn brand_thumb_32() -> Option<Bitmap> {
    static ICON: OnceLock<Option<Bitmap>> = OnceLock::new();
    ICON.get_or_init(|| {
        let img = image::load_from_memory(include_bytes!("../assets/logo.png")).ok()?;
        let rgba = img.resize_exact(32, 32, image::imageops::FilterType::Lanczos3).to_rgba8();
        Bitmap::from_rgba(rgba.width(), rgba.height(), rgba.into_raw())
    })
    .clone()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    History,
    Status,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsSection {
    General,
    Appearance,
    Pairing,
    Shortcuts,
    Updates,
    About,
}

impl SettingsSection {
    const ALL: [SettingsSection; 6] = [
        Self::General,
        Self::Appearance,
        Self::Pairing,
        Self::Shortcuts,
        Self::Updates,
        Self::About,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::General => "常规",
            Self::Appearance => "外观",
            Self::Pairing => "配对码",
            Self::Shortcuts => "快捷键",
            Self::Updates => "更新",
            Self::About => "关于",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::General => IconName::Settings,
            Self::Appearance => IconName::Contrast,
            Self::Pairing => IconName::Shield,
            Self::Shortcuts => IconName::Keyboard,
            Self::Updates => IconName::Download,
            Self::About => IconName::Info,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SRow {
    SyncFeature,
    ClipFeature,
    SyncEnabled,
    ShotToClip,
    LatestOnly,
    ShowTray,
    SilentStart,
    AlwaysOnTop,
    HideToBg,
    QuitApp,
    Mode,
    LightTheme,
    DarkTheme,
    Compact,
    PairStatus,
    QrPair,
    PairInput,
    GenPair,
    Unpair,
    HotkeyShow,
    HotkeyToggle,
    OpenConfigDir,
    UpdateCheck,
    UpdateStartup,
    Links,
}

struct SGroup {
    section: SettingsSection,
    title: &'static str,
    rows: &'static [SRow],
}

const SGROUPS: &[SGroup] = &[
    SGroup {
        section: SettingsSection::General,
        title: "同步开关",
        rows: &[
            SRow::SyncFeature,
            SRow::ClipFeature,
            SRow::SyncEnabled,
            SRow::ShotToClip,
            SRow::LatestOnly,
        ],
    },
    SGroup {
        section: SettingsSection::General,
        title: "启动与后台",
        rows: &[
            SRow::ShowTray,
            SRow::SilentStart,
            SRow::AlwaysOnTop,
            SRow::OpenConfigDir,
            SRow::HideToBg,
            SRow::QuitApp,
        ],
    },
    SGroup {
        section: SettingsSection::Appearance,
        title: "主题",
        rows: &[SRow::Mode, SRow::LightTheme, SRow::DarkTheme],
    },
    SGroup {
        section: SettingsSection::Appearance,
        title: "界面",
        rows: &[SRow::Compact],
    },
    SGroup {
        section: SettingsSection::Pairing,
        title: "配对码与钥匙",
        rows: &[
            SRow::PairStatus,
            SRow::QrPair,
            SRow::PairInput,
            SRow::GenPair,
            SRow::Unpair,
        ],
    },
    SGroup {
        section: SettingsSection::Shortcuts,
        title: "全局快捷键",
        rows: &[SRow::HotkeyShow, SRow::HotkeyToggle],
    },
    SGroup {
        section: SettingsSection::Updates,
        title: "更新",
        rows: &[SRow::UpdateCheck, SRow::UpdateStartup],
    },
    SGroup {
        section: SettingsSection::About,
        title: "更多",
        rows: &[SRow::Links],
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HotkeySlot {
    Show,
    Toggle,
}

enum PendingReply {
    PairGen(oneshot::Receiver<Result<String, String>>),
    Msg(oneshot::Receiver<String>),
    Unpair(oneshot::Receiver<Result<(), String>>),
}

enum RowAction {
    Copy(ClipEntry),
    TogglePin(String),
    Remove(String),
    Preview(String),
}

fn set_low_priority(low: bool) {
    unsafe {
        let proc = GetCurrentProcess();
        let prio = if low {
            BELOW_NORMAL_PRIORITY_CLASS
        } else {
            NORMAL_PRIORITY_CLASS
        };
        let _ = SetPriorityClass(proc, prio);
        if low {
            let _ = SetProcessWorkingSetSize(proc, usize::MAX, usize::MAX);
        }
    }
}

/// 同步窗口类背景刷为主题外框色，避免无边框窗口切换主题/首帧时闪白或闪灰。
#[cfg(windows)]
fn prevent_white_background_erase(frame: Color) {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(
            lp_enum_func: Option<unsafe extern "system" fn(*mut c_void, isize) -> i32>,
            l_param: isize,
        ) -> i32;
        fn GetWindowThreadProcessId(hwnd: *mut c_void, lpdw_process_id: *mut u32) -> u32;
        fn GetWindowTextLengthW(hwnd: *mut c_void) -> i32;
        fn GetWindowTextW(hwnd: *mut c_void, lp_string: *mut u16, n_max_count: i32) -> i32;
        fn SetClassLongPtrW(hwnd: *mut c_void, n_index: i32, dw_new_long: isize) -> isize;
    }
    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn CreateSolidBrush(color: u32) -> *mut c_void;
        fn DeleteObject(hobj: *mut c_void) -> i32;
    }

    unsafe extern "system" fn find_main(hwnd: *mut c_void, lparam: isize) -> i32 {
        unsafe {
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != std::process::id() {
                return 1;
            }
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 || len > 64 {
                return 1;
            }
            let mut buf = [0u16; 64];
            let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), 64);
            let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
            if title != APP_TITLE {
                return 1;
            }
            *(lparam as *mut *mut c_void) = hwnd;
            0
        }
    }

    static BRUSH: AtomicIsize = AtomicIsize::new(0);
    static BRUSH_COLOR: AtomicU32 = AtomicU32::new(u32::MAX);
    const GCLP_HBRBACKGROUND: i32 = -10;

    let colorref = (((frame.b * 255.0).round() as u32) & 0xff) << 16
        | (((frame.g * 255.0).round() as u32) & 0xff) << 8
        | (((frame.r * 255.0).round() as u32) & 0xff);

    if BRUSH_COLOR.load(Ordering::Relaxed) == colorref {
        return;
    }

    unsafe {
        let mut found: *mut c_void = std::ptr::null_mut();
        EnumWindows(Some(find_main), (&raw mut found) as isize);
        if found.is_null() {
            return;
        }
        let b = CreateSolidBrush(colorref) as isize;
        if b == 0 {
            return;
        }
        SetClassLongPtrW(found, GCLP_HBRBACKGROUND, b);
        let old = BRUSH.swap(b, Ordering::Relaxed);
        if old != 0 {
            DeleteObject(old as *mut c_void);
        }
        BRUSH_COLOR.store(colorref, Ordering::Relaxed);
    }
}

struct ClipSyncApp {
    settings: Arc<SettingsStore>,
    devices: Arc<DeviceRegistry>,
    history: Arc<StdMutex<ClipHistory>>,
    worker: Arc<ClipWorkerHandle>,
    engine: Arc<EngineHandle>,
    instance: Option<SingleInstance>,
    gs: Option<GlobalShortcuts>,
    tray: Option<Tray>,
    tray_icon_bmp: Option<Bitmap>,
    tray_last_sync_on: Option<bool>,
    tray_last_tip: Option<String>,
    notifications: Option<Notifications>,
    hotkey_show_sc: Shortcut,
    hotkey_toggle_sc: Shortcut,
    shortcuts_initialized: bool,
    waker_slot: Arc<StdMutex<Option<Waker>>>,

    theme_cfg: ThemeSettings,
    theme_dirty: bool,
    always_on_top: bool,

    page: Page,
    sidebar_collapsed: bool,
    group_nav_open: bool,

    search_query: String,
    settings_open: bool,
    join_modal_open: bool,
    join_qr_cache: Option<(u64, Bitmap)>,
    settings_section: SettingsSection,
    settings_query: String,
    update_checker: UpdateChecker,
    startup_update_checked: bool,

    exiting: bool,
    in_background: bool,
    close_hover: bool,
    applied_dark_mode: Option<bool>,
    first_ui_frame: bool,

    thumb_cache: HashMap<String, Bitmap>,
    preview_bitmap: Option<(String, Bitmap, u32, u32, String)>,
    preview_entry_id: Option<String>,
    preview_open: bool,
    focus_history_search: bool,

    recording_hotkey: Option<HotkeySlot>,
    pending_replies: Vec<PendingReply>,
    pending_copy_rx: Vec<std_mpsc::Receiver<bool>>,
    pending_toasts: VecDeque<String>,

    pair_input: String,
    show_pair_code: bool,
    new_pair_code: Option<String>,
    confirm_unpair: bool,

    rename_target: String,
    rename_input: String,
    confirm_clear: bool,
}

impl ClipSyncApp {
    fn show_main_window(&mut self, app: &mut AppControl<'_>, token: Option<&str>) {
        if self.in_background {
            self.in_background = false;
            set_low_priority(false);
        }
        if !app.windows().contains(&Window::MAIN) {
            let (l, d) = self.theme_cfg.pair();
            app.open_window(Window::MAIN, window_options(l, d, self.theme_cfg.appearance.into()));
        }
        app.show_window(Window::MAIN);
        app.focus_window_with_token(Window::MAIN, token);
    }

    fn ensure_tray(&mut self, app: &mut AppControl<'_>) {
        if self.tray.is_none() {
            if self.tray_icon_bmp.is_none() {
                self.tray_icon_bmp = brand_thumb_32();
            }
            if let Some(icon) = self.tray_icon_bmp.clone() {
                match Tray::new(INSTANCE_ID, &icon) {
                    Ok(tray) => {
                        tray.wake_with(app.waker());
                        tray.set_tooltip("Ifboard 剪贴板同步");
                        self.tray_last_sync_on = None;
                        self.tray_last_tip = None;
                        self.tray = Some(tray);
                    }
                    Err(e) => {
                        logger::log(format!("create tray icon failed: {e}"));
                        if app.windows().is_empty() {
                            self.pending_toasts
                                .push_back("托盘图标不可用，已打开主窗口（可在设置中关闭托盘图标）".into());
                            self.show_main_window(app, None);
                        }
                    }
                }
            }
        }
        if let Some(tray) = &self.tray {
            tray.wake_with(app.waker());
        }
    }

    fn enter_background_cleanup(&mut self) {
        self.thumb_cache.clear();
        self.preview_bitmap = None;
        self.preview_entry_id = None;
        self.preview_open = false;
        self.in_background = true;
        set_low_priority(true);
    }

    fn register_initial_shortcuts(&mut self) {
        if self.shortcuts_initialized {
            return;
        }
        self.shortcuts_initialized = true;
        let Some(gs) = &self.gs else { return };
        if gs.register(self.hotkey_show_sc, "唤出 Ifboard 剪贴板同步窗口").is_err() {
            self.pending_toasts
                .push_back("唤出快捷键注册失败（可能被占用），可在设置中修改".into());
            logger::log("register hotkey_show failed".to_string());
        }
        if gs.register(self.hotkey_toggle_sc, "开关 Ifboard 剪贴板同步").is_err() {
            self.pending_toasts
                .push_back("同步开关快捷键注册失败（可能被占用），可在设置中修改".into());
        }
    }

    fn apply_hotkey(&mut self, slot: HotkeySlot, candidate: Shortcut) -> Result<(), String> {
        if candidate.mods.cmd {
            return Err("不支持 Win/Cmd 修饰键".into());
        }
        if !(candidate.mods.ctrl || candidate.mods.alt || candidate.mods.shift) {
            return Err("请至少包含 Ctrl、Alt 或 Shift 中的一个修饰键".into());
        }
        let canonical_text = shortcut_to_csharp(&candidate);
        let canonical = parse_hotkey_text(&canonical_text)?;

        let (old, other, setting_key, desc) = match slot {
            HotkeySlot::Show => (
                self.hotkey_show_sc,
                self.hotkey_toggle_sc,
                "HotkeyShow",
                "唤出 Ifboard 剪贴板同步窗口",
            ),
            HotkeySlot::Toggle => (
                self.hotkey_toggle_sc,
                self.hotkey_show_sc,
                "HotkeyToggleSync",
                "开关 Ifboard 剪贴板同步",
            ),
        };
        if canonical == other {
            return Err("该快捷键已被另一个功能占用".into());
        }
        let Some(gs) = &self.gs else {
            return Err("全局快捷键模块不可用".into());
        };
        if canonical == old {
            let text = shortcut_to_csharp(&canonical);
            let _ = self.settings.update(|m| {
                m.insert(setting_key.into(), Value::String(text));
            });
            return Ok(());
        }

        gs.unregister(old);
        match gs.register(canonical, desc) {
            Ok(()) => {
                match slot {
                    HotkeySlot::Show => self.hotkey_show_sc = canonical,
                    HotkeySlot::Toggle => self.hotkey_toggle_sc = canonical,
                }
                let text = shortcut_to_csharp(&canonical);
                self.settings
                    .update(|m| {
                        m.insert(setting_key.into(), Value::String(text));
                    })
                    .map_err(|e| format!("保存配置失败：{e}"))?;
                Ok(())
            }
            Err(e) => {
                let _ = gs.register(old, desc);
                Err(match e {
                    cpui_desktop::Error::Taken => "该快捷键已被其他程序占用，已恢复原快捷键".into(),
                    cpui_desktop::Error::Unsupported => "该按键组合不支持全局注册".into(),
                    other => format!("注册快捷键失败（{other}），已恢复原快捷键"),
                })
            }
        }
    }

    fn handle_tray_events(&mut self, app: &mut AppControl<'_>) {
        let show_tray = self.settings.snapshot().show_tray_icon;
        if show_tray {
            self.ensure_tray(app);
        } else if self.tray.is_some() {
            self.tray = None;
            self.tray_last_sync_on = None;
            self.tray_last_tip = None;
        }

        if let Some(tray) = &self.tray {
            let sync_on = self.settings.snapshot().clipboard_sync_enabled;
            let online = self.engine.snapshot_ui().peers.len();
            let tip = format!(
                "Ifboard 剪贴板同步\n剪贴板同步：{}\n在线设备：{} 台",
                if sync_on { "已开启" } else { "已关闭" },
                online
            );
            if self.tray_last_tip.as_deref() != Some(tip.as_str()) {
                self.tray_last_tip = Some(tip.clone());
                tray.set_tooltip(&tip);
            }
            if self.tray_last_sync_on != Some(sync_on) {
                self.tray_last_sync_on = Some(sync_on);
                tray.set_menu(
                    &TrayMenu::new()
                        .item(TrayItem::new("open", "显示主窗口"))
                        .item(TrayItem::new(
                            "toggle",
                            if sync_on { "关闭剪贴板同步" } else { "开启剪贴板同步" },
                        ))
                        .item(TrayItem::new("sync_now", "立即同步"))
                        .separator()
                        .item(TrayItem::new("settings", "设置"))
                        .separator()
                        .item(TrayItem::new("quit", "完全退出")),
                );
            }
        }
        let tray_events: Vec<TrayEvent> = self
            .tray
            .as_ref()
            .map(|tray| tray.events().collect())
            .unwrap_or_default();
        for ev in tray_events {
            match ev {
                TrayEvent::Clicked => self.show_main_window(app, None),
                TrayEvent::Menu(id) if id == "open" => self.show_main_window(app, None),
                TrayEvent::Menu(id) if id == "settings" => {
                    self.open_settings(SettingsSection::General);
                    self.show_main_window(app, None);
                }
                TrayEvent::Menu(id) if id == "toggle" => {
                    self.send_cmd(EngineCommand::ToggleSync { notify: true });
                }
                TrayEvent::Menu(id) if id == "sync_now" => self.send_sync_now(),
                TrayEvent::Menu(id) if id == "quit" => self.exiting = true,
                _ => {}
            }
        }
    }

    fn poll_desktop_events(&mut self, app: &mut AppControl<'_>) {
        let waker = app.waker();
        if let Ok(mut slot) = self.waker_slot.lock() {
            *slot = Some(waker.clone());
        }
        if let Some(gs) = &self.gs {
            gs.wake_with(waker.clone());
        }
        if let Some(inst) = &self.instance {
            inst.wake_with(waker.clone());
        }

        if let Some(inst) = &self.instance {
            let activations: Vec<_> = inst.activations().collect();
            for activation in activations {
                let silent_only = !activation.args().is_empty()
                    && activation.args().iter().all(|a| {
                        let s = a.to_string_lossy();
                        s == "--silent" || s == "--background"
                    });
                if !silent_only {
                    self.show_main_window(app, activation.activation_token());
                }
            }
        }

        if self.notifications.is_none() {
            self.notifications = Notifications::new("Ifboard 剪贴板同步", waker).ok();
        }

        self.handle_tray_events(app);

        if let Some(gs) = &self.gs {
            for ev in gs.events() {
                if let GsEvent::Pressed(sc) = ev {
                    if sc == self.hotkey_show_sc {
                        if !app.is_window_visible(Window::MAIN) {
                            self.show_main_window(app, None);
                        } else {
                            app.show_window(Window::MAIN);
                            app.focus_window(Window::MAIN);
                        }
                    } else if sc == self.hotkey_toggle_sc {
                        self.send_cmd(EngineCommand::ToggleSync { notify: true });
                    }
                }
            }
        }

        for t in self.engine.poll_toasts() {
            if let Some(n) = &self.notifications {
                let key = format!("sync-{}", now_ms());
                if let Err(e) = n.send(
                    key,
                    Notification::new(t.title.as_str())
                        .body(t.body.as_str())
                        .show_in_front(true),
                ) {
                    logger::log(format!("send toast failed: {e}"));
                    self.pending_toasts.push_back(t.body);
                }
            } else {
                self.pending_toasts.push_back(t.body);
            }
        }

        if let Some(n) = &self.notifications {
            if !n.clicked().is_empty() {
                self.show_main_window(app, None);
            }
        }

        let mut remaining = Vec::new();
        for mut pr in self.pending_replies.drain(..) {
            match &mut pr {
                PendingReply::PairGen(rx) => match rx.try_recv() {
                    Ok(Ok(code)) => {
                        self.show_pair_code = true;
                        self.new_pair_code = Some(code.clone());
                        self.pair_input = code;
                        self.pending_toasts
                            .push_back("已生成新配对码，请在手机端输入完成配对".into());
                    }
                    Ok(Err(e)) => self.pending_toasts.push_back(format!("生成配对码失败：{e}")),
                    Err(oneshot::error::TryRecvError::Empty) => remaining.push(pr),
                    Err(_) => self.pending_toasts.push_back("生成配对码失败（后台中断）".into()),
                },
                PendingReply::Msg(rx) => match rx.try_recv() {
                    Ok(msg) => self.pending_toasts.push_back(msg),
                    Err(oneshot::error::TryRecvError::Empty) => remaining.push(pr),
                    Err(_) => {}
                },
                PendingReply::Unpair(rx) => match rx.try_recv() {
                    Ok(Ok(())) => self.pending_toasts.push_back("已解除配对".into()),
                    Ok(Err(e)) => self.pending_toasts.push_back(format!("解绑失败：{e}")),
                    Err(oneshot::error::TryRecvError::Empty) => remaining.push(pr),
                    Err(_) => {}
                },
            }
        }
        self.pending_replies = remaining;

        let mut remain_copy = Vec::new();
        for rx in self.pending_copy_rx.drain(..) {
            match rx.try_recv() {
                Ok(true) => self.pending_toasts.push_back("配对码已复制到剪贴板".into()),
                Ok(false) => self
                    .pending_toasts
                    .push_back("复制配对码失败（剪贴板被占用）".into()),
                Err(std_mpsc::TryRecvError::Empty) => remain_copy.push(rx),
                Err(_) => {}
            }
        }
        self.pending_copy_rx = remain_copy;
    }

    fn send_cmd(&self, cmd: EngineCommand) {
        let _ = self.engine.cmd_tx.send(cmd);
    }

    fn send_sync_now(&mut self) {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(EngineCommand::SyncNow { reply: tx });
        self.pending_replies.push(PendingReply::Msg(rx));
    }

    fn open_settings(&mut self, section: SettingsSection) {
        self.settings_section = section;
        self.settings_query.clear();
        self.settings_open = true;
    }

    fn open_join_modal(&mut self) {
        // 先同步重置为「准备中」，避免首次绘制闪出上一次配对的结果文案
        if let Ok(mut g) = self.engine.join_state.lock() {
            *g = join::JoinPairState {
                seq: join::next_join_seq(),
                phase: JoinPairPhase::Qr,
                ..Default::default()
            };
        }
        self.join_qr_cache = None;
        self.join_modal_open = true;
        self.send_cmd(EngineCommand::StartJoinPairing);
    }

    fn set_appearance_pref(&mut self, ui: &mut Ui<'_>, pref: AppearancePref) {
        self.theme_cfg.appearance = pref;
        ui.set_appearance(Appearance::from(pref));
        let _ = self.theme_cfg.save(&self.settings);
    }

    fn retheme(&mut self, ui: &mut Ui<'_>) {
        let (l, d) = self.theme_cfg.pair();
        ui.set_themes(l, d);
        let _ = self.theme_cfg.save(&self.settings);
    }

    fn set_always_on_top_pref(&mut self, ui: &mut Ui<'_>, on: bool) {
        self.always_on_top = on;
        ui.set_always_on_top(on);
        let _ = self.settings.update(move |m| {
            m.insert("UiAlwaysOnTop".into(), Value::Bool(on));
        });
    }

    // ------------------------------------------------------------------
    // 外壳：标题栏 / 侧栏 / 内容卡片 / 底部状态栏（照抄 FeatherKit shell）
    // ------------------------------------------------------------------

    fn render_titlebar(&mut self, ui: &mut Ui<'_>) {
        let collapsed = self.sidebar_collapsed;
        let label = if collapsed { "展开侧栏" } else { "收起侧栏" };
        let icon = if collapsed {
            IconName::SidebarCollapsed
        } else {
            IconName::Sidebar
        };
        let search_w = (ui.window_size().0 * 0.32).clamp(SEARCH_MIN_W, SEARCH_MAX_W);

        ui.row()
            .w_fill()
            .h(TITLEBAR_HEIGHT)
            .pl(ISLAND_GAP + 6.0)
            .pr(ISLAND_GAP + 4.0)
            .gap(8)
            .items_center()
            .drag_window()
            .children(|ui| {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    if ui
                        .button(label)
                        .ghost()
                        .icon(icon)
                        .icon_only()
                        .tooltip(label)
                        .clicked()
                    {
                        self.sidebar_collapsed = !self.sidebar_collapsed;
                    }
                });

                // 中间搜索触发条（点击跳到历史页并聚焦历史页搜索框）
                let t = ui.theme();
                let dim = theme::text_dim(&t);
                let gb = theme::group_bg(&t);
                let (_, sresp) = ui
                    .row()
                    .w(search_w)
                    .h(CAPTION)
                    .px(10)
                    .gap(8)
                    .items_center()
                    .offset(0.0, 0.5)
                    .bg(gb)
                    .rounded(RADIUS_ROW)
                    .hover(|s| s.bg(t.muted))
                    .children_with_response(|ui| {
                        ui.icon(IconName::Search).size(14).text_color(t.muted_foreground);
                        ui.text("搜索剪贴板历史…")
                            .text_sm()
                            .text_color(dim)
                            .w_fill()
                            .truncate();
                        let accent_line = theme::accent_line(&t);
                        if self.page == Page::History && !self.search_query.trim().is_empty() {
                            ui.text(format!("已筛选 {}", self.search_query.chars().count()))
                                .text_sm()
                                .text_color(accent_line);
                        } else {
                            ui.kbd(shortcut_to_csharp(&self.hotkey_show_sc));
                        }
                    });
                ui.tooltip(&sresp, "跳到历史记录页并聚焦搜索框");
                if sresp.clicked() {
                    self.page = Page::History;
                    self.focus_history_search = true;
                }

                ui.row()
                    .w_fill()
                    .gap(2)
                    .items_center()
                    .justify_end()
                    .children(|ui| self.render_caption_buttons(ui));
            });
    }

    fn render_caption_buttons(&mut self, ui: &mut Ui<'_>) {
        let maximized = ui.window_maximized();
        let (max_icon, max_label) = if maximized {
            (IconName::WindowRestore, "还原")
        } else {
            (IconName::WindowMaximize, "最大化")
        };
        if ui
            .button("最小化")
            .ghost()
            .icon(IconName::Minus)
            .icon_only()
            .tab_stop(false)
            .tooltip("最小化")
            .clicked()
        {
            ui.minimize_window();
        }
        if ui
            .button(max_label)
            .ghost()
            .icon(max_icon)
            .icon_only()
            .tab_stop(false)
            .tooltip(max_label)
            .clicked()
        {
            ui.set_window_maximized(!maximized);
        }
        // 关闭按钮：FeatherKit 原版红底白字 hover
        let t = ui.theme();
        let was_hovered = self.close_hover;
        let glyph_color = if was_hovered {
            t.danger_foreground
        } else {
            t.muted_foreground
        };
        let (_, resp) = ui
            .row()
            .w(CAPTION)
            .h(CAPTION)
            .rounded(RADIUS_ROW)
            .items_center()
            .justify_center()
            .hover(|s| s.bg(t.danger))
            .children_with_response(|ui| {
                ui.icon(IconName::Close).size(14).text_color(glyph_color);
            });
        ui.tooltip(&resp, "关闭窗口到后台");
        let hovered = resp.hovered();
        if hovered != was_hovered {
            self.close_hover = hovered;
            ui.request_repaint();
        }
        if resp.clicked() {
            ui.hide_window();
        }
    }

    fn render_sidebar_island(&mut self, ui: &mut Ui<'_>) {
        let collapsed = self.sidebar_collapsed;
        let shown = ui.animate("sidebar-shown", if collapsed { 0.0 } else { 1.0 });
        if shown <= 0.0 {
            return;
        }
        let full = self.sidebar_w();
        let visible = (full * shown).round().max(0.0);
        let count = self.history.lock().map(|h| h.len()).unwrap_or(0);
        let online = self.engine.snapshot_ui().peers.len();

        ui.row()
            .w(visible)
            .h_fill()
            .overflow_hidden()
            .justify_end()
            .children(|ui| {
                ui.column()
                    .w(full)
                    .h_fill()
                    .bg_surface()
                    .rounded(RADIUS_CARD)
                    .opacity(shown)
                    .children(|ui| {
                        ui.column().fill().pt(8).pb(6).gap(4).children(|ui| {
                            ui.column().w_fill().px(8).gap(1).children(|ui| {
                                ui.sidebar_item(&mut self.page, Page::History, "剪贴板历史")
                                    .icon(IconName::History)
                                    .badge(count.to_string());
                            });

                            let fold_state = if self.group_nav_open {
                                Some((false, false))
                            } else {
                                let marked = self.page == Page::Status;
                                Some((true, marked))
                            };
                            let clicked = ui.column().w_fill().px(8).children(|ui| {
                                sidebar_caption(ui, "连接与同步", fold_state)
                            });
                            if clicked {
                                self.group_nav_open = !self.group_nav_open;
                            }
                            if self.group_nav_open {
                                ui.column().w_fill().px(8).gap(1).children(|ui| {
                                    let mut item = ui
                                        .sidebar_item(&mut self.page, Page::Status, "连接与设备")
                                        .icon(IconName::Monitor);
                                    if online > 0 {
                                        item = item.badge(online.to_string());
                                    }
                                    let _ = item;
                                });
                            }
                        });
                    });
            });
    }

    fn sidebar_w(&self) -> f32 {
        SIDEBAR_WIDTH
    }

    fn render_content_card(&mut self, ui: &mut Ui<'_>) {
        ui.column()
            .fill()
            .bg_surface()
            .rounded(RADIUS_CARD)
            .overflow_hidden()
            .children(|ui| {
                self.render_tab_strip(ui);
                match self.page {
                    Page::History => self.render_history_body(ui),
                    Page::Status => self.render_status_body(ui),
                }
            });
    }

    fn render_tab_strip(&mut self, ui: &mut Ui<'_>) {
        let t = ui.theme();
        let hover = theme::hover_bg(&t);
        let active_fill = theme::tab_fill(&t);
        ui.row()
            .w_fill()
            .h(44)
            .px(16)
            .gap(4)
            .items_center()
            .children(|ui| {
                for (page, label, icon) in [
                    (Page::History, "历史记录", IconName::History),
                    (Page::Status, "连接与状态", IconName::Monitor),
                ] {
                    let on = self.page == page;
                    let fg = if on { t.foreground } else { t.muted_foreground };
                    let (_, resp) = ui
                        .row()
                        .px(12)
                        .h(28)
                        .gap(6)
                        .items_center()
                        .rounded(RADIUS_ROW)
                        .bg(if on { active_fill } else { t.surface.alpha(0.0) })
                        .when(!on, |r| r.hover(|s| s.bg(hover)))
                        .children_with_response(|ui| {
                            ui.icon(icon).size(14).text_color(if on { theme::accent_line(&t) } else { t.muted_foreground });
                            ui.text(label).text_sm().text_color(fg).font_medium();
                        });
                    if resp.clicked() {
                        self.page = page;
                    }
                }

                ui.spacer();

                if self.page == Page::History {
                    if ui
                        .button("立即同步")
                        .ghost()
                        .small()
                        .icon(IconName::Sync)
                        .clicked()
                    {
                        self.send_sync_now();
                    }
                }
            });
        ui.row().w_fill().px(16).children(|ui| {
            ui.separator();
        });
    }

    fn render_history_body(&mut self, ui: &mut Ui<'_>) {
        let all = self.history.lock().map(|h| h.snapshot()).unwrap_or_default();
        let total_unpinned = all.iter().filter(|e| !e.pinned).count();
        let q = self.search_query.trim().to_lowercase();
        let filtered: Vec<ClipEntry> = all
            .iter()
            .filter(|e| {
                q.is_empty()
                    || e.preview_text().to_lowercase().contains(&q)
                    || e.from_name.to_lowercase().contains(&q)
                    || e.file_path.as_deref().unwrap_or("").to_lowercase().contains(&q)
            })
            .cloned()
            .collect();

        ui.column().fill().children(|ui| {
            // FeatherKit tool_header + 固定工具条（输入框位置固定不跳动）
            ui.column().w_fill().px(24).pt(14).pb(12).gap(12).children(|ui| {
                ui.column().w_fill().gap(2).children(|ui| {
                    ui.heading("剪贴板历史");
                    ui.text("手机同步内容与本机复制实时记录；单击文字条目复制回剪贴板，单击图片查看大图")
                        .text_sm()
                        .muted();
                });

                ui.row().w_fill().items_center().justify_between().children(|ui| {
                    let search_resp = ui
                        .text_input(&mut self.search_query)
                        .icon(IconName::Search)
                        .placeholder("筛选文字内容、来源或文件名…")
                        .clearable()
                        .w(340)
                        .response();
                    if self.focus_history_search {
                        self.focus_history_search = false;
                        ui.focus(&search_resp);
                    }
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.text(format!("显示 {} / {} 条", filtered.len(), total_unpinned + all.iter().filter(|e| e.pinned).count()))
                            .text_sm()
                            .muted();
                        if ui
                            .button("清空未置顶")
                            .outline()
                            .small()
                            .icon(IconName::Trash)
                            .disabled(total_unpinned == 0)
                            .clicked()
                        {
                            self.confirm_clear = true;
                        }
                    });
                });
            });

            if filtered.is_empty() {
                let t = ui.theme();
                ui.column().fill().items_center().justify_center().children(|ui| {
                    ui.column().w(320).gap(10).items_center().children(|ui| {
                        ui.icon(IconName::Clipboard).size(36).text_color(t.muted_foreground);
                        ui.text(if all.is_empty() { "暂无剪贴板历史" } else { "没有匹配的历史记录" })
                            .font_semibold();
                        ui.text("关闭窗口只会隐藏界面，后台仍持续记录剪贴板同步")
                            .text_sm()
                            .muted();
                    });
                });
            } else {
                let ids: Vec<String> = filtered.iter().map(|e| e.id.clone()).collect();
                let mut actions: Vec<RowAction> = Vec::new();
                if self.thumb_cache.len() > 32 {
                    self.thumb_cache.clear();
                }
                ui.column().fill().px(24).pb(14).children(|ui| {
                    ui.list(filtered.len())
                        .row_height(96)
                        .estimated_row_height(96)
                        .fill()
                        .scrollbar_gutter()
                        .row_key(move |i| ids[i].clone())
                        .show(|ui, row| {
                            if row >= filtered.len() {
                                return;
                            }
                            let entry = filtered[row].clone();
                            ui.column().w_fill().h_fill().pb(8).children(|ui| {
                                self.render_history_row(ui, &entry, &mut actions);
                            });
                        });
                });

                for act in actions {
                    match act {
                        RowAction::Copy(entry) => {
                            self.worker.enqueue(WorkerJob::PutLocalHistory { entry });
                        }
                        RowAction::TogglePin(id) => {
                            if let Ok(mut h) = self.history.lock() {
                                h.toggle_pin(&id);
                            }
                        }
                        RowAction::Remove(id) => {
                            if let Ok(mut h) = self.history.lock() {
                                h.remove(&id);
                            }
                            self.thumb_cache.remove(&id);
                        }
                        RowAction::Preview(id) => {
                            self.preview_entry_id = Some(id);
                            self.preview_bitmap = None;
                            self.preview_open = true;
                        }
                    }
                }
            }
        });
    }

    fn render_history_row(
        &mut self,
        ui: &mut Ui<'_>,
        entry: &ClipEntry,
        actions: &mut Vec<RowAction>,
    ) {
        let t = ui.theme();
        let mut thumb_bmp: Option<Bitmap> = None;
        if entry.is_image() {
            if let Some(c) = self.thumb_cache.get(&entry.id) {
                thumb_bmp = Some(c.clone());
            } else if let Ok(dyn_img) = image::load_from_memory(&entry.data) {
                let rgba = dyn_img.to_rgba8();
                let tw = rgba.width().min(240);
                let th = if rgba.width() > 0 {
                    (rgba.height() as u64 * tw as u64 / rgba.width() as u64).max(1) as u32
                } else {
                    120
                };
                let small = image::imageops::thumbnail(&rgba, tw, th);
                if let Some(b) =
                    Bitmap::from_rgba(small.width(), small.height(), small.into_raw())
                {
                    self.thumb_cache.insert(entry.id.clone(), b.clone());
                    thumb_bmp = Some(b);
                }
            }
        }

        let time_str = chrono::Local
            .timestamp_millis_opt(entry.ts)
            .single()
            .map(|dt| dt.format("%H:%M:%S").to_string())
            .unwrap_or_default();
        let from_name = if entry.from_name.trim().is_empty() {
            "本机".to_string()
        } else {
            entry.from_name.clone()
        };
        let preview = if entry.is_file() {
            format!("文件：{}", entry.file_path.as_deref().unwrap_or(""))
        } else if entry.is_image() {
            format!("图片 · {:.1} KB", entry.data.len() as f64 / 1024.0)
        } else {
            entry.preview_text().trim().to_string()
        };

        let card_bg = theme::group_bg(&t);
        let (_, resp) = ui
            .row()
            .w_fill()
            .h_fill()
            .p(10)
            .gap(12)
            .bg(card_bg)
            .rounded(RADIUS_PANEL)
            .hover(|s| s.bg(t.muted))
            .items_center()
            .children_with_response(|ui| {
                ui.row()
                    .w(68)
                    .h(60)
                    .bg(t.surface)
                    .rounded(8)
                    .items_center()
                    .justify_center()
                    .children(|ui| {
                        if let Some(b) = &thumb_bmp {
                            ui.image(b).size(64.0, 56.0);
                        } else {
                            ui.icon(if entry.is_file() {
                                IconName::File
                            } else {
                                IconName::FileText
                            })
                            .size(22)
                            .text_color(t.muted_foreground);
                        }
                    });

                ui.column().w_fill().h_fill().justify_between().py(2).children(|ui| {
                    ui.row().w_fill().items_center().gap(8).children(|ui| {
                        ui.text(from_name).text_sm().font_semibold().truncate();
                        if entry.pinned {
                            ui.text("已置顶").text_sm().text_color(theme::accent_line(&t));
                        }
                        ui.text(time_str).text_sm().muted();
                    });
                    ui.text(preview).line_clamp(2).w_fill();
                });

                ui.row().gap(2).items_center().children(|ui| {
                    let pin_tip = if entry.pinned { "取消置顶" } else { "置顶" };
                    if ui
                        .button(pin_tip)
                        .ghost()
                        .icon(IconName::Pin)
                        .icon_only()
                        .tooltip(pin_tip)
                        .clicked()
                    {
                        actions.push(RowAction::TogglePin(entry.id.clone()));
                    }
                    if entry.is_image()
                        && ui
                            .button("查看大图")
                            .ghost()
                            .icon(IconName::Eye)
                            .icon_only()
                            .tooltip("查看大图")
                            .clicked()
                    {
                        actions.push(RowAction::Preview(entry.id.clone()));
                    }
                    if ui
                        .button("复制到剪贴板")
                        .ghost()
                        .icon(IconName::Copy)
                        .icon_only()
                        .tooltip("复制到剪贴板")
                        .clicked()
                    {
                        actions.push(RowAction::Copy(entry.clone()));
                    }
                    if ui
                        .button("删除")
                        .ghost()
                        .icon(IconName::Trash)
                        .icon_only()
                        .tooltip("删除这条历史")
                        .clicked()
                    {
                        actions.push(RowAction::Remove(entry.id.clone()));
                    }
                });
            });

        if resp.double_clicked() {
            actions.push(RowAction::Copy(entry.clone()));
        } else if resp.clicked() {
            if entry.is_image() {
                actions.push(RowAction::Preview(entry.id.clone()));
            } else {
                actions.push(RowAction::Copy(entry.clone()));
            }
        }
    }

    fn render_status_body(&mut self, ui: &mut Ui<'_>) {
        let uist = self.engine.snapshot_ui();
        let snap = self.settings.snapshot();
        let devices_all = self.devices.all();
        let online_ids: Vec<String> = uist.peers.iter().map(|p| p.device_id.clone()).collect();

        ui.scroll().fill().px(24).pt(14).pb(24).gap(18).children(|ui| {
            ui.column().w_fill().gap(2).children(|ui| {
                ui.heading("连接与状态");
                ui.text("局域网会话、设备名册与钥匙指纹；点击左下状态文本也可快速开关同步")
                    .text_sm()
                    .muted();
            });

            self.render_status_groups(ui, &uist, &snap, &devices_all, &online_ids);
        });
    }

    fn render_status_groups(
        &mut self,
        ui: &mut Ui<'_>,
        uist: &crate::sync_engine::UiStateSnapshot,
        snap: &crate::config::SettingsSnapshot,
        devices_all: &[crate::devices::DeviceInfo],
        online_ids: &[String],
    ) {
        let t = ui.theme();
        group_section(ui, "运行详情", |ui| {
            option_row(ui, IconName::Monitor, "局域网端口", Some("TCP 同步端口 / UDP 发现端口".into()), |ui| {
                ui.text(format!("{} / {}", uist.listening_port, uist.listening_udp_port)).muted();
            });
            if !uist.key_fp.is_empty() {
                option_row(ui, IconName::Key, "钥匙指纹", Some("用于确认两端使用同一组配对钥匙".into()), |ui| {
                    ui.text(uist.key_fp.clone()).muted();
                });
            }
            option_row(
                ui,
                IconName::Smartphone,
                "扫码配对",
                Some("电脑显示一次性二维码，手机 Ifboard 扫码即可加入局域网同步".into()),
                |ui| {
                    if ui
                        .button("配对二维码")
                        .outline()
                        .icon(IconName::Smartphone)
                        .clicked()
                    {
                        self.open_join_modal();
                    }
                },
            );
            option_row(
                ui,
                IconName::Sync,
                "立即同步",
                Some("向当前在线设备请求同步并推送本机最新剪贴板".into()),
                |ui| {
                    if ui.button("立即同步").outline().icon(IconName::Sync).clicked() {
                        self.send_sync_now();
                    }
                },
            );
            option_row(
                ui,
                if snap.clipboard_sync_enabled { IconName::Link } else { IconName::Lock },
                "剪贴板同步开关",
                Some(if snap.clipboard_sync_enabled {
                    "同步已开启，点击右侧按钮关闭".into()
                } else {
                    "同步已关闭，点击右侧按钮开启（未配对时不会联网）".into()
                }),
                |ui| {
                    if ui
                        .button(if snap.clipboard_sync_enabled { "关闭同步" } else { "开启同步" })
                        .outline()
                        .clicked()
                    {
                        self.send_cmd(EngineCommand::ToggleSync { notify: true });
                    }
                },
            );
            if !snap.has_pair {
                option_row(ui, IconName::Shield, "尚未设置配对码", Some("配对后才能与手机建立加密局域网会话".into()), |ui| {
                    if ui.button("去设置配对码").primary().icon(IconName::Settings).clicked() {
                        self.open_settings(SettingsSection::Pairing);
                    }
                });
            }
        });

        group_section(ui, &format!("已连接设备（{}）", uist.peers.len()), |ui| {
            if uist.peers.is_empty() {
                ui.row().w_fill().px(14).py(12).children(|ui| {
                    ui.text("暂无在线会话。确保手机与电脑在同一局域网并已填入配对码。")
                        .text_sm()
                        .muted();
                });
            }
            for p in &uist.peers {
                ui.key(("peer-row", &p.device_id), |ui| {
                    option_row(
                        ui,
                        IconName::Smartphone,
                        p.name.clone(),
                        Some(format!("协议 v{} · 在线", p.ver)),
                        |ui| {
                            if ui.button("备注").outline().icon(IconName::Edit).clicked() {
                                self.rename_target = p.device_id.clone();
                                self.rename_input = p.name.clone();
                                ui.open_dialog("rename_device");
                            }
                        },
                    );
                });
            }
        });

        let others: Vec<_> = devices_all
            .iter()
            .filter(|d| !online_ids.contains(&d.id))
            .collect();
        group_section(ui, "设备名册（含离线与历史设备）", |ui| {
            if others.is_empty() {
                ui.row().w_fill().px(14).py(12).children(|ui| {
                    ui.text("名册中暂无其他离线设备").text_sm().muted();
                });
            }
            for d in others {
                ui.key(("dev-row", &d.id), |ui| {
                    let is_self = d.id == snap.device_id;
                    let subtitle = if is_self {
                        "本机设备".to_string()
                    } else {
                        format!("离线 · {}", d.plat)
                    };
                    option_row(
                        ui,
                        if is_self { IconName::Laptop } else { IconName::Smartphone },
                        d.display_name(),
                        Some(subtitle),
                        |ui| {
                            ui.row().gap(6).children(|ui| {
                                if ui.button("备注").outline().clicked() {
                                    self.rename_target = d.id.clone();
                                    self.rename_input =
                                        d.alias.clone().unwrap_or_else(|| d.name.clone());
                                    ui.open_dialog("rename_device");
                                }
                                if !is_self && ui.button("移除").danger().clicked() {
                                    self.send_cmd(EngineCommand::ForgetDevice { id: d.id.clone() });
                                }
                            });
                        },
                    );
                });
            }
            let _ = t;
        });
    }

    fn render_statusbar(&mut self, ui: &mut Ui<'_>) {
        let uist = self.engine.snapshot_ui();
        ui.row()
            .w_fill()
            .h(STATUS_H)
            .pl(ISLAND_GAP + 8.0)
            .pr(ISLAND_GAP + 2.0)
            .gap(6)
            .items_center()
            .text_sm()
            .children(|ui| {
                let t = ui.theme();
                let dim = theme::text_dim(&t);
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.text("剪贴板同步").muted().truncate();
                    crumb_arrow(ui, dim);
                    ui.text(match self.page {
                        Page::History => "历史记录",
                        Page::Status => "连接与状态",
                    });
                    crumb_arrow(ui, dim);
                    if ui
                        .button(uist.status.clone())
                        .link()
                        .small()
                        .tooltip("点击切换剪贴板同步开关")
                        .clicked()
                    {
                        self.send_cmd(EngineCommand::ToggleSync { notify: true });
                    }
                    let online = uist.peers.len();
                    if online > 0 {
                        ui.text(format!("· {online} 台在线")).muted();
                    }
                });

                let mut pinned = self.always_on_top;
                let pin_label = if pinned { "取消窗口置顶" } else { "窗口置顶" };
                if ui
                    .toggle(&mut pinned, pin_label)
                    .small()
                    .icon(IconName::Pin)
                    .icon_only()
                    .tooltip(pin_label)
                    .changed()
                {
                    self.set_always_on_top_pref(ui, pinned);
                }

                let pref = self.theme_cfg.appearance;
                let (icon, next) = match pref {
                    AppearancePref::System => (IconName::Monitor, AppearancePref::Light),
                    AppearancePref::Light => (IconName::Sun, AppearancePref::Dark),
                    AppearancePref::Dark => (IconName::Moon, AppearancePref::System),
                };
                let tip = format!("主题模式：当前{}（点击切换为{}）", pref.label(), next.label());
                if ui
                    .button(&tip)
                    .ghost()
                    .small()
                    .icon(icon)
                    .icon_only()
                    .tooltip(&tip)
                    .clicked()
                {
                    self.set_appearance_pref(ui, next);
                }

                if ui
                    .button("设置")
                    .ghost()
                    .small()
                    .icon(IconName::Settings)
                    .icon_only()
                    .tooltip("设置")
                    .clicked()
                {
                    self.open_settings(SettingsSection::General);
                }
            });
    }

    // ------------------------------------------------------------------
    // 设置弹窗（方案 A：照抄 FeatherKit settings_page.rs）
    // ------------------------------------------------------------------

    fn render_settings_modal(&mut self, ui: &mut Ui<'_>) {
        // 与 FeatherKit `settings_page::show` 一致：每帧都调用 modal，内部动画归零后自动停止渲染，
        // 这样关闭时才会有平滑的淡出过程（淡出期间 `disabled(!live)` 不响应输入）。
        let mut open = self.settings_open;
        let mut close = false;
        let allow_escape = self.recording_hotkey.is_none()
            && !self.preview_open
            && !self.join_modal_open
            && !ui.is_dialog_open("confirm_exit");

        modal_card(
            ui,
            ("settings", "panel"),
            &mut open,
            ModalSpec {
                width: SETTINGS_CARD_W,
                height: Some(SETTINGS_CARD_H),
                dim: 2.0,
            },
            allow_escape,
            |ui| {
                let t = ui.theme();
                let nav_bg = theme::group_bg(&t);
                let nav_top = (SETTINGS_HEADER_H - t.control_height) / 2.0;
                let surface = t.surface;
                ui.row()
                    .fill()
                    .items_stretch()
                    .bg(nav_bg)
                    .rounded(RADIUS_PANEL)
                    .children(|ui| {
                        ui.column()
                            .w(SETTINGS_NAV_W)
                            .h_fill()
                            .px(8)
                            .pt(nav_top)
                            .gap(8)
                            .children(|ui| self.render_settings_nav(ui));

                        ui.column()
                            .fill()
                            .bg(surface)
                            .rounded(RADIUS_PANEL)
                            .children(|ui| {
                                if self.render_settings_header(ui) {
                                    close = true;
                                }
                                ui.scroll().fill().px(SETTINGS_PAD).pb(24).pt(4).gap(18).children(|ui| {
                                    self.render_settings_body(ui);
                                });
                            });
                    });
            },
        );

        self.settings_open = open && !close;
    }

    fn render_join_modal(&mut self, ui: &mut Ui<'_>) {
        // 与设置弹窗一致：关闭时也继续调用 modal_card，让淡出动画播放完整
        let st = self
            .engine
            .join_state
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();

        let in_transition = matches!(
            st.phase,
            JoinPairPhase::Joining | JoinPairPhase::Finishing
        );

        // 二维码位图按会话序号缓存，避免每帧重新编码矩阵
        let qr_bitmap: Option<Bitmap> = if st.phase == JoinPairPhase::Qr && !st.qr_text.is_empty() {
            if let Some((cached_seq, bmp)) = &self.join_qr_cache {
                if *cached_seq == st.seq {
                    Some(bmp.clone())
                } else {
                    self.join_qr_cache = None;
                    self.build_join_qr_bitmap(st.seq, &st.qr_text)
                }
            } else {
                self.build_join_qr_bitmap(st.seq, &st.qr_text)
            }
        } else {
            None
        };

        let mut open = self.join_modal_open;
        let mut close = false;
        let allow_escape = !in_transition
            && self.recording_hotkey.is_none()
            && !self.preview_open
            && !ui.is_dialog_open("confirm_exit")
            && !ui.is_dialog_open("confirm_clear");

        modal_card(
            ui,
            ("join-qr", "panel"),
            &mut open,
            ModalSpec {
                width: 420.0,
                height: Some(540.0),
                dim: 1.6,
            },
            allow_escape,
            |ui| {
                let t = ui.theme();
                let dim = theme::text_dim(&t);
                let body_text = theme::ink(&t);

                ui.column().fill().items_stretch().children(|ui| {
                    // 顶栏：标题 + 右上角关闭图标按钮（FeatherKit 弹窗样式）
                    ui.row()
                        .w_fill()
                        .h(52.0)
                        .pl(22)
                        .pr(12)
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.text("扫码配对").font_semibold().text_size(16.0);
                            if ui
                                .button("关闭")
                                .ghost()
                                .icon(IconName::Close)
                                .icon_only()
                                .tooltip(if in_transition {
                                    "配对正在收尾，请稍候"
                                } else {
                                    "关闭并取消本次配对"
                                })
                                .disabled(in_transition)
                                .clicked()
                            {
                                close = true;
                            }
                        });

                    // 内容区
                    ui.column()
                        .fill()
                        .w_fill()
                        .px(24)
                        .gap(12)
                        .items_center()
                        .justify_center()
                        .children(|ui| {
                            match st.phase {
                                JoinPairPhase::Idle | JoinPairPhase::Qr => {
                                    if let Some(bmp) = &qr_bitmap {
                                        let (bw, bh) = bmp.size();
                                        // 原生 GPU 圆角裁剪（style.clip + radius 走 within_rounded 抗锯齿层），无位图锯齿
                                        ui.column()
                                            .style(
                                                Style::column()
                                                    .w(bw as f32)
                                                    .h(bh as f32)
                                                    .rounded(12.0)
                                                    .overflow_hidden(),
                                            )
                                            .children(|ui| {
                                                ui.image(bmp).size(bw as f32, bh as f32);
                                            });
                                        let rem_ms = (st.expires_at_ms - now_ms()).max(0);
                                        let mins = rem_ms / 60_000;
                                        let secs = (rem_ms % 60_000) / 1_000;
                                        ui.text(format!("有效剩余 {mins:02}:{secs:02} · 仅限局域网一次性配对"))
                                            .text_sm()
                                            .text_color(dim);
                                        ui.text("1. 手机打开 Ifboard「同步设置向导 → 再加一台设备 → 扫一扫」")
                                            .text_sm()
                                            .text_color(body_text)
                                            .w_fill();
                                        ui.text("2. 扫描上方二维码，核对手机与电脑上显示的 4 位数字")
                                            .text_sm()
                                            .text_color(body_text)
                                            .w_fill();
                                        ui.text("3. 在电脑端点击「允许加入」，手机即自动填入配对码并开启同步")
                                            .text_sm()
                                            .text_color(dim)
                                            .w_fill();
                                    } else {
                                        ui.spinner();
                                        ui.text("正在准备局域网二维码…").text_sm().muted();
                                    }
                                }
                                JoinPairPhase::Confirm => {
                                    ui.text("收到手机配对请求")
                                        .font_semibold()
                                        .text_size(15.0)
                                        .text_color(body_text);
                                    ui.text(format!("设备：{}", st.peer_name))
                                        .text_sm()
                                        .text_color(dim);
                                    ui.column()
                                        .w_fill()
                                        .rounded(RADIUS_CARD)
                                        .py(20)
                                        .items_center()
                                        .gap(8)
                                        .children(|ui| {
                                            ui.text("核对数字").text_sm().muted();
                                            ui.text(&st.verify_code)
                                                .text_size(44.0)
                                                .font_bold()
                                                .mono()
                                                .letter_spacing(8.0)
                                                .text_color(body_text);
                                        });
                                    ui.text("请确认手机屏幕上显示的 4 位数字与此完全一致，以防误连")
                                        .text_sm()
                                        .text_color(dim);
                                }
                                JoinPairPhase::Joining => {
                                    ui.spinner();
                                    ui.text("正在向对方发送配对信息…").muted();
                                }
                                JoinPairPhase::Finishing => {
                                    ui.spinner();
                                    ui.text("已配对成功，正在完成收尾…")
                                        .font_semibold()
                                        .text_color(body_text);
                                    ui.text("手机若询问是否搬设置，点「不用」即可（剪贴板配对已生效）")
                                        .text_sm()
                                        .muted();
                                }
                                JoinPairPhase::Done => {
                                    ui.heading("配对完成");
                                    ui.text(&st.message)
                                        .text_sm()
                                        .text_color(body_text);
                                    ui.text("手机已换用配对码，局域网发现成功后会自动连上（主界面可查看连接状态）")
                                        .text_sm()
                                        .muted();
                                }
                                JoinPairPhase::Failed => {
                                    ui.text("本次配对未完成")
                                        .font_semibold()
                                        .text_size(15.0)
                                        .text_color(body_text);
                                    ui.text(&st.message)
                                        .text_sm()
                                        .muted();
                                    ui.text("临时二维码与临时端口已销毁，可直接生成新的二维码重试。")
                                        .text_sm()
                                        .muted();
                                }
                            }
                        });

                    // 底部按钮栏
                    ui.row()
                        .w_fill()
                        .h(64.0)
                        .px(20)
                        .gap(8)
                        .items_center()
                        .justify_end()
                        .children(|ui| {
                            match st.phase {
                                JoinPairPhase::Qr if qr_bitmap.is_some() => {
                                    if ui
                                        .button("复制配对文本")
                                        .outline()
                                        .icon(IconName::Copy)
                                        .tooltip("复制二维码链接文本；仅写入剪贴板且不进入历史、不同步给其他设备")
                                        .clicked()
                                    {
                                        if !st.qr_text.is_empty() {
                                            let (tx, rx) = std_mpsc::channel();
                                            self.worker.enqueue(WorkerJob::CopySensitive {
                                                text: st.qr_text.clone(),
                                                reply: tx,
                                            });
                                            self.pending_copy_rx.push(rx);
                                        }
                                    }
                                    if ui.button("关闭").outline().clicked() {
                                        close = true;
                                    }
                                }
                                JoinPairPhase::Confirm => {
                                    if ui.button("不允许").outline().clicked() {
                                        self.send_cmd(EngineCommand::DecideJoinPairing {
                                            allow: false,
                                        });
                                    }
                                    if ui.button("允许加入").primary().clicked() {
                                        self.send_cmd(EngineCommand::DecideJoinPairing {
                                            allow: true,
                                        });
                                    }
                                }
                                JoinPairPhase::Done => {
                                    if ui.button("完成").primary().clicked() {
                                        close = true;
                                    }
                                }
                                JoinPairPhase::Failed => {
                                    if ui.button("换一个码").outline().icon(IconName::Sync).clicked() {
                                        self.send_cmd(EngineCommand::StartJoinPairing);
                                    }
                                    if ui.button("关闭").primary().clicked() {
                                        close = true;
                                    }
                                }
                                _ => {
                                    if !in_transition && ui.button("关闭").outline().clicked() {
                                        close = true;
                                    }
                                }
                            }
                        });
                });
            },
        );

        let prev_open = self.join_modal_open;
        self.join_modal_open = open && !close;
        if prev_open && !self.join_modal_open {
            self.send_cmd(EngineCommand::CancelJoinPairing);
        }
    }

    fn build_join_qr_bitmap(&mut self, seq: u64, text: &str) -> Option<Bitmap> {
        // scale=5、静区 4 模块（20px 白边），圆角半径 15px（小于静区宽度，不裁到模块）
        let (w, h, rgba) = render_qr_rgba(text, 5, 4).ok()?;
        let bmp = Bitmap::from_rgba(w, h, rgba)?;
        self.join_qr_cache = Some((seq, bmp.clone()));
        Some(bmp)
    }

    fn update_status_desc(&self) -> String {
        let ver = env!("CARGO_PKG_VERSION");
        match self.update_checker.state() {
            UpdateState::Idle => format!("当前版本 v{ver}"),
            UpdateState::Checking { .. } => "正在从 GitHub 检查最新版本…".into(),
            UpdateState::UpToDate { latest_tag } => format!("当前已是最新版本（{latest_tag}）"),
            UpdateState::Available { release, .. } => {
                format!("发现新版本 {}，点击查看更新详情", release.tag_name)
            }
            UpdateState::Error { message } => format!("检查失败：{message}"),
        }
    }

    fn render_settings_nav(&mut self, ui: &mut Ui<'_>) {
        ui.text_input(&mut self.settings_query)
            .icon(IconName::Search)
            .placeholder("搜索设置")
            .clearable()
            .w_fill();
        let searching = !self.settings_query.trim().is_empty();
        ui.column().w_fill().gap(4).children(|ui| {
            for section in SettingsSection::ALL {
                let mut current = if searching {
                    None
                } else {
                    Some(self.settings_section)
                };
                let changed = ui
                    .sidebar_item(&mut current, Some(section), section.title())
                    .icon(section.icon())
                    .changed();
                if changed {
                    self.settings_section = section;
                    self.settings_query.clear();
                }
            }
        });
    }

    fn render_settings_header(&mut self, ui: &mut Ui<'_>) -> bool {
        let t = ui.theme();
        let dim = theme::text_dim(&t);
        let searching = !self.settings_query.trim().is_empty();
        let mut close = false;
        ui.row()
            .w_fill()
            .h(SETTINGS_HEADER_H)
            .pl(SETTINGS_PAD)
            .pr(12)
            .gap(8)
            .items_center()
            .children(|ui| {
                ui.text("设置").muted();
                ui.icon(IconName::ChevronRight).size(11).text_color(dim);
                if searching {
                    ui.text("搜索结果").w_fill().truncate();
                } else {
                    ui.text(self.settings_section.title()).w_fill().truncate();
                }
                close = ui
                    .button("关闭")
                    .ghost()
                    .icon(IconName::Close)
                    .icon_only()
                    .tooltip("关闭")
                    .clicked();
            });
        close
    }

    fn render_settings_body(&mut self, ui: &mut Ui<'_>) {
        if self.settings_section == SettingsSection::About && self.settings_query.trim().is_empty() {
            self.render_about_product(ui);
        }

        let query = self.settings_query.trim().to_lowercase();
        let searching = !query.is_empty();
        let mut any = false;

        for sec_group in SGROUPS {
            if !searching && sec_group.section != self.settings_section {
                continue;
            }
            let rows: Vec<SRow> = sec_group
                .rows
                .iter()
                .copied()
                .filter(|&r| self.row_visible(r))
                .filter(|&r| !searching || row_matches(self, r, &query))
                .collect();
            if rows.is_empty() {
                continue;
            }
            any = true;
            ui.key(("settings-group", sec_group.title), |ui| {
                if !searching && sec_group.title != self.settings_section.title() {
                    group_section(ui, sec_group.title, |ui| {
                        for row in &rows {
                            ui.key(("settings-row", row_key_str(*row)), |ui| {
                                self.setting_row(ui, *row);
                            });
                        }
                    });
                } else {
                    group(ui, |ui| {
                        for row in &rows {
                            ui.key(("settings-row", row_key_str(*row)), |ui| {
                                self.setting_row(ui, *row);
                            });
                        }
                    });
                }
            });
        }

        if searching && !any {
            ui.text("没有找到匹配的设置项").muted();
        }

        if !searching && self.settings_section == SettingsSection::About {
            let dim = theme::text_dim(&ui.theme());
            ui.row().w_fill().px(4).justify_center().children(|ui| {
                ui.text("纯局域网剪贴板同步 · 兼容 Ifboard 协议 · 界面基于 CPUI 构建")
                    .text_sm()
                    .text_color(dim);
            });
        }
    }

    fn row_visible(&self, row: SRow) -> bool {
        match row {
            SRow::Unpair => self.settings.snapshot().has_pair,
            _ => true,
        }
    }

    fn setting_row(&mut self, ui: &mut Ui<'_>, row: SRow) {
        let snap = self.settings.snapshot();
        match row {
            SRow::SyncFeature => setting_bool_row(ui, self, IconName::Sync, "启用剪贴板同步服务", "同步总功能开关", "SyncFeatureEnabled", snap.sync_feature_enabled),
            SRow::ClipFeature => setting_bool_row(ui, self, IconName::Clipboard, "剪贴板功能", "关闭后不监听本机复制，也不记录本地历史", "ClipboardFeatureEnabled", snap.clipboard_feature_enabled),
            SRow::SyncEnabled => {
                option_row(ui, IconName::Link, "剪贴板同步", Some("关闭后停止联网传输，本机历史仍继续记录".into()), |ui| {
                    let mut v = snap.clipboard_sync_enabled;
                    if ui.switch(&mut v, "").changed() {
                        self.send_cmd(EngineCommand::SetSyncEnabled { enabled: v, notify: true });
                    }
                });
            }
            SRow::ShotToClip => setting_bool_row(ui, self, IconName::FileImage, "手机截图写进剪贴板", "关闭时手机截图只进历史面板，不覆盖电脑剪贴板", "ClipScreenshotToClipboard", snap.clip_screenshot_to_clipboard),
            SRow::LatestOnly => setting_bool_row(ui, self, IconName::History, "手机连接时仅同步最新一条历史", "默认开启；避免重连时把多条旧历史一次性推入剪贴板", "ClipConnectLatestOnly", snap.clip_connect_latest_only),
            SRow::ShowTray => setting_bool_row(ui, self, IconName::Eye, "显示托盘图标", "默认开启。左键托盘唤出窗口，右键可开关同步或完全退出", "ShowTrayIcon", snap.show_tray_icon),
            SRow::SilentStart => setting_bool_row(ui, self, IconName::Monitor, "静默启动", "启动时不显示主窗口，直接进入后台同步", "SilentStart", snap.silent_start),
            SRow::AlwaysOnTop => {
                option_row(ui, IconName::Pin, "窗口置顶", Some("主窗口保持在其他窗口上方".into()), |ui| {
                    let mut v = self.always_on_top;
                    if ui.switch(&mut v, "").changed() {
                        self.set_always_on_top_pref(ui, v);
                    }
                });
            }
            SRow::HideToBg => option_row(ui, IconName::SidebarCollapsed, "隐藏窗口到后台", Some("立即隐藏主窗口并释放界面缓存，进程继续低占用后台同步".into()), |ui| {
                if ui.button("隐藏窗口").outline().clicked() {
                    ui.hide_window();
                }
            }),
            SRow::QuitApp => option_row(ui, IconName::Close, "完全退出软件", Some("停止剪贴板同步并结束后台常驻进程".into()), |ui| {
                if ui.button("完全退出").danger().clicked() {
                    ui.open_dialog("confirm_exit");
                }
            }),
            SRow::Mode => option_row(ui, IconName::Contrast, "外观模式", Some("跟随系统时随 Windows 深浅色自动切换".into()), |ui| {
                let choices = [
                    (AppearancePref::System, "跟随系统"),
                    (AppearancePref::Light, "浅色"),
                    (AppearancePref::Dark, "深色"),
                ];
                let mut val = self.theme_cfg.appearance;
                if ui.tabs(&mut val, &choices).changed() {
                    self.set_appearance_pref(ui, val);
                }
            }),
            SRow::LightTheme => option_row(ui, IconName::Sun, "浅色配色", None, |ui| {
                ui.row().gap(10).children(|ui| {
                    for lt in LightTheme::ALL {
                        let on = self.theme_cfg.light_theme == lt;
                        ui.key(("light-tile", lt.id()), |ui| {
                            if theme_tile(ui, lt.swatch(), lt.label(), on) && !on {
                                self.theme_cfg.light_theme = lt;
                                self.retheme(ui);
                            }
                        });
                    }
                });
            }),
            SRow::DarkTheme => option_row(ui, IconName::Moon, "深色配色", None, |ui| {
                ui.row().gap(10).children(|ui| {
                    for dt in DarkTheme::ALL {
                        let on = self.theme_cfg.dark_theme == dt;
                        ui.key(("dark-tile", dt.id()), |ui| {
                            if theme_tile(ui, dt.swatch(), dt.label(), on) && !on {
                                self.theme_cfg.dark_theme = dt;
                                self.retheme(ui);
                            }
                        });
                    }
                });
            }),
            SRow::Compact => option_row(ui, IconName::Settings, "紧凑控件密度", Some("减小按钮与行高，一屏显示更多内容".into()), |ui| {
                let mut v = self.theme_cfg.compact;
                if ui.switch(&mut v, "").changed() {
                    self.theme_cfg.compact = v;
                    self.retheme(ui);
                }
            }),
            SRow::PairStatus => {
                let key_fp = self.engine.snapshot_ui().key_fp;
                let desc = if snap.has_pair {
                    format!("已配对 · 钥匙指纹 {key_fp}")
                } else {
                    "尚未设置配对码，配对后自动开启局域网监听".to_string()
                };
                option_row(ui, IconName::Key, "配对状态", Some(desc), |ui| {
                    if snap.has_pair && self.show_pair_code {
                        if let Some(code) = self.settings.pairing_code() {
                            ui.kbd(code);
                        }
                    }
                    if ui
                        .button(if self.show_pair_code { "隐藏" } else { "显示" })
                        .outline()
                        .small()
                        .disabled(!snap.has_pair)
                        .clicked()
                    {
                        self.show_pair_code = !self.show_pair_code;
                    }
                    if ui
                        .button("复制配对码")
                        .outline()
                        .small()
                        .icon(IconName::Copy)
                        .disabled(!snap.has_pair)
                        .clicked()
                    {
                        if let Some(code) = self.settings.pairing_code() {
                            let (tx, rx) = std_mpsc::channel();
                            self.worker.enqueue(WorkerJob::CopySensitive { text: code, reply: tx });
                            self.pending_copy_rx.push(rx);
                        }
                    }
                });
            }
            SRow::QrPair => option_row(ui, IconName::Smartphone, "扫码配对（推荐）", Some("电脑显示一次性二维码，手机 Ifboard 扫码即可加入局域网同步（免手输配对码）".into()), |ui| {
                if ui
                    .button("配对二维码")
                    .primary()
                    .small()
                    .icon(IconName::Smartphone)
                    .clicked()
                {
                    self.open_join_modal();
                }
            }),
            SRow::PairInput => option_row(ui, IconName::Link, "输入配对码", Some("可输入手机或另一台电脑已有的 24 位配对码".into()), |ui| {
                ui.row().w_fill().gap(8).children(|ui| {
                    ui.text_input(&mut self.pair_input)
                        .placeholder("XXXXX-XXXXX-XXXXX-XXXXX")
                        .w(230);
                    if ui
                        .button("使用")
                        .primary()
                        .small()
                        .disabled(self.pair_input.trim().is_empty())
                        .clicked()
                    {
                        let code = self.pair_input.clone();
                        let (tx, rx) = oneshot::channel();
                        self.send_cmd(EngineCommand::PairWithCode { code, reply: tx });
                        self.pending_replies.push(PendingReply::PairGen(rx));
                    }
                });
            }),
            SRow::GenPair => option_row(ui, IconName::Shield, "生成新配对码", Some("生成后将使用新钥匙重启局域网服务，手机需重新输入配对码".into()), |ui| {
                if ui.button("生成新配对码").outline().icon(IconName::Plus).clicked() {
                    let (tx, rx) = oneshot::channel();
                    self.send_cmd(EngineCommand::GeneratePairing { reply: tx });
                    self.pending_replies.push(PendingReply::PairGen(rx));
                }
            }),
            SRow::Unpair => {
                let t = ui.theme();
                let desc = if self.confirm_unpair {
                    "再次点击右侧确认解除按钮将清除配对并关闭网络同步".into()
                } else {
                    "清除当前配对码并停止局域网同步".into()
                };
                let _ = t;
                option_row(ui, IconName::Lock, "解除配对", Some(desc), |ui| {
                    if self.confirm_unpair {
                        if ui.button("确认解除").danger().small().clicked() {
                            let (tx, rx) = oneshot::channel();
                            self.send_cmd(EngineCommand::Unpair { reply: tx });
                            self.pending_replies.push(PendingReply::Unpair(rx));
                            self.confirm_unpair = false;
                            self.show_pair_code = false;
                        }
                        if ui.button("取消").ghost().small().clicked() {
                            self.confirm_unpair = false;
                        }
                    } else if ui.button("解除配对").danger().small().clicked() {
                        self.confirm_unpair = true;
                    }
                });
            }
            SRow::HotkeyShow | SRow::HotkeyToggle => {
                let (slot, icon, title, desc, current, default_txt) = match row {
                    SRow::HotkeyShow => (HotkeySlot::Show, IconName::Eye, "唤出主窗口", "从后台或托盘唤出主界面", self.hotkey_show_sc, "Alt+V"),
                    _ => (HotkeySlot::Toggle, IconName::Sync, "开关剪贴板同步", "切换时弹出 Windows 系统 Toast 通知", self.hotkey_toggle_sc, "Ctrl+Alt+S"),
                };
                let recording = self.recording_hotkey == Some(slot);
                option_row(ui, icon, title, Some(desc.to_string()), |ui| {
                    if recording {
                        ui.kbd("按下组合键… Esc 取消");
                    } else {
                        ui.kbd(shortcut_to_csharp(&current));
                    }
                    if ui
                        .button(if recording { "取消" } else { "修改" })
                        .outline()
                        .small()
                        .clicked()
                    {
                        self.recording_hotkey = if recording { None } else { Some(slot) };
                    }
                    if ui.button("默认").ghost().small().clicked() {
                        if let Ok(sc) = parse_hotkey_text(default_txt) {
                            match self.apply_hotkey(slot, sc) {
                                Ok(()) => {
                                    self.recording_hotkey = None;
                                    self.pending_toasts.push_back(format!("已恢复默认快捷键 {default_txt}"));
                                }
                                Err(e) => self.pending_toasts.push_back(e),
                            }
                        }
                    }
                });
            }
            SRow::OpenConfigDir => option_row(ui, IconName::Folder, "共享配置目录", Some("%LOCALAPPDATA%\\Ifboard（直接复用 C# 版 settings.json）".into()), |ui| {
                if ui.button("打开目录").outline().icon(IconName::Folder).clicked() {
                    let dir = dirs::data_local_dir().map(|p| p.join("Ifboard"));
                    if let Some(d) = dir {
                        let _ = opener::open(d);
                    }
                }
            }),
            SRow::UpdateCheck => {
                let desc = self.update_status_desc();
                let checking = self.update_checker.is_checking();
                let has_available = matches!(self.update_checker.state(), UpdateState::Available { .. });
                option_row(ui, IconName::Refresh, "检查更新", Some(desc), |ui| {
                    if has_available {
                        if ui.button("查看更新").primary().small().clicked() {
                            ui.open_dialog("software_update");
                        }
                        if ui
                            .button("重新检查")
                            .ghost()
                            .small()
                            .icon(IconName::Refresh)
                            .icon_only()
                            .tooltip("重新检查")
                            .clicked()
                        {
                            self.update_checker.start_check(true);
                        }
                    } else {
                        let btn = ui
                            .button(if checking { "检查中…" } else { "检查更新" })
                            .outline()
                            .small()
                            .loading(checking)
                            .disabled(checking);
                        if btn.clicked() {
                            self.update_checker.start_check(true);
                        }
                    }
                });
            }
            SRow::UpdateStartup => {
                let cur = self.settings.get_bool("CheckUpdatesOnStartup", true);
                option_row(
                    ui,
                    IconName::Monitor,
                    "启动时自动检查更新",
                    Some("默认开启；后台静默检查一次，发现新版本时仅提示、不自动下载".into()),
                    |ui| {
                        let mut v = cur;
                        if ui.switch(&mut v, "").changed() {
                            let _ = self.settings.update(move |m| {
                                m.insert("CheckUpdatesOnStartup".into(), Value::Bool(v));
                            });
                        }
                    },
                );
            }
            SRow::Links => option_row(
                ui,
                IconName::Link,
                "相关链接",
                Some("GitHub 仓库、发布版本页与 CPUI 框架官网".into()),
                |ui| {
                    for (label, url) in [
                        ("GitHub 仓库", update::GITHUB_REPO_URL),
                        ("发布版本", update::GITHUB_RELEASES_URL),
                        ("CPUI 官网", update::CPUI_SITE_URL),
                    ] {
                        if ui
                            .button(label)
                            .link()
                            .small()
                            .icon_end(IconName::ExternalLink)
                            .clicked()
                        {
                            if let Err(e) = update::open_external_url(url) {
                                ui.toast(e);
                            }
                        }
                    }
                },
            ),
        }
    }

    fn render_about_product(&mut self, ui: &mut Ui<'_>) {
        // FeatherKit `product` 原版：64×64 图标、大号标题、版本小字居中于 group_bg 圆角卡片
        let t = ui.theme();
        let dim = theme::text_dim(&t);
        let bg = theme::group_bg(&t);
        ui.column()
            .w_fill()
            .pt(20)
            .pb(16)
            .gap(6)
            .items_center()
            .bg(bg)
            .rounded(RADIUS_PANEL)
            .children(|ui| {
                if let Some(bmp) = brand_bitmap() {
                    ui.image(bmp).size(64, 64);
                }
                ui.text("Ifboard 剪贴板同步").text_size(t.font_size + 7.0);
                ui.text(format!("版本 {}", env!("CARGO_PKG_VERSION")))
                    .text_sm()
                    .text_color(dim);
            });
    }

    fn render_image_preview_modal(&mut self, ui: &mut Ui<'_>) {
        if !self.preview_open {
            return;
        }
        let preview_data: Option<(Bitmap, u32, u32, String)> = (|| {
            let id = self.preview_entry_id.clone()?;
            if let Some((cid, bmp, ow, oh, info)) = &self.preview_bitmap {
                if cid == &id {
                    return Some((bmp.clone(), *ow, *oh, info.clone()));
                }
            }
            let entry = {
                let h = self.history.lock().ok()?;
                h.snapshot().into_iter().find(|e| e.id == id)?
            };
            let dyn_img = image::load_from_memory(&entry.data).ok()?;
            let rgba = dyn_img.to_rgba8();
            let (ow, oh) = (rgba.width().max(1), rgba.height().max(1));
            let bmp = Bitmap::from_rgba(ow, oh, rgba.into_raw())?;
            let info = format!("{ow} × {oh} · {:.1} KB", entry.data.len() as f64 / 1024.0);
            self.preview_bitmap = Some((id, bmp.clone(), ow, oh, info.clone()));
            Some((bmp, ow, oh, info))
        })();

        let Some((bmp, ow, oh, info)) = preview_data else {
            self.preview_open = false;
            return;
        };

        // 浮窗尺寸完全随图片尺寸变化：图片默认 1:1 原始像素显示，
        // 仅当超出窗口可用区域（四周留 32px 边距）时等比缩小，确保整图完整显示。
        let (win_w, win_h) = ui.window_size();
        const MARGIN: f32 = 32.0;
        const CARD_PAD_X: f32 = 28.0;
        const HEADER_H: f32 = 44.0;
        const FOOTER_H: f32 = 56.0;
        const CHROME_H: f32 = HEADER_H + FOOTER_H + 8.0;

        let max_img_w = (win_w - MARGIN * 2.0 - CARD_PAD_X).max(80.0);
        let max_img_h = (win_h - MARGIN * 2.0 - CHROME_H).max(80.0);
        let scale = (max_img_w / ow as f32).min(max_img_h / oh as f32).min(1.0);
        let dw = (ow as f32 * scale).round().max(1.0);
        let dh = (oh as f32 * scale).round().max(1.0);
        let card_w = (dw + CARD_PAD_X).min((win_w - MARGIN * 2.0).max(80.0));
        let card_h = dh + CHROME_H;

        let mut open = true;
        let mut close = false;
        let allow_escape = self.recording_hotkey.is_none()
            && !ui.is_dialog_open("confirm_exit")
            && !ui.is_dialog_open("confirm_clear");

        modal_card(
            ui,
            ("image-preview", "panel"),
            &mut open,
            ModalSpec {
                width: card_w,
                height: Some(card_h),
                dim: 1.6,
            },
            allow_escape,
            |ui| {
                ui.column().w(card_w).h(card_h).children(|ui| {
                    ui.row().w_fill().h(HEADER_H).px(14).gap(8).items_center().children(|ui| {
                        ui.text("图片预览").text_sm().font_semibold();
                        ui.text(info.clone()).text_sm().muted();
                        ui.spacer();
                        if ui
                            .button("关闭预览")
                            .ghost()
                            .small()
                            .icon(IconName::Close)
                            .icon_only()
                            .tooltip("关闭 (Esc)")
                            .clicked()
                        {
                            close = true;
                        }
                    });
                    ui.row()
                        .w(card_w)
                        .h(dh)
                        .items_center()
                        .justify_center()
                        .children(|ui| {
                            ui.image(&bmp).size(dw, dh);
                        });
                    ui.row()
                        .w_fill()
                        .h(FOOTER_H)
                        .px(14)
                        .gap(8)
                        .items_center()
                        .justify_end()
                        .children(|ui| {
                            if ui
                                .button("复制到剪贴板")
                                .primary()
                                .small()
                                .icon(IconName::Copy)
                                .clicked()
                            {
                                if let Some(id) = &self.preview_entry_id {
                                    let entry = self
                                        .history
                                        .lock()
                                        .ok()
                                        .and_then(|h| {
                                            h.snapshot().into_iter().find(|e| &e.id == id)
                                        });
                                    if let Some(entry) = entry {
                                        self.worker.enqueue(WorkerJob::PutLocalHistory { entry });
                                        ui.toast("已复制到剪贴板");
                                    }
                                }
                            }
                            if ui.button("关闭").outline().small().clicked() {
                                close = true;
                            }
                        });
                });
            },
        );
        self.preview_open = !close;
    }

    fn render_dialogs(&mut self, ui: &mut Ui<'_>) {
        if self.confirm_clear {
            self.confirm_clear = false;
            ui.open_dialog("confirm_clear");
        }
        let mut clear_yes = false;
        ui.dialog("confirm_clear").title("清空未置顶历史").children(|ui| {
            ui.column().w(360).gap(12).children(|ui| {
                ui.text("确定清空所有未置顶的历史记录吗？已置顶条目会保留。")
                    .text_sm()
                    .w_fill();
                ui.row().justify_end().gap(8).children(|ui| {
                    if ui.button("取消").ghost().clicked() {
                        ui.close_dialog("confirm_clear");
                    }
                    if ui.button("清空").danger().clicked() {
                        clear_yes = true;
                        ui.close_dialog("confirm_clear");
                    }
                });
            });
        });
        if clear_yes {
            if let Ok(mut h) = self.history.lock() {
                h.clear_unpinned();
            }
            self.thumb_cache.clear();
        }

        let mut rename_yes = false;
        ui.dialog("rename_device").title("设置设备备注").children(|ui| {
            ui.column().w(340).gap(12).children(|ui| {
                ui.text_input(&mut self.rename_input).placeholder("留空则恢复原始名称").w_fill();
                ui.row().justify_end().gap(8).children(|ui| {
                    if ui.button("取消").ghost().clicked() {
                        ui.close_dialog("rename_device");
                    }
                    if ui.button("保存").primary().clicked() {
                        rename_yes = true;
                        ui.close_dialog("rename_device");
                    }
                });
            });
        });
        if rename_yes {
            self.send_cmd(EngineCommand::RenameDevice {
                id: self.rename_target.clone(),
                name: self.rename_input.clone(),
            });
            self.pending_toasts.push_back("备注已更新".into());
        }

        let mut exit_yes = false;
        ui.dialog("confirm_exit").title("完全退出软件").children(|ui| {
            ui.column().w(360).gap(12).children(|ui| {
                ui.text("退出后将停止剪贴板同步并结束后台进程，确定退出吗？").text_sm().w_fill();
                ui.row().justify_end().gap(8).children(|ui| {
                    if ui.button("取消").ghost().clicked() {
                        ui.close_dialog("confirm_exit");
                    }
                    if ui.button("完全退出").danger().clicked() {
                        exit_yes = true;
                        ui.close_dialog("confirm_exit");
                    }
                });
            });
        });
        if exit_yes {
            self.exiting = true;
        }

        // 软件更新弹窗（参考 FeatherKit `update_dialog.rs` 的 Available 分支）
        let available_release: Option<update::ReleaseInfo> = match self.update_checker.state() {
            UpdateState::Available { release, .. } => Some(release.clone()),
            _ => None,
        };
        ui.dialog("software_update").title("软件更新").children(|ui| {
            ui.column().w(480).gap(14).children(|ui| {
                if let Some(rel) = &available_release {
                    ui.column().w_fill().gap(4).children(|ui| {
                        ui.text(format!("发现新版本 {}", rel.tag_name)).font_semibold();
                        let cur = env!("CARGO_PKG_VERSION");
                        let latest_num = rel.tag_name.trim_start_matches(['v', 'V']);
                        ui.text(format!("当前版本 {cur}  →  {latest_num}"))
                            .text_sm()
                            .muted();
                    });
                    if !rel.name.trim().is_empty() {
                        ui.text(rel.name.clone()).text_sm().font_medium().muted();
                    }

                    ui.column().w_fill().gap(6).children(|ui| {
                        ui.text("更新说明").text_sm().font_semibold().muted();
                        ui.scroll()
                            .w_fill()
                            .max_h(190)
                            .p(12)
                            .gap(4)
                            .bg_muted()
                            .rounded_md()
                            .children(|ui| {
                                let trimmed = rel.body.trim();
                                if trimmed.is_empty() {
                                    ui.text("发布页未填写更新说明，可点击「在 GitHub 查看」浏览详情。")
                                        .text_sm()
                                        .muted();
                                } else {
                                    for line in trimmed.lines() {
                                        let clean = line.trim_end();
                                        if clean.trim().is_empty() {
                                            ui.column().h(4).children(|_| {});
                                        } else if let Some(h) = clean
                                            .strip_prefix("### ")
                                            .or_else(|| clean.strip_prefix("## "))
                                            .or_else(|| clean.strip_prefix("# "))
                                        {
                                            ui.text(h.to_string()).text_sm().font_semibold();
                                        } else {
                                            ui.text(clean.to_string()).text_sm().selectable();
                                        }
                                    }
                                }
                            });
                    });

                    ui.row().w_fill().pt(4).gap(8).items_center().children(|ui| {
                        if ui
                            .button("在 GitHub 查看")
                            .link()
                            .small()
                            .icon_end(IconName::ExternalLink)
                            .clicked()
                        {
                            if let Err(e) = update::open_external_url(&rel.html_url) {
                                ui.toast(e);
                            }
                        }
                        ui.spacer();
                        if ui.button("跳过此版本").ghost().small().clicked() {
                            if let Err(e) =
                                self.update_checker.skip_version(&rel.tag_name, &self.settings)
                            {
                                ui.toast(format!("保存跳过版本失败：{e}"));
                            }
                            ui.close_dialog("software_update");
                        }
                        if ui.button("稍后").outline().small().clicked() {
                            ui.close_dialog("software_update");
                        }
                        if ui
                            .button("前往下载")
                            .primary()
                            .small()
                            .icon_end(IconName::ExternalLink)
                            .clicked()
                        {
                            let _ = update::open_external_url(&rel.html_url);
                            ui.close_dialog("software_update");
                        }
                    });
                } else {
                    ui.text("当前没有待下载的新版本。").muted();
                }
            });
        });

        while let Some(msg) = self.pending_toasts.pop_front() {
            ui.toast(msg);
        }
    }

    fn handle_hotkey_recording(&mut self, ui: &mut Ui<'_>) {
        let Some(slot) = self.recording_hotkey else { return };
        let shortcuts = ui.input().shortcuts.clone();
        if shortcuts.is_empty() {
            return;
        }
        if shortcuts.iter().any(|sc| sc.key == KeyCode::Named(Key::Escape)) {
            self.recording_hotkey = None;
            self.pending_toasts.push_back("已取消快捷键录制".into());
            return;
        }
        let picked = shortcuts.iter().rev().find(|sc| {
            !sc.mods.cmd && (sc.mods.ctrl || sc.mods.alt || sc.mods.shift)
        });
        let Some(sc) = picked else {
            if shortcuts.iter().any(|sc| !sc.mods.cmd) {
                self.pending_toasts
                    .push_back("请搭配 Ctrl、Alt 或 Shift 修饰键（Esc 取消录制）".into());
            }
            return;
        };
        let key_norm = match sc.key {
            KeyCode::Char(' ') => KeyCode::Named(Key::Space),
            KeyCode::Char(c) => KeyCode::Char(c.to_ascii_lowercase()),
            other => other,
        };
        let cand = Shortcut { mods: sc.mods, key: key_norm };
        match self.apply_hotkey(slot, cand) {
            Ok(()) => {
                self.recording_hotkey = None;
                self.pending_toasts
                    .push_back(format!("快捷键已更新为 {}", shortcut_to_csharp(&cand)));
            }
            Err(e) => {
                self.pending_toasts.push_back(e);
            }
        }
    }
}

impl App for ClipSyncApp {
    fn close_requested(&mut self, _window: Window) -> bool {
        // 放行系统原生关闭（Alt+F4 等）：CPUI 关闭后立刻触发 `update`，在其中做后台清理且不退出进程
        true
    }

    fn update(&mut self, app: &mut AppControl<'_>) {
        self.register_initial_shortcuts();
        if !self.startup_update_checked {
            self.startup_update_checked = true;
            if self.settings.get_bool("CheckUpdatesOnStartup", true) {
                self.update_checker.start_check(false);
            }
        }
        self.poll_desktop_events(app);

        if self.exiting {
            self.tray = None;
            self.engine.shutdown();
            self.worker.shutdown();
            app.quit();
            return;
        }

        if !app.is_window_visible(Window::MAIN) {
            if !self.in_background {
                self.enter_background_cleanup();
            }
        } else if self.in_background {
            self.in_background = false;
            set_low_priority(false);
        }
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        #[cfg(windows)]
        prevent_white_background_erase(ui.theme().background);
        #[cfg(windows)]
        {
            let dark_now = ui.theme().is_dark();
            if self.applied_dark_mode != Some(dark_now) {
                self.applied_dark_mode = Some(dark_now);
                crate::win_dark_menu::apply_dark_mode(dark_now);
                // 强制重建一次托盘菜单 HMENU，确保菜单项按新主题重绘
                self.tray_last_sync_on = None;
            }
        }
        if self.first_ui_frame {
            self.first_ui_frame = false;
            if self.always_on_top {
                ui.set_always_on_top(true);
            }
        }
        if self.in_background {
            self.in_background = false;
            set_low_priority(false);
        }
        if self.theme_dirty {
            self.theme_dirty = false;
            let (l, d) = self.theme_cfg.pair();
            ui.set_themes(l, d);
        }

        self.handle_hotkey_recording(ui);

        if let Some(ev) = self.update_checker.poll() {
            match ev {
                UpdateEvent::Available(info, manual) => {
                    if manual {
                        ui.open_dialog("software_update");
                    } else {
                        self.pending_toasts.push_back(format!(
                            "发现新版本 {}，可在「设置 → 更新」中查看",
                            info.tag_name
                        ));
                    }
                }
                UpdateEvent::UpToDate(_tag, manual) => {
                    if manual {
                        self.pending_toasts.push_back(format!(
                            "当前已是最新版本（v{}）",
                            env!("CARGO_PKG_VERSION")
                        ));
                    }
                }
                UpdateEvent::Failed(msg, manual) => {
                    if manual {
                        self.pending_toasts.push_back(format!("检查更新失败：{msg}"));
                    } else {
                        logger::log(format!("auto update check failed: {msg}"));
                    }
                }
            }
        }

        let t = ui.theme();
        ui.column().fill().bg(t.background).children(|ui| {
            self.render_titlebar(ui);
            ui.row()
                .fill()
                .px(ISLAND_GAP)
                .items_stretch()
                .gap(ISLAND_GAP)
                .children(|ui| {
                    self.render_sidebar_island(ui);
                    self.render_content_card(ui);
                });
            self.render_statusbar(ui);
        });

        self.render_settings_modal(ui);
        self.render_join_modal(ui);
        self.render_image_preview_modal(ui);
        self.render_dialogs(ui);
    }
}

// =====================================================================
// FeatherKit 布局组件等价移植（group / option_row / theme_tile / modal）
// =====================================================================

thread_local! {
    static GROUP_ROWS: Cell<Option<usize>> = const { Cell::new(None) };
}

fn crumb_arrow(ui: &mut Ui<'_>, color: Color) {
    ui.icon(IconName::ChevronRight).size(10).text_color(color);
}

fn sidebar_caption(
    ui: &mut Ui<'_>,
    title: &str,
    fold: Option<(bool, bool)>,
) -> bool {
    let t = ui.theme();
    let dim = theme::text_dim(&t);
    let hover = theme::hover_bg(&t);
    let foldable = fold.is_some();
    let mut resp = None;
    ui.column().w_fill().pt(8).children(|ui| {
        let (_, r) = ui
            .row()
            .w_fill()
            .h(24)
            .px(8)
            .gap(6)
            .items_center()
            .rounded(RADIUS_ROW)
            .when(foldable, |r| r.hover(|s| s.bg(hover)))
            .children_with_response(|ui| {
                ui.text(title).text_sm().text_color(dim).font_medium().w_fill().truncate();
                if let Some((collapsed, marked)) = fold {
                    if marked {
                        ui.row().w(6).h(6).rounded_full().bg(t.accent).children(|_| {});
                    }
                    ui.icon(if collapsed { IconName::ChevronRight } else { IconName::ChevronDown })
                        .size(12)
                        .text_color(dim);
                }
            });
        resp = Some(r);
    });
    foldable && resp.map(|r| r.clicked()).unwrap_or(false)
}

fn enter_group_row(ui: &mut Ui<'_>) {
    GROUP_ROWS.with(|c| {
        if let Some(n) = c.get() {
            if n > 0 {
                ui.row().w_fill().px(14).children(|ui| {
                    ui.separator();
                });
            }
            c.set(Some(n + 1));
        }
    });
}

fn group(ui: &mut Ui<'_>, body: impl FnOnce(&mut Ui<'_>)) {
    let bg = theme::group_bg(&ui.theme());
    ui.column().w_fill().bg(bg).rounded(RADIUS_PANEL).children(|ui| {
        let outer = GROUP_ROWS.with(|c| c.replace(Some(0)));
        body(ui);
        GROUP_ROWS.with(|c| c.set(outer));
    });
}

fn group_section(ui: &mut Ui<'_>, title: &str, body: impl FnOnce(&mut Ui<'_>)) {
    let dim = theme::text_dim(&ui.theme());
    ui.column().w_fill().gap(6).children(|ui| {
        ui.row().w_fill().px(4).children(|ui| {
            ui.text(title).text_sm().text_color(dim).truncate();
        });
        group(ui, body);
    });
}

fn option_row(
    ui: &mut Ui<'_>,
    icon: IconName,
    title: impl std::fmt::Display,
    description: Option<String>,
    control: impl FnOnce(&mut Ui<'_>),
) {
    enter_group_row(ui);
    let t = ui.theme();
    let dim = theme::text_dim(&t);
    let tall = description.is_some();
    ui.row()
        .w_fill()
        .min_h(if tall { 56 } else { 42 })
        .px(14)
        .py(8)
        .gap(12)
        .items_center()
        .children(|ui| {
            ui.icon(icon).size(15).text_color(dim);
            ui.column().w_fill().gap(2).children(|ui| {
                ui.text(title);
                if let Some(desc) = description {
                    ui.text(desc).text_sm().muted();
                }
            });
            ui.row().gap(8).items_center().children(control);
        });
}

fn setting_bool_row(
    ui: &mut Ui<'_>,
    app: &ClipSyncApp,
    icon: IconName,
    title: &str,
    desc: &str,
    key: &'static str,
    cur: bool,
) {
    option_row(ui, icon, title, Some(desc.to_string()), |ui| {
        let mut v = cur;
        if ui.switch(&mut v, "").changed() {
            let _ = app.engine.cmd_tx.send(EngineCommand::SetSettingBool { key, value: v });
        }
    });
}

fn theme_tile(ui: &mut Ui<'_>, s: theme::ThemeSwatch, name: &str, on: bool) -> bool {
    let t = ui.theme();
    let ring = if on { t.accent } else { t.border };
    let (_, resp) = ui
        .column()
        .gap(4)
        .items_center()
        .children_with_response(|ui| {
            ui.row()
                .w(72)
                .h(48)
                .p(4)
                .gap(3)
                .items_stretch()
                .bg(s.frame)
                .rounded(7)
                .border(if on { 2 } else { 1 }, ring)
                .children(|ui| {
                    ui.column().w(16).h_fill().bg(s.card).rounded(3).children(|_| {});
                    ui.column()
                        .w_fill()
                        .h_fill()
                        .p(4)
                        .gap(3)
                        .bg(s.card)
                        .rounded(3)
                        .children(|ui| {
                            ui.row().w(20).h(4).bg(s.accent).rounded(2).children(|_| {});
                            swatch_line(ui, s.line, 30.0);
                            swatch_line(ui, s.line, 22.0);
                        });
                });
            let color = if on { t.foreground } else { t.muted_foreground };
            ui.text(name).text_sm().text_color(color);
        });
    resp.clicked()
}

fn swatch_line(ui: &mut Ui<'_>, color: Color, width: f32) {
    ui.row().w(width).h(2).bg(color).rounded(1).children(|_| {});
}

fn row_title(row: SRow) -> &'static str {
    match row {
        SRow::SyncFeature => "启用剪贴板同步服务",
        SRow::ClipFeature => "剪贴板功能",
        SRow::SyncEnabled => "剪贴板同步",
        SRow::ShotToClip => "手机截图写进剪贴板",
        SRow::LatestOnly => "手机连接时仅同步最新一条历史",
        SRow::ShowTray => "显示托盘图标",
        SRow::SilentStart => "静默启动",
        SRow::AlwaysOnTop => "窗口置顶",
        SRow::HideToBg => "隐藏窗口到后台",
        SRow::QuitApp => "完全退出软件",
        SRow::Mode => "外观模式",
        SRow::LightTheme => "浅色配色",
        SRow::DarkTheme => "深色配色",
        SRow::Compact => "紧凑控件密度",
        SRow::PairStatus => "配对状态",
        SRow::QrPair => "扫码配对 二维码 手机扫码加入",
        SRow::PairInput => "输入配对码",
        SRow::GenPair => "生成新配对码",
        SRow::Unpair => "解除配对",
        SRow::HotkeyShow => "唤出主窗口快捷键",
        SRow::HotkeyToggle => "开关剪贴板同步快捷键",
        SRow::OpenConfigDir => "共享配置目录",
        SRow::UpdateCheck => "检查更新",
        SRow::UpdateStartup => "启动时自动检查更新",
        SRow::Links => "相关链接 GitHub 仓库 发布版本 CPUI 官网",
    }
}

fn row_key_str(row: SRow) -> &'static str {
    row_title(row)
}

fn row_matches(app: &ClipSyncApp, row: SRow, query: &str) -> bool {
    let t = row_title(row).to_lowercase();
    t.contains(query) || app.settings_section.title().contains(query)
}

struct ModalSpec {
    width: f32,
    height: Option<f32>,
    dim: f32,
}

/// FeatherKit `widgets/modal.rs` 等价移植：自定义尺寸、淡入上升动画、Esc/点击遮罩关闭
fn modal_card<R>(
    ui: &mut Ui<'_>,
    key: impl std::hash::Hash + Copy,
    open: &mut bool,
    spec: ModalSpec,
    allow_escape: bool,
    body: impl FnOnce(&mut Ui<'_>) -> R,
) -> Option<R> {
    const MARGIN: f32 = 24.0;
    const RISE: f32 = 8.0;

    let shown = ui.animate((key, "modal"), if *open { 1.0 } else { 0.0 });
    if shown <= 0.0 {
        return None;
    }
    let t = ui.theme();
    let (win_w, win_h) = ui.window_size();
    let width = spec.width.min((win_w - 2.0 * MARGIN).max(0.0));
    let height = spec
        .height
        .map(|h| h.min((win_h - 2.0 * MARGIN).max(0.0)));
    let scrim = t.scrim.alpha((t.scrim.a * spec.dim).min(0.85) * shown);
    let edge = theme::ink(&t).alpha(if t.is_dark() { 0.09 } else { 0.08 });
    let shadow = t.shadow.alpha((t.shadow.a * 2.2).min(0.7));
    let live = *open;

    let mut result = None;
    let mut card_hovered = false;
    let (_, layer) = ui
        .overlay(Place::Fill)
        .bg(scrim)
        .items_center()
        .justify_center()
        .children_with_response(|ui| {
            let style = Style::column()
                .w(width)
                .when_some(height, |s, h| s.h(h).overflow_hidden())
                .bg(t.surface)
                .border(1, edge)
                .rounded(RADIUS_PANEL)
                .shadow(32.0, 10.0, shadow)
                .opacity(shown.clamp(0.0, 1.0))
                .offset(0.0, (1.0 - shown) * RISE);
            let (r, card) = ui
                .column()
                .style(style)
                .disabled(!live)
                .children_with_response(body);
            card_hovered = card.hovered();
            result = Some(r);
        });

    if live
        && ((allow_escape && ui.key_pressed(Key::Escape)) || (layer.clicked() && !card_hovered))
    {
        *open = false;
    }
    result
}
