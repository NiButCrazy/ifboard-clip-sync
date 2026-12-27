use std::ffi::c_void;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use image::ImageFormat;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CBM_INIT, CreateDIBitmap, DIB_RGB_COLORS, DeleteObject,
    GetDC, GetDIBits, HBITMAP, HDC, HGDIOBJ, RGBQUAD, ReleaseDC,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::UI::Shell::{
    DROPFILES, DragQueryFileW, FOLDERID_Downloads, HDROP, KNOWN_FOLDER_FLAG, SHGetKnownFolderPath,
};
use windows::core::PCWSTR;

use crate::history::ClipEntry;
use crate::protocol::safe_file_name;

pub const CF_BITMAP: u32 = 2;
pub const CF_DIB: u32 = 8;
pub const CF_UNICODETEXT: u32 = 13;
pub const CF_HDROP: u32 = 15;

const MAX_READ_BYTES: usize = 32 * 1024 * 1024;

pub fn sequence_number() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

fn cached_format(cache: &OnceLock<u32>, name: &str) -> u32 {
    *cache.get_or_init(|| {
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        wide.push(0);
        unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) }
    })
}

pub fn fmt_png() -> u32 {
    static F: OnceLock<u32> = OnceLock::new();
    cached_format(&F, "PNG")
}

pub fn fmt_exclude_monitor() -> u32 {
    static F: OnceLock<u32> = OnceLock::new();
    cached_format(&F, "ExcludeClipboardContentFromMonitorProcessing")
}

pub fn fmt_can_history() -> u32 {
    static F: OnceLock<u32> = OnceLock::new();
    cached_format(&F, "CanIncludeInClipboardHistory")
}

pub fn fmt_can_cloud() -> u32 {
    static F: OnceLock<u32> = OnceLock::new();
    cached_format(&F, "CanUploadToCloudClipboard")
}

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn open_clipboard_retry() -> Result<ClipboardGuard, String> {
    for attempt in 0..4 {
        match unsafe { OpenClipboard(None) } {
            Ok(()) => return Ok(ClipboardGuard),
            Err(_) if attempt < 3 => thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(format!("OpenClipboard failed: {e}")),
        }
    }
    Err("OpenClipboard retry exhausted".into())
}

fn read_hglobal_raw(h: HANDLE) -> Option<Vec<u8>> {
    if h.0.is_null() {
        return None;
    }
    unsafe {
        let hg = HGLOBAL(h.0);
        let ptr = GlobalLock(hg) as *const u8;
        if ptr.is_null() {
            return None;
        }
        let size = GlobalSize(hg).min(MAX_READ_BYTES);
        let out = std::slice::from_raw_parts(ptr, size).to_vec();
        let _ = GlobalUnlock(hg);
        Some(out)
    }
}

fn write_hglobal(data: &[u8]) -> Result<HGLOBAL, String> {
    unsafe {
        let alloc_size = data.len().max(1);
        let hg = GlobalAlloc(GMEM_MOVEABLE, alloc_size).map_err(|e| format!("GlobalAlloc: {e}"))?;
        let ptr = GlobalLock(hg) as *mut u8;
        if ptr.is_null() {
            let _ = GlobalFree(Some(hg));
            return Err("GlobalLock failed".into());
        }
        if !data.is_empty() {
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
        }
        let _ = GlobalUnlock(hg);
        Ok(hg)
    }
}

/// SetClipboardData 成功后 HGLOBAL 所有权移交系统，绝不能再 GlobalFree；失败则由我们释放
fn set_clip_hglobal(format: u32, data: &[u8]) -> Result<(), String> {
    let hg = write_hglobal(data)?;
    match unsafe { SetClipboardData(format, Some(HANDLE(hg.0))) } {
        Ok(_) => Ok(()),
        Err(e) => {
            unsafe {
                let _ = GlobalFree(Some(hg));
            }
            Err(format!("SetClipboardData fmt={format}: {e}"))
        }
    }
}

fn format_present(fmt: u32) -> bool {
    unsafe { IsClipboardFormatAvailable(fmt) }.is_ok()
}

fn is_zero_dword(fmt: u32) -> bool {
    if !format_present(fmt) {
        return false;
    }
    unsafe {
        if let Ok(h) = GetClipboardData(fmt) {
            if let Some(bytes) = read_hglobal_raw(h) {
                if bytes.len() >= 4 {
                    return i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) == 0;
                }
            }
        }
    }
    false
}

