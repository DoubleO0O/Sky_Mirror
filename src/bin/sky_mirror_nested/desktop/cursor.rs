//! 独立会话自绘的 24×28 命名光标。热点与路径共用输出像素坐标，不依赖主题或字体。

use super::{CURSOR_H, CURSOR_W, CursorIcon, Result};
use cairo::Context;
use std::f64::consts::{FRAC_PI_2, FRAC_PI_4, TAU};

/// 箭头始终对准尖端，手指对准指尖，放大镜对准镜心。调整大小时固定中心。
pub(super) fn hotspot(icon: CursorIcon) -> (f64, f64) {
    use CursorIcon::*;
    match icon {
        Pointer => (9., 3.),
        ZoomIn | ZoomOut => (9., 11.),
        Wait | Cell | Crosshair | Text | VerticalText | Move | NotAllowed | Grab | Grabbing
        | EResize | NResize | NeResize | NwResize | SResize | SeResize | SwResize | WResize
        | EwResize | NsResize | NeswResize | NwseResize | ColResize | RowResize | AllScroll
        | AllResize => (12., 14.),
        _ => (2., 2.),
    }
}

/// 输出与面板相同的预乘 BGRA8。纹理缓存及其 GLES 生命周期由调用方负责。
pub(super) fn pixels(icon: CursorIcon) -> Result<Vec<u8>> {
    let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, CURSOR_W, CURSOR_H)?;
    {
        let c = Context::new(&surface)?;
        c.set_line_join(cairo::LineJoin::Round);
        draw(&c, icon)?;
    }
    let mut bytes = surface.take_data()?.to_vec();
    if cfg!(target_endian = "big") {
        for px in bytes.as_chunks_mut::<4>().0 {
            px.reverse();
        }
    }
    Ok(bytes)
}

fn draw(c: &Context, icon: CursorIcon) -> Result<()> {
    use CursorIcon::*;
    // 每张图拥有自己的 Context，各分支可以独立旋转和缩放。
    match icon {
        ContextMenu | Help | Progress | Alias | Copy | NoDrop | DndAsk => badge(c, icon),
        Pointer | Grab | Grabbing => hand(c, icon),
        Wait => hourglass(c),
        Cell | Crosshair | Move | AllResize | AllScroll => compass(c, icon),
        Text | VerticalText => beam(c, icon == VerticalText),
        NotAllowed => forbidden(c, 12., 14., 8.),
        ZoomIn | ZoomOut => lens(c, icon == ZoomIn),
        ColResize | RowResize => divider(c, icon == RowResize),
        EResize => resize(c, 0, false),
        SeResize => resize(c, 1, false),
        SResize => resize(c, 2, false),
        SwResize => resize(c, 3, false),
        WResize => resize(c, 4, false),
        NwResize => resize(c, -3, false),
        NResize => resize(c, -2, false),
        NeResize => resize(c, -1, false),
        EwResize => resize(c, 0, true),
        NwseResize => resize(c, 1, true),
        NsResize => resize(c, 2, true),
        NeswResize => resize(c, -1, true),
        _ => arrow(c),
    }
}

fn dark(c: &Context) {
    c.set_source_rgb(0.04, 0.07, 0.12);
}

fn light(c: &Context) {
    c.set_source_rgb(0.96, 0.99, 1.);
}

// 深色轮廓先描再填，浅底和暗底上都保留一条反差边。
fn solid(c: &Context) -> Result<()> {
    c.close_path();
    c.set_line_width(2.2);
    dark(c);
    c.stroke_preserve()?;
    light(c);
    c.fill()?;
    Ok(())
}

fn line(c: &Context, width: f64) -> Result<()> {
    c.set_line_cap(cairo::LineCap::Round);
    c.set_line_width(width + 2.);
    dark(c);
    c.stroke_preserve()?;
    c.set_line_width(width);
    light(c);
    c.stroke()?;
    Ok(())
}

fn detail(c: &Context, width: f64) -> Result<()> {
    c.set_line_cap(cairo::LineCap::Round);
    c.set_line_width(width);
    dark(c);
    c.stroke()?;
    Ok(())
}

