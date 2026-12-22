//! 翻卡中途改变堆栈时，绘制选层须以工作区当前的活动卡为准。
use super::*;

#[test]
fn interrupted_flip_keeps_only_pairs_owned_by_the_current_stack() {
    #[derive(Debug, Clone, Copy)]
    enum Edit {
        Cover,
        MoveFrom,
        MoveTo,
        UnmapFrom,
        UnmapTo,
        DestroyFrom,
        DestroyTo,
    }

    let move_to = |state: &mut NestedCompositor, key| {
        state.handle_compositor_shortcut(XKB_KEY_SHIFT_L, KeyState::Pressed);
        alt(state, key);
        state.handle_compositor_shortcut(XKB_KEY_SHIFT_L, KeyState::Released);
    };
    for edit in [
        Edit::Cover,
        Edit::MoveFrom,
        Edit::MoveTo,
        Edit::UnmapFrom,
        Edit::UnmapTo,
        Edit::DestroyFrom,
        Edit::DestroyTo,
    ] {
        // 全屏下第一格 [A,B,C]，第二格 [D,E]，第三格 F。图像接受由夹具模拟。
        let (mut display, mut state) = server();
        state.config.animation.enabled = true;
        alt(&mut state, XKB_KEY_F);
        let mut client = TestClient::connect(&mut display, &mut state);
        // 保留根表面，以便区分 null attach 和销毁角色这两种失效路径。
        let mut open = |state: &mut NestedCompositor| {
            let (surface, xdg) = client.xdg_surface();
            let role = xdg.get_toplevel(&client.queue.handle(), ());
            surface.commit();
            client.pump(&mut display, state);
            client.attach_buffer(&surface);
            client.pump_accepted_image(&mut display, state);
            (surface, role, state.core.compositor.focus.window.unwrap())
        };
        let (surface_a, role_a, a) = open(&mut state);
        let (_, _role_b, b) = open(&mut state);
        move_to(&mut state, XKB_KEY_1);
        let (surface_c, role_c, c) = open(&mut state);
        move_to(&mut state, XKB_KEY_1);
        let (_, _role_d, d) = open(&mut state);
        let (_, _role_e, e) = open(&mut state);
        move_to(&mut state, XKB_KEY_2);
        let (_, _role_f, f) = open(&mut state);

        // 检查真实绘制入口会选择的图层，活动卡必须位于末层。即使格位暂时隐藏也保留有效翻卡。
        let check = |state: &NestedCompositor, slot, wanted: &[WindowId]| {
            let ws = state.core.compositor.current_workspace().unwrap();
            let active = ws.slot_window(slot).unwrap();
            assert_eq!(wanted.last(), Some(&active), "{edit:?}, slot={slot}");
            let cards = state
                .anim
                .frame_cards(slot, active, AnimRect::default(), true);
            let ids: Vec<_> = cards
                .as_slice()
                .iter()
                .map(|layer| layer.window_id)
                .collect();
            assert_eq!(ids, wanted, "{edit:?}, slot={slot}");
        };
        for key in [XKB_KEY_1, XKB_KEY_2] {
            alt(&mut state, key);
            alt(&mut state, XKB_KEY_J);
        }
        state.anim.tick(0.05);
        check(&state, 0, &[c, a]);
        check(&state, 1, &[e, d]);
        // 移到原格没有改动堆栈。不能仅因收到同步请求就取消仍有效的翻卡。
        move_to(&mut state, XKB_KEY_2);
        check(&state, 1, &[e, d]);

        // 退场卡离开后，原格仍有两张卡且活动卡不变。仅检查活动卡或堆栈长度都会漏判。
        match edit {
            Edit::Cover => {
                // 连翻到末卡 C。移出随后压入的 F 时，堆栈会重新选中 C，旧的 B→C 不得复活。
                alt(&mut state, XKB_KEY_1);
                alt(&mut state, XKB_KEY_J);
                alt(&mut state, XKB_KEY_J);
                check(&state, 0, &[b, c]);
                alt(&mut state, XKB_KEY_3);
                move_to(&mut state, XKB_KEY_1);
                check(&state, 0, &[f]);
                move_to(&mut state, XKB_KEY_3);
            }
            Edit::MoveFrom => {
                // 快捷键只移动活动卡。用工作区公开操作模拟单独移出背面卡，再走同一同步入口。
                let ws = state.core.compositor.current_workspace_mut().unwrap();
                assert!(ws.move_window_to_slot(c, 0, 2));
                state.sync_layout_and_configure();
            }
            Edit::MoveTo => {
                alt(&mut state, XKB_KEY_1);
                move_to(&mut state, XKB_KEY_3);
                check(&state, 2, &[a]);
            }
            Edit::UnmapFrom | Edit::UnmapTo => {
                let (surface, id) = if matches!(edit, Edit::UnmapFrom) {
                    (surface_c, c)
                } else {
                    (surface_a, a)
                };
                surface.attach(None, 0, 0);
                surface.commit();
                client.pump(&mut display, &mut state);
                assert!(state.core.registry.is_alive(id));
                assert!(state.windows[&id].views.current.is_none());
            }
            Edit::DestroyFrom | Edit::DestroyTo => {
                let (role, id) = if matches!(edit, Edit::DestroyFrom) {
                    (role_c, c)
                } else {
                    (role_a, a)
                };
                role.destroy();
                client.pump(&mut display, &mut state);
                assert!(!state.core.registry.is_alive(id));
                assert!(!state.windows.contains_key(&id));
            }
        }
        let survivor = match edit {
            Edit::Cover => c,
            Edit::MoveTo | Edit::UnmapTo | Edit::DestroyTo => b,
            Edit::MoveFrom | Edit::UnmapFrom | Edit::DestroyFrom => a,
        };
        check(&state, 0, &[survivor]);
        check(&state, 1, &[e, d]);
        // 每轮的窗口角色、匿名缓冲和私有连接随作用域释放。
    }
}

