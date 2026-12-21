//! 在真实协议连接与离屏 GLES 之间控制首帧导入时机，不依赖物理输入或显示器。
use super::*;
use crate::direct::Offscreen;

/// 同一角色先收到全屏提示，再跨越顶栏阈值或变更布局。真正导入时只认当前工作区。
#[test]
fn late_first_image_and_remap_follow_the_live_work_area() -> Result<(), Box<dyn std::error::Error>>
{
    Offscreen::test_with_software_egl(|| {
        let (mut display, mut state) = server();
        let mut client = TestClient::connect(&mut display, &mut state);
        let qh = client.queue.handle();
        client.events.seat.as_ref().unwrap().get_keyboard(&qh, ());
        let (root, xdg) = client.xdg_surface();
        let _role = xdg.get_toplevel(&qh, ());
        let gap = 2 * state.config.theme.slot_gap_px as i32;
        let bar = crate::direct::StatusBar::HEIGHT;

        for (from, to, mode) in [
            ((640, 360), (639, 360), LayoutMode::Split),
            ((639, 360), (640, 360), LayoutMode::Grid),
            ((640, 360), (640, 359), LayoutMode::Fullscreen),
            ((640, 359), (640, 360), LayoutMode::Fullscreen),
            ((640, 360), (640, 360), LayoutMode::Fullscreen),
        ] {
            // 每轮使用独立的 EGL 上下文。只重建持有纹理缓存的桌面，保留同一客户端和角色。
            state.desktop = Some(desktop::Desktop::default());
            state
                .core
                .compositor
                .current_workspace_mut()
                .unwrap()
                .layout = LayoutMode::Fullscreen;
            state.resize_host(from.into());
            let before = client.events.sizes.len();
            root.commit();
            client.pump(&mut display, &mut state);
            let height = from.1
                - gap
                - if from.0 >= 640 && from.1 >= 360 {
                    bar
                } else {
                    0
                };
            let hint = (from.0 - gap, height);
            assert_eq!(&client.events.sizes[before..], &[hint]);
            assert!(!client.events.activated && client.events.enter_serial.is_none());

            // 客户端按旧提示交图。上传前，切布局与输出变化均不得把这个角色纳入焦点。
            state
                .core
                .compositor
                .current_workspace_mut()
                .unwrap()
                .layout = mode;
            state.resize_host(to.into());
            state.sync_layout_and_configure();
            let image = client.attach_shm(&root, hint.0, hint.1);
            client.pump(&mut display, &mut state);
            assert_eq!(client.events.sizes.len(), before + 1);
            assert!(state.current_placements().is_empty());
            assert!(client.events.enter_serial.is_none());

            let mut output = Offscreen::new(to.into())?;
            output.draw(|renderer, target| state.paint_scene(renderer, target, to.into()))?;
            client.pump(&mut display, &mut state);
            let [(_, _, rect)] = state.current_placements()[..] else {
                panic!("首图导入后应有唯一的可见窗口");
            };
            let actual = (rect.width as i32, rect.height as i32);
            assert_eq!(&client.events.sizes[before..], &[hint, actual]);
            let top = if to.0 >= 640 && to.1 >= 360 { bar } else { 0 };
            assert_eq!(rect.y, top + gap / 2);
            assert_eq!(actual == hint, mode == LayoutMode::Fullscreen && from == to);
            assert!(client.events.activated && client.events.enter_serial.is_some());

            // 取消映射释放用户可见状态，下一轮仍使用同一角色并重新协商尺寸。
            root.attach(None, 0, 0);
            root.commit();
            client.pump(&mut display, &mut state);
            assert!(state.current_placements().is_empty() && client.events.enter_serial.is_none());
            image.destroy();
            // 先释放本轮光标纹理，再让离屏输出和它的上下文离开作用域。
            state.desktop = None;
        }
        Ok(())
    })
}