fn path(c: &Context, points: &[(f64, f64)]) {
    if let Some((&(x, y), tail)) = points.split_first() {
        c.move_to(x, y);
        for &(x, y) in tail {
            c.line_to(x, y);
        }
    }
}

fn arrow(c: &Context) -> Result<()> {
    path(
        c,
        &[
            (2., 2.),
            (2., 22.),
            (7.4, 16.8),
            (12., 26.),
            (16.1, 24.),
            (11.5, 15.),
            (19.3, 15.),
        ],
    );
    solid(c)
}

fn beam(c: &Context, vertical_text: bool) -> Result<()> {
    // 竖排文字的光标横置，略收短两端以适应较窄的纹理。
    let (top, bottom) = if vertical_text {
        c.translate(12., 14.);
        c.rotate(FRAC_PI_2);
        c.translate(-12., -14.);
        (5.5, 22.5)
    } else {
        (4., 24.)
    };
    path(c, &[(12., top), (12., bottom)]);
    for y in [top, bottom] {
        path(c, &[(7., y), (17., y)]);
    }
    line(c, 2.)
}

fn lens(c: &Context, plus: bool) -> Result<()> {
    path(c, &[(13., 15.), (20., 22.)]);
    line(c, 3.)?;
    c.arc(9., 11., 6.7, 0., TAU);
    solid(c)?;
    path(c, &[(5.5, 11.), (12.5, 11.)]);
    if plus {
        path(c, &[(9., 7.5), (9., 14.5)]);
    }
    detail(c, 1.8)
}

fn forbidden(c: &Context, x: f64, y: f64, radius: f64) -> Result<()> {
    c.arc(x, y, radius, 0., TAU);
    c.close_path();
    let d = radius * std::f64::consts::FRAC_1_SQRT_2;
    path(c, &[(x - d, y - d), (x + d, y + d)]);
    line(c, 2.)
}

fn hourglass(c: &Context) -> Result<()> {
    path(
        c,
        &[
            (5., 4.),
            (19., 4.),
            (19., 8.),
            (13., 14.),
            (19., 20.),
            (19., 24.),
            (5., 24.),
            (5., 20.),
            (11., 14.),
            (5., 8.),
        ],
    );
    solid(c)?;
    for y in [3.5, 24.5] {
        path(c, &[(4., y), (20., y)]);
    }
    line(c, 1.6)?;
    path(c, &[(8., 7.5), (16., 7.5), (12., 11.5)]);
    path(c, &[(7., 21.5), (12., 17.5), (17., 21.5)]);
    dark(c);
    c.fill()?;
    Ok(())
}

// 操作提示使用短箭头，在原有点击点右下方留出角标空间。
fn badge(c: &Context, icon: CursorIcon) -> Result<()> {
    use CursorIcon::*;
    c.save()?;
    c.translate(2., 2.);
    c.scale(0.78, 0.78);
    c.translate(-2., -2.);
    arrow(c)?;
    c.restore()?;
    c.translate(16., 20.);
    match icon {
        ContextMenu => {
            c.rectangle(-6.5, -5.5, 12., 11.);
            solid(c)?;
            for y in [-3., 0., 3.] {
                path(c, &[(-4., y), (3., y)]);
            }
            detail(c, 1.3)
        }
        Help => {
            c.move_to(-3., -13.5);
            c.curve_to(-2., -18.5, 5., -18., 4.5, -13.5);
            c.curve_to(4.2, -10., 1., -10.5, 1., -7.5);
            line(c, 2.)?;
            c.arc(1., -3.5, 1.3, 0., TAU);
            solid(c)
        }
        DndAsk => {
            path(
                c,
                &[
                    (-6.5, -6.),
                    (5.5, -6.),
                    (5.5, 3.),
                    (-1., 3.),
                    (-5., 5.8),
                    (-5., 3.),
                    (-6.5, 3.),
                ],
            );
            solid(c)?;
            c.move_to(-2.6, -3.);
            c.curve_to(-2.6, -6., 3., -5., 1., -2.8);
            c.line_to(-0.5, -1.5);
            detail(c, 1.4)?;
            c.arc(-0.5, 0.7, 0.85, 0., TAU);
            c.fill()?;
            Ok(())
        }
        Progress => {
            c.arc(0., 0., 5.7, 0., TAU);
            solid(c)?;
            path(c, &[(0., -3.4), (0., 0.), (2.7, 1.4)]);
            detail(c, 1.5)
        }
        Copy => {
            c.rectangle(-7., -6.5, 9., 9.);
            solid(c)?;
            c.rectangle(-3.5, -3.5, 9., 9.);
            solid(c)?;
            path(c, &[(-1.4, 1.), (3.4, 1.)]);
            path(c, &[(1., -1.4), (1., 3.4)]);
            detail(c, 1.6)
        }
        Alias => {
            c.move_to(-6.5, 5.);
            c.curve_to(-6.5, -2., -4., -4., 0., -4.);
            c.line_to(0., -6.5);
            c.line_to(5.8, -2.);
            c.line_to(0., 2.5);
            c.line_to(0., 0.);
            c.curve_to(-3., 0., -5., 2., -6.5, 5.);
            solid(c)
        }
        _ => forbidden(c, 0., 0., 4.7),
    }
}

