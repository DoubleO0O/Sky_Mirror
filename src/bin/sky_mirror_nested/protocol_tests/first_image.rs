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