fn is_sensitive_locked() -> bool {
    if format_present(fmt_exclude_monitor()) {
        return true;
    }
    if is_zero_dword(fmt_can_history()) {
        return true;
    }
    if is_zero_dword(fmt_can_cloud()) {
        return true;
    }
    false
}

#[derive(Debug, Clone)]
pub enum LocalContent {
    Text(String),
    ImagePng(Vec<u8>),
    Files(Vec<PathBuf>),
}

pub fn read_local() -> Option<LocalContent> {
    let _guard = open_clipboard_retry().ok()?;
    if is_sensitive_locked() {
        return None;
    }

    // 1. 优先纯文本 Unicode
    if format_present(CF_UNICODETEXT) {
        unsafe {
            if let Ok(h) = GetClipboardData(CF_UNICODETEXT) {
                if let Some(raw) = read_hglobal_raw(h) {
                    let u16s: Vec<u16> = raw
                        .chunks_exact(2)
                        .map(|c| u16::from_le_bytes([c[0], c[1]]))
                        .collect();
                    let end = u16s.iter().position(|&u| u == 0).unwrap_or(u16s.len());
                    let text = String::from_utf16_lossy(&u16s[..end]);
                    return if text.is_empty() {
                        None
                    } else {
                        Some(LocalContent::Text(text))
                    };
                }
            }
        }
        return None;
    }

    // 2. 自定义 "PNG" 原始字节格式
    if format_present(fmt_png()) {
        unsafe {
            if let Ok(h) = GetClipboardData(fmt_png()) {
                if let Some(raw) = read_hglobal_raw(h) {
                    if !raw.is_empty() {
                        return Some(LocalContent::ImagePng(raw));
                    }
                }
            }
        }
    }

    // 3. 图像：优先 CF_DIB，回退 CF_BITMAP
    if format_present(CF_DIB) {
        unsafe {
            if let Ok(h) = GetClipboardData(CF_DIB) {
                if let Some(raw) = read_hglobal_raw(h) {
                    if let Some(png) = dib_bytes_to_png(&raw) {
                        return Some(LocalContent::ImagePng(png));
                    }
                }
            }
        }
    } else if format_present(CF_BITMAP) {
        unsafe {
            if let Ok(h) = GetClipboardData(CF_BITMAP) {
                if !h.0.is_null() {
                    if let Some(png) = hbitmap_to_png(HBITMAP(h.0)) {
                        return Some(LocalContent::ImagePng(png));
                    }
                }
            }
        }
    }

    // 4. 文件列表 FileDrop
    if format_present(CF_HDROP) {
        unsafe {
            if let Ok(h) = GetClipboardData(CF_HDROP) {
                if !h.0.is_null() {
                    let paths = read_hdrop(HDROP(h.0));
                    if !paths.is_empty() {
                        return Some(LocalContent::Files(paths));
                    }
                }
            }
        }
    }

    None
}

unsafe fn read_hdrop(hdrop: HDROP) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let count = unsafe { DragQueryFileW(hdrop, 0xFFFFFFFF, None) };
    let count = count.min(256);
    for i in 0..count {
        let needed = unsafe { DragQueryFileW(hdrop, i, None) };
        if needed == 0 || needed > 32767 {
            continue;
        }
        let mut buf = vec![0u16; (needed as usize) + 1];
        let written = unsafe { DragQueryFileW(hdrop, i, Some(&mut buf)) } as usize;
        if written > 0 && written <= buf.len() {
            let path: String = String::from_utf16_lossy(&buf[..written]);
            paths.push(PathBuf::from(path));
        }
    }
    paths
}