fn hand(c: &Context, icon: CursorIcon) -> Result<()> {
    use CursorIcon::*;
    // 食指、张掌和握拳共用掌根，分开的指缝在小尺寸下仍需保留。
    if icon == Pointer {
        path(c, &[(7., 15.), (7., 4.5)]);
        c.curve_to(7., 2., 11., 2., 11., 4.5);
        c.line_to(11., 11.);
        c.curve_to(11., 8.4, 14.5, 8.4, 14.5, 11.);
        c.line_to(14.5, 12.);
        c.curve_to(14.5, 9.5, 18., 9.5, 18., 12.);
        c.line_to(18., 13.);
        c.curve_to(18., 10.8, 21.2, 10.8, 21.2, 13.5);
        c.line_to(21.2, 17.);
    } else if icon == Grab {
        path(c, &[(7., 15.), (4.5, 7.7)]);
        c.curve_to(3.8, 5.2, 7., 4.2, 8., 6.7);
        c.line_to(10., 12.);
        c.line_to(9.4, 5.);
        c.curve_to(9.1, 2., 12.9, 1.9, 13., 5.);
        c.line_to(13.6, 11.);
        c.line_to(14.3, 6.);
        c.curve_to(14.7, 3., 18.2, 3.7, 17.9, 6.5);
        c.line_to(17.2, 13.);
        c.line_to(18.8, 9.1);
        c.curve_to(19.7, 7., 22.4, 8.2, 21.7, 10.3);
        c.line_to(20.6, 17.);
    } else {
        path(c, &[(4., 13.), (4., 10.)]);
        c.curve_to(4., 7., 8.4, 7., 8.4, 10.);
        c.curve_to(8.4, 5.6, 13., 5.8, 13., 9.);
        c.curve_to(13., 6.3, 17.3, 6.8, 17.3, 10.);
        c.curve_to(17.3, 7.5, 21., 8.9, 21., 11.);
        c.line_to(21., 17.);
    }
    c.curve_to(21., 21., 18.5, 22., 18.5, 25.);
    c.line_to(9., 25.);
    c.curve_to(8., 22., 5., 20., 2.8, 16.);
    if icon == Grabbing {
        c.curve_to(2., 14.8, 2.9, 13., 4., 13.);
    } else {
        c.curve_to(1.3, 13., 4., 11.6, 5.4, 13.4);
    }
    solid(c)?;
    if icon == Grabbing {
        path(c, &[(4., 13.), (10., 13.)]);
        c.curve_to(13., 13., 12., 17., 8.5, 17.);
        for x in [8.4, 13., 17.3] {
            path(c, &[(x, 9.7), (x, 13.)]);
        }
        detail(c, 1.3)?;
    } else if icon == Pointer {
        for (x, y) in [(11., 11.), (14.5, 12.), (18., 13.)] {
            path(c, &[(x, y), (x, 15.5)]);
        }
        detail(c, 1.2)?;
    }
    Ok(())
}

