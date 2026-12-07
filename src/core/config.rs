//! User-facing configuration for the nested Sky Mirror compositor.
//!
//! The configuration is intentionally dependency-free beyond the serde stack
//! already used by the project.  Colors are represented as CSS-style hex
//! strings in JSON so that the file remains easy to edit by hand.

use serde::de;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::core::card_animation::CardFlipStyle;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};

const DEFAULT_TERMINAL_COMMAND: &str = "foot";
const DEFAULT_WIDTH: u32 = 1280;
const DEFAULT_HEIGHT: u32 = 720;
// Keep `gap as i32` and `2 * gap + 16` (`8208` at the limit) bounded in Nested.
const MAX_SLOT_GAP_PX: u32 = 4096;
// Keep `width as i32` and `2 * width` (`128` at the limit) bounded in Nested.
const MAX_BORDER_WIDTH_PX: u32 = 64;

fn unit(value: f32, non_finite: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        non_finite
    }
}

fn default_alpha() -> f32 {
    1.0
}

/// An RGBA color whose components are always intended to be in `0.0..=1.0`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RgbaColor {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl RgbaColor {
    pub const fn new(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    /// Parse `#RRGGBB` or `#RRGGBBAA` into normalized components.
    pub fn from_hex(value: &str) -> Result<Self, String> {
        let digits = value
            .strip_prefix('#')
            .ok_or_else(|| format!("color must start with '#', got {value:?}"))?;

        if digits.len() != 6 && digits.len() != 8 {
            return Err(format!(
                "color must use #RRGGBB or #RRGGBBAA, got {value:?}"
            ));
        }

        let parse = |range: std::ops::Range<usize>| {
            u8::from_str_radix(&digits[range], 16)
                .map_err(|_| format!("invalid hexadecimal color value {value:?}"))
        };
        let r = parse(0..2)?;
        let g = parse(2..4)?;
        let b = parse(4..6)?;
        let a = if digits.len() == 8 { parse(6..8)? } else { 255 };

        Ok(Self::new(
            f32::from(r) / 255.0,
            f32::from(g) / 255.0,
            f32::from(b) / 255.0,
            f32::from(a) / 255.0,
        ))
    }

    pub fn sanitize(&mut self) {
        self.r = unit(self.r, 0.0);
        self.g = unit(self.g, 0.0);
        self.b = unit(self.b, 0.0);
        self.a = unit(self.a, 1.0);
    }

    fn byte(component: f32) -> u8 {
        (unit(component, 0.0) * 255.0).round() as u8
    }
}

impl Serialize for RgbaColor {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let r = Self::byte(self.r);
        let g = Self::byte(self.g);
        let b = Self::byte(self.b);
        let a = Self::byte(self.a);
        if a == 255 {
            serializer.serialize_str(&format!("#{r:02X}{g:02X}{b:02X}"))
        } else {
            serializer.serialize_str(&format!("#{r:02X}{g:02X}{b:02X}{a:02X}"))
        }
    }
}

impl<'de> Deserialize<'de> for RgbaColor {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Hex(String),
            Components {
                r: f32,
                g: f32,
                b: f32,
                #[serde(default = "default_alpha")]
                a: f32,
            },
        }

        match Repr::deserialize(deserializer)? {
            Repr::Hex(value) => Self::from_hex(&value).map_err(de::Error::custom),
            Repr::Components { r, g, b, a } => {
                let mut color = Self::new(r, g, b, a);
                color.sanitize();
                Ok(color)
            }
        }
    }
}

impl Default for RgbaColor {
    fn default() -> Self {
        Self::new(0.0, 0.0, 0.0, 1.0)
    }
}

fn color(value: &str) -> RgbaColor {
    RgbaColor::from_hex(value).expect("built-in color constants must be valid")
}

/// Colors and dimensions used by the nested card layout.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ThemeConfig {
    pub background: RgbaColor,
    pub focused_border: RgbaColor,
    pub unfocused_border: RgbaColor,
    pub dot_active: RgbaColor,
    pub dot_inactive: RgbaColor,
    pub slot_gap_px: u32,
    pub border_width_px: u32,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            background: color("#0F1117"),
            focused_border: color("#5EEAD4"),
            unfocused_border: color("#262B38"),
            dot_active: color("#5EEAD4"),
            dot_inactive: color("#64748B"),
            slot_gap_px: 8,
            border_width_px: 2,
        }
    }
}

