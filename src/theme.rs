//! 照抄移植自 FeatherKit（https://github.com/Mystic-Stars/FeatherKit）`src/theme.rs` 的配色与设计 token。
//! 四套配色：晴昼、宣纸（浅色），夜航、远山（深色），跟随系统 / 浅色 / 深色三档模式。
//! 持久化到共享 `settings.json` 的 `Ui*` 自定义键（C# 版忽略未知键，不受影响）。

use cpui::{Appearance, Color, Theme};

use crate::config::SettingsStore;

const WHITE: Color = Color::hex(0xffffff);
const BLACK: Color = Color::hex(0x000000);

pub const DEFAULT_FONT_SIZE: f32 = 13.0;

/// 窗口卡片（侧栏与内容）圆角
pub const RADIUS_CARD: f32 = 10.0;
/// 浮动大卡片（设置弹窗）与设置分组圆角
pub const RADIUS_PANEL: f32 = 12.0;
/// 行、按钮与标签胶囊圆角
pub const RADIUS_ROW: f32 = 6.0;
/// 窗口边缘与卡片、两张卡片之间的间距
pub const ISLAND_GAP: f32 = 6.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tokens {
    pub dark: bool,
    pub frame: Color,
    pub card: Color,
    pub popup: Color,
    pub text: Color,
    pub text_muted: Color,
    pub accent: Color,
    pub selection: Color,
    pub error: Color,
    pub warning: Color,
    pub success: Color,
}

/// 晴昼 Daylight
pub const DAYLIGHT: Tokens = Tokens {
    dark: false,
    frame: Color::hex(0xE9EBEF),
    card: Color::hex(0xFBFBFC),
    popup: Color::hex(0xFFFFFF),
    text: Color::hex(0x24272E),
    text_muted: Color::hex(0x5C6370),
    accent: Color::hex(0x2B66D2),
    selection: Color::hex(0xC9DCFA),
    error: Color::hex(0xC2373A),
    warning: Color::hex(0x9A6200),
    success: Color::hex(0x16805F),
};

/// 宣纸 Paper
pub const PAPER: Tokens = Tokens {
    dark: false,
    frame: Color::hex(0xEAE6DE),
    card: Color::hex(0xF7F4EE),
    popup: Color::hex(0xFCFAF6),
    text: Color::hex(0x2A2824),
    text_muted: Color::hex(0x5F5A52),
    accent: Color::hex(0x2A62C8),
    selection: Color::hex(0xD6E0EE),
    error: Color::hex(0xBB3434),
    warning: Color::hex(0x935C00),
    success: Color::hex(0x157A5A),
};

/// 夜航 Night Flight
pub const NIGHT: Tokens = Tokens {
    dark: true,
    frame: Color::hex(0x15171C),
    card: Color::hex(0x1B1E24),
    popup: Color::hex(0x23272E),
    text: Color::hex(0xD4D8DF),
    text_muted: Color::hex(0x959CA8),
    accent: Color::hex(0x3D6FC4),
    selection: Color::hex(0x2C4468),
    error: Color::hex(0xF07F7F),
    warning: Color::hex(0xE2BA6A),
    success: Color::hex(0x5FBFA0),
};