// 屏幕坐标向下为正。以东为零、顺时针每 45° 一档，斜向可用较长的对角线。
fn resize(c: &Context, octant: i8, both: bool) -> Result<()> {
    c.translate(12., 14.);
    c.rotate(f64::from(octant) * FRAC_PI_4);
    let tip = if octant % 2 == 0 { 9.5 } else { 11.8 };
    let shoulder = tip - if both { 5. } else { 6.5 };
    let half = if both { 4.2 } else { 5. };
    let back = if both { -shoulder } else { 2. - tip };
    path(
        c,
        &[
            (back, -1.4),
            (shoulder, -1.4),
            (shoulder, -half),
            (tip, 0.),
            (shoulder, half),
            (shoulder, 1.4),
            (back, 1.4),
        ],
    );
    if both {
        c.line_to(back, half);
        c.line_to(-tip, 0.);
        c.line_to(back, -half);
    }
    solid(c)
}

fn divider(c: &Context, row: bool) -> Result<()> {
    c.translate(12., 14.);
    if row {
        c.rotate(FRAC_PI_2);
    }
    for s in [-1., 1.] {
        path(c, &[(s * 4.8, -3.7), (s * 9.5, 0.), (s * 4.8, 3.7)]);
        solid(c)?;
    }
    for x in [-1.6, 1.6] {
        path(c, &[(x, -8.), (x, 8.)]);
    }
    line(c, 1.3)
}