impl ThemeConfig {
    fn sanitize(&mut self) {
        self.background.sanitize();
        self.focused_border.sanitize();
        self.unfocused_border.sanitize();
        self.dot_active.sanitize();
        self.dot_inactive.sanitize();
        self.slot_gap_px = self.slot_gap_px.min(MAX_SLOT_GAP_PX);
        self.border_width_px = self.border_width_px.min(MAX_BORDER_WIDTH_PX);
    }
}

/// Motion settings for card flipping, layout changes, and scroll input.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AnimationConfig {
    pub enabled: bool,
    pub flip_style: CardFlipStyle,
    pub card_flip_duration_ms: u64,
    pub layout_transition_duration_ms: u64,
    pub scroll_cooldown_ms: u64,
}

impl Default for AnimationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            flip_style: CardFlipStyle::default(),
            card_flip_duration_ms: 240,
            layout_transition_duration_ms: 200,
            scroll_cooldown_ms: 120,
        }
    }
}

impl AnimationConfig {
    fn sanitize(&mut self) {
        self.card_flip_duration_ms = self.card_flip_duration_ms.clamp(60, 800);
        self.layout_transition_duration_ms = self.layout_transition_duration_ms.clamp(60, 800);
        self.scroll_cooldown_ms = self.scroll_cooldown_ms.clamp(40, 500);
    }
}

/// Complete user configuration for Sky Mirror.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SkyMirrorConfig {
    pub theme: ThemeConfig,
    pub animation: AnimationConfig,
    pub default_split_ratio: f32,
    pub terminal_command: String,
    pub default_width: u32,
    pub default_height: u32,
}

impl Default for SkyMirrorConfig {
    fn default() -> Self {
        Self {
            theme: ThemeConfig::default(),
            animation: AnimationConfig::default(),
            default_split_ratio: 0.5,
            terminal_command: DEFAULT_TERMINAL_COMMAND.to_owned(),
            default_width: DEFAULT_WIDTH,
            default_height: DEFAULT_HEIGHT,
        }
    }
}

impl SkyMirrorConfig {
    /// Parse JSON and normalize all bounded values before returning it.
    pub fn load_from_str(contents: &str) -> Result<Self, serde_json::Error> {
        let mut config = serde_json::from_str::<Self>(contents)?;
        config.sanitize();
        Ok(config)
    }

    /// Load a config file, falling back to defaults for missing or invalid files.
    pub fn load_or_default(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        fs::read_to_string(path)
            .ok()
            .and_then(|contents| Self::load_from_str(&contents).ok())
            .unwrap_or_default()
    }

    /// Return the conventional per-user config path.
    pub fn default_config_path() -> PathBuf {
        if let Some(config_home) = std::env::var_os("XDG_CONFIG_HOME") {
            return PathBuf::from(config_home).join("sky-mirror/config.json");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(".config/sky-mirror/config.json");
        }
        if let Some(home) = std::env::var_os("USERPROFILE") {
            return PathBuf::from(home).join(".config/sky-mirror/config.json");
        }
        PathBuf::from(".config/sky-mirror/config.json")
    }

    /// Clamp values to their supported ranges and restore empty essentials.
    pub fn sanitize(&mut self) {
        self.theme.sanitize();
        self.animation.sanitize();
        self.default_split_ratio = if self.default_split_ratio.is_finite() {
            self.default_split_ratio.clamp(0.25, 0.75)
        } else {
            0.5
        };
        if self.terminal_command.trim().is_empty() {
            self.terminal_command = DEFAULT_TERMINAL_COMMAND.to_owned();
        }
        self.default_width = self.default_width.max(1);
        self.default_height = self.default_height.max(1);
    }
}

/// 配置文件内容指纹：长度与哈希共同判定变化，避免粗粒度 mtime 漏掉快速改写。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ConfigFileFingerprint {
    len: u64,
    hash: u64,
}