#[test]
fn popup_committed_before_parent_import_uses_the_accepted_view()
-> Result<(), Box<dyn std::error::Error>> {
    Offscreen::test_with_software_egl(|| {
        let size = (800, 600).into();
        let mut output = Offscreen::new(size)?;
        for cancelled in [false, true] {
            let (mut display, mut state) = server();
            let mut client = TestClient::connect(&mut display, &mut state);
            let qh = client.queue.handle();
            let (root, parent) = client.xdg_surface();
            let _top = parent.get_toplevel(&qh, ());
            root.commit();
            client.pump(&mut display, &mut state);
            // 同一轮提交父窗口和弹窗，父窗口客户区将放大两倍。先不绘制。
            parent.set_window_geometry(8, 12, 392, 292);
            let image = client.attach_shm(&root, 408, 316);
            let pos = client
                .events
                .shell
                .as_ref()
                .unwrap()
                .create_positioner(&qh, ());
            pos.set_size(90, 60);
            pos.set_anchor_rect(15, 10, 10, 8);
            pos.set_anchor(xdg_positioner::Anchor::BottomRight);
            pos.set_gravity(xdg_positioner::Gravity::BottomRight);
            let (menu, shell) = client.xdg_surface();
            let _popup = shell.get_popup(Some(&parent), &pos, &qh, ());
            menu.commit();
            client.pump(&mut display, &mut state);
            assert!(
                client.events.popup_geometry.is_empty(),
                "父图未导入时不能发出未缩放的初始位置"
            );
            if cancelled {
                image.destroy();
                client.pump(&mut display, &mut state);
            }
            output.draw(|r, t| state.paint_scene(r, t, size))?;
            client.pump(&mut display, &mut state);
            if cancelled {
                assert_eq!(client.events.popup_done, 1);
                assert!(client.events.popup_geometry.is_empty());
                assert!(state.current_placements().is_empty());
            } else {
                assert_eq!(client.events.popup_geometry, [(50, 36, 90, 60)]);
                client.attach_shm(&menu, 90, 60);
                client.pump(&mut display, &mut state);
                let (_, origin) = state.popup_under((59., 45.).into()).unwrap();
                assert_eq!(origin, (58., 44.).into());
            }
        }
        Ok(())
    })
}

#[test]
fn repeated_attach_cannot_release_an_image_still_waiting_for_import()
-> Result<(), Box<dyn std::error::Error>> {
    Offscreen::test_with_software_egl(|| {
        let (mut display, mut state) = server();
        let mut client = TestClient::connect(&mut display, &mut state);
        let (surface, shell) = client.xdg_surface();
        let _top = shell.get_toplevel(&client.queue.handle(), ());
        surface.commit();
        client.pump(&mut display, &mut state);
        // 同一个 wl_buffer 仍是下一帧的数据源，不能在它最后一次被读取前通知客户端复写。
        surface.frame(&client.queue.handle(), 71);
        let image = client.attach_shm(&surface, 128, 96);
        for x in 0..64 {
            surface.attach(Some(&image), 0, 0);
            surface.damage(x, 0, 1, 1);
            surface.damage_buffer(x, 1, 1, 1);
            surface.commit();
            client.pump(&mut display, &mut state);
        }
        // 重复挂载同一缓冲并上报损伤，release 前不改写共享像素。损伤不能随提交次数累积。
        assert_eq!(committed_damage_count(&state), 0, "待导入窗口遗留了损伤");
        assert!(client.events.frames.is_empty());
        assert!(
            client.events.released.is_empty(),
            "重复 attach 提前归还仍在排队的图像"
        );
        assert_eq!(state.pending_imports.len(), 1);
        let size = (800, 600).into();
        let mut output = Offscreen::new(size)?;
        output.draw(|r, t| state.paint_scene(r, t, size))?;
        client.pump(&mut display, &mut state);
        assert_eq!(client.events.released, [image]);
        assert!(client.events.frames.is_empty());
        let mut batch = FrameBatch::default();
        state.collect_frame_callbacks(&mut batch);
        batch.presented(state.start_time.elapsed());
        client.pump(&mut display, &mut state);
        assert_eq!(client.events.frames, [71]);

        // 已导入后只提交损伤也不应保留历史或再次释放缓冲。
        for x in 0..64 {
            state.needs_redraw = false;
            surface.damage_buffer(x, 0, 1, 1);
            surface.commit();
            client.pump(&mut display, &mut state);
            assert!(state.needs_redraw, "消费损伤不能取消已映射窗口的重绘");
        }
        assert_eq!(committed_damage_count(&state), 0, "已导入窗口遗留了损伤");
        assert!(state.pending_imports.is_empty());
        assert_eq!(client.events.released.len(), 1);
        assert_eq!(client.events.frames, [71]);
        Ok(())
    })
}

