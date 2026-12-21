//! 两条 Wayland 连接和真实软件 GLES 读回。顶层首次建窗借用已有协议夹具，
//! 随后重新导入带红色标记的编辑器图像，与候选框的绿色像素独立对照。
//! 仅覆盖受控动画帧，不代表外部输入法引擎或物理显示器已经验收。
use super::*;
use crate::direct::Offscreen;
use smithay::reexports::rustix::fs::{MemfdFlags, memfd_create};

/// 编辑器插入点位于红块左下角。候选窗不缩放，预期在该点正下方出现。
fn attach(client: &TestClient, surface: &wl_surface::WlSurface, editor: bool) {
    let (w, h, bytes) = if editor {
        let mut bytes = vec![0; 640 * 480 * 4];
        for y in 160..200 {
            // 保证最窄的受测布局也有一条标记伸出候选框右边，可独立验证下边缘。
            for x in 216..420 {
                bytes[(y * 640 + x) * 4 + 2] = 255;
            }
        }
        (640, 480, bytes)
    } else {
        (28, 18, [0, 255, 0, 255].repeat(28 * 18))
    };
    let fd = memfd_create(c"sky-ime-motion", MemfdFlags::CLOEXEC).unwrap();
    let mut file = std::fs::File::from(fd);
    file.write_all(&bytes).unwrap();
    let qh = client.queue.handle();
    let pool =
        client
            .events
            .shm
            .as_ref()
            .unwrap()
            .create_pool(file.as_fd(), bytes.len() as i32, &qh, ());
    let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
    pool.destroy();
    surface.attach(Some(&buffer), 0, 0);
    surface.damage_buffer(0, 0, w, h);
    surface.commit();
}

fn show(x: &mut Exchange, app: &mut Editor) -> (ZwpInputPopupSurfaceV2, wl_surface::WlSurface) {
    let pair = start_popup(x, app);
    attach(&x.panel, &pair.1, false);
    x.pump(app);
    pair
}

fn start_popup(
    x: &mut Exchange,
    app: &mut Editor,
) -> (ZwpInputPopupSurfaceV2, wl_surface::WlSurface) {
    x.activate(app);
    app.input.set_cursor_rectangle(216, 180, 0, 20);
    app.input.commit();
    attach(&app.app, &app.surface, true);
    let qh = x.panel.queue.handle();
    let surface = x
        .panel
        .events
        .compositor
        .as_ref()
        .unwrap()
        .create_surface(&qh, ());
    let popup = x.method.get_input_popup_surface(&surface, &qh, ());
    (popup, surface)
}

/// 直接从像素验证锚点，避免复制生产路径的插值、卡片缩放与取整公式。
fn check_frame(
    x: &mut Exchange,
    output: &mut Offscreen,
    visible: bool,
) -> Option<Point<i32, Logical>> {
    check_marker(x, output, visible, false)
}

/// 40 ms 的淡入帧只有约 1.85% 的红色贡献。相邻像素相减，去掉下面旧卡的颜色。
fn check_marker(
    x: &mut Exchange,
    output: &mut Offscreen,
    visible: bool,
    early_fade: bool,
) -> Option<Point<i32, Logical>> {
    let size = (
        x.state.output_size.width as i32,
        x.state.output_size.height as i32,
    )
        .into();
    let frame = output.draw(|r, t| x.state.paint_scene(r, t, size)).unwrap();
    let mapped = x.state.candidate_surface();
    if !visible {
        assert!(mapped.is_none(), "不可见的编辑器仍有可点击候选框");
        assert!(
            !frame.pixels.chunks_exact(4).any(|p| p[..3] == [0, 255, 0]),
            "画面残留候选框"
        );
        return None;
    }
    let (_, origin) = mapped.expect("可见编辑器丢失候选框");
    let pixel = |dx: i32, dy: i32| {
        let y = origin.y + dy;
        let row = if frame.flip_y { size.h - 1 - y } else { y };
        let i = row as usize * frame.stride + (origin.x + dx) as usize * 4;
        [frame.pixels[i], frame.pixels[i + 1], frame.pixels[i + 2]]
    };
    let red = |[b, g, r]: [u8; 3]| r > b.max(g).saturating_add(25);
    assert_eq!(pixel(4, 4), [0, 255, 0], "候选框没有画在命中区域");
    if early_fade {
        // 默认 240 ms 的三次缓入在 40 ms 时贡献 255 / 54 ≈ 4.72 级红色。
        // 左边与右下须同色，标记内部只能改变红通道，且边界须落在原点附近。
        let outside = pixel(-4, -4);
        assert_eq!(outside, pixel(34, 4));
        assert_eq!(outside, pixel(-2, -4));
        let inside = pixel(5, -4);
        assert_eq!(inside, pixel(2, -4));
        assert_eq!(inside, pixel(34, -2));
        assert_eq!(outside, pixel(34, 2));
        assert_eq!(inside[..2], outside[..2]);
        assert!(
            (4..=5).contains(&inside[2].saturating_sub(outside[2])),
            "淡入帧标记错位或亮度错误: {origin:?} {inside:?} {outside:?}"
        );
        return Some(origin);
    }
    assert!(
        red(pixel(5, -4))
            && !red(pixel(-4, -4))
            && red(pixel(34, -2))
            && !red(pixel(34, 2))
            && !red(pixel(34, 4)),
        "候选框偏离编辑器标记左下角: {origin:?} {:?}",
        pixel(5, -4)
    );
    Some(origin)
}