impl ConfigFileFingerprint {
    fn of(contents: &str) -> Self {
        let mut hasher = DefaultHasher::new();
        contents.hash(&mut hasher);
        Self {
            len: contents.len() as u64,
            hash: hasher.finish(),
        }
    }
}

/// 单次文件检查状态；错误变体携带可直接展示的原因，不把失败伪装成有效配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigFileState {
    /// 内容与上次成功加载一致，配置保持不变。
    Unchanged,
    /// 内容变化且解析成功，配置已更新。
    Reloaded,
    /// 内容变化但 JSON 无效；配置保留上次有效值，指纹不提交以便持续暴露错误。
    Invalid { error: String },
    /// 文件不存在；配置保留上次有效值。
    Missing,
    /// 文件存在但读取失败；配置保留上次有效值。
    ReadError { error: String },
}

/// 一次热重载检查结果；config 始终是调用方可继续使用的配置。
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigReload {
    /// 本次检查后应使用的配置；失败时是上一次成功加载的配置。
    pub config: SkyMirrorConfig,
    /// 本次检查的文件状态与失败原因。
    pub state: ConfigFileState,
}

/// 无平台依赖的配置文件观察器：只持有路径、当前配置和已生效内容的指纹。
#[derive(Debug, Clone)]
pub struct ConfigFileWatcher {
    path: PathBuf,
    config: SkyMirrorConfig,
    fingerprint: Option<ConfigFileFingerprint>,
}