#[test]
fn remapping_a_role_can_start_an_animation_during_paint() -> Result<(), Box<dyn std::error::Error>>
{
    Offscreen::test_with_software_egl(|| {
        let (mut display, mut state) = server();
        let mut clock = SceneClock::new();
        let size = (800, 600).into();
        let mut output = Offscreen::new(size)?;
        let mut client = TestClient::connect(&mut display, &mut state);
        let (surface, xdg) = client.xdg_surface();
        let _role = xdg.get_toplevel(&client.queue.handle(), ());
        alt(&mut state, XKB_KEY_F);
        surface.commit();
        client.pump(&mut display, &mut state);
        client.attach_buffer(&surface);
        client.pump(&mut display, &mut state);
        output.draw(|r, t| state.paint_scene(r, t, size))?;
        assert!(!state.anim.is_animating());

        // 同一角色先取消映射，换布局后再次提交。旧窗口矩形使这次导入触发布局动画。
        surface.attach(None, 0, 0);
        surface.commit();
        client.pump(&mut display, &mut state);
        alt(&mut state, XKB_KEY_G);
        surface.commit();
        client.pump(&mut display, &mut state);
        client.attach_buffer(&surface);
        client.pump(&mut display, &mut state);
        assert!(clock.prepare(&mut state, true)?);
        assert!(clock.last_frame.is_none());
        output.draw(|r, t| state.paint_scene(r, t, size))?;
        assert!(state.anim.is_animating());
        // 受控模拟提交成功。下一次动画不能依赖客户端继续提交或配置轮询来唤醒。
        clock.submitted(&mut state);
        assert!(!state.needs_redraw);
        assert!(clock.last_frame.is_some());
        clock.last_config_poll = Instant::now();
        assert!(
            clock.timeout(&state, true) <= clock.frame_interval,
            "重映射后动画调度丢失"
        );
        assert!(clock.timeout(&state, false) > Duration::ZERO);
        Ok(())
    })
}

/// 通过两条真实连接和软件 GLES 分开驱动协议提交、导入与键盘投递。
/// 故意推迟绘制，复现合成器在等下一帧或 DRM 暂不可写时仍然处理输入的窗口期。
#[test]
fn first_image_owns_focus_only_after_successful_import() -> Result<(), Box<dyn std::error::Error>> {
    Offscreen::test_with_software_egl(|| {
        let (mut display, mut state) = server();
        let size = (800, 600).into();
        let mut output = Offscreen::new(size)?;
        let mut draw = |state: &mut NestedCompositor| {
            output
                .draw(|renderer, target| state.paint_scene(renderer, target, size))
                .unwrap();
        };
        let mut clients = Vec::new();
        for _ in 0..2 {
            let client = TestClient::connect(&mut display, &mut state);
            client
                .events
                .seat
                .as_ref()
                .unwrap()
                .get_keyboard(&client.queue.handle(), ());
            clients.push(client);
        }
        let first = &mut clients[0];
        let (root, xdg) = first.xdg_surface();
        let _first = xdg.get_toplevel(&first.queue.handle(), ());
        root.commit();
        first.pump(&mut display, &mut state);
        let initial = first.attach_shm(&root, 120, 80);
        first.pump(&mut display, &mut state);
        draw(&mut state);
        assert_key_target(&mut display, &mut state, &mut clients, Some(0));
        assert_eq!(clients[0].events.released, [initial]);
        let prior = state.current_placements();

        // B 已非空提交，但还没有可画的纹理。此刻的 x 必须仍由 A 收到。
        let second = &mut clients[1];
        let (surface, xdg) = second.xdg_surface();
        let _second = xdg.get_toplevel(&second.queue.handle(), ());
        surface.commit();
        second.pump(&mut display, &mut state);
        let discarded = second.attach_shm(&surface, 128, 96);
        second.pump(&mut display, &mut state);
        assert_key_target(&mut display, &mut state, &mut clients, Some(0));
        assert_eq!(state.current_placements(), prior);
        assert!(clients[1].events.released.is_empty());
        discarded.destroy();
        clients[1].pump(&mut display, &mut state);
        draw(&mut state);
        assert_key_target(&mut display, &mut state, &mut clients, Some(0));
        assert_eq!(state.current_placements(), prior);
        assert!(clients[1].events.released.is_empty());

        // 同一角色重提，替换未导入的缓冲区应立即释放旧对象，只在新图导入后转移焦点。
        let replaced = clients[1].attach_shm(&surface, 128, 96);
        let accepted = clients[1].attach_shm(&surface, 130, 98);
        clients[1].pump(&mut display, &mut state);
        assert_key_target(&mut display, &mut state, &mut clients, Some(0));
        assert_eq!(clients[1].events.released, std::slice::from_ref(&replaced));
        draw(&mut state);
        assert_key_target(&mut display, &mut state, &mut clients, Some(1));
        assert_eq!(clients[1].events.released, [replaced, accepted]);
        Ok(())
    })
}

