//! 用真实 Wayland 连接检查命名光标的权限、序号和可见结果。

use super::*;

#[test]
fn nested_does_not_advertise_named_cursors() {
    // 嵌套模式由宿主管理指针，不能向客户端承诺独立会话的绘制路径。
    let (mut display, mut state) = server();
    let client = TestClient::connect(&mut display, &mut state);
    assert!(client.events.shape_manager.is_none());
}

#[test]
fn named_cursor_grab_rejects_stale_enter_and_keeps_owner_shape()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::direct::Offscreen;
    use wp_cursor_shape_device_v1::Shape;
    // 同一 Seat 上两条独立连接。只用真实请求、Smithay 隐式抓取和 GLES 读回；
    // 另一连接不能通过猜中 enter 序号修改当前客户的光标。
    Offscreen::test_with_software_egl(|| {
        let size = (800, 600).into();
        let mut output = Offscreen::new(size)?;
        let (mut display, mut state) = server();
        state.desktop = Some(desktop::Desktop::on_display(&state.display_handle));
        state.config.animation.enabled = false;
        state.pointer_location = (120., 110.).into();
        let mut client = TestClient::connect(&mut display, &mut state);
        let mut other = TestClient::connect(&mut display, &mut state);
        let qh = client.queue.handle();
        let pointer = client.events.seat.as_ref().unwrap().get_pointer(&qh, ());
        let device = client
            .events
            .shape_manager
            .as_ref()
            .unwrap()
            .get_pointer(&pointer, &qh, ());
        let oq = other.queue.handle();
        let outside = other.events.seat.as_ref().unwrap().get_pointer(&oq, ());
        let stranger = other
            .events
            .shape_manager
            .as_ref()
            .unwrap()
            .get_pointer(&outside, &oq, ());
        other.pump(&mut display, &mut state);
        let (surface, xdg) = client.xdg_surface();
        let _top = xdg.get_toplevel(&qh, ());
        surface.commit();
        client.pump(&mut display, &mut state);
        let _buffer = client.attach_shm(&surface, 784, 540);
        client.pump(&mut display, &mut state);

        // 只比同一位置的局部像素，不把图案写死，允许命名光标调色和调整尺寸。
        let mut pixels =
            |state: &mut NestedCompositor| -> Result<Vec<u8>, Box<dyn std::error::Error>> {
                let frame = output.draw(|r, t| state.paint_scene(r, t, size))?;
                let mut crop = Vec::with_capacity(56 * 56 * 4);
                for y in 82..138 {
                    let row = if frame.flip_y { 599 - y } else { y };
                    let start = row * frame.stride + 92 * 4;
                    crop.extend_from_slice(&frame.pixels[start..start + 56 * 4]);
                }
                Ok(crop)
            };
        let arrow = pixels(&mut state)?;
        client.pump(&mut display, &mut state);
        let old = client.events.pointer_enter.unwrap();
        device.set_shape(old, Shape::Text);
        client.pump(&mut display, &mut state);
        let text = pixels(&mut state)?;
        assert!(text != arrow, "有效文字和默认光标必须可区分");
        state.pointer_location = (120., 12.).into();
        state.sync_pointer_focus();
        client.pump(&mut display, &mut state);
        assert!(client.events.pointer_position.is_none());
        state.pointer_location = (120., 110.).into();
        state.sync_pointer_focus();
        client.pump(&mut display, &mut state);
        let fresh = client.events.pointer_enter.unwrap();
        assert_ne!(old, fresh);
        let seat_pointer = state.seat.get_pointer().unwrap();
        assert_eq!(seat_pointer.last_enter(), Some(fresh.into()));
        assert!(pixels(&mut state)? == arrow);
        assert_ne!(client.server_id, other.server_id);
        assert!(other.events.pointer_enter.is_none());
        stranger.set_shape(fresh, Shape::Text);
        other.pump(&mut display, &mut state);
        assert!(
            pixels(&mut state)? == arrow,
            "非焦点连接不能借用另一连接的序号"
        );

        let button = |state: &mut NestedCompositor, value| {
            seat_pointer.button(
                state,
                &ButtonEvent {
                    button: 0x110,
                    state: value,
                    serial: SERIAL_COUNTER.next_serial(),
                    time: 1,
                },
            );
            seat_pointer.frame(state);
        };
        state.forwarded_buttons.insert(0x110);
        button(&mut state, ButtonState::Pressed);
        client.pump(&mut display, &mut state);
        assert!(seat_pointer.is_grabbed());
        assert_eq!(client.events.pointer_presses, 1);
        assert_eq!(seat_pointer.last_enter(), Some(fresh.into()));
        assert_eq!(
            seat_pointer.current_focus().unwrap().client().unwrap().id(),
            client.server_id
        );
        assert!(pixels(&mut state)? == arrow);
        state.needs_redraw = false;
        device.set_shape(old, Shape::Text);
        client.pump(&mut display, &mut state);
        let stale_redraw = state.needs_redraw;
        assert!(
            pixels(&mut state)? == arrow,
            "抓取期间旧 enter 序号覆盖了光标"
        );
        assert!(!stale_redraw, "旧请求不应触发重绘");
        device.set_shape(fresh, Shape::Text);
        client.pump(&mut display, &mut state);
        assert!(pixels(&mut state)? == text, "抓取本身不能禁用合法请求");
        // wl_pointer 和命名协议共用同一最新 enter。按住鼠标时也不能用旧值
        // 隐藏当前光标或把它切回位图回退，更不能触发一次无效重绘。
        let bitmap = client
            .events
            .compositor
            .as_ref()
            .unwrap()
            .create_surface(&qh, ());
        for surface in [None, Some(&bitmap)] {
            state.needs_redraw = false;
            pointer.set_cursor(old, surface, 0, 0);
            client.pump(&mut display, &mut state);
            assert!(!state.needs_redraw, "抓取期间接受了过期的 set_cursor");
            assert!(pixels(&mut state)? == text, "过期的 set_cursor 改变了光标");
        }
        pointer.set_cursor(fresh, None, 0, 0);
        client.pump(&mut display, &mut state);
        let hidden = pixels(&mut state)?;
        assert!(hidden != text && hidden != arrow);
        pointer.set_cursor(fresh, Some(&bitmap), 0, 0);
        client.pump(&mut display, &mut state);
        assert!(pixels(&mut state)? == arrow);
        device.set_shape(fresh, Shape::Text);
        client.pump(&mut display, &mut state);
        assert!(pixels(&mut state)? == text);
        stranger.set_shape(fresh, Shape::Default);
        other.pump(&mut display, &mut state);
        assert!(
            pixels(&mut state)? == text,
            "另一连接不能覆盖抓取客户的形状"
        );
        device.destroy();
        client.pump(&mut display, &mut state);
        assert!(pixels(&mut state)? == text, "销毁形状对象不能更改当前光标");
        state.forwarded_buttons.remove(&0x110);
        button(&mut state, ButtonState::Released);
        client.pump(&mut display, &mut state);
        assert!(!seat_pointer.is_grabbed());
        Ok(())
    })
}

