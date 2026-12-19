//! 一条固定高度的直接会话状态栏。只从可见焦点和当前工作区取值，
//! 不在这里推断哪个应用应当接收按键，也不把应用文本解释成命令。

use super::*;
use crate::core::{layout::OutputSize, workspace::LayoutMode};

/// 可点击动作只来自固定按钮。空白区域负责消费按下及对应的释放。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Control {
    /// 使用既有的会话子进程入口。
    Launch(LaunchAction),
    /// 与键盘共用 Core 的布局命令。
    Layout(LayoutMode),
    /// 保留事件归属，不执行操作。
    Background,
}

/// 当前输出的单帧状态。缓存只保留最后一项，不按标题积累纹理。
#[derive(PartialEq, Eq)]
pub(crate) struct StatusBar {
    pub(crate) width: i32,
    pub(crate) title: String,
    pub(crate) slot: Option<u8>,
    pub(crate) layout: LayoutMode,
    /// 计数按被布局遮住的非空格子，不把叠层中的非活动窗口计为隐藏格。
    pub(crate) hidden: usize,
    pub(crate) hover: Option<Control>,
}

struct Button {
    action: Control,
    left: i32,
    width: i32,
    label: &'static str,
}

impl StatusBar {
    pub(crate) const HEIGHT: i32 = 44;

    /// 太窄的模式保留原始工作区和快捷键，不绘制被截断的控件。
    pub(crate) fn fits(size: OutputSize) -> bool {
        size.width >= 640 && size.height >= 360
    }

    fn buttons(width: i32) -> [Button; 5] {
        let cell = if width >= 960 { 82 } else { 38 };
        let right = width - 234;
        let layout = |mode, n, label| Button {
            action: Control::Layout(mode),
            left: right - n * cell,
            width: cell - 2,
            label: if cell == 38 { "" } else { label },
        };
        [
            layout(LayoutMode::Fullscreen, 3, "Full"),
            layout(LayoutMode::Split, 2, "Split"),
            layout(LayoutMode::Grid, 1, "Grid"),
            Button {
                action: Control::Launch(LaunchAction::Terminal),
                left: width - 214,
                width: 110,
                label: "Terminal",
            },
            Button {
                action: Control::Launch(LaunchAction::Files),
                left: width - 96,
                width: 84,
                label: "Files",
            },
        ]
    }

    /// 用与绘制相同的圆角矩形命中。状态栏内的空白不能开始拖动分隔线。
    pub(crate) fn hit(width: i32, x: f64, y: f64) -> Option<Control> {
        if !(0.0..f64::from(width)).contains(&x) || !(0.0..f64::from(Self::HEIGHT)).contains(&y) {
            return None;
        }
        for button in Self::buttons(width) {
            let dx = x - x.clamp(
                f64::from(button.left + 7),
                f64::from(button.left + button.width - 7),
            );
            let dy = y - y.clamp(14., 30.);
            if dx * dx + dy * dy < 49.0 {
                return Some(button.action);
            }
        }
        Some(Control::Background)
    }

    pub(crate) fn rasterize(&self) -> Result<Vec<u8>> {
        let surface = ImageSurface::create(Format::ARgb32, self.width, Self::HEIGHT)?;
        self.paint(&Context::new(&surface)?)?;
        argb_pixels(surface)
    }

