//! 对比同一组顶层窗口在嵌套与独立会话下的工作区、按键目标和状态栏。
use super::*;
use crate::direct::Offscreen;

/// 真正绘制一张未抓取的弹窗，覆盖面板按钮。帮助期间不可命中或提前交付回调。
#[test]
fn direct_help_hides_ungrabbed_popups_until_the_panel_closes()
-> Result<(), Box<dyn std::error::Error>> {
    Offscreen::test_with_software_egl(|| {
        let (mut display, mut state) = server();
        state.desktop = Some(desktop::Desktop::default());
        let size = (800, 600).into();
        let mut output = Offscreen::new(size)?;
        let mut client = TestClient::connect(&mut display, &mut state);
        let qh = client.queue.handle();
        let (root, parent) = client.xdg_surface();
        let _top = parent.get_toplevel(&qh, ());
        root.commit();
        client.pump(&mut display, &mut state);
        client.attach_shm(&root, 784, 540);
        client.pump(&mut display, &mut state);
        output.draw(|r, t| state.paint_scene(r, t, size))?;
        let pos = client
            .events
            .shell
            .as_ref()
            .unwrap()
            .create_positioner(&qh, ());
        pos.set_size(80, 50);
        pos.set_anchor_rect(210, 200, 20, 20);
        pos.set_anchor(xdg_positioner::Anchor::BottomRight);
        pos.set_gravity(xdg_positioner::Gravity::BottomRight);
        let (menu, shell) = client.xdg_surface();
        let _popup = shell.get_popup(Some(&parent), &pos, &qh, ());
        menu.commit();
        client.pump(&mut display, &mut state);
        menu.frame(&qh, 77);
        client.attach_shm(&menu, 80, 50);
        client.pump(&mut display, &mut state);
        let point = (245., 287.).into();
        assert!(state.popup_owner().is_none() && state.popup_under(point).is_some());
        alt(&mut state, XKB_KEY_SLASH);
        assert!(state.help_visible);
        assert!(
            state.popup_under(point).is_none(),
            "帮助面板与未抓取弹窗重叠"
        );
        let mut batch = FrameBatch::default();
        for shown in [false, true] {
            if shown {
                alt(&mut state, XKB_KEY_SLASH);
            }
            output.draw(|r, t| state.paint_scene(r, t, size))?;
            state.collect_frame_callbacks(&mut batch);
            batch.presented(state.start_time.elapsed());
            client.pump(&mut display, &mut state);
            assert_eq!(state.popup_under(point).is_some(), shown);
            assert_eq!(client.events.frames.contains(&77), shown);
        }
        Ok(())
    })
}

#[test]
fn direct_help_rejects_a_delayed_popup_grab_using_an_earlier_press() {
    // 客户端先创建角色，用户打开帮助后才提交原始按键对应的 grab。
    let (mut display, mut state) = server();
    state.desktop = Some(desktop::Desktop::default());
    let mut client = TestClient::connect(&mut display, &mut state);
    let qh = client.queue.handle();
    let (root, parent) = client.xdg_surface();
    let _top = parent.get_toplevel(&qh, ());
    root.commit();
    client.pump(&mut display, &mut state);
    client.attach_buffer(&root);
    client.pump_accepted_image(&mut display, &mut state);
    let keyboard = state.seat.get_keyboard().unwrap();
    let serial = SERIAL_COUNTER.next_serial();
    state.remember_press(serial, keyboard.current_focus());
    let pos = client
        .events
        .shell
        .as_ref()
        .unwrap()
        .create_positioner(&qh, ());
    pos.set_size(70, 40);
    pos.set_anchor_rect(2, 3, 12, 12);
    let (_menu, shell) = client.xdg_surface();
    let popup = shell.get_popup(Some(&parent), &pos, &qh, ());
    client.pump(&mut display, &mut state);
    alt(&mut state, XKB_KEY_SLASH);
    popup.grab(client.events.seat.as_ref().unwrap(), serial.into());
    client.pump(&mut display, &mut state);
    assert_eq!(client.events.popup_done, 1);
    assert!(state.help_visible && state.popup_owner().is_none());
    assert!(!keyboard.is_grabbed());
    assert!(!state.seat.get_pointer().unwrap().is_grabbed());
}