#[test]
fn named_cursor_invalid_shape_reports_the_exact_device_error() {
    use wayland_client::Proxy as _;
    // 按各自协商的版本发一次非法请求。未取得焦点也不能掩盖非法枚举。
    // 只接受 wl_display.error 的正确接口、对象编号和错误码，不把 IO 断连当通过。
    for version in [1, 2] {
        let (mut display, mut state) = server();
        state.desktop = Some(desktop::Desktop::on_display(&state.display_handle));
        let mut peer = TestClient::connect(&mut display, &mut state);
        let mut invalid = TestClient::connect(&mut display, &mut state);
        let qh = invalid.queue.handle();
        let pointer = invalid.events.seat.as_ref().unwrap().get_pointer(&qh, ());
        let (registry, name) = invalid.events.shape_registry.as_ref().unwrap();
        let manager: wp_cursor_shape_manager_v1::WpCursorShapeManagerV1 =
            registry.bind(*name, version, &qh, ());
        let device = manager.get_pointer(&pointer, &qh, ());
        invalid.pump(&mut display, &mut state);
        assert_eq!(device.version(), version);
        let id = device.id().protocol_id();
        if version == 1 {
            device.set_shape(0, wp_cursor_shape_device_v1::Shape::DndAsk);
        } else {
            device
                .send_request(wp_cursor_shape_device_v1::Request::SetShape {
                    serial: 0,
                    shape: wayland_client::WEnum::Unknown(u32::MAX),
                })
                .unwrap();
        }
        invalid.conn.flush().unwrap();
        display.dispatch_clients(&mut state).unwrap();
        let result = invalid
            .queue
            .prepare_read()
            .expect("没有消费干净的客户端队列")
            .read();
        let Err(WaylandError::Protocol(error)) = result else {
            panic!("没有收到明确的 invalid_shape 协议错误: {result:?}");
        };
        assert_eq!(error.code, 1);
        assert_eq!(error.object_id, id);
        assert_eq!(error.object_interface, "wp_cursor_shape_device_v1");
        // 同一 Display 的另一条连接还能独立完成同步。此处不是帧呈现回调。
        let _mark = peer.conn.display().sync(&peer.queue.handle(), 89_u32);
        peer.pump(&mut display, &mut state);
        assert_eq!(peer.events.frames, [89]);
    }
}