/// 把 24 位 BI_RGB BGRA/RGB 像素（RGBA 输入）编码为 CF_DIB（BITMAPINFOHEADER 40B + bottom-up BGR 行）
pub fn encode_dib_24(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let row_stride = (w * 3 + 3) & !3;
    let mut out = vec![0u8; 40 + row_stride * h];
    // BITMAPINFOHEADER
    out[0..4].copy_from_slice(&40u32.to_le_bytes()); // biSize
    out[4..8].copy_from_slice(&(width as i32).to_le_bytes()); // biWidth
    out[8..12].copy_from_slice(&(height as i32).to_le_bytes()); // biHeight 正数 = bottom-up
    out[12..14].copy_from_slice(&1u16.to_le_bytes()); // biPlanes
    out[14..16].copy_from_slice(&24u16.to_le_bytes()); // biBitCount
    out[16..20].copy_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    let img_size = (row_stride * h) as u32;
    out[20..24].copy_from_slice(&img_size.to_le_bytes()); // biSizeImage
    for y_out in 0..h {
        let y_src = h - 1 - y_out;
        let dst_row = 40 + y_out * row_stride;
        for x in 0..w {
            let src = (y_src * w + x) * 4;
            let dst = dst_row + x * 3;
            out[dst] = rgba[src + 2]; // B
            out[dst + 1] = rgba[src + 1]; // G
            out[dst + 2] = rgba[src]; // R
        }
    }
    out
}

/// 把完整 CF_DIB 字节转成 BMP 文件格式后交给 image crate 解码，再编码为 PNG
pub fn dib_bytes_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < 40 {
        return None;
    }
    let bi_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]) as usize;
    if bi_size < 40 || bi_size > dib.len() {
        return None;
    }
    let bit_count = u16::from_le_bytes([dib[14], dib[15]]) as u32;
    let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);
    let clr_used = u32::from_le_bytes([dib[32], dib[33], dib[34], dib[35]]) as usize;
    let palette_entries = if clr_used > 0 {
        clr_used
    } else if bit_count <= 8 {
        1usize << bit_count
    } else {
        0
    };
    let mut pixel_offset = bi_size + palette_entries * 4;
    if compression == 3 && bi_size == 40 {
        // BITMAPINFOHEADER + BI_BITFIELDS：掩码位于 header 后
        pixel_offset += 12;
    }
    if pixel_offset > dib.len() {
        return None;
    }
    let file_size = 14 + dib.len();
    let mut bmp = Vec::with_capacity(file_size);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&(file_size as u32).to_le_bytes());
    bmp.extend_from_slice(&[0u8; 4]); // reserved
    bmp.extend_from_slice(&((14 + pixel_offset) as u32).to_le_bytes()); // bfOffBits
    bmp.extend_from_slice(dib);

    let img = image::load_from_memory_with_format(&bmp, ImageFormat::Bmp)
        .ok()?
        .to_rgba8();
    encode_rgba_to_png(img.as_raw(), img.width(), img.height())
}

pub fn encode_rgba_to_png(rgba: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let img = image::RgbaImage::from_raw(width, height, rgba.to_vec())?;
    let mut out = Vec::new();
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .ok()?;
    Some(out)
}

unsafe fn hbitmap_to_png(hbm: HBITMAP) -> Option<Vec<u8>> {
    let hdc = unsafe { GetDC(None) };
    if hdc.0.is_null() {
        return None;
    }
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: 40,
            biWidth: 0,
            biHeight: 0,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0 as u32,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [RGBQUAD::default()],
    };
    let first = unsafe {
        GetDIBits(
            hdc,
            hbm,
            0,
            0,
            None,
            &mut bmi as *mut BITMAPINFO,
            DIB_RGB_COLORS,
        )
    };
    let mut png = None;
    if first != 0 {
        let w = bmi.bmiHeader.biWidth.unsigned_abs();
        let h = bmi.bmiHeader.biHeight.unsigned_abs();
        if w > 0 && h > 0 && w <= 16384 && h <= 16384 {
            bmi.bmiHeader.biHeight = h as i32; // bottom-up
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB.0 as u32;
            let stride = w as usize * 4;
            let mut pixels = vec![0u8; stride * h as usize];
            let got = unsafe {
                GetDIBits(
                    hdc,
                    hbm,
                    0,
                    h,
                    Some(pixels.as_mut_ptr() as *mut c_void),
                    &mut bmi as *mut BITMAPINFO,
                    DIB_RGB_COLORS,
                )
            };
            if got > 0 {
                // BGRA -> RGBA 供 PNG 编码
                let mut rgba = vec![0u8; pixels.len()];
                for i in 0..(w as usize * h as usize) {
                    rgba[i * 4] = pixels[i * 4 + 2];
                    rgba[i * 4 + 1] = pixels[i * 4 + 1];
                    rgba[i * 4 + 2] = pixels[i * 4];
                    rgba[i * 4 + 3] = 255;
                }
                png = encode_rgba_to_png(&rgba, w, h);
            }
        }
    }
    unsafe {
        ReleaseDC(None, hdc);
    }
    png
}