/// 远山 Distant Hills
pub const SLATE: Tokens = Tokens {
    dark: true,
    frame: Color::hex(0x1E2127),
    card: Color::hex(0x252930),
    popup: Color::hex(0x2C3038),
    text: Color::hex(0xCED3DB),
    text_muted: Color::hex(0x99A0AC),
    accent: Color::hex(0x4472C2),
    selection: Color::hex(0x35496B),
    error: Color::hex(0xF08585),
    warning: Color::hex(0xE2BD70),
    success: Color::hex(0x66C2A5),
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AppearancePref {
    #[default]
    System,
    Light,
    Dark,
}

impl AppearancePref {
    pub const ALL: [AppearancePref; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn label(self) -> &'static str {
        match self {
            Self::System => "跟随系统",
            Self::Light => "浅色",
            Self::Dark => "深色",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn from_id(s: &str) -> Self {
        match s {
            "light" => Self::Light,
            "dark" => Self::Dark,
            _ => Self::System,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::System => Self::Light,
            Self::Light => Self::Dark,
            Self::Dark => Self::System,
        }
    }
}

impl From<AppearancePref> for Appearance {
    fn from(p: AppearancePref) -> Appearance {
        match p {
            AppearancePref::System => Appearance::System,
            AppearancePref::Light => Appearance::Light,
            AppearancePref::Dark => Appearance::Dark,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LightTheme {
    #[default]
    Daylight,
    Paper,
}

impl LightTheme {
    pub const ALL: [LightTheme; 2] = [Self::Daylight, Self::Paper];

    pub fn label(self) -> &'static str {
        match self {
            Self::Daylight => "晴昼",
            Self::Paper => "宣纸",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Daylight => "daylight",
            Self::Paper => "paper",
        }
    }

    pub fn from_id(s: &str) -> Self {
        match s {
            "paper" => Self::Paper,
            _ => Self::Daylight,
        }
    }

    pub fn swatch(self) -> ThemeSwatch {
        swatch(self.tokens())
    }

    fn tokens(self) -> Tokens {
        match self {
            Self::Daylight => DAYLIGHT,
            Self::Paper => PAPER,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DarkTheme {
    #[default]
    Night,
    Slate,
}

impl DarkTheme {
    pub const ALL: [DarkTheme; 2] = [Self::Night, Self::Slate];

    pub fn label(self) -> &'static str {
        match self {
            Self::Night => "夜航",
            Self::Slate => "远山",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Night => "night",
            Self::Slate => "slate",
        }
    }

    pub fn from_id(s: &str) -> Self {
        match s {
            "slate" => Self::Slate,
            _ => Self::Night,
        }
    }

    pub fn swatch(self) -> ThemeSwatch {
        swatch(self.tokens())
    }

    fn tokens(self) -> Tokens {
        match self {
            Self::Night => NIGHT,
            Self::Slate => SLATE,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemeSwatch {
    pub frame: Color,
    pub card: Color,
    pub accent: Color,
    pub text: Color,
    pub line: Color,
}

const fn swatch(t: Tokens) -> ThemeSwatch {
    let ink = if t.dark { WHITE } else { BLACK };
    ThemeSwatch {
        frame: t.frame,
        card: t.card,
        accent: t.accent,
        text: t.text_muted,
        line: mix(ink, t.card, if t.dark { 0.12 } else { 0.1 }),
    }
}

const fn mix(fg: Color, bg: Color, t: f32) -> Color {
    Color {
        r: bg.r + (fg.r - bg.r) * t,
        g: bg.g + (fg.g - bg.g) * t,
        b: bg.b + (fg.b - bg.b) * t,
        a: 1.0,
    }
}

fn even(v: f32) -> f32 {
    (v / 2.0).round() * 2.0
}

fn build(t: Tokens, font_size: f32, compact: bool) -> Theme {
    let dark = t.dark;
    let ink = if dark { WHITE } else { BLACK };
    let base = if dark { Theme::dark() } else { Theme::light() };
    let on_status = if dark { t.frame } else { WHITE };
    let (hover, active) = if dark {
        (t.error.mix(WHITE, 0.12), t.error.mix(BLACK, 0.12))
    } else {
        (t.error.mix(BLACK, 0.12), t.error.mix(BLACK, 0.24))
    };
    let theme = Theme {
        background: t.frame,
        foreground: t.text,
        surface: t.card,
        muted: mix(ink, t.card, if dark { 0.10 } else { 0.06 }),
        muted_foreground: t.text_muted,
        border: mix(ink, t.card, if dark { 0.085 } else { 0.1 }),
        border_strong: mix(ink, t.card, if dark { 0.17 } else { 0.2 }),
        secondary: mix(ink, t.card, if dark { 0.075 } else { 0.05 }),
        secondary_foreground: t.text,
        danger: t.error,
        danger_hover: hover,
        danger_active: active,
        danger_foreground: on_status,
        success: t.success,
        success_foreground: on_status,
        warning: t.warning,
        warning_foreground: on_status,
        shadow: BLACK.alpha(if dark { 0.45 } else { 0.08 }),
        scrim: BLACK.alpha(if dark { 0.45 } else { 0.16 }),
        tooltip: t.popup,
        tooltip_foreground: t.text,
        ..base
    }
    .with_accent(t.accent);

    let size = font_size.clamp(12.0, 18.0);
    let grow = size.max(DEFAULT_FONT_SIZE) / DEFAULT_FONT_SIZE;
    let theme = Theme {
        accent_foreground: WHITE,
        ring: t.accent.alpha(if dark { 0.5 } else { 0.32 }),
        selection: t.selection,
        font_size: size,
        font_size_sm: size - 1.0,
        font_size_heading: size + 3.0,
        font_size_title: size + 8.0,
        radius_sm: 4.0,
        radius: RADIUS_ROW,
        radius_lg: RADIUS_CARD,
        control_height_sm: even(24.0 * grow),
        control_height: even(28.0 * grow),
        control_height_lg: even(34.0 * grow),
        row_height: even(28.0 * grow),
        spacing: 8.0,
        motion: 0.14,
        ..theme
    };
    if compact { theme.compact() } else { theme }
}

/// 界面外观偏好集合
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemeSettings {
    pub appearance: AppearancePref,
    pub light_theme: LightTheme,
    pub dark_theme: DarkTheme,
    pub compact: bool,
    pub font_size: f32,
}

impl Default for ThemeSettings {
    fn default() -> Self {
        Self {
            appearance: AppearancePref::System,
            light_theme: LightTheme::Daylight,
            dark_theme: DarkTheme::Night,
            compact: false,
            font_size: DEFAULT_FONT_SIZE,
        }
    }
}

impl ThemeSettings {
    pub fn load(store: &SettingsStore) -> Self {
        let mut s = Self::default();
        if let Some(v) = store.get_string("UiAppearance") {
            s.appearance = AppearancePref::from_id(&v);
        }
        if let Some(v) = store.get_string("UiLightTheme") {
            s.light_theme = LightTheme::from_id(&v);
        }
        if let Some(v) = store.get_string("UiDarkTheme") {
            s.dark_theme = DarkTheme::from_id(&v);
        }
        s.compact = store.get_bool("UiCompact", false);
        s
    }

    pub fn save(&self, store: &SettingsStore) -> Result<(), String> {
        let ap = self.appearance.id().to_string();
        let lt = self.light_theme.id().to_string();
        let dt = self.dark_theme.id().to_string();
        let compact = self.compact;
        store.update(move |m| {
            m.insert("UiAppearance".into(), serde_json::Value::String(ap));
            m.insert("UiLightTheme".into(), serde_json::Value::String(lt));
            m.insert("UiDarkTheme".into(), serde_json::Value::String(dt));
            m.insert("UiCompact".into(), serde_json::Value::Bool(compact));
        })?;
        Ok(())
    }

    pub fn pair(&self) -> (Theme, Theme) {
        (
            build(self.light_theme.tokens(), self.font_size, self.compact),
            build(self.dark_theme.tokens(), self.font_size, self.compact),
        )
    }
}

pub fn ink(t: &Theme) -> Color {
    if t.is_dark() { WHITE } else { BLACK }
}

pub fn group_bg(t: &Theme) -> Color {
    t.surface.mix(ink(t), if t.is_dark() { 0.035 } else { 0.03 })
}

pub fn hover_bg(t: &Theme) -> Color {
    ink(t).alpha(if t.is_dark() { 0.05 } else { 0.045 })
}

pub fn text_dim(t: &Theme) -> Color {
    t.muted_foreground.mix(t.surface, 0.38)
}

pub fn tab_fill(t: &Theme) -> Color {
    t.surface.mix(t.accent, if t.is_dark() { 0.24 } else { 0.1 })
}

pub fn accent_line(t: &Theme) -> Color {
    if t.is_dark() { t.accent.mix(WHITE, 0.32) } else { t.accent }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(c: Color) -> f32 {
        let lin = |x: f32| {
            if x <= 0.04045 {
                x / 12.92
            } else {
                ((x + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b)
    }

    fn contrast(a: Color, b: Color) -> f32 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn every_theme_keeps_readable_text_and_hierarchy() {
        for t in [DAYLIGHT, PAPER, NIGHT, SLATE] {
            let theme = build(t, DEFAULT_FONT_SIZE, false);
            assert_eq!(theme.is_dark(), t.dark);
            assert!(contrast(theme.foreground, theme.surface) >= 7.0);
            assert!(contrast(theme.muted_foreground, theme.surface) >= 4.5);
            assert!(contrast(theme.accent_foreground, theme.accent) >= 4.0);
            assert_ne!(theme.background, theme.surface);
            assert_ne!(theme.muted, theme.surface);
        }
    }

    #[test]
    fn sizes_follow_font_size() {
        let base = build(DAYLIGHT, 13.0, false);
        assert_eq!(base.control_height, 28.0);
        assert_eq!(base.font_size_sm, 12.0);
        let large = build(DAYLIGHT, 16.0, false);
        assert!(large.control_height > base.control_height);
        let dense = build(DAYLIGHT, 13.0, true);
        assert!(dense.control_height < base.control_height);
    }
}