#[test]
fn candidate_follows_layout_and_retargets_stationary_pointer()
-> Result<(), Box<dyn std::error::Error>> {
    Offscreen::test_with_software_egl(|| {
        let mut x = Exchange::new();
        x.state.config.animation.enabled = true;
        alt(&mut x.state, XKB_KEY_F);
        let mut app = x.editor();
        let qh = x.panel.queue.handle();
        let _mouse = x.panel.events.seat.as_ref().unwrap().get_pointer(&qh, ());
        let (popup, surface) = show(&mut x, &mut app);
        let size = (1000, 700).into();
        let mut output = Offscreen::new(size)?;
        x.state.resize_host(size);
        // 从旧尺寸起步。只推进时钟，期间不发送光标或鼠标移动请求。
        let first = check_frame(&mut x, &mut output, true).unwrap();
        let (candidate, _) = x.state.candidate_surface().unwrap();
        let pointer = x.state.seat.get_pointer().unwrap();
        let point = (first.x as f64 + 6., first.y as f64 + 6.).into();
        x.state.move_pointer(point, 10);
        x.pump(&mut app);
        assert_eq!(pointer.current_focus(), Some(candidate.clone()));
        assert!(x.panel.events.pointer_enter.is_some());
        x.state.anim.tick(0.1);
        let middle = check_frame(&mut x, &mut output, true).unwrap();
        x.pump(&mut app);
        assert_ne!(pointer.current_focus(), Some(candidate));
        assert_eq!(
            pointer.current_focus(),
            x.state.surface_under(point).map(|(s, _)| s)
        );
        assert!(x.panel.events.pointer_enter.is_none());
        x.state.anim.tick(0.1);
        let mut last = check_frame(&mut x, &mut output, true).unwrap();
        assert!(first.x < middle.x && middle.x < last.x);
        for key in [XKB_KEY_S, XKB_KEY_G, XKB_KEY_F] {
            alt(&mut x.state, key);
            assert_eq!(check_frame(&mut x, &mut output, true), Some(last));
            x.state.anim.tick(0.1);
            let mid = check_frame(&mut x, &mut output, true).unwrap();
            x.state.anim.tick(0.1);
            let end = check_frame(&mut x, &mut output, true).unwrap();
            assert_ne!(mid, last);
            assert_ne!(mid, end);
            last = end;
        }
        popup.destroy();
        surface.destroy();
        x.pump(&mut app);
        Ok(())
    })
}

fn check_flip(style: CardFlipStyle) -> Result<(), Box<dyn std::error::Error>> {
    Offscreen::test_with_software_egl(|| {
        let mut x = Exchange::new();
        x.state.config.animation.enabled = true;
        x.state.flip_style = style;
        alt(&mut x.state, XKB_KEY_G);
        let mut app = x.editor();
        let id = x.state.core.compositor.focus.window.unwrap();
        let mut other = x.editor();
        assert!(x.state.core.move_focused_window_to_slot(0));
        x.state.sync_layout_and_configure();
        x.state.anim.tick(0.1);
        x.state.anim.tick(0.1);
        assert_ne!(x.state.core.compositor.focus.window, Some(id));
        alt(&mut x.state, XKB_KEY_J);
        x.pump(&mut app);
        assert_eq!(x.state.core.compositor.focus.window, Some(id));
        let (popup, surface) = show(&mut x, &mut app);
        let mut output = Offscreen::new((800, 600).into())?;
        // CrossFade 的新卡首帧完全透明，DepthStack 的新卡已位移且缩小。
        let first = check_frame(&mut x, &mut output, style != CardFlipStyle::CrossFade);
        x.state.anim.tick(0.04);
        let mid = if style == CardFlipStyle::CrossFade {
            let early = check_marker(&mut x, &mut output, true, true);
            // 在同一次动画中额外检查半透明帧，沿用不透明卡片的绝对色差断言。
            x.state.anim.tick(0.08);
            check_frame(&mut x, &mut output, true);
            x.state.anim.tick(0.02);
            early
        } else {
            let mid = check_frame(&mut x, &mut output, true);
            x.state.anim.tick(0.1);
            mid
        };
        x.state.anim.tick(0.1);
        x.state.anim.tick(0.1);
        let end = check_frame(&mut x, &mut output, true);
        assert!(!x.state.anim.is_animating());
        if style == CardFlipStyle::DepthStack {
            assert_ne!(first, mid);
            assert_ne!(mid, end);
        }
        // 不重提候选缓冲区，即使再次翻回且引擎重新激活，也不能复活失焦前的内容。
        alt(&mut x.state, XKB_KEY_J);
        x.pump(&mut other);
        check_frame(&mut x, &mut output, false);
        alt(&mut x.state, XKB_KEY_J);
        x.pump(&mut app);
        x.activate(&mut app);
        x.state.anim.tick(0.1);
        check_frame(&mut x, &mut output, false);
        popup.destroy();
        surface.destroy();
        x.pump(&mut app);
        Ok(())
    })
}