pub fn write_text(text: &str, sensitive: bool) -> Result<(), String> {
    let mut u16s: Vec<u16> = text.encode_utf16().collect();
    u16s.push(0);
    let mut raw = Vec::with_capacity(u16s.len() * 2);
    for u in u16s {
        raw.extend_from_slice(&u.to_le_bytes());
    }
    let _guard = open_clipboard_retry()?;
    unsafe { EmptyClipboard() }.map_err(|e| format!("EmptyClipboard: {e}"))?;
    set_clip_hglobal(CF_UNICODETEXT, &raw)?;
    if sensitive {
        let zero = [0u8; 4];
        let _ = set_clip_hglobal(fmt_exclude_monitor(), &zero);
        let _ = set_clip_hglobal(fmt_can_history(), &zero);
        let _ = set_clip_hglobal(fmt_can_cloud(), &zero);
    }
    Ok(())
}

pub fn write_image(mime: &str, data: &[u8]) -> Result<(), String> {
    let rgba = image::load_from_memory(data)
        .map_err(|e| format!("decode remote image failed: {e}"))?
        .to_rgba8();
    let (w, h) = (rgba.width(), rgba.height());
    if w == 0 || h == 0 || w > 32768 || h > 32768 {
        return Err("image size invalid".into());
    }
    let dib = encode_dib_24(rgba.as_raw(), w, h);
    let stride = (w as usize * 3 + 3) & !3;

    // 预创建 CF_BITMAP HBITMAP 兼容仅认 CF_BITMAP 的旧程序
    let mut hbm_to_set: HBITMAP = HBITMAP(std::ptr::null_mut());
    unsafe {
        let hdc: HDC = GetDC(None);
        if !hdc.0.is_null() {
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: 40,
                    biWidth: w as i32,
                    biHeight: h as i32,
                    biPlanes: 1,
                    biBitCount: 24,
                    biCompression: BI_RGB.0 as u32,
                    biSizeImage: (stride * h as usize) as u32,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [RGBQUAD::default()],
            };
            let hbm = CreateDIBitmap(
                hdc,
                Some(&bmi.bmiHeader),
                CBM_INIT as u32,
                Some(dib.as_ptr().add(40) as *const c_void),
                Some(&bmi as *const BITMAPINFO),
                DIB_RGB_COLORS,
            );
            ReleaseDC(None, hdc);
            if !hbm.0.is_null() {
                hbm_to_set = hbm;
            }
        }
    }

    let guard_res = open_clipboard_retry();
    let _guard = match guard_res {
        Ok(g) => g,
        Err(e) => {
            if !hbm_to_set.0.is_null() {
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(hbm_to_set.0));
                }
            }
            return Err(e);
        }
    };
    if let Err(e) = unsafe { EmptyClipboard() } {
        if !hbm_to_set.0.is_null() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(hbm_to_set.0));
            }
        }
        return Err(format!("EmptyClipboard: {e}"));
    }
    set_clip_hglobal(CF_DIB, &dib)?;
    if mime == "image/png" {
        let _ = set_clip_hglobal(fmt_png(), data);
    }
    if !hbm_to_set.0.is_null() {
        unsafe {
            match SetClipboardData(CF_BITMAP, Some(HANDLE(hbm_to_set.0))) {
                Ok(_) => {} // 所有权移交系统
                Err(_) => {
                    let _ = DeleteObject(HGDIOBJ(hbm_to_set.0));
                }
            }
        }
    }
    Ok(())
}