impl ConfigFileWatcher {
    /// 从当前文件创建观察器；缺失或非法文件回退默认值，与 load_or_default 兼容。
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let mut watcher = Self {
            path: path.into(),
            config: SkyMirrorConfig::default(),
            fingerprint: None,
        };
        // 初始探测只提交有效内容；详细错误仍可由后续 poll 返回。
        let _ = watcher.poll();
        watcher
    }

    /// 返回当前生效的配置引用。
    pub fn config(&self) -> &SkyMirrorConfig {
        &self.config
    }

    /// 检查文件变化；只有成功解析的新内容才替换配置并提交指纹。
    pub fn poll(&mut self) -> ConfigReload {
        let contents = match fs::read_to_string(&self.path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return ConfigReload {
                    config: self.config.clone(),
                    state: ConfigFileState::Missing,
                };
            }
            Err(error) => {
                return ConfigReload {
                    config: self.config.clone(),
                    state: ConfigFileState::ReadError {
                        error: error.to_string(),
                    },
                };
            }
        };

        let fingerprint = ConfigFileFingerprint::of(&contents);
        if self.fingerprint == Some(fingerprint) {
            return ConfigReload {
                config: self.config.clone(),
                state: ConfigFileState::Unchanged,
            };
        }

        match SkyMirrorConfig::load_from_str(&contents) {
            Ok(config) => {
                self.config = config;
                self.fingerprint = Some(fingerprint);
                ConfigReload {
                    config: self.config.clone(),
                    state: ConfigFileState::Reloaded,
                }
            }
            Err(error) => ConfigReload {
                config: self.config.clone(),
                state: ConfigFileState::Invalid {
                    error: error.to_string(),
                },
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEMP_PATH_SEQ: AtomicU64 = AtomicU64::new(0);

    // 清理守卫保证断言失败或 panic 时也删除临时文件，不污染测试环境。
    struct TempConfigFile(PathBuf);

    impl TempConfigFile {
        fn new(label: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock should be after epoch")
                .as_nanos();
            let seq = TEMP_PATH_SEQ.fetch_add(1, Ordering::Relaxed);
            Self(
                std::env::temp_dir().join(format!("sky-mirror-reload-{label}-{unique}-{seq}.json")),
            )
        }
    }

    impl Drop for TempConfigFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    #[test]
    fn default_theme_is_dark_glass() {
        let config = SkyMirrorConfig::default();
        assert_eq!(config.theme.background, color("#0F1117"));
        assert_eq!(config.theme.focused_border, color("#5EEAD4"));
        assert_eq!(config.theme.unfocused_border, color("#262B38"));
        assert_eq!(config.theme.dot_active, color("#5EEAD4"));
        assert_eq!(config.theme.dot_inactive, color("#64748B"));
        assert_eq!(config.theme.slot_gap_px, 8);
        assert_eq!(config.theme.border_width_px, 2);
        assert_eq!(config.animation.card_flip_duration_ms, 240);
    }

    #[test]
    fn partial_json_uses_defaults() {
        let config = SkyMirrorConfig::load_from_str(
            r##"{"theme":{"background":"#112233"},"default_split_ratio":0.6}"##,
        )
        .expect("partial config should parse");

        assert_eq!(config.theme.background, color("#112233"));
        assert_eq!(config.theme.focused_border, color("#5EEAD4"));
        assert_eq!(config.default_split_ratio, 0.6);
        assert_eq!(config.default_width, 1280);
        assert_eq!(config.terminal_command, "foot");
    }

    #[test]
    fn invalid_values_are_clamped() {
        let mut config = SkyMirrorConfig::load_from_str(
            r#"{
                "default_split_ratio": 9.0,
                "animation": {
                    "card_flip_duration_ms": 1,
                    "layout_transition_duration_ms": 9000,
                    "scroll_cooldown_ms": 0
                },
                "theme": {"background": {"r": 2.0, "g": -1.0, "b": 0.5, "a": 3.0}}
            }"#,
        )
        .expect("invalid bounded values should still parse");

        config.sanitize();
        assert_eq!(config.default_split_ratio, 0.75);
        assert_eq!(config.animation.card_flip_duration_ms, 60);
        assert_eq!(config.animation.layout_transition_duration_ms, 800);
        assert_eq!(config.animation.scroll_cooldown_ms, 40);
        assert_eq!(config.theme.background, RgbaColor::new(1.0, 0.0, 0.5, 1.0));
    }

    #[test]
    fn extreme_theme_dimensions_are_clamped() {
        let mut theme = ThemeConfig {
            slot_gap_px: u32::MAX,
            border_width_px: u32::MAX,
            ..ThemeConfig::default()
        };

        theme.sanitize();

        assert_eq!(theme.slot_gap_px, MAX_SLOT_GAP_PX);
        assert_eq!(theme.border_width_px, MAX_BORDER_WIDTH_PX);
    }

    #[test]
    fn extreme_theme_dimensions_from_json_are_sanitized() {
        let config = SkyMirrorConfig::load_from_str(
            r#"{
                "theme": {
                    "slot_gap_px": 4294967295,
                    "border_width_px": 4294967295
                }
            }"#,
        )
        .expect("extreme theme dimensions should parse and sanitize");

        assert_eq!(config.theme.slot_gap_px, MAX_SLOT_GAP_PX);
        assert_eq!(config.theme.border_width_px, MAX_BORDER_WIDTH_PX);
    }

    #[test]
    fn parses_rgb_and_rgba_hex_colors() {
        let rgb = RgbaColor::from_hex("#0F1117").expect("RGB hex should parse");
        let rgba = RgbaColor::from_hex("#5EEAD480").expect("RGBA hex should parse");
        assert_eq!(
            rgb,
            RgbaColor::new(15.0 / 255.0, 17.0 / 255.0, 23.0 / 255.0, 1.0)
        );
        assert_eq!(rgba.a, 128.0 / 255.0);
        assert_eq!(
            serde_json::from_str::<RgbaColor>(r##""#ABCDEF""##).unwrap(),
            RgbaColor::from_hex("#ABCDEF").unwrap()
        );
        assert!(RgbaColor::from_hex("#12345").is_err());
    }

    #[test]
    fn missing_file_falls_back_to_default() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("sky-mirror-missing-{unique}.json"));
        assert_eq!(
            SkyMirrorConfig::load_or_default(&path),
            SkyMirrorConfig::default()
        );
    }

    #[test]
    fn config_serializes_colors_as_hex_strings() {
        let json =
            serde_json::to_string(&SkyMirrorConfig::default()).expect("config should serialize");
        assert!(json.contains("#0F1117"));
        assert!(json.contains("#5EEAD4"));
    }

    // Red/Green 依据：未实现 ConfigFileWatcher 时无法编译；实现后未修改文件必须报告 Unchanged。
    #[test]
    fn reload_reports_unchanged_for_same_file() {
        // 准备：合法配置 + 已记录指纹的观察器。
        let guard = TempConfigFile::new("unchanged");
        fs::write(
            &guard.0,
            r#"{"terminal_command":"kitty","default_width":1000}"#,
        )
        .expect("fixture write should succeed");
        let mut watcher = ConfigFileWatcher::load(&guard.0);
        assert_eq!(watcher.config().terminal_command, "kitty");

        // 执行：文件未变时再次检查。
        let reload = watcher.poll();

        // 断言：状态为 Unchanged，配置沿用首次加载结果。
        assert_eq!(reload.state, ConfigFileState::Unchanged);
        assert_eq!(reload.config.terminal_command, "kitty");
        assert_eq!(reload.config.default_width, 1000);
    }

    // Red/Green 依据：未实现时无法编译；实现后合法改写必须提交新配置。
    #[test]
    fn reload_applies_changed_valid_file() {
        // 准备：先加载旧配置，再写入合法新内容。
        let guard = TempConfigFile::new("changed");
        fs::write(&guard.0, r#"{"terminal_command":"kitty"}"#)
            .expect("fixture write should succeed");
        let mut watcher = ConfigFileWatcher::load(&guard.0);
        fs::write(
            &guard.0,
            r#"{"terminal_command":"alacritty","default_width":900}"#,
        )
        .expect("fixture rewrite should succeed");

        // 执行与断言：报告 Reloaded，返回值和观察器都持有新配置。
        let reload = watcher.poll();
        assert_eq!(reload.state, ConfigFileState::Reloaded);
        assert_eq!(reload.config.terminal_command, "alacritty");
        assert_eq!(reload.config.default_width, 900);
        assert_eq!(watcher.config().terminal_command, "alacritty");
    }

    // Red/Green 依据：未实现时无法编译；实现后坏 JSON 必须报错且不得污染有效配置。
    #[test]
    fn reload_preserves_config_on_malformed_change() {
        // 准备：以合法配置建立基线。
        let guard = TempConfigFile::new("malformed");
        fs::write(&guard.0, r#"{"terminal_command":"kitty"}"#)
            .expect("fixture write should succeed");
        let mut watcher = ConfigFileWatcher::load(&guard.0);

        // 执行：把文件改成非法 JSON。
        fs::write(&guard.0, "{ this is not json").expect("fixture rewrite should succeed");
        let reload = watcher.poll();

        // 断言：Invalid 携带错误文本，旧配置原样保留且指纹未提交。
        match &reload.state {
            ConfigFileState::Invalid { error } => assert!(!error.is_empty()),
            other => panic!("expected Invalid state, got {other:?}"),
        }
        assert_eq!(reload.config.terminal_command, "kitty");
        assert_eq!(watcher.config().terminal_command, "kitty");
    }

    // Red/Green 依据：未实现时无法编译；实现后缺失文件保持默认配置且可恢复。
    #[test]
    fn reload_reports_missing_file_and_recovers_when_created() {
        // 准备：路径指向不存在的文件（守卫只负责测试末尾清理）。
        let guard = TempConfigFile::new("missing");
        let mut watcher = ConfigFileWatcher::load(&guard.0);
        assert_eq!(watcher.config(), &SkyMirrorConfig::default());

        // 执行与断言：缺失时报告 Missing 且保持默认值。
        let reload = watcher.poll();
        assert_eq!(reload.state, ConfigFileState::Missing);
        assert_eq!(reload.config, SkyMirrorConfig::default());

        // 文件出现后指纹从空变为有效内容，下一次检查应成功加载。
        fs::write(&guard.0, r#"{"terminal_command":"foot"}"#)
            .expect("fixture write should succeed");
        let reload = watcher.poll();
        assert_eq!(reload.state, ConfigFileState::Reloaded);
        assert_eq!(reload.config.terminal_command, "foot");
    }

    fn _assert_deserialize_owned<T: serde::de::DeserializeOwned>() {}
}