#[test]
fn direct_named_cursor_tracks_enter_serial_and_resets_on_leave()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::direct::Offscreen;
    use wp_cursor_shape_device_v1::Shape;
    // 真客户端请求 + 软件 GLES 读回。只覆盖光标绘制，不替代 KMS 上屏与交互验收。
    Offscreen::test_with_software_egl(|| {
        let size = (800, 600).into();
        let mut output = Offscreen::new(size)?;
        let (mut display, mut state) = server();
        state.desktop = Some(desktop::Desktop::on_display(&state.display_handle));
        state.config.animation.enabled = false;
        state.pointer_location = (120., 110.).into();
        let mut client = TestClient::connect(&mut display, &mut state);
        let qh = client.queue.handle();
        let pointer = client.events.seat.as_ref().unwrap().get_pointer(&qh, ());
        let shapes = client
            .events
            .shape_manager
            .as_ref()
            .expect("独立会话必须注册命名光标");
        let device = shapes.get_pointer(&pointer, &qh, ());
        let (root, parent) = client.xdg_surface();
        let _top = parent.get_toplevel(&qh, ());
        root.commit();
        client.pump(&mut display, &mut state);
        client.attach_shm(&root, 784, 540);
        client.pump(&mut display, &mut state);

        // 黑色窗口上，热点上方 6 像素应为文字光标的白线，右下方只在箭头内。
        // 每次只带出两个采样值，下一次绘制前已释放借用的读回缓冲。
        let mut pixels = |state: &mut NestedCompositor| -> Result<_, Box<dyn std::error::Error>> {
            let frame = output.draw(|r, t| state.paint_scene(r, t, size))?;
            let white = |x: usize, y: usize| {
                let row = if frame.flip_y { 599 - y } else { y };
                let off = row * frame.stride + x * 4;
                frame.pixels[off..off + 3].iter().all(|&c| c > 200)
            };
            Ok((white(120, 104), white(124, 116)))
        };
        let arrow = (false, true);
        let text = (true, false);
        assert_eq!(pixels(&mut state)?, arrow);
        client.pump(&mut display, &mut state);
        let serial = client.events.pointer_enter.expect("窗口没有收到指针 enter");

        state.needs_redraw = false;
        device.set_shape(serial, Shape::Text);
        client.pump(&mut display, &mut state);
        let redraw = state.needs_redraw;
        assert_eq!(
            pixels(&mut state)?,
            text,
            "有效文字光标请求没有改变实际像素"
        );
        assert!(redraw, "光标改变必须触发绘制");

        state.needs_redraw = false;
        device.set_shape(serial, Shape::Text);
        client.pump(&mut display, &mut state);
        assert!(!state.needs_redraw, "重复请求不应单独触发绘制");
        device.set_shape(serial, Shape::Default);
        client.pump(&mut display, &mut state);
        assert!(state.needs_redraw);
        assert_eq!(pixels(&mut state)?, arrow);

        device.set_shape(serial, Shape::Text);
        client.pump(&mut display, &mut state);
        assert_eq!(pixels(&mut state)?, text);
        // 移到状态栏后再返回，旧的 enter 序号不可恢复文字光标。
        state.pointer_location = (120., 12.).into();
        state.sync_pointer_focus();
        client.pump(&mut display, &mut state);
        assert!(client.events.pointer_position.is_none());
        state.pointer_location = (120., 110.).into();
        state.sync_pointer_focus();
        client.pump(&mut display, &mut state);
        let fresh = client.events.pointer_enter.unwrap();
        assert_ne!(fresh, serial);
        assert_eq!(pixels(&mut state)?, arrow);
        device.set_shape(serial, Shape::Text);
        client.pump(&mut display, &mut state);
        assert_eq!(pixels(&mut state)?, arrow);
        device.set_shape(fresh, Shape::Text);
        client.pump(&mut display, &mut state);
        assert_eq!(pixels(&mut state)?, text);

        // 原有位图请求继续回退为默认箭头，不能沿用上次命名光标。
        let surface = client
            .events
            .compositor
            .as_ref()
            .unwrap()
            .create_surface(&qh, ());
        pointer.set_cursor(fresh, Some(&surface), 0, 0);
        client.pump(&mut display, &mut state);
        assert_eq!(pixels(&mut state)?, arrow);
        // 真实空表面请求隐藏光标。重复隐藏不制造绘制，交还指针后恢复。
        pointer.set_cursor(fresh, None, 0, 0);
        client.pump(&mut display, &mut state);
        assert_eq!(
            pixels(&mut state)?,
            (false, false),
            "空光标请求后仍画出箭头"
        );
        state.needs_redraw = false;
        pointer.set_cursor(fresh, None, 0, 0);
        client.pump(&mut display, &mut state);
        assert!(!state.needs_redraw);
        state.pointer_location = (120., 12.).into();
        state.sync_pointer_focus();
        client.pump(&mut display, &mut state);
        assert!(client.events.pointer_position.is_none());
        state.pointer_location = (120., 110.).into();
        state.sync_pointer_focus();
        client.pump(&mut display, &mut state);
        let returned = client.events.pointer_enter.unwrap();
        assert_ne!(returned, fresh);
        assert_eq!(pixels(&mut state)?, arrow);
        device.set_shape(returned, Shape::Text);
        client.pump(&mut display, &mut state);
        assert_eq!(pixels(&mut state)?, text);
        Ok(())
    })
}