pub fn write_files(paths: &[PathBuf]) -> Result<(), String> {
    let header_size = std::mem::size_of::<DROPFILES>() as u32; // 20
    let mut buf = Vec::new();
    buf.extend_from_slice(&header_size.to_le_bytes()); // pFiles
    buf.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    buf.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    buf.extend_from_slice(&0u32.to_le_bytes()); // fNC
    buf.extend_from_slice(&1u32.to_le_bytes()); // fWide = TRUE
    for p in paths {
        let s = p.to_string_lossy().to_string();
        for u in s.encode_utf16() {
            buf.extend_from_slice(&u.to_le_bytes());
        }
        buf.extend_from_slice(&0u16.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
    let _guard = open_clipboard_retry()?;
    unsafe { EmptyClipboard() }.map_err(|e| format!("EmptyClipboard: {e}"))?;
    set_clip_hglobal(CF_HDROP, &buf)
}

pub fn put_entry_on_clipboard(entry: &ClipEntry) -> Result<(), String> {
    if entry.is_file() {
        let p = entry
            .file_path
            .as_ref()
            .ok_or_else(|| "missing file path".to_string())?;
        if !Path::new(p).exists() {
            return Err("file no longer exists".into());
        }
        write_files(&[PathBuf::from(p)])
    } else if entry.is_image() {
        write_image(&entry.mime, &entry.data)
    } else {
        write_text(&String::from_utf8_lossy(&entry.data), false)
    }
}

fn downloads_dir() -> PathBuf {
    unsafe {
        if let Ok(pwstr) = SHGetKnownFolderPath(&FOLDERID_Downloads, KNOWN_FOLDER_FLAG(0), None) {
            if !pwstr.is_null() {
                let s = pwstr.to_string().ok();
                CoTaskMemFree(Some(pwstr.0 as *const c_void));
                if let Some(path) = s.filter(|s| !s.is_empty()) {
                    return PathBuf::from(path);
                }
            }
        }
    }
    dirs::download_dir()
        .or_else(|| std::env::var_os("USERPROFILE").map(|u| PathBuf::from(u).join("Downloads")))
        .unwrap_or_else(|| PathBuf::from("Downloads"))
}

pub fn received_dir() -> PathBuf {
    downloads_dir().join("Ifboard")
}

/// 下载\Ifboard 下落盘：同名同字节复用，同名不同内容 stem (i).ext 最多 1000 次
pub fn save_received_file(name: &str, body: &[u8]) -> std::io::Result<PathBuf> {
    let dir = received_dir();
    std::fs::create_dir_all(&dir)?;
    let safe = safe_file_name(name);
    let p = Path::new(&safe);
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "file".to_string());
    let ext = p
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();

    for i in 0..1000u32 {
        let candidate = if i == 0 {
            dir.join(&safe)
        } else {
            dir.join(format!("{stem} ({i}){ext}"))
        };
        if candidate.exists() {
            if let Ok(meta) = std::fs::metadata(&candidate) {
                if meta.len() == body.len() as u64 {
                    if let Ok(existing) = std::fs::read(&candidate) {
                        if existing == body {
                            return Ok(candidate);
                        }
                    }
                }
            }
            continue;
        }
        std::fs::write(&candidate, body)?;
        return Ok(candidate);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "too many conflicting file names",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dib_24_roundtrip_via_bmp_decoder() {
        // 4x3 非对称宽度测试行对齐补字节逻辑
        let w = 4u32;
        let h = 3u32;
        let mut rgba = Vec::new();
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[(x * 50) as u8, (y * 80) as u8, 128, 255]);
            }
        }
        let dib = encode_dib_24(&rgba, w, h);
        assert_eq!(dib.len(), 40 + ((w as usize * 3 + 3) & !3) * h as usize);
        let png = dib_bytes_to_png(&dib).expect("decode dib to png");
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(decoded.width(), w);
        assert_eq!(decoded.height(), h);
        for i in 0..(w * h) as usize {
            assert_eq!(decoded.as_raw()[i * 4], rgba[i * 4]);
            assert_eq!(decoded.as_raw()[i * 4 + 1], rgba[i * 4 + 1]);
            assert_eq!(decoded.as_raw()[i * 4 + 2], rgba[i * 4 + 2]);
        }
    }

    #[test]
    fn save_received_file_reuse_and_conflict() {
        // 写到临时下载子目录测试重名逻辑（不触碰系统剪贴板）
        let body_a = b"abc123";
        let body_b = b"different-content";
        let dir = crate::win_clip::received_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let unique = format!("test_{}.bin", crate::protocol::now_ms());
        let p0 = save_received_file(&unique, body_a).unwrap();
        let p_reuse = save_received_file(&unique, body_a).unwrap();
        assert_eq!(p0, p_reuse);
        let p1 = save_received_file(&unique, body_b).unwrap();
        assert_ne!(p0, p1);
        assert!(p1.to_string_lossy().contains("(1)"));
        let _ = std::fs::remove_file(p0);
        let _ = std::fs::remove_file(p1);
    }
}
