//! 让 Win32 原生弹出菜单（如 `cpui-desktop` 托盘右键菜单 `TrackPopupMenuEx`）跟随 GUI 深浅色主题。
//!
//! 背景：`cpui-desktop` 使用经典 Win32 `HMENU`，Windows 默认不给它套深色主题。
//! 通过 `uxtheme.dll` 的深色策略接口（Windows 10 1809 / build 17763 起）设置进程首选 AppMode、
//! 给本进程窗口开启 `AllowDarkModeForWindow` 并调用 `FlushMenuThemes` 刷新菜单画刷缓存即可切换。

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
        fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *mut c_void;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(
            lp_enum_func: Option<unsafe extern "system" fn(*mut c_void, isize) -> i32>,
            l_param: isize,
        ) -> i32;
        fn GetWindowThreadProcessId(hwnd: *mut c_void, lpdw_process_id: *mut u32) -> u32;
    }

    #[repr(C)]
    struct OsVersionInfoW {
        dw_os_version_info_size: u32,
        dw_major_version: u32,
        dw_minor_version: u32,
        dw_build_number: u32,
        dw_platform_id: u32,
        sz_csd_version: [u16; 128],
    }

    // uxtheme.dll 未公开导出序号（Windows 10 1809 build 17763 及以上有效）
    const ORD_ALLOW_DARK_MODE_FOR_WINDOW: u16 = 133;
    const ORD_SET_PREFERRED_APP_MODE: u16 = 135;
    const ORD_FLUSH_MENU_THEMES: u16 = 136;

    // uxtheme AppMode 枚举：2 = ForceDark，3 = ForceLight
    const APP_MODE_FORCE_DARK: u32 = 2;
    const APP_MODE_FORCE_LIGHT: u32 = 3;

    type SetPreferredAppMode = unsafe extern "system" fn(u32) -> u32;
    type AllowDarkModeForWindow = unsafe extern "system" fn(*mut c_void, bool) -> bool;
    type FlushMenuThemes = unsafe extern "system" fn();

    static ALLOW_WINDOW_FN: AtomicUsize = AtomicUsize::new(0);
    static DARK_FLAG: AtomicBool = AtomicBool::new(false);

    fn wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe fn proc_by_ordinal<T: Copy>(module: *mut c_void, ordinal: u16) -> Option<T> {
        if module.is_null() {
            return None;
        }
        let addr = unsafe { GetProcAddress(module, ordinal as usize as *const u8) };
        if addr.is_null() {
            None
        } else {
            // 导出函数地址与目标函数指针同为指针宽度
            Some(unsafe { std::mem::transmute_copy(&addr) })
        }
    }

    fn os_build_number() -> u32 {
        static BUILD: OnceLock<u32> = OnceLock::new();
        *BUILD.get_or_init(|| unsafe {
            let ntdll = GetModuleHandleW(wide_nul("ntdll.dll").as_ptr());
            if ntdll.is_null() {
                return 0;
            }
            let addr = GetProcAddress(ntdll, b"RtlGetVersion\0".as_ptr());
            if addr.is_null() {
                return 0;
            }
            let rtl_get_version: unsafe extern "system" fn(*mut OsVersionInfoW) -> i32 =
                std::mem::transmute_copy(&addr);
            let mut info = OsVersionInfoW {
                dw_os_version_info_size: std::mem::size_of::<OsVersionInfoW>() as u32,
                dw_major_version: 0,
                dw_minor_version: 0,
                dw_build_number: 0,
                dw_platform_id: 0,
                sz_csd_version: [0; 128],
            };
            if rtl_get_version(&mut info) >= 0 {
                info.dw_build_number
            } else {
                0
            }
        })
    }

    unsafe extern "system" fn allow_dark_enum_cb(hwnd: *mut c_void, _lparam: isize) -> i32 {
        let mut pid: u32 = 0;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if pid == std::process::id() {
            let raw = ALLOW_WINDOW_FN.load(Ordering::Relaxed);
            if raw != 0 {
                let f: AllowDarkModeForWindow = unsafe { std::mem::transmute(raw) };
                unsafe { f(hwnd, DARK_FLAG.load(Ordering::Relaxed)) };
            }
        }
        1
    }

    pub fn apply_dark_mode(dark: bool) {
        if os_build_number() < 17763 {
            return;
        }
        unsafe {
            static UXTHEME: OnceLock<usize> = OnceLock::new();
            let uxtheme = *UXTHEME.get_or_init(|| LoadLibraryW(wide_nul("uxtheme.dll").as_ptr()) as usize)
                as *mut c_void;
            if uxtheme.is_null() {
                return;
            }

            if let Some(set_mode) =
                proc_by_ordinal::<SetPreferredAppMode>(uxtheme, ORD_SET_PREFERRED_APP_MODE)
            {
                set_mode(if dark { APP_MODE_FORCE_DARK } else { APP_MODE_FORCE_LIGHT });
            }

            if let Some(allow_window) =
                proc_by_ordinal::<AllowDarkModeForWindow>(uxtheme, ORD_ALLOW_DARK_MODE_FOR_WINDOW)
            {
                ALLOW_WINDOW_FN.store(allow_window as usize, Ordering::Relaxed);
                DARK_FLAG.store(dark, Ordering::Relaxed);
                EnumWindows(Some(allow_dark_enum_cb), 0);
            }

            if let Some(flush) = proc_by_ordinal::<FlushMenuThemes>(uxtheme, ORD_FLUSH_MENU_THEMES) {
                flush();
            }
        }
    }
}

/// 按当前 GUI 生效的深浅色切换原生弹出菜单（托盘右键菜单等）的深色/浅色主题。
pub fn apply_dark_mode(dark: bool) {
    #[cfg(windows)]
    imp::apply_dark_mode(dark);
    #[cfg(not(windows))]
    let _ = dark;
}