#[test]
fn targeted_launch_preserves_the_active_card_in_other_full_slots() {
    // 四格全满，第一格 [A, E] 刚从 E 翻回 A。每个窗口使用独立的真实协议连接。
    let (mut display, mut state) = server();
    state.config.animation.enabled = true;
    alt(&mut state, XKB_KEY_G);
    let mut clients: Vec<_> = (0..6)
        .map(|_| {
            let client = TestClient::connect(&mut display, &mut state);
            client
                .events
                .seat
                .as_ref()
                .unwrap()
                .get_keyboard(&client.queue.handle(), ());
            client
        })
        .collect();
    let mut roles = Vec::new();
    let mut ids = Vec::new();
    for client in &mut clients[..5] {
        roles.push(client.open_window(&mut display, &mut state));
        ids.push(state.core.compositor.focus.window.unwrap());
    }
    let (a, b, e) = (ids[0], ids[1], ids[4]);
    alt(&mut state, XKB_KEY_J);
    state.anim.tick(0.05);
    alt(&mut state, XKB_KEY_2);
    let check_first = |state: &NestedCompositor| {
        let ws = state.core.compositor.current_workspace().unwrap();
        assert_eq!(ws.slot_window(0), Some(a));
        // 落盘用相同转换，非末卡的 active 也要保留。这里只查内存，不写会话文件。
        let restored = workspace_from_session(&workspace_to_session(ws));
        let SlotContent::Stack(first) = &restored.slots[0].content else {
            panic!("第一格应保留两张卡")
        };
        assert_eq!(first.windows, [a, e]);
        assert_eq!(first.active, 0);
        let layers = state.anim.frame_cards(0, a, AnimRect::default(), true);
        let cards: Vec<_> = layers
            .as_slice()
            .iter()
            .map(|card| card.window_id)
            .collect();
        assert_eq!(cards, [e, a]);
    };
    check_first(&state);
    assert_key_target(&mut display, &mut state, &mut clients, Some(1));

    // 以测试进程 PID 模拟终端启动回执，不派生子进程。图像接受由夹具模拟。
    apply_spawn_attempt(
        &mut state.pending_spawn,
        Some(1),
        Some((std::process::id(), None)),
        Instant::now(),
    );
    let f_role = clients[5].open_window(&mut display, &mut state);
    assert!(state.pending_spawn.is_none());
    let f = state.core.compositor.focus.window.unwrap();
    let ws = state.core.compositor.current_workspace().unwrap();
    assert_eq!(ws.slot_window(1), Some(f));
    assert_eq!(ws.window_ids(), [a, e, b, f, ids[2], ids[3]]);
    assert_key_target(&mut display, &mut state, &mut clients, Some(5));
    // 旧实现把 F 先压到第一格再移走，此时 A 被未经请求的末卡 E 替换。
    check_first(&state);

    f_role.destroy();
    clients[5].pump(&mut display, &mut state);
    assert_key_target(&mut display, &mut state, &mut clients, Some(1));
    check_first(&state);
    // 其余角色与私有连接随作用域释放。
}

