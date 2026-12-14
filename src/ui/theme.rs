use crate::config::ThemeMode;
use crate::win32_bridge;
use gpui::{hsla, rgb, rgba, Hsla, Rgba};

#[derive(Debug, Clone, Copy)]
pub struct ThemePalette {
    pub is_dark: bool,
    pub window_bg: Rgba,
    pub surface_subtle: Rgba,
    pub divider: Rgba,
    pub row_hover_bg: Rgba,
    pub row_selected_bg: Rgba,
    pub accent: Rgba,
    pub accent_hover: Rgba,
    pub accent_text: Rgba,
    pub accent_soft_bg: Rgba,
    pub accent_soft_fg: Rgba,
    pub input_bg: Rgba,
    pub input_border: Rgba,
    pub text_primary: Rgba,
    pub text_secondary: Rgba,
    pub text_muted: Rgba,
    pub placeholder: Hsla,
    pub selection_bg: Rgba,
    pub seg_track_bg: Rgba,
    pub seg_active_bg: Rgba,
    pub seg_active_fg: Rgba,
    pub btn_bg: Rgba,
    pub btn_hover: Rgba,
    pub btn_text: Rgba,
    pub danger_text: Rgba,
    pub danger_hover_bg: Rgba,
    pub dock_exp_dot: Rgba,
}

impl ThemePalette {
    pub fn resolve(mode: ThemeMode) -> Self {
        let dark = match mode {
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
            ThemeMode::System => win32_bridge::is_windows_dark_theme(),
        };
        if dark {
            Self::dark()
        } else {
            Self::light()
        }
    }

    /// 中性深炭风（对齐 Zed / Linear / Win11 原生深色）
    pub fn dark() -> Self {
        Self {
            is_dark: true,
            window_bg: rgb(0x18191c),
            surface_subtle: rgb(0x141518),
            divider: rgb(0x272930),
            row_hover_bg: rgb(0x202229),
            row_selected_bg: rgb(0x252832),
            accent: rgb(0x3b82f6),
            accent_hover: rgb(0x2563eb),
            accent_text: rgb(0xffffff),
            accent_soft_bg: rgb(0x1e2a3d),
            accent_soft_fg: rgb(0x93c5fd),
            input_bg: rgb(0x131417),
            input_border: rgb(0x2e313b),
            text_primary: rgb(0xeceef2),
            text_secondary: rgb(0xb0b5c0),
            text_muted: rgb(0x737885),
            placeholder: hsla(0.6, 0.05, 0.58, 0.65),
            selection_bg: rgba(0x3b82f650),
            seg_track_bg: rgb(0x111215),
            seg_active_bg: rgb(0x2c303b),
            seg_active_fg: rgb(0xf4f5f8),
            btn_bg: rgb(0x24262e),
            btn_hover: rgb(0x2f323d),
            btn_text: rgb(0xd4d8e2),
            danger_text: rgb(0xf87171),
            danger_hover_bg: rgb(0x361e22),
            dock_exp_dot: rgb(0x10b981),
        }
    }

    /// 原生 Win11 极简浅色风（纯净白底、中性灰层次、无塑料蓝药丸）
    pub fn light() -> Self {
        Self {
            is_dark: false,
            window_bg: rgb(0xffffff),
            surface_subtle: rgb(0xf7f8fa),
            divider: rgb(0xeaecef),
            row_hover_bg: rgb(0xf5f6f8),
            row_selected_bg: rgb(0xf0f4fa),
            accent: rgb(0x2563eb),
            accent_hover: rgb(0x1d4ed8),
            accent_text: rgb(0xffffff),
            accent_soft_bg: rgb(0xeaf1fe),
            accent_soft_fg: rgb(0x1d4ed8),
            input_bg: rgb(0xffffff),
            input_border: rgb(0xd4d8e0),
            text_primary: rgb(0x18181b),
            text_secondary: rgb(0x52525b),
            text_muted: rgb(0x8e929e),
            placeholder: hsla(0.6, 0.04, 0.50, 0.72),
            selection_bg: rgba(0x2563eb35),
            seg_track_bg: rgb(0xf1f2f5),
            seg_active_bg: rgb(0xffffff),
            seg_active_fg: rgb(0x18181b),
            btn_bg: rgb(0xf1f2f5),
            btn_hover: rgb(0xe4e6eb),
            btn_text: rgb(0x27272a),
            danger_text: rgb(0xdc2626),
            danger_hover_bg: rgb(0xfee2e2),
            dock_exp_dot: rgb(0x059669),
        }
    }
}