    fn paint(&self, ctx: &Context) -> cairo::Result<()> {
        ctx.set_line_cap(LineCap::Round);
        ctx.set_line_join(LineJoin::Round);
        ink(ctx, PANEL);
        ctx.paint()?;
        ink(ctx, 0x30405a);
        ctx.rectangle(0., 43., f64::from(self.width), 1.);
        ctx.fill()?;

        // 左侧编号和窗口外框同色。标题截断不能覆盖布局状态或应用入口。
        ink(ctx, 0x174047);
        rounded(ctx, 12., 8., 30., 28., 7.);
        ctx.fill()?;
        font(ctx, 14., FontWeight::Bold);
        let slot = self
            .slot
            .map_or_else(|| "–".into(), |n| (n + 1).to_string());
        text(
            ctx,
            27. - ctx.text_extents(&slot)?.x_advance() / 2.,
            27.,
            MINT,
            &slot,
        )?;
        let buttons = Self::buttons(self.width);
        let mut end = f64::from(buttons[0].left - 16);
        if self.hidden > 0 {
            let hint = if self.width >= 960 {
                format!("{} hidden  ·  Alt+G", self.hidden)
            } else {
                format!("{} hidden", self.hidden)
            };
            font(ctx, 13., FontWeight::Normal);
            end -= ctx.text_extents(&hint)?.x_advance();
            text(ctx, end, 27., 0xffd18c, &hint)?;
            end -= 18.;
        }
        ctx.save()?;
        ctx.rectangle(54., 4., end - 54., 36.);
        ctx.clip();
        font(ctx, 15., FontWeight::Bold);
        let mut title = self.title.as_str();
        let limit = end - 54.;
        if ctx.text_extents(title)?.x_advance() > limit {
            let remaining = limit - ctx.text_extents("…")?.x_advance();
            let boundaries: Vec<_> = title.char_indices().map(|(i, _)| i).collect();
            // 最多 256 个标量；按 UTF-8 字符边界二分，避免逐字重新测量整个前缀。
            let mut lo = 0;
            let mut hi = boundaries.len();
            while lo + 1 < hi {
                let mid = (lo + hi) / 2;
                if ctx.text_extents(&title[..boundaries[mid]])?.x_advance() <= remaining {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            title = &title[..boundaries[lo]];
            text(
                ctx,
                54. + ctx.text_extents(title)?.x_advance(),
                27.,
                MUTED,
                "…",
            )?;
        }
        text(ctx, 54., 27., TEXT, title)?;
        ctx.restore()?;
        for button in buttons {
            self.paint_button(ctx, button)?;
        }
        Ok(())
    }

    fn paint_button(&self, ctx: &Context, button: Button) -> cairo::Result<()> {
        let selected = button.action == Control::Layout(self.layout);
        let hover = self.hover == Some(button.action);
        let launch = matches!(button.action, Control::Launch(_));
        let (bg, fg) = match (selected, hover, launch) {
            (true, _, _) => (0x17484b, MINT),
            (_, true, _) => (0x334961, TEXT),
            (_, _, true) => (0x24334a, TEXT),
            _ => (PANEL, MUTED),
        };
        ctx.save()?;
        ctx.translate(f64::from(button.left), 7.);
        ink(ctx, bg);
        rounded(ctx, 0., 0., f64::from(button.width), 30., 7.);
        ctx.fill()?;
        let left = if button.label.is_empty() {
            f64::from(button.width) / 2. - 8.
        } else {
            11.
        };
        ctx.translate(left, 7.);
        ink(ctx, if launch { MINT } else { fg });
        ctx.set_line_width(1.5);
        match button.action {
            Control::Layout(mode) => {
                rounded(ctx, 0.75, 1.75, 14.5, 12.5, 2.);
                if mode != LayoutMode::Fullscreen {
                    ctx.move_to(8., 2.);
                    ctx.line_to(8., 14.);
                }
                if mode == LayoutMode::Grid {
                    ctx.move_to(1., 8.);
                    ctx.line_to(15., 8.);
                }
            }
            Control::Launch(LaunchAction::Terminal) => {
                rounded(ctx, 0.75, 1.75, 14.5, 12.5, 2.);
                ctx.move_to(4., 5.5);
                ctx.line_to(6.5, 8.);
                ctx.line_to(4., 10.5);
                ctx.move_to(8., 10.5);
                ctx.line_to(11.5, 10.5);
            }
            Control::Launch(LaunchAction::Files) => {
                ctx.move_to(1., 13.5);
                ctx.line_to(1., 2.5);
                ctx.line_to(6., 2.5);
                ctx.line_to(8., 5.);
                ctx.line_to(15., 5.);
                ctx.line_to(15., 13.5);
                ctx.close_path();
                ctx.move_to(1., 7.5);
                ctx.line_to(15., 7.5);
            }
            Control::Background => {}
        }
        ctx.stroke()?;
        font(ctx, 13., FontWeight::Bold);
        text(ctx, 23., 13., fg, button.label)?;
        ctx.restore()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_raster_and_hit_share_button_geometry_and_keep_long_titles_inside() -> Result<()> {
        for width in [640, 800, 959, 960, 1280] {
            let mut bar = StatusBar {
                width,
                title: "Terminal".into(),
                slot: Some(1),
                layout: LayoutMode::Split,
                hidden: 2,
                hover: None,
            };
            let original = bar.rasterize()?;
            assert_eq!(original.len(), (width * StatusBar::HEIGHT * 4) as usize);
            let buttons = StatusBar::buttons(width);
            let left = buttons[0].left;
            bar.title = "文W".repeat(128);
            let clipped = bar.rasterize()?;
            for y in 0..StatusBar::HEIGHT {
                let row = ((y * width + left) * 4) as usize..((y + 1) * width * 4) as usize;
                assert_eq!(original[row.clone()], clipped[row]);
            }
            for b in buttons {
                let x = f64::from(b.left + b.width / 2);
                assert_eq!(StatusBar::hit(width, x, 22.), Some(b.action));
                assert_eq!(
                    StatusBar::hit(width, f64::from(b.left), 7.),
                    Some(Control::Background)
                );
                assert_eq!(StatusBar::hit(width, x, 44.), None);
                let i = ((8 * width + b.left + b.width / 2) * 4) as usize;
                assert_eq!(original[i + 3], 255);
                bar.hover = Some(b.action);
                if b.action != Control::Layout(bar.layout) {
                    assert_ne!(bar.rasterize()?[i..i + 3], original[i..i + 3]);
                }
            }
            assert_eq!(StatusBar::hit(width, f64::NAN, 22.), None);
        }
        Ok(())
    }
}
