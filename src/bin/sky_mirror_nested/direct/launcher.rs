//! 独立会话的启动面板与状态栏。绘制与命中使用同一套几何，启动权限留在会话循环。
//! Cairo 使用 DejaVu Sans，实际字形覆盖受当前字体限制。

#[path = "bar.rs"]
mod bar;
pub(crate) use bar::{Control, StatusBar};

use std::f64::consts::{FRAC_PI_2, PI, TAU};

use cairo::{
    Antialias, Context, FontOptions, FontSlant, FontWeight, Format, HintStyle, ImageSurface,
    LineCap, LineJoin,
};
use smithay::utils::{Physical, Rectangle, Size};

use super::Result;

/// 面板只暴露可启动的应用。退出会话始终需要键盘组合键。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum LaunchAction {
    /// 启动终端，与 Alt+Enter 共用命令。
    Terminal,
    /// 启动文件管理器，与 Alt+E 共用命令。
    Files,
}

const BUTTONS: [(LaunchAction, f64); 2] =
    [(LaunchAction::Terminal, 28.0), (LaunchAction::Files, 292.0)];
const BUTTON_TOP: f64 = 88.0;
const BUTTON_WIDTH: f64 = 248.0;
const BUTTON_HEIGHT: f64 = 84.0;
const BUTTON_RADIUS: f64 = 12.0;
const PANEL: u32 = 0x151d2d;
const TEXT: u32 = 0xf2f7ff;
const MUTED: u32 = 0xb3c4d9;
const MINT: u32 = 0x5eead4;

/// 无状态的启动面板，按钮与鼠标命中共享同一套纹理坐标。
pub(crate) struct Launcher;

impl Launcher {
    /// 固定纹理宽度（像素），与输出模式无关。
    pub(crate) const WIDTH: i32 = 568;
    /// 固定纹理高度（像素），与输出模式无关。
    pub(crate) const HEIGHT: i32 = 296;

    /// 居中显示，低分辨率按比例缩小，保留少量屏幕边距。
    pub(crate) fn bounds(mut size: Size<i32, Physical>, has_bar: bool) -> Rectangle<i32, Physical> {
        // 顶栏可见时必须在工作区内居中；窄屏不能让面板遮住状态栏。
        let top = if has_bar { StatusBar::HEIGHT } else { 0 };
        size.h -= top;
        let fit = |extent: i32, natural: i32| f64::from(extent - extent / 24) / f64::from(natural);
        let scale = fit(size.w, Self::WIDTH)
            .min(fit(size.h, Self::HEIGHT))
            .clamp(0.0, 1.0);
        let w = (f64::from(Self::WIDTH) * scale).round() as i32;
        let h = (f64::from(Self::HEIGHT) * scale).round() as i32;
        Rectangle::new(
            ((size.w - w) / 2, top + (size.h - h) / 2).into(),
            (w, h).into(),
        )
    }

    /// 物理坐标反投影到真实绘制矩形，忽略圆角空白、快捷键提示及无效坐标。
    pub(crate) fn hit_test(area: Rectangle<i32, Physical>, x: f64, y: f64) -> Option<LaunchAction> {
        if area.size.w == 0 || area.size.h == 0 {
            return None;
        }
        let x = (x - f64::from(area.loc.x)) * f64::from(Self::WIDTH) / f64::from(area.size.w);
        let y = (y - f64::from(area.loc.y)) * f64::from(Self::HEIGHT) / f64::from(area.size.h)
            - BUTTON_TOP;
        BUTTONS.into_iter().find_map(|(action, left)| {
            let x = x - left;
            let dx = x - x.clamp(BUTTON_RADIUS, BUTTON_WIDTH - BUTTON_RADIUS);
            let dy = y - y.clamp(BUTTON_RADIUS, BUTTON_HEIGHT - BUTTON_RADIUS);
            (dx * dx + dy * dy < BUTTON_RADIUS * BUTTON_RADIUS).then_some(action)
        })
    }

    /// 生成由上至下、每行紧密排列的预乘 BGRA8。调用方按悬停状态缓存纹理。
    pub(crate) fn rasterize(hover: Option<LaunchAction>) -> Result<Vec<u8>> {
        let surface = ImageSurface::create(Format::ARgb32, Self::WIDTH, Self::HEIGHT)?;
        paint(&Context::new(&surface)?, hover)?;
        argb_pixels(surface)
    }
}

/// Cairo 按本机字节序写入 ARGB32，上传 GLES 前统一字节序。
fn argb_pixels(surface: ImageSurface) -> Result<Vec<u8>> {
    let mut pixels = surface.take_data()?.to_vec();
    if cfg!(target_endian = "big") {
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.reverse();
        }
    }
    Ok(pixels)
}

fn ink(ctx: &Context, rgb: u32) {
    let [_, r, g, b] = rgb.to_be_bytes();
    ctx.set_source_rgb(
        f64::from(r) / 255.0,
        f64::from(g) / 255.0,
        f64::from(b) / 255.0,
    );
}