#[test]
fn dragging_between_two_buttons_for_the_same_action_cannot_launch_a_client() {
    let (mut display, mut state) = server();
    state.desktop = Some(desktop::Desktop::default());
    let mut client = TestClient::connect(&mut display, &mut state);
    client.open_window(&mut display, &mut state);
    alt(&mut state, XKB_KEY_SLASH);
    // 从顶栏终端按钮拖到面板的终端按钮。先检查身份，避免 Red 真正启动应用。
    state.move_pointer((640., 22.).into(), 1);
    let bar = state.desktop_target().unwrap();
    assert!(state.launcher_button(0x110, ButtonState::Pressed));
    state.move_pointer((245., 287.).into(), 2);
    let panel = state.desktop_target().unwrap();
    assert_ne!(bar, panel, "不能只按启动动作匹配按下和释放");
    assert!(state.launcher_button(0x110, ButtonState::Released));
    assert!(state.help_visible);
}

#[test]
fn direct_help_keeps_covered_buttons_keys_and_divider_from_the_client() {
    let (mut display, mut state) = server();
    state.desktop = Some(desktop::Desktop::default());
    let mut client = TestClient::connect(&mut display, &mut state);
    client.open_window(&mut display, &mut state);
    state.move_pointer((245., 287.).into(), 1);
    let pointer = state.seat.get_pointer().unwrap();
    let previous = pointer.current_focus().unwrap();
    alt(&mut state, XKB_KEY_SLASH);
    assert!(state.help_visible);
    assert!(
        pointer.current_focus().is_none(),
        "帮助面板仍然把指针留在其下的客户端"
    );
    assert!(state.launcher_button(0x110, ButtonState::Pressed));
    state.move_pointer((90., 80.).into(), 2);
    assert!(state.launcher_button(0x110, ButtonState::Released));
    assert!(state.help_visible, "移出按钮应取消启动");
    // 关闭面板的普通按键成对消费，先按下的右键也不能把释放送给窗口。
    assert!(state.launcher_button(0x111, ButtonState::Pressed));
    assert!(state.handle_compositor_shortcut(38, KeyState::Pressed));
    assert!(state.handle_compositor_shortcut(38, KeyState::Released));
    assert!(!state.help_visible);
    assert!(state.launcher_button(0x111, ButtonState::Released));
    assert_eq!(pointer.current_focus(), Some(previous));
    assert!(!state.handle_compositor_shortcut(38, KeyState::Pressed));
    assert!(!state.handle_compositor_shortcut(38, KeyState::Released));

    // 保留快捷键，用遮罩空白处的点击收起面板，不拖动分隔线。
    alt(&mut state, XKB_KEY_SLASH);
    alt(&mut state, XKB_KEY_S);
    assert!(state.is_split_layout());
    assert!(!state.help_visible);
    state.move_pointer((400., 540.).into(), 3);
    alt(&mut state, XKB_KEY_SLASH);
    assert!(state.launcher_button(0x110, ButtonState::Pressed));
    assert!(state.launcher_button(0x110, ButtonState::Released));
    assert!(!state.help_visible);
    assert!(!state.dragging_divider);
}

#[test]
fn direct_help_does_not_take_over_a_button_already_owned_by_a_client() {
    let (mut display, mut state) = server();
    state.desktop = Some(desktop::Desktop::default());
    let mut client = TestClient::connect(&mut display, &mut state);
    client.open_window(&mut display, &mut state);
    state.forwarded_buttons.insert(0x110);
    alt(&mut state, XKB_KEY_SLASH);
    assert!(!state.help_visible);
    assert!(!state.launcher_button(0x110, ButtonState::Released));
    state.forwarded_buttons.clear();
    alt(&mut state, XKB_KEY_SLASH);
    assert!(state.help_visible);
    state.clear_host_focus();
    assert!(!state.help_visible);
    state.restore_host_focus();
    assert!(!state.help_visible);
}

#[test]
fn desktop_bar_reserves_only_direct_work_area_and_owns_clicks() {
    // 同一输出和布局，只有独立会话预留状态栏。不能依赖某个应用自行躲开。
    let (mut display, mut state) = server();
    let mut client = TestClient::connect(&mut display, &mut state);
    let top = client.open_window(&mut display, &mut state);
    let nested = state.current_placements()[0].2;
    let point = Point::from((750., 22.));
    assert!(state.surface_under(point).is_some());
    state.desktop = Some(desktop::Desktop::default());
    state.sync_layout_and_configure();
    let direct = state.current_placements()[0].2;
    assert_eq!(direct.y, nested.y + 44);
    assert_eq!(direct.height + 44, nested.height);
    assert_eq!(direct.width, nested.width);
    assert!(state.surface_under(point).is_none());
    assert!(state.slot_at(point).is_none());
    assert!(state.surface_under((50., 90.).into()).is_some());

    // 点击按下后移出按钮。释放归面板，不能启动应用或交给底下的窗口。
    state.move_pointer(point, 10);
    assert!(state.launcher_button(0x110, ButtonState::Pressed));
    state.move_pointer((50., 90.).into(), 11);
    assert!(state.launcher_button(0x110, ButtonState::Released));
    assert!(!state.launcher_button(0x110, ButtonState::Released));
    state.needs_redraw = false;
    top.set_title("Editor".into());
    client.pump(&mut display, &mut state);
    assert!(state.needs_redraw, "焦点标题变更没有唤醒状态栏");
    state.needs_redraw = false;
    top.set_title("Editor".into());
    client.pump(&mut display, &mut state);
    assert!(!state.needs_redraw, "相同标题不应反复重绘");
}