#[test]
fn hidden_launch_keeps_visible_keys_and_consumes_the_target_only_once() {
    use wayland_client::protocol::wl_keyboard::KeyState::{Pressed, Released};

    fn check_x(
        display: &mut Display<NestedCompositor>,
        state: &mut NestedCompositor,
        clients: &mut [TestClient],
        target: usize,
    ) {
        // 复用焦点、激活与按下检查，并在每个连接上逐次核对完整按放，防止只漏出松键。
        assert_key_target(display, state, clients, Some(target));
        for (index, client) in clients.iter_mut().enumerate() {
            let expected: &[_] = if index == target {
                &[(45, Pressed), (45, Released)]
            } else {
                &[]
            };
            assert_eq!(client.events.key_edges, expected, "客户端 {index}");
            client.events.key_edges.clear();
        }
    }

    let (mut display, mut state) = server();
    alt(&mut state, XKB_KEY_G);
    let mut clients: Vec<_> = (0..5)
        .map(|_| {
            let client = TestClient::connect(&mut display, &mut state);
            client
                .events
                .seat
                .as_ref()
                .unwrap()
                .get_keyboard(&client.queue.handle(), ());
            client
        })
        .collect();
    let mut roles = Vec::new();
    for client in &mut clients[..4] {
        roles.push(client.open_window(&mut display, &mut state));
    }
    let visible = |state: &NestedCompositor| {
        state
            .current_placements()
            .into_iter()
            .map(|(_, id, _)| id)
            .collect::<Vec<_>>()
    };
    let [a, b, c, d]: [WindowId; 4] = visible(&state).try_into().unwrap();

    // 模拟第四格的启动回执。真实角色已创建，先不给图，让用户有机会切回第二格和分屏。
    assert_eq!(state.core.compositor.focus.slot, 3);
    apply_spawn_attempt(
        &mut state.pending_spawn,
        Some(3),
        Some((std::process::id(), None)),
        Instant::now(),
    );
    let (surface, xdg) = clients[4].xdg_surface();
    let role = xdg.get_toplevel(&clients[4].queue.handle(), ());
    surface.commit();
    clients[4].pump(&mut display, &mut state);
    assert!(state.pending_spawn.is_none());
    alt(&mut state, XKB_KEY_2);
    alt(&mut state, XKB_KEY_S);
    check_x(&mut display, &mut state, &mut clients, 1);

    // 首图接受由夹具模拟。第四格被隐藏，之前可见的 B 保持收键，F 不得收到任一边沿。
    clients[4].attach_buffer(&surface);
    clients[4].pump_accepted_image(&mut display, &mut state);
    assert_eq!(visible(&state), [a, b]);
    check_x(&mut display, &mut state, &mut clients, 1);
    alt(&mut state, XKB_KEY_G);
    let f = state
        .core
        .compositor
        .current_workspace()
        .unwrap()
        .slot_window(3)
        .unwrap();
    assert_ne!(f, d);
    assert_eq!(visible(&state), [a, b, c, f]);
    check_x(&mut display, &mut state, &mut clients, 1);
    alt(&mut state, XKB_KEY_4);
    check_x(&mut display, &mut state, &mut clients, 4);

    // 空附着后仍用同一角色重新握手。四格全满时应默认压入首格，不能再次使用启动格。
    surface.attach(None, 0, 0);
    surface.commit();
    clients[4].pump(&mut display, &mut state);
    assert_eq!(visible(&state), [a, b, c, d]);
    surface.commit();
    clients[4].pump(&mut display, &mut state);
    clients[4].attach_buffer(&surface);
    clients[4].pump_accepted_image(&mut display, &mut state);
    assert_eq!(visible(&state), [f, b, c, d]);
    check_x(&mut display, &mut state, &mut clients, 4);
    role.destroy();
    clients[4].pump(&mut display, &mut state);
    assert_eq!(visible(&state), [a, b, c, d]);
    check_x(&mut display, &mut state, &mut clients, 0);
    // 其余角色、匿名缓冲和连接由本例作用域释放。
}