#[test]
fn simultaneous_images_follow_commit_order_and_cancel_stale_roles()
-> Result<(), Box<dyn std::error::Error>> {
    Offscreen::test_with_software_egl(|| {
        let (mut display, mut state) = server();
        alt(&mut state, XKB_KEY_G);
        let mut clients = Vec::new();
        let mut roles = Vec::new();
        for _ in 0..4 {
            let mut client = TestClient::connect(&mut display, &mut state);
            let qh = client.queue.handle();
            client.events.seat.as_ref().unwrap().get_keyboard(&qh, ());
            let (surface, shell) = client.xdg_surface();
            let top = shell.get_toplevel(&qh, ());
            surface.commit();
            client.pump(&mut display, &mut state);
            roles.push((surface, shell, top));
            clients.push(client);
        }

        // 顺序刻意与登记顺序不同。C 在等待时换图，B 取消映射，D 释放角色。
        let mut images = Vec::new();
        for i in [2, 1, 3, 0] {
            images.push(clients[i].attach_shm(&roles[i].0, 120, 80));
            clients[i].pump(&mut display, &mut state);
        }
        let replacement = clients[2].attach_shm(&roles[2].0, 124, 86);
        clients[2].pump(&mut display, &mut state);
        roles[1].0.attach(None, 0, 0);
        roles[1].0.commit();
        clients[1].pump(&mut display, &mut state);
        roles[3].2.destroy();
        clients[3].pump(&mut display, &mut state);
        assert!(state.current_placements().is_empty());
        assert_eq!(state.pending_imports.len(), 2);
        assert_key_target(&mut display, &mut state, &mut clients, None);
        assert_eq!(clients[2].events.released, images[0..1]);
        assert_eq!(clients[1].events.released, images[1..2]);
        assert_eq!(clients[3].events.released, images[2..3]);

        // 剩余角色 C 和 A 按非空提交次序占用前两格。只有最后一个映射的窗口收键。
        let size = (800, 600).into();
        let mut output = Offscreen::new(size)?;
        output.draw(|renderer, target| state.paint_scene(renderer, target, size))?;
        assert_key_target(&mut display, &mut state, &mut clients, Some(0));
        let assigned: Vec<_> = state
            .current_placements()
            .into_iter()
            .map(|(slot, id, _)| (slot, state.windows[&id]._client_id.clone()))
            .collect();
        assert_eq!(
            assigned,
            [
                (0, Some(clients[2].server_id.clone())),
                (1, Some(clients[0].server_id.clone()))
            ]
        );
        assert!(state.pending_imports.is_empty());
        assert_eq!(clients[0].events.released, images[3..4]);
        assert_eq!(clients[2].events.released, [images[0].clone(), replacement]);
        Ok(())
    })
}

/// 真实单客户可读时可让出一次，下一轮必须取到新图，旧回调不能被重复发送。
#[test]
fn direct_first_redraw_replaces_only_the_unsubmitted_readback()
-> Result<(), Box<dyn std::error::Error>> {
    check_first_redraw(Request::NewBuffer)
}

/// 第二个客户没有窗口，单纯 sync 也会让整个 Display 可读。不能据此跳过当前客户的绘制结果。
#[test]
fn direct_first_redraw_retains_frame_for_an_unrelated_sync()
-> Result<(), Box<dyn std::error::Error>> {
    check_first_redraw(Request::ForeignSync)
}

/// 同一连接只发 sync 时也可读。只能让出一轮，不能等下一次提交才重画。
#[test]
fn direct_first_redraw_retries_after_own_sync_without_another_commit()
-> Result<(), Box<dyn std::error::Error>> {
    check_first_redraw(Request::OwnSync)
}

/// 让 Display 可读的来源。仅 NewBuffer 确实替换像素。
#[derive(Clone, Copy)]
enum Request {
    NewBuffer,
    OwnSync,
    ForeignSync,
}

