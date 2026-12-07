//! Pure geometry for compositor overlays.
//!
//! The module deliberately contains no renderer, font, or Wayland dependency. Its
//! panels fit their source bounds; window decorations are clipped at the output.

use crate::core::{
    card_animation::AnimRect,
    layout::{OutputSize, Rect},
};

/// A renderer-neutral rectangle in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl OverlayRect {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn is_finite_non_negative(self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width >= 0.0
            && self.height >= 0.0
    }
}

/// Font-free keycap geometry used by the help overlay.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HelpKeycap {
    pub key: OverlayRect,
    pub bar: OverlayRect,
}

/// Geometry for the empty desktop onboarding card.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EmptyDesktopPanel {
    pub panel: OverlayRect,
    pub title_bar: OverlayRect,
    pub body_bar: OverlayRect,
    pub keycap: OverlayRect,
}

/// Geometry for the optional help card. Labels are represented by keycaps and bars.
#[derive(Debug, Clone, PartialEq)]
pub struct HelpPanel {
    pub panel: OverlayRect,
    pub title_bar: OverlayRect,
    pub keys: Vec<HelpKeycap>,
}

fn finite(value: f32, fallback: f32) -> f32 {
    if value.is_finite() { value } else { fallback }
}

fn safe_rect(rect: AnimRect) -> AnimRect {
    let x = finite(rect.x, 0.0);
    let y = finite(rect.y, 0.0);
    AnimRect {
        x,
        y,
        width: finite(rect.width, 0.0).clamp(0.0, f32::MAX - x.max(0.0)),
        height: finite(rect.height, 0.0).clamp(0.0, f32::MAX - y.max(0.0)),
    }
}

/// 生成内容矩形外侧的一圈四边。上下边包含四角，左右边只连接两条横边。
/// gap 和 thickness 是渲染方给出的非负像素距离；负坐标留到输出裁剪时处理。
pub fn outer_frame_edges(rect: AnimRect, gap: f32, thickness: f32) -> [OverlayRect; 4] {
    let outer = gap + thickness;
    let left = rect.x - outer;
    let width = rect.width + 2.0 * outer;
    let side_top = rect.y - gap;
    let side_height = rect.height + 2.0 * gap;
    [
        OverlayRect::new(left, rect.y - outer, width, thickness),
        OverlayRect::new(left, rect.y + rect.height + gap, width, thickness),
        OverlayRect::new(left, side_top, thickness, side_height),
        OverlayRect::new(rect.x + rect.width + gap, side_top, thickness, side_height),
    ]
}

/// 从边框外缘向外构造三道互不重叠的空心光带；失焦或零强度时不绘制。
pub fn focus_glow_layers(
    rect: AnimRect,
    focused: bool,
    intensity: f32,
    border_width: u32,
) -> Vec<[OverlayRect; 4]> {
    if !focused {
        return Vec::new();
    }
    let bounds = safe_rect(rect);
    let intensity = finite(intensity, 0.0).clamp(0.0, 1.0);
    if intensity <= 0.0 || bounds.width <= 0.0 || bounds.height <= 0.0 {
        return Vec::new();
    }

    let thickness = 2.0 * intensity;
    (0..3)
        .map(|index| {
            let gap = border_width as f32 + index as f32 * thickness;
            outer_frame_edges(bounds, gap, thickness)
        })
        .collect()
}

/// 布局调用方以整数内容矩形和边框宽度生成光带。
pub fn focus_glow_layers_rect(
    rect: Rect,
    focused: bool,
    intensity: f32,
    border_width: u32,
) -> Vec<[OverlayRect; 4]> {
    focus_glow_layers(
        AnimRect {
            x: rect.x as f32,
            y: rect.y as f32,
            width: rect.width as f32,
            height: rect.height as f32,
        },
        focused,
        intensity,
        border_width,
    )
}

fn centered_panel(output: OutputSize, width_ratio: f32, height: f32) -> OverlayRect {
    let width = (output.width as f32 * width_ratio)
        .clamp(180.0, 560.0)
        .min(output.width as f32);
    let height = height.min(output.height as f32).max(0.0);
    OverlayRect::new(
        ((output.width as f32 - width) * 0.5).max(0.0),
        ((output.height as f32 - height) * 0.5).max(0.0),
        width,
        height,
    )
}