#[test]
fn candidate_follows_incoming_card() -> Result<(), Box<dyn std::error::Error>> {
    check_flip(CardFlipStyle::DepthStack)
}

#[test]
fn transparent_or_blurred_editor_cannot_expose_candidate() -> Result<(), Box<dyn std::error::Error>>
{
    check_flip(CardFlipStyle::CrossFade)
}

/// 引擎可能等待首个矩形才提交缓冲。透明过渡结束后不应要求引擎发起第二次请求。
#[test]
fn unmapped_candidate_gets_rectangle_as_editor_fades_in() -> Result<(), Box<dyn std::error::Error>>
{
    Offscreen::test_with_software_egl(|| {
        let mut x = Exchange::new();
        x.state.config.animation.enabled = true;
        x.state.flip_style = CardFlipStyle::CrossFade;
        alt(&mut x.state, XKB_KEY_G);
        let mut app = x.editor();
        let _other = x.editor();
        assert!(x.state.core.move_focused_window_to_slot(0));
        x.state.sync_layout_and_configure();
        x.state.anim.tick(0.1);
        x.state.anim.tick(0.1);
        alt(&mut x.state, XKB_KEY_J);
        x.pump(&mut app);
        let (popup, surface) = start_popup(&mut x, &mut app);
        x.pump(&mut app);
        let mut output = Offscreen::new((800, 600).into())?;
        check_frame(&mut x, &mut output, false);
        x.pump(&mut app);
        assert!(x.panel_events().rectangles.is_empty());
        x.state.anim.tick(0.1);
        check_frame(&mut x, &mut output, false);
        x.pump(&mut app);
        assert_eq!(
            x.panel_events().rectangles.len(),
            1,
            "等待首个矩形的输入法无法继续"
        );
        attach(&x.panel, &surface, false);
        x.pump(&mut app);
        check_frame(&mut x, &mut output, true);
        popup.destroy();
        surface.destroy();
        x.pump(&mut app);
        Ok(())
    })
}

/// 缩窗后过渡起点仍在旧输出右半边。候选框不能单独被夹到新输出边缘。
#[test]
fn candidate_waits_for_offscreen_editor_to_return() -> Result<(), Box<dyn std::error::Error>> {
    Offscreen::test_with_software_egl(|| {
        let mut x = Exchange::new();
        x.state.config.animation.enabled = true;
        alt(&mut x.state, XKB_KEY_G);
        let _left = x.editor();
        let mut app = x.editor();
        x.state.anim.tick(0.1);
        x.state.anim.tick(0.1);
        let (popup, surface) = show(&mut x, &mut app);
        // 先只检查协议命中位置。保持纹理在随后唯一的离屏 EGL 上下文中导入。
        let (_, start) = x.state.candidate_surface().expect("原输出缺少候选框");
        assert!(start.x > 320);
        let keyboard = x.state.seat.get_keyboard().unwrap();
        let editor = keyboard.current_focus().expect("缩窗前编辑器未获焦");
        x.state.resize_host((320, 240).into());
        let mut small = Offscreen::new((320, 240).into())?;
        check_frame(&mut x, &mut small, false);
        x.state.anim.tick(0.1);
        x.state.anim.tick(0.1);
        check_frame(&mut x, &mut small, true);
        assert_eq!(keyboard.current_focus(), Some(editor));
        popup.destroy();
        surface.destroy();
        x.pump(&mut app);
        Ok(())
    })
}