/// 生成可与黑帧区分的单像素图像。池可立即销毁，缓冲区留给调用方控制提交和释放时机。
fn green_pixel(client: &TestClient) -> std::io::Result<wl_buffer::WlBuffer> {
    use smithay::reexports::rustix::fs::{MemfdFlags, memfd_create};

    let mut file = std::fs::File::from(memfd_create(c"sky-checkpoint-pixel", MemfdFlags::CLOEXEC)?);
    file.write_all(&[0, 255, 0, 255])?;
    let qh = client.queue.handle();
    let pool = client
        .events
        .shm
        .as_ref()
        .unwrap()
        .create_pool(file.as_fd(), 4, &qh, ());
    let green = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Xrgb8888, &qh, ());
    pool.destroy();
    Ok(green)
}

fn check_first_redraw(request: Request) -> Result<(), Box<dyn std::error::Error>> {
    use crate::direct::display_readable;

    Offscreen::test_with_software_egl(|| {
        // 真实连接、SHM 与软件 EGL；仅 KMS 接受与 Presented 由夹具明确推进。
        let (mut display, mut state) = server();
        state.desktop = Some(desktop::Desktop::default());
        state.config.animation.enabled = false;
        state
            .core
            .compositor
            .current_workspace_mut()
            .unwrap()
            .layout = LayoutMode::Fullscreen;
        let size = (320, 200).into();
        state.resize_host(size);
        let mut output = Offscreen::new(size)?;
        let mut client = TestClient::connect(&mut display, &mut state);
        let qh = client.queue.handle();
        client.events.seat.as_ref().unwrap().get_keyboard(&qh, ());
        let (root, xdg) = client.xdg_surface();
        let _top = xdg.get_toplevel(&qh, ());
        root.commit();
        client.pump(&mut display, &mut state);
        root.frame(&qh, 1);
        let _old = client.attach_shm(&root, 8, 8);
        client.pump(&mut display, &mut state);
        let mut gate = session::FrameInput::default();
        let mut clock = SceneClock::new();
        let mut batch = FrameBatch::default();
        assert!(gate.before_map(&state));
        let mut flight = gate.first_import(&state);
        let id = flight.expect("首图未进入导入队列");
        output.draw(|r, t| state.paint_scene(r, t, size))?;
        assert!(output.has_readback());
        gate.submitted(true, true, Instant::now());
        gate.remember_target(&state);
        state.collect_frame_callbacks(&mut batch);
        clock.submitted(&mut state);
        let mut empty = flight;
        assert!(session::FrameInput::first_presented(&mut empty, &FrameBatch::default()).is_none());
        let first = session::FrameInput::first_presented(&mut flight, &batch);
        assert_eq!(first, Some(id));
        assert!(session::FrameInput::first_presented(&mut flight, &batch).is_none());
        batch.presented(state.start_time.elapsed());
        state.flush_client_events()?;
        client.receive_pending();
        assert_eq!(client.events.frames, [1]);

        // 已有图像的空提交只请求重绘。普通键仍由 prepare 正常刷出。
        root.commit();
        client.pump(&mut display, &mut state);
        send_test_x(&mut state);
        assert!(clock.prepare(&mut state, true)?);
        client.receive_pending();
        assert_eq!(client.events.pressed, [45]);
        assert!(!display_readable(&display)?);
        let candidate = first.filter(|id| gate.plain_redraw(&state, &clock, *id));
        assert_eq!(candidate, Some(id));
        let mut second = matches!(request, Request::ForeignSync)
            .then(|| TestClient::connect(&mut display, &mut state));
        let mut green = None;
        let stale = output.draw_checked(|renderer, target| {
            let fence = state.paint_with_fence(renderer, target, size, |_| Ok(()))?;
            let start = Instant::now();
            while !fence.is_reached() {
                assert!(
                    start.elapsed() < Duration::from_secs(1),
                    "测试 fence 未就绪"
                );
                thread::yield_now();
            }
            // 空 fd 不得拦截。完成绘制之后再由同一客户送入绿色新图，不驱动服务端。
            assert!(gate.readback_allowed(&state, &clock, &display, candidate, &fence)?);
            if let Some(other) = &second {
                let _sync = other.conn.display().sync(&other.queue.handle(), 3_u32);
                other.conn.flush().unwrap();
                assert!(display_readable(&display)?);
                return gate.readback_allowed(&state, &clock, &display, candidate, &fence);
            }
            if matches!(request, Request::OwnSync) {
                let _sync = client.conn.display().sync(&qh, 3_u32);
                client.conn.flush().unwrap();
                assert!(display_readable(&display)?);
                return gate.readback_allowed(&state, &clock, &display, candidate, &fence);
            }
            green = Some(green_pixel(&client)?);
            root.attach(green.as_ref(), 0, 0);
            root.damage_buffer(0, 0, 1, 1);
            root.commit();
            client.conn.flush().unwrap();
            assert!(display_readable(&display)?);
            assert!(gate.readback_allowed(&state, &clock, &display, None, &fence)?);
            state.help_visible = true;
            assert!(gate.readback_allowed(&state, &clock, &display, candidate, &fence)?);
            // 面板拥有的右键要等到释放。关闭面板不能改变这次按压的归属。
            assert!(state.launcher_button(0x111, ButtonState::Pressed));
            state.help_visible = false;
            assert!(gate.readback_allowed(&state, &clock, &display, candidate, &fence)?);
            assert!(state.launcher_button(0x111, ButtonState::Released));
            assert!(!gate.readback_allowed(&state, &clock, &display, candidate, &fence)?);
            // 通过实际的按钮处理建立再释放 Smithay 抓取。
            state.move_pointer((100., 100.).into(), 10);
            let pointer = state.seat.get_pointer().unwrap();
            assert_eq!(
                pointer.current_focus().unwrap().client().unwrap().id(),
                client.server_id
            );
            for (button_state, time) in [(ButtonState::Pressed, 11), (ButtonState::Released, 12)] {
                state.forward_pointer_button(ButtonEvent {
                    button: BTN_LEFT,
                    state: button_state,
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                });
                let pressed = button_state == ButtonState::Pressed;
                assert_eq!(pointer.is_grabbed(), pressed);
                assert_eq!(state.forwarded_buttons.contains(&BTN_LEFT), pressed);
                assert_eq!(
                    gate.readback_allowed(&state, &clock, &display, candidate, &fence)?,
                    pressed
                );
            }
            state.dragging_divider = true;
            assert!(gate.readback_allowed(&state, &clock, &display, candidate, &fence)?);
            state.dragging_divider = false;
            let allow = gate.readback_allowed(&state, &clock, &display, candidate, &fence)?;
            assert!(!allow, "本轮首图回调和真实可读请求必须命中检查点");
            Ok(allow)
        })?;
        if let Some(other) = &mut second {
            assert!(stale.is_some(), "无窗口客户的同步请求不能取消当前重绘");
            assert!(display_readable(&display)? && batch.0.is_empty());
            clock.submitted(&mut state);
            other.pump(&mut display, &mut state);
            client.receive_pending();
            assert_eq!(other.events.frames, [3]);
            assert_eq!(client.events.frames, [1]);
            assert!(!display_readable(&display)?);
            return Ok(());
        }
        assert!(stale.is_none(), "可读请求到达后仍读回首图后的旧重绘");
        assert!(!output.has_readback());
        assert!(display_readable(&display)?);
        assert!(state.pending_imports.is_empty() && batch.0.is_empty());
        assert!(state.needs_redraw);
        gate.submitted(false, false, Instant::now());
        assert_eq!(clock.timeout(&state, true), Duration::ZERO);
        assert_eq!(client.events.frames, [1]);

        // 到下一轮才消费协议请求，不能把 sync 当作新图。
        display.dispatch_clients(&mut state)?;
        if matches!(request, Request::OwnSync) {
            assert!(state.pending_imports.is_empty() && state.needs_redraw);
            assert!(clock.prepare(&mut state, true)?);
            client.receive_pending();
            assert_eq!(client.events.frames, [1, 3]);
            assert!(!display_readable(&display)?);
            let retry = output
                .draw_checked(|r, t| {
                    let fence = state.paint_with_fence(r, t, size, |_| Ok(()))?;
                    gate.readback_allowed(&state, &clock, &display, None, &fence)
                })?
                .expect("纯同步后未重新读回");
            // attach_shm 的 XRGB 缓冲由零初始化，内容区仍应是黑色。
            let row = if retry.flip_y { 199 - 70 } else { 70 };
            let offset = row * retry.stride + 100 * 4;
            assert_eq!(&retry.pixels[offset..offset + 3], &[0, 0, 0]);
            state.collect_frame_callbacks(&mut batch);
            assert!(batch.0.is_empty());
            clock.submitted(&mut state);
            assert!(!state.needs_redraw);
            return Ok(());
        }
        // 新图和仅请求回调的提交都不得走放弃路径。
        assert_eq!(state.pending_imports.front(), Some(&id));
        assert!(!gate.plain_redraw(&state, &clock, id));
        assert!(clock.prepare(&mut state, true)?);
        let next = output
            .draw_checked(|r, t| {
                let fence = state.paint_with_fence(r, t, size, |_| Ok(()))?;
                gate.readback_allowed(&state, &clock, &display, None, &fence)
            })?
            .expect("下一轮未读回新画面");
        let row = if next.flip_y { 199 - 70 } else { 70 };
        let offset = row * next.stride + 100 * 4;
        assert_eq!(&next.pixels[offset..offset + 3], &[0, 255, 0]);
        assert!(state.pending_imports.is_empty());
        clock.submitted(&mut state);
        root.frame(&qh, 2);
        root.commit();
        client.pump(&mut display, &mut state);
        assert!(state.pending_imports.is_empty() && state.needs_redraw);
        assert!(!gate.plain_redraw(&state, &clock, id));
        output.draw(|r, t| state.paint_scene(r, t, size))?;
        state.collect_frame_callbacks(&mut batch);
        assert_eq!(batch.0.len(), 1);
        assert_eq!(client.events.frames, [1]);
        batch.presented(state.start_time.elapsed());
        state.flush_client_events()?;
        client.receive_pending();
        assert_eq!(client.events.frames, [1, 2]);
        // 连接、客户端缓冲与离屏对象归各自所有者，子进程由父测试限时回收。
        drop(green);
        Ok(())
    })
}