fn within(bounds: OverlayRect, rect: OverlayRect) -> OverlayRect {
    let bounds_right = finite(bounds.x + bounds.width, f32::MAX).max(bounds.x);
    let bounds_bottom = finite(bounds.y + bounds.height, f32::MAX).max(bounds.y);
    let left = finite(rect.x, bounds_right).max(bounds.x).min(bounds_right);
    let top = finite(rect.y, bounds_bottom)
        .max(bounds.y)
        .min(bounds_bottom);
    let right = finite(rect.x + rect.width, f32::MAX)
        .min(bounds_right)
        .max(left);
    let bottom = finite(rect.y + rect.height, f32::MAX)
        .min(bounds_bottom)
        .max(top);
    OverlayRect::new(left, top, right - left, bottom - top)
}

/// Centered, bounded onboarding geometry for a desktop with no placements.
pub fn empty_desktop_panel(output: OutputSize) -> EmptyDesktopPanel {
    let panel = centered_panel(output, 0.56, 132.0);
    let inset = 18.0_f32.min(panel.width * 0.2);
    let content = OverlayRect::new(
        panel.x + inset,
        panel.y,
        (panel.width - inset * 2.0).max(0.0),
        panel.height,
    );
    EmptyDesktopPanel {
        panel,
        title_bar: within(
            panel,
            OverlayRect::new(
                content.x,
                panel.y + 24.0,
                content.width,
                10.0_f32.min(panel.height),
            ),
        ),
        body_bar: within(
            panel,
            OverlayRect::new(
                content.x,
                panel.y + 52.0,
                (panel.width * 0.60).min(content.width),
                8.0_f32.min(panel.height),
            ),
        ),
        keycap: within(
            panel,
            OverlayRect::new(
                content.x,
                panel.y + 86.0,
                48.0_f32.min(content.width),
                24.0_f32.min(panel.height),
            ),
        ),
    }
}

/// Toggleable keycap/bar help geometry. Hidden help has no draw geometry.
pub fn help_panel_geometry(output: OutputSize, visible: bool) -> HelpPanel {
    if !visible {
        return HelpPanel {
            panel: OverlayRect::new(0.0, 0.0, 0.0, 0.0),
            title_bar: OverlayRect::new(0.0, 0.0, 0.0, 0.0),
            keys: Vec::new(),
        };
    }
    let panel = centered_panel(output, 0.66, 188.0);
    let inset = 18.0_f32.min(panel.width * 0.2);
    let title_bar = within(
        panel,
        OverlayRect::new(
            panel.x + inset,
            panel.y + 20.0,
            (panel.width - inset * 2.0).max(0.0),
            10.0_f32.min(panel.height),
        ),
    );
    let mut keys = Vec::new();
    let key_width = 42.0;
    let key_height = 24.0;
    let bar_height = 7.0;
    for row in 0..3 {
        let y = panel.y + 56.0 + row as f32 * 38.0;
        let key = within(
            panel,
            OverlayRect::new(panel.x + inset, y, key_width, key_height),
        );
        let bar = within(
            panel,
            OverlayRect::new(
                key.x + key_width + 12.0,
                y + 8.0,
                (panel.width - inset * 2.0 - key_width - 12.0).max(0.0),
                bar_height,
            ),
        );
        keys.push(HelpKeycap { key, bar });
    }
    HelpPanel {
        panel,
        title_bar,
        keys,
    }
}