fn rounded(ctx: &Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    ctx.new_sub_path();
    ctx.arc(x + w - r, y + r, r, -FRAC_PI_2, 0.0);
    ctx.arc(x + w - r, y + h - r, r, 0.0, FRAC_PI_2);
    ctx.arc(x + r, y + h - r, r, FRAC_PI_2, PI);
    ctx.arc(x + r, y + r, r, PI, PI + FRAC_PI_2);
    ctx.close_path();
}

fn font(ctx: &Context, size: f64, weight: FontWeight) {
    ctx.select_font_face("DejaVu Sans", FontSlant::Normal, weight);
    ctx.set_font_size(size);
}

fn text(ctx: &Context, x: f64, y: f64, rgb: u32, value: &str) -> cairo::Result<()> {
    ink(ctx, rgb);
    ctx.move_to(x, y);
    ctx.show_text(value)
}

/// 山峰和日轮位于镜面上方，下半面只保留收窄的倒影。
fn wordmark(ctx: &Context) -> cairo::Result<()> {
    font(ctx, 29.0, FontWeight::Bold);
    let title = "Sky Mirror";
    let left =
        ((f64::from(Launcher::WIDTH) - ctx.text_extents(title)?.x_advance() - 70.0) / 2.0).round();
    text(ctx, left + 70.0, 55.0, TEXT, title)?;
    ctx.save()?;
    ctx.translate(left, 20.0);
    ink(ctx, MINT);
    ctx.move_to(0.0, 25.0);
    ctx.line_to(19.0, 3.0);
    ctx.line_to(30.0, 16.0);
    ctx.line_to(39.0, 7.0);
    ctx.line_to(55.0, 25.0);
    ctx.line_to(41.0, 25.0);
    ctx.line_to(35.0, 19.0);
    ctx.line_to(29.0, 25.0);
    ctx.close_path();
    ctx.fill()?;
    ctx.arc(30.0, 4.0, 3.0, 0.0, TAU);
    ctx.fill()?;
    ink(ctx, 0x40999e);
    ctx.move_to(3.0, 29.0);
    ctx.line_to(52.0, 29.0);
    ctx.line_to(39.0, 40.0);
    ctx.line_to(29.0, 34.0);
    ctx.line_to(19.0, 44.0);
    ctx.close_path();
    ctx.fill()?;
    ctx.restore()
}

fn application(ctx: &Context, action: LaunchAction, left: f64, hover: bool) -> cairo::Result<()> {
    ctx.save()?;
    ctx.translate(left, BUTTON_TOP);
    rounded(ctx, 0.0, 0.0, BUTTON_WIDTH, BUTTON_HEIGHT, BUTTON_RADIUS);
    ink(ctx, if hover { 0x194250 } else { 0x21304a });
    ctx.fill_preserve()?;
    ink(ctx, if hover { MINT } else { 0x364a64 });
    // 整条高亮边线落在可点击圆角内，不扩大实际命中范围。
    ctx.clip_preserve();
    ctx.set_line_width(if hover { 4.0 } else { 2.0 });
    ctx.stroke()?;
    ctx.translate(26.0, 26.0);
    ctx.set_line_width(2.5);
    ink(ctx, MINT);
    let (name, shortcut) = match action {
        LaunchAction::Terminal => {
            rounded(ctx, 0.0, 2.0, 36.0, 28.0, 4.0);
            ctx.move_to(8.0, 10.0);
            ctx.line_to(14.0, 16.0);
            ctx.line_to(8.0, 22.0);
            ctx.move_to(19.0, 22.0);
            ctx.line_to(27.0, 22.0);
            ("Terminal", "Alt+Enter")
        }
        LaunchAction::Files => {
            ctx.move_to(0.0, 10.0);
            ctx.line_to(0.0, 5.0);
            ctx.arc(3.0, 5.0, 3.0, PI, PI + FRAC_PI_2);
            ctx.line_to(13.0, 2.0);
            ctx.line_to(18.0, 7.0);
            ctx.line_to(32.0, 7.0);
            ctx.arc(32.0, 11.0, 4.0, -FRAC_PI_2, 0.0);
            ctx.arc(32.0, 26.0, 4.0, 0.0, FRAC_PI_2);
            ctx.arc(4.0, 26.0, 4.0, FRAC_PI_2, PI);
            ctx.close_path();
            ctx.move_to(0.0, 13.0);
            ctx.line_to(36.0, 13.0);
            ("Files", "Alt+E")
        }
    };
    ctx.stroke()?;
    font(ctx, 20.0, FontWeight::Bold);
    text(ctx, 56.0, 13.0, TEXT, name)?;
    font(ctx, 15.0, FontWeight::Normal);
    text(ctx, 56.0, 36.0, if hover { MINT } else { MUTED }, shortcut)?;
    ctx.restore()
}

fn hint(
    ctx: &Context,
    center: f64,
    baseline: f64,
    action: &str,
    shortcut: &str,
) -> cairo::Result<()> {
    let advance = ctx.text_extents(action)?.x_advance() + 10.0;
    let left = (center - (advance + ctx.text_extents(shortcut)?.x_advance()) / 2.0).round();
    text(ctx, left, baseline, TEXT, action)?;
    text(ctx, left + advance, baseline, MUTED, shortcut)
}