/// 真实 Seat、软件 EGL 和客户端。夹具代替设备轮询与翻页，分别在两个检查点送入按放。
/// 客户端在绘制中应收齐一次，帧回调要等模拟的 Presented。实际 libinput 接线须在会话中验收。
#[test]
fn direct_paint_checks_focus_and_delivers_before_render() -> Result<(), Box<dyn std::error::Error>>
{
    Offscreen::test_with_software_egl(|| {
        let (mut display, mut state) = server();
        state.config.animation.enabled = false;
        let size = (320, 200).into();
        state.resize_host(size);
        let mut output = Offscreen::new(size)?;
        let mut client = TestClient::connect(&mut display, &mut state);
        let qh = client.queue.handle();
        client.events.seat.as_ref().unwrap().get_keyboard(&qh, ());
        let (root, xdg) = client.xdg_surface();
        let _top = xdg.get_toplevel(&qh, ());
        root.commit();
        client.pump(&mut display, &mut state);
        let _buffer = client.attach_shm(&root, 8, 8);
        client.pump(&mut display, &mut state);
        let mut gate = session::FrameInput::default();
        assert!(!gate.may_type(&state, [Some(53)]));
        output.draw(|r, t| state.paint_scene(r, t, size))?;
        gate.remember_target(&state);

        let pair = [
            (45, wl_keyboard::KeyState::Pressed),
            (45, wl_keyboard::KeyState::Released),
        ];
        for checkpoint in 1..=2 {
            root.frame(&qh, checkpoint);
            root.commit();
            client.pump(&mut display, &mut state);
            client.events.key_edges.clear();
            let mut passes = 0;
            output.draw(|r, t| {
                let _ = state.paint_with_fence(r, t, size, |state| {
                    passes += 1;
                    assert!(gate.may_type(state, [Some(53), Some(53)]));
                    assert!(!gate.may_type(state, [Some(53), None]));
                    assert!(!gate.may_type(state, [Some(XKB_KEY_ALT_L)]));
                    if passes == checkpoint {
                        send_test_x(state);
                        state.flush_client_events()?;
                    }
                    client.receive_pending();
                    if passes < checkpoint {
                        assert!(client.events.key_edges.is_empty());
                    } else {
                        assert_eq!(client.events.key_edges, pair);
                    }
                    assert!(!client.events.frames.contains(&checkpoint));
                    Ok(())
                })?;
                Ok(())
            })?;
            assert_eq!(passes, 2);
            let mut batch = FrameBatch::default();
            state.collect_frame_callbacks(&mut batch);
            batch.presented(state.start_time.elapsed());
            state.flush_client_events()?;
            client.receive_pending();
            assert_eq!(client.events.key_edges, pair);
            assert_eq!(client.events.frames.last(), Some(&checkpoint));
        }
        assert_eq!(client.events.frames, [1, 2]);
        Ok(())
    })
}