/// Clamp a generated rectangle to the output viewport.
pub fn clip_to_output(rect: OverlayRect, output: OutputSize) -> OverlayRect {
    let output_w = output.width as f32;
    let output_h = output.height as f32;
    let x = finite(rect.x, 0.0);
    let y = finite(rect.y, 0.0);
    let width = finite(rect.width, 0.0).max(0.0);
    let height = finite(rect.height, 0.0).max(0.0);
    let left = x.clamp(0.0, output_w);
    let top = y.clamp(0.0, output_h);
    let right = (x + width).clamp(left, output_w);
    let bottom = (y + height).clamp(top, output_h);
    OverlayRect::new(left, top, right - left, bottom - top)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_safe(rect: OverlayRect) {
        assert!(rect.is_finite_non_negative(), "unsafe geometry: {rect:?}");
    }

    #[test]
    fn focus_layers_normal_and_switches() {
        let rect = AnimRect {
            x: 10.0,
            y: 20.0,
            width: 100.0,
            height: 80.0,
        };
        let layers = focus_glow_layers(rect, true, 1.0, 2);
        assert_eq!(layers.len(), 3);
        for (i, [top, bottom, left, right]) in layers.into_iter().enumerate() {
            let gap = 2.0 + 2.0 * i as f32;
            assert_eq!(top.y + top.height, 20.0 - gap);
            assert_eq!(bottom.y, 100.0 + gap);
            assert_eq!(left.x + left.width, 10.0 - gap);
            assert_eq!(right.x, 110.0 + gap);
        }
        assert!(focus_glow_layers(rect, false, 1.0, 2).is_empty());
        assert!(focus_glow_layers(rect, true, 0.0, 2).is_empty());
    }

    #[test]
    fn focus_layers_tolerate_tiny_nan_and_infinity() {
        for rect in [
            AnimRect {
                x: f32::NAN,
                y: f32::INFINITY,
                width: f32::NAN,
                height: f32::NEG_INFINITY,
            },
            AnimRect {
                x: -4.0,
                y: -3.0,
                width: 0.001,
                height: 0.001,
            },
        ] {
            assert!(focus_glow_layers(rect, true, f32::INFINITY, 2).is_empty());
            for layer in focus_glow_layers(rect, true, 1.0, 2).into_iter().flatten() {
                assert_safe(layer);
            }
        }
    }

    #[test]
    fn focus_layers_tolerate_maximum_finite_rectangles() {
        let mut edge_count = 0;
        for rect in [
            AnimRect {
                x: 0.0,
                y: 0.0,
                width: f32::MAX,
                height: f32::MAX,
            },
            AnimRect {
                x: f32::MAX - 1024.0,
                y: f32::MAX - 1024.0,
                width: 1024.0,
                height: 1024.0,
            },
        ] {
            for layer in focus_glow_layers(rect, true, 1.0, 2).into_iter().flatten() {
                edge_count += 1;
                assert_safe(layer);
            }
        }
        assert!(edge_count >= 12);
    }

    #[test]
    fn panels_are_centered_bounded_and_toggleable() {
        let output = OutputSize {
            width: 800,
            height: 600,
        };
        let empty = empty_desktop_panel(output);
        assert_safe(empty.panel);
        assert!((empty.panel.x + empty.panel.width * 0.5 - 400.0).abs() < 0.01);
        assert!((empty.panel.y + empty.panel.height * 0.5 - 300.0).abs() < 0.01);
        let hidden = help_panel_geometry(output, false);
        assert!(hidden.keys.is_empty());
        let shown = help_panel_geometry(output, true);
        assert_eq!(shown.keys.len(), 3);
        assert_safe(shown.panel);
        for key in shown.keys {
            assert_safe(key.key);
            assert_safe(key.bar);
        }
        for tiny in [
            OutputSize {
                width: 1,
                height: 1,
            },
            OutputSize {
                width: 2,
                height: 10,
            },
        ] {
            let panel = empty_desktop_panel(tiny);
            assert_safe(panel.panel);
            assert_safe(panel.title_bar);
            assert_safe(panel.body_bar);
            assert_safe(panel.keycap);
            let help = help_panel_geometry(tiny, true);
            for key in help.keys {
                assert_safe(key.key);
                assert_safe(key.bar);
            }
        }
    }

    #[test]
    fn panel_geometry_stays_within_tiny_outputs() {
        for output in [
            OutputSize {
                width: 1,
                height: 1,
            },
            OutputSize {
                width: 100,
                height: 100,
            },
        ] {
            let width = output.width as f32;
            let height = output.height as f32;
            let assert_within_output = |rect: OverlayRect| {
                assert!(
                    rect.is_finite_non_negative()
                        && rect.x >= 0.0
                        && rect.y >= 0.0
                        && rect.x <= width
                        && rect.y <= height
                        && rect.x + rect.width <= width
                        && rect.y + rect.height <= height,
                    "geometry escapes {output:?}: {rect:?}"
                );
            };

            let empty = empty_desktop_panel(output);
            for rect in [empty.panel, empty.title_bar, empty.body_bar, empty.keycap] {
                assert_within_output(rect);
            }

            let help = help_panel_geometry(output, true);
            assert_within_output(help.panel);
            assert_within_output(help.title_bar);
            for key in help.keys {
                assert_within_output(key.key);
                assert_within_output(key.bar);
            }
        }
    }

    #[test]
    fn clipping_never_escapes_output() {
        let clipped = clip_to_output(
            OverlayRect::new(-10.0, -5.0, 999.0, 999.0),
            OutputSize {
                width: 20,
                height: 10,
            },
        );
        assert_eq!(clipped, OverlayRect::new(0.0, 0.0, 20.0, 10.0));
    }
}