#[test]
fn desktop_bar_layout_click_reveals_hidden_slots_without_moving_focus() {
    let (mut display, mut state) = server();
    state.desktop = Some(desktop::Desktop::default());
    alt(&mut state, XKB_KEY_S);
    let mut clients = Vec::new();
    for _ in 0..4 {
        let mut client = TestClient::connect(&mut display, &mut state);
        client.open_window(&mut display, &mut state);
        clients.push(client);
    }
    assert_eq!(state.current_placements().len(), 2);
    let focused = state.core.compositor.focus.window;
    let status = state
        .status_bar(
            &state.current_placements(),
            &state.core.slot_stack_summaries(),
        )
        .unwrap();
    assert_eq!(status.hidden, 2);
    assert_eq!(status.slot, Some(state.core.compositor.focus.slot));
    // 紧凑栏右侧的网格按钮，按下时保持布局，松开时才执行一次。
    state.move_pointer((547., 22.).into(), 1);
    assert!(state.launcher_button(0x110, ButtonState::Pressed));
    assert!(state.is_split_layout());
    assert!(state.launcher_button(0x110, ButtonState::Released));
    assert_eq!(state.current_placements().len(), 4);
    let status = state
        .status_bar(
            &state.current_placements(),
            &state.core.slot_stack_summaries(),
        )
        .unwrap();
    assert_eq!(status.hidden, 0);
    assert_eq!(status.layout, LayoutMode::Grid);
    assert_eq!(state.core.compositor.focus.window, focused);
    assert!(state.current_placements().iter().all(|(_, _, r)| r.y >= 44));
}

/// 从合成器读回真实像素。改名不附加新图像时，只有标题区域允许变化。
#[test]
fn desktop_bar_redraws_the_visible_title_without_a_client_repaint()
-> Result<(), Box<dyn std::error::Error>> {
    Offscreen::test_with_software_egl(|| {
        let (mut display, mut state) = server();
        state.desktop = Some(desktop::Desktop::default());
        state.config.animation.enabled = false;
        let size = (800, 600).into();
        let mut output = Offscreen::new(size)?;
        let mut clients = Vec::new();
        alt(&mut state, XKB_KEY_S);
        for name in ["Left", "Right"] {
            let mut client = TestClient::connect(&mut display, &mut state);
            let (surface, shell) = client.xdg_surface();
            let top = shell.get_toplevel(&client.queue.handle(), ());
            top.set_title(name.into());
            surface.commit();
            client.pump(&mut display, &mut state);
            client.attach_shm(&surface, 200, 100);
            client.pump(&mut display, &mut state);
            output.draw(|r, t| state.paint_scene(r, t, size))?;
            clients.push((client, top));
        }
        alt(&mut state, XKB_KEY_1);
        let before = output
            .draw(|r, t| state.paint_scene(r, t, size))?
            .pixels
            .to_vec();
        state.needs_redraw = false;
        clients[1].1.set_title("Off focus".into());
        clients[1].0.pump(&mut display, &mut state);
        assert!(!state.needs_redraw);
        clients[0].1.set_title("A different window title".into());
        clients[0].0.pump(&mut display, &mut state);
        assert!(state.needs_redraw);
        let after = output.draw(|r, t| state.paint_scene(r, t, size))?;
        let mut changed = 0;
        for (i, (a, b)) in before
            .chunks_exact(4)
            .zip(after.pixels.chunks_exact(4))
            .enumerate()
        {
            if a[..3] != b[..3] {
                let x = i % 800;
                let y = if after.flip_y { 599 - i / 800 } else { i / 800 };
                assert!((54..436).contains(&x) && y < 44, "标题绘制越界 ({x},{y})");
                changed += 1;
            }
        }
        assert!(changed > 120, "焦点标题区域没有实际变化");
        Ok(())
    })
}