/// 以真实 SHM 颜色区分新活动卡与旧翻卡首帧。只覆盖软件 GLES 离屏绘制。
#[test]
fn replacing_a_flipping_stack_must_paint_its_new_active_window()
-> Result<(), Box<dyn std::error::Error>> {
    Offscreen::test_with_software_egl(|| {
        let (mut display, mut state) = server();
        state.config.animation.enabled = true;
        let size = (800, 600).into();
        let mut output = Offscreen::new(size)?;
        let mut client = TestClient::connect(&mut display, &mut state);
        let mut probe =
            |state: &mut NestedCompositor| -> Result<[u8; 3], Box<dyn std::error::Error>> {
                let frame = output.draw(|r, t| state.paint_scene(r, t, size))?;
                let row = if frame.flip_y { 599 - 120 } else { 120 };
                let i = row * frame.stride + 180 * 4;
                Ok([frame.pixels[i], frame.pixels[i + 1], frame.pixels[i + 2]])
            };
        let move_to_first = |state: &mut NestedCompositor| {
            state.handle_compositor_shortcut(XKB_KEY_SHIFT_L, KeyState::Pressed);
            alt(state, XKB_KEY_1);
            state.handle_compositor_shortcut(XKB_KEY_SHIFT_L, KeyState::Released);
        };
        alt(&mut state, XKB_KEY_F);

        // 准备两张黑卡 A、B，分别映射到第一、二格，再把 B 压入第一格。
        let mut roles = Vec::new();
        for _ in 0..2 {
            let (surface, xdg) = client.xdg_surface();
            let role = xdg.get_toplevel(&client.queue.handle(), ());
            surface.commit();
            client.pump(&mut display, &mut state);
            let image = client.attach_shm(&surface, 8, 8);
            client.pump(&mut display, &mut state);
            assert_eq!(probe(&mut state)?, [0, 0, 0]);
            roles.push((surface, xdg, role, image));
        }
        assert_eq!(state.core.compositor.focus.slot, 1);
        move_to_first(&mut state);
        let b = state.core.compositor.focus.window.unwrap();
        assert_eq!(state.core.compositor.focus.slot, 0);

        // C 以真 SHM 绿图映射到腾出的第二格。用同一读回点验证它确实已成功导入。
        let (surface, xdg) = client.xdg_surface();
        let qh = client.queue.handle();
        let _role = xdg.get_toplevel(&qh, ());
        surface.commit();
        client.pump(&mut display, &mut state);
        let green = green_pixel(&client)?;
        surface.attach(Some(&green), 0, 0);
        surface.commit();
        client.pump(&mut display, &mut state);
        assert_eq!(probe(&mut state)?, [0, 255, 0]);
        let c = state.core.compositor.focus.window.unwrap();
        assert_eq!(state.core.compositor.focus.slot, 1);
        assert_ne!(b, c);

        // 第一格开始 B→A。切到全屏第二格后第一格应隐藏，此时尚未发生第二次翻卡。
        alt(&mut state, XKB_KEY_1);
        assert_eq!(state.core.compositor.focus.window, Some(b));
        alt(&mut state, XKB_KEY_J);
        state.anim.tick(0.05);
        let a = state.core.compositor.focus.window.unwrap();
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert!(state.anim.is_animating());
        assert_ne!(probe(&mut state)?, [0, 255, 0]);
        alt(&mut state, XKB_KEY_2);
        assert_eq!(state.core.compositor.focus.window, Some(c));
        assert_eq!(probe(&mut state)?, [0, 255, 0]);

        // C 成为第一格的活动卡。检查实际布局与收敛后的参考色，再判断首帧是否错画旧卡。
        move_to_first(&mut state);
        let placements = state.current_placements();
        assert_eq!(placements.len(), 1);
        assert_eq!((placements[0].0, placements[0].1), (0, c));
        assert_eq!(state.core.compositor.focus.window, Some(c));
        let first = probe(&mut state)?;
        for _ in 0..3 {
            state.anim.tick(0.1);
        }
        assert!(!state.anim.is_animating());
        assert_eq!(probe(&mut state)?, [0, 255, 0]);
        assert_eq!(
            first,
            [0, 255, 0],
            "焦点已到 C，绘制仍沿用了 B→A 的两张旧卡"
        );
        // 角色、连接、匿名文件与 EGL 上下文由当前测试作用域释放。
        Ok(())
    })
}