fn compass(c: &Context, icon: CursorIcon) -> Result<()> {
    use CursorIcon::*;
    c.translate(12., 14.);
    if icon == AllResize {
        c.rotate(FRAC_PI_4);
    }
    // 粗十字选单元格，细十字精确定位。滚动有独立中心，移动和全向缩放连成一体。
    let stem = if icon == Cell { 2.5 } else { 1.25 };
    let reach = if icon == AllResize { 11.5 } else { 9.4 };
    if matches!(icon, Cell | Move | AllResize) {
        c.move_to(stem, -stem);
    }
    for _ in 0..4 {
        match icon {
            AllScroll => {
                path(c, &[(5., -2.9), (reach, 0.), (5., 2.9)]);
                solid(c)?;
            }
            Crosshair => path(c, &[(4., 0.), (reach, 0.)]),
            Cell => {
                c.line_to(reach, -stem);
                c.line_to(reach, stem);
                c.line_to(stem, stem);
            }
            _ => {
                let neck = reach - 3.9;
                c.line_to(neck, -stem);
                c.line_to(neck, -3.4);
                c.line_to(reach, 0.);
                c.line_to(neck, 3.4);
                c.line_to(neck, stem);
                c.line_to(stem, stem);
            }
        }
        c.rotate(FRAC_PI_2);
    }
    if icon == Crosshair {
        line(c, 1.3)?;
        c.arc(0., 0., 0.9, 0., TAU);
    } else if icon == AllScroll {
        c.arc(0., 0., 1.8, 0., TAU);
    }
    solid(c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use CursorIcon::*;

    // 按 wp_cursor_shape_device_v1 的 1..=36 编号，最后两个来自协议 v2。
    const ICONS: [CursorIcon; 36] = [
        Default,
        ContextMenu,
        Help,
        Pointer,
        Progress,
        Wait,
        Cell,
        Crosshair,
        Text,
        VerticalText,
        Alias,
        Copy,
        Move,
        NoDrop,
        NotAllowed,
        Grab,
        Grabbing,
        EResize,
        NResize,
        NeResize,
        NwResize,
        SResize,
        SeResize,
        SwResize,
        WResize,
        EwResize,
        NsResize,
        NeswResize,
        NwseResize,
        ColResize,
        RowResize,
        AllScroll,
        ZoomIn,
        ZoomOut,
        DndAsk,
        AllResize,
    ];

    fn sample(data: &[u8], x: usize, y: usize) -> &[u8] {
        let i = (y * CURSOR_W as usize + x) * 4;
        &data[i..i + 4]
    }

    #[test]
    fn named_cursors_have_distinct_premultiplied_pixels() -> Result<()> {
        use std::collections::HashSet;
        let mut images = HashSet::new();
        for icon in ICONS {
            let data = pixels(icon)?;
            let (x, y) = hotspot(icon);
            assert_eq!(data.len(), 24 * 28 * 4);
            assert!(
                sample(&data, x as usize, y as usize)[3] > 128,
                "{icon:?} 热点缺失"
            );
            for (i, p) in data.chunks_exact(4).enumerate() {
                assert!(p[..3].iter().all(|&v| v <= p[3]), "{icon:?} 未预乘");
                let side = matches!(i % 24, 0 | 23);
                let end = matches!(i / 24, 0 | 27);
                if side && end {
                    assert_eq!(p[3], 0, "{icon:?} 角点不透明");
                } else if side || end {
                    // 默认箭头保留原来的 2.2 像素抗锯齿描边，边缘只能有微量覆盖。
                    assert!(p[3] < 64, "{icon:?} 光标被裁切，像素 {i}");
                }
            }
            assert!(images.insert(data), "{icon:?} 和前面的图形重复");
        }
        Ok(())
    }

    #[test]
    fn directional_heads_point_to_the_requested_edges() -> Result<()> {
        // 独立按像素质心检查八个箭头，不能用生成路径的旋转角度充当断言依据。
        for (icon, dx, dy) in [
            (EResize, 1, 0),
            (WResize, -1, 0),
            (NResize, 0, -1),
            (SResize, 0, 1),
            (NeResize, 1, -1),
            (NwResize, -1, -1),
            (SeResize, 1, 1),
            (SwResize, -1, 1),
        ] {
            let (mut x, mut y) = (0_i32, 0_i32);
            for (i, p) in pixels(icon)?.chunks_exact(4).enumerate() {
                x += (2 * (i as i32 % 24) + 1 - 24) * i32::from(p[3]);
                y += (2 * (i as i32 / 24) + 1 - 28) * i32::from(p[3]);
            }
            assert!(x * dx + y * dy > 2 * (x * dy - y * dx).abs(), "{icon:?}");
        }
        for (icon, a, b) in [
            (EwResize, (3, 14), (20, 14)),
            (NsResize, (12, 5), (12, 22)),
            (NeswResize, (4, 21), (19, 6)),
            (NwseResize, (4, 6), (19, 21)),
        ] {
            let data = pixels(icon)?;
            for (x, y) in [a, b] {
                assert!(sample(&data, x, y)[3] > 200, "{icon:?} 缺少端点");
            }
        }
        Ok(())
    }

    #[test]
    fn pointer_tips_text_beams_and_zoom_signs_align() -> Result<()> {
        for icon in [
            Default,
            ContextMenu,
            Help,
            Progress,
            Alias,
            Copy,
            NoDrop,
            DndAsk,
        ] {
            assert_eq!(hotspot(icon), (2., 2.));
        }
        assert_eq!(sample(&pixels(Default)?, 2, 2)[3], 255);
        assert_eq!(hotspot(Pointer), (9., 3.));
        assert_eq!(sample(&pixels(Pointer)?, 9, 3)[3], 255);
        assert_eq!(hotspot(Text), (12., 14.));
        assert!(sample(&pixels(Text)?, 12, 8)[0] > 200);
        assert_eq!(sample(&pixels(VerticalText)?, 12, 8)[3], 0);
        assert!(sample(&pixels(VerticalText)?, 6, 14)[0] > 200);
        assert!(sample(&pixels(ColResize)?, 10, 11)[0] > 180);
        assert!(sample(&pixels(RowResize)?, 10, 11)[0] < 140);
        assert!(sample(&pixels(ZoomIn)?, 9, 8)[0] < 100);
        assert!(sample(&pixels(ZoomOut)?, 9, 8)[0] > 200);
        Ok(())
    }
}