fn paint(ctx: &Context, hover: Option<LaunchAction>) -> cairo::Result<()> {
    let mut options = FontOptions::new()?;
    // 灰阶抗锯齿不假定输出面板的 RGB 子像素顺序，适合纹理缩放与合成。
    options.set_antialias(Antialias::Gray);
    options.set_hint_style(HintStyle::Slight);
    ctx.set_font_options(&options);
    ctx.set_line_cap(LineCap::Round);
    ctx.set_line_join(LineJoin::Round);
    rounded(
        ctx,
        0.5,
        0.5,
        f64::from(Launcher::WIDTH - 1),
        f64::from(Launcher::HEIGHT - 1),
        22.0,
    );
    ink(ctx, PANEL);
    ctx.fill_preserve()?;
    ink(ctx, 0x303e53);
    ctx.set_line_width(1.0);
    ctx.stroke()?;
    wordmark(ctx)?;
    for (action, left) in BUTTONS {
        application(ctx, action, left, hover == Some(action))?;
    }
    font(ctx, 16.0, FontWeight::Normal);
    hint(ctx, 101.0, 212.0, "Split", "Alt+S")?;
    hint(ctx, 259.0, 212.0, "Grid", "Alt+G")?;
    hint(ctx, 443.0, 212.0, "Fullscreen", "Alt+F")?;
    ink(ctx, 0x303e53);
    ctx.rectangle(28.0, 235.0, 512.0, 1.0);
    ctx.fill()?;
    font(ctx, 15.0, FontWeight::Normal);
    hint(ctx, 284.0, 271.0, "Exit session", "Alt+Shift+Esc")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_application_buttons_accept_clicks_at_native_and_scaled_sizes() {
        // 在不同屏幕上投影同一组纹理点；退出提示、两按钮间距及圆角均不触发启动。
        for (size, bar) in [
            ((1280, 720), false),
            ((800, 601), true),
            ((370, 240), false),
            ((520, 200), false),
            ((640, 360), true),
        ] {
            let bounds = Launcher::bounds(size.into(), bar);
            assert!(bounds.loc.x >= 0 && bounds.loc.y >= if bar { StatusBar::HEIGHT } else { 0 });
            assert!(bounds.loc.y + bounds.size.h <= size.1);
            assert!(bounds.size.w <= Launcher::WIDTH && bounds.size.h <= Launcher::HEIGHT);
            let hit = |x: f64, y: f64| {
                Launcher::hit_test(
                    bounds,
                    f64::from(bounds.loc.x)
                        + x * f64::from(bounds.size.w) / f64::from(Launcher::WIDTH),
                    f64::from(bounds.loc.y)
                        + y * f64::from(bounds.size.h) / f64::from(Launcher::HEIGHT),
                )
            };
            assert_eq!(hit(152.0, 130.0), Some(LaunchAction::Terminal));
            assert_eq!(hit(416.0, 130.0), Some(LaunchAction::Files));
            assert_eq!(hit(28.5, 88.5), None);
            assert_eq!(hit(27.9, 130.0), None);
            assert_eq!(hit(28.1, 130.0), Some(LaunchAction::Terminal));
            assert_eq!(hit(539.9, 130.0), Some(LaunchAction::Files));
            assert_eq!(hit(540.1, 130.0), None);
            assert_eq!(hit(284.0, 140.0), None);
            assert_eq!(hit(280.0, 265.0), None);
            assert_eq!(hit(f64::NAN, 138.0), None);
        }
        assert_eq!(
            Launcher::hit_test(Launcher::bounds((0, 0).into(), false), 0.0, 0.0),
            None
        );
    }

    #[test]
    fn raster_matches_hit_regions_and_keeps_the_footer_passive() -> Result<()> {
        // 读取非文字区域，不依赖不同系统的字形光栅化细节。
        let normal = Launcher::rasterize(None)?;
        let row = Launcher::WIDTH as usize * 4;
        assert_eq!(normal.len(), row * Launcher::HEIGHT as usize);
        assert_eq!(&normal[..4], &[0; 4]);
        assert!(
            normal
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[..3].iter().all(|&c| c <= p[3]))
        );
        let background = row * 80 + 40 * 4;
        assert_eq!(
            &normal[background..background + 4],
            &[0x2d, 0x1d, 0x15, 0xff]
        );
        for action in [LaunchAction::Terminal, LaunchAction::Files] {
            let active = Launcher::rasterize(Some(action))?;
            for (x, target) in [(39, LaunchAction::Terminal), (303, LaunchAction::Files)] {
                let corner = row * 128 + x * 4;
                assert_eq!(
                    normal[corner..corner + 4] != active[corner..corner + 4],
                    target == action
                );
            }
            assert_eq!(normal[row * 180..], active[row * 180..]);
        }
        Ok(())
    }
}
