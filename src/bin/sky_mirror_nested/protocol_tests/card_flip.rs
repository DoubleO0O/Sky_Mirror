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
