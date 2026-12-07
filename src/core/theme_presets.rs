//! 可直接应用到嵌套卡片布局的主题预设。

use crate::core::config::{RgbaColor, ThemeConfig};

/// Sky Mirror 内置的主题预设。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemePreset {
    /// 深色玻璃质感主题。
    NightGlass,
    /// 暖色日落主题。
    Sunset,
    /// 冷色极光主题。
    Aurora,
    /// 明亮纸张主题。
    PaperLight,
    /// 黑白单色主题。
    Mono,
    /// 粉色樱花主题。
    Sakura,
}

impl ThemePreset {
    /// 返回按界面轮换顺序排列的全部主题预设。
    pub const fn all() -> &'static [Self] {
        &[
            Self::NightGlass,
            Self::Sunset,
            Self::Aurora,
            Self::PaperLight,
            Self::Mono,
            Self::Sakura,
        ]
    }

    /// 返回当前主题之后的主题，并在末尾循环回第一个主题。
    pub const fn next(self) -> Self {
        match self {
            Self::NightGlass => Self::Sunset,
            Self::Sunset => Self::Aurora,
            Self::Aurora => Self::PaperLight,
            Self::PaperLight => Self::Mono,
            Self::Mono => Self::Sakura,
            Self::Sakura => Self::NightGlass,
        }
    }

    /// 返回用于界面展示的主题名称。
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::NightGlass => "Night Glass",
            Self::Sunset => "Sunset",
            Self::Aurora => "Aurora",
            Self::PaperLight => "Paper Light",
            Self::Mono => "Mono",
            Self::Sakura => "Sakura",
        }
    }

    /// 根据名称查找主题，忽略大小写、空格、连字符和下划线。
    pub fn from_name(name: &str) -> Option<Self> {
        let normalized = name
            .chars()
            .filter(|character| character.is_ascii_alphanumeric())
            .map(|character| character.to_ascii_lowercase())
            .collect::<String>();

        match normalized.as_str() {
            "nightglass" => Some(Self::NightGlass),
            "sunset" => Some(Self::Sunset),
            "aurora" => Some(Self::Aurora),
            "paperlight" => Some(Self::PaperLight),
            "mono" => Some(Self::Mono),
            "sakura" => Some(Self::Sakura),
            _ => None,
        }
    }

    /// 将主题预设转换为布局使用的完整主题配置。
    pub fn to_theme(self) -> ThemeConfig {
        match self {
            Self::NightGlass => ThemeConfig {
                background: color("#0F1117"),
                focused_border: color("#5EEAD4"),
                unfocused_border: color("#262B38"),
                dot_active: color("#5EEAD4"),
                dot_inactive: color("#64748B"),
                slot_gap_px: 8,
                border_width_px: 2,
            },
            Self::Sunset => ThemeConfig {
                background: color("#2A1420"),
                focused_border: color("#FFD166"),
                unfocused_border: color("#733C4C"),
                dot_active: color("#FF8C69"),
                dot_inactive: color("#B87A85"),
                slot_gap_px: 8,
                border_width_px: 2,
            },
            Self::Aurora => ThemeConfig {
                background: color("#071A20"),
                focused_border: color("#A7F3D0"),
                unfocused_border: color("#205B5F"),
                dot_active: color("#67E8F9"),
                dot_inactive: color("#5B7C85"),
                slot_gap_px: 8,
                border_width_px: 2,
            },
            Self::PaperLight => ThemeConfig {
                background: color("#F5F1E8"),
                focused_border: color("#6B21A8"),
                unfocused_border: color("#C8BFAE"),
                dot_active: color("#7C3AED"),
                dot_inactive: color("#78716C"),
                slot_gap_px: 10,
                border_width_px: 2,
            },
            Self::Mono => ThemeConfig {
                background: color("#161616"),
                focused_border: color("#F5F5F5"),
                unfocused_border: color("#666666"),
                dot_active: color("#FFFFFF"),
                dot_inactive: color("#A3A3A3"),
                slot_gap_px: 6,
                border_width_px: 2,
            },
            Self::Sakura => ThemeConfig {
                background: color("#2A101E"),
                focused_border: color("#FFD6E7"),
                unfocused_border: color("#713B55"),
                dot_active: color("#FF8FAB"),
                dot_inactive: color("#B76E8B"),
                slot_gap_px: 8,
                border_width_px: 2,
            },
        }
    }
}

fn color(hex: &str) -> RgbaColor {
    RgbaColor::from_hex(hex).expect("theme preset colors must be valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_color_components_are_normalized(color: RgbaColor) {
        for component in [color.r, color.g, color.b, color.a] {
            assert!((0.0..=1.0).contains(&component));
        }
    }

    fn relative_luminance(color: RgbaColor) -> f32 {
        fn linearize(component: f32) -> f32 {
            if component <= 0.04045 {
                component / 12.92
            } else {
                ((component + 0.055) / 1.055).powf(2.4)
            }
        }

        0.2126 * linearize(color.r) + 0.7152 * linearize(color.g) + 0.0722 * linearize(color.b)
    }

    #[test]
    fn all_preset_color_components_are_normalized() {
        for preset in ThemePreset::all() {
            let theme = preset.to_theme();
            for color in [
                theme.background,
                theme.focused_border,
                theme.unfocused_border,
                theme.dot_active,
                theme.dot_inactive,
            ] {
                assert_color_components_are_normalized(color);
            }
        }
    }

    #[test]
    fn next_cycles_back_to_the_start() {
        for &preset in ThemePreset::all() {
            let mut current = preset;
            for _ in 0..ThemePreset::all().len() {
                current = current.next();
            }
            assert_eq!(current, preset);
        }
    }

    #[test]
    fn from_name_ignores_case_and_separators() {
        assert_eq!(
            ThemePreset::from_name("night-glass"),
            Some(ThemePreset::NightGlass)
        );
        assert_eq!(
            ThemePreset::from_name("NIGHTGLASS"),
            Some(ThemePreset::NightGlass)
        );
        assert_eq!(
            ThemePreset::from_name("paper light"),
            Some(ThemePreset::PaperLight)
        );
        assert_eq!(
            ThemePreset::from_name("paper_light"),
            Some(ThemePreset::PaperLight)
        );
        assert_eq!(ThemePreset::from_name("not-a-theme"), None);
    }

    #[test]
    fn focused_border_has_sufficient_luminance_contrast() {
        for preset in ThemePreset::all() {
            let theme = preset.to_theme();
            let contrast = (relative_luminance(theme.focused_border)
                - relative_luminance(theme.background))
            .abs();
            assert!(
                contrast > 0.25,
                "{} contrast was only {contrast}",
                preset.display_name()
            );
        }
    }
}
