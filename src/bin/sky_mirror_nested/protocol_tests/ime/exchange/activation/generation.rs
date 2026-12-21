//! 使用原 Seat 入口和两个真实的协议端点，按确定的请求顺序复现跨代交接。
//! 不通过睡眠制造时序，也不把受控的暂停回调当作一次真实的内核 VT 往返。
use super::*;

fn ready_preedit(x: &mut Exchange, app: &mut Editor, serial: u32) {
    x.method.set_preedit_string("".into(), 0, 0);
    x.method.commit(serial);
    x.pump(app);
}

/// A 在 B 已经启用后才处理先前的 deactivate。只销毁 A 的抓取，
/// 不能借此授权旧对象接收 B 的按键，也不能终止 B 等待新服务响应的事务。
fn delayed_retirement(press_before_release: bool) {
    let mut x = late_panel();
    x.state.ime.start_policy = crate::linux_nested::ime::StartPolicy::Preedit;
    alt(&mut x.state, XKB_KEY_G);
    let mut first = x.editor();
    let old = x.activate(&mut first);
    accept_keys(&mut x, &mut first);
    ready_preedit(&mut x, &mut first, old);

    // 故意暂不响应旧窗口失焦。留着代理，先收完过渡期内可能错投给它的事件。
    let mut second = x.editor();
    x.pump(&mut first);
    assert_eq!(first.app.events.ime_events.leave, [first.surface.clone()]);
    assert_eq!(x.panel_events().deactivated, 1);
    let fresh = x.activate(&mut second);
    assert_ne!(old, fresh);
    if press_before_release {
        x.key(&mut second);
        assert!(x.panel_events().grab.is_empty(), "旧抓取收到了新窗口的键");
        assert!(second.app.events.key_edges.is_empty());
    }

    x.grab.take().unwrap().release();
    x.pump(&mut second);
    if !press_before_release {
        x.key(&mut second);
    }
    assert!(
        second.app.events.key_edges.is_empty(),
        "销毁上一代抓取错误地把新窗口首键交给了应用"
    );
    assert!(x.panel_events().grab.is_empty());

    // 清掉旧键图凭据，保证下面的断言确实观察到新抓取。旧 serial 和新 grab
    // 都不能替代新一轮有效的预编辑响应，只有二者同代后才能交付暂存序列。
    assert!(x.panel.events.ime_events.map.take().is_some());
    accept_keys(&mut x, &mut second);
    ready_preedit(&mut x, &mut second, old);
    assert!(x.panel_events().grab.is_empty());
    assert!(second.app.events.key_edges.is_empty());
    assert!(second.app.events.ime_events.edits.is_empty());
    ready_preedit(&mut x, &mut second, fresh);
    x.pump(&mut first);
    assert_eq!(x.panel_events().grab, [(77, 45, 1), (78, 45, 0)]);
    assert!(first.app.events.key_edges.is_empty());
    assert!(second.app.events.key_edges.is_empty());
}

#[test]
fn retiring_previous_grab_keeps_the_new_editors_held_edges() {
    delayed_retirement(true);
}

#[test]
fn retiring_previous_grab_does_not_disarm_the_next_press() {
    delayed_retirement(false);
}

/// 首次按下只给了旧抓取。上一输入源在放开这个键前消失，故意不伪造物理 up。
/// 随后的真实同码按下必须取代旧的释放债，无论它是立刻转发，还是先暂存再回退。
fn same_code_after_revocation(revoke: fn(&mut NestedCompositor), disconnect: bool) {
    let mut x = late_panel();
    let mut app = x.editor();
    x.activate(&mut app);
    accept_keys(&mut x, &mut app);
    let code = 45u32 + 8;
    x.state.dispatch_key(code.into(), KeyState::Pressed, 71);
    x.pump(&mut app);
    assert_eq!(x.panel_events().grab, [(71, 45, 1)]);
    assert!(app.app.events.key_edges.is_empty());

    revoke(&mut x.state);
    x.pump(&mut app);
    assert_eq!(app.app.events.ime_events.leave, [app.surface.clone()]);
    x.grab.take().unwrap().release();
    x.pump(&mut app);
    x.state.restore_host_focus();
    x.pump(&mut app);
    assert_eq!(app.app.events.ime_events.enter.len(), 2);
    x.activate(&mut app);

    // 新一代先只送 down。必须在旧服务已经退出或应用已 disable 后，
    // 从普通 wl_keyboard 看到这次回退，不能用下一次输入才触发它。
    x.state.dispatch_key(code.into(), KeyState::Pressed, 81);
    x.pump(&mut app);
    assert!(app.app.events.key_edges.is_empty());
    assert_eq!(x.panel_events().grab, [(71, 45, 1)]);
    if disconnect {
        disconnect_panel(&mut x);
    } else {
        app.input.disable();
        app.input.commit();
    }
    app.app.pump(&mut x.display, &mut x.state);
    assert_eq!(
        app.app.events.key_edges,
        [(45, wl_keyboard::KeyState::Pressed)]
    );

    // 这次 up 对应应用实收的新 down。如果旧债未在新按下时退休，就只剩孤立的 down。
    x.state.dispatch_key(code.into(), KeyState::Released, 82);
    app.app.pump(&mut x.display, &mut x.state);
    assert_eq!(app.app.events.key_edges, X_EDGES, "旧代撤权吞掉了新释放");
}

#[test]
fn repeated_code_after_revocation_keeps_its_release_on_disconnect() {
    same_code_after_revocation(NestedCompositor::clear_host_focus, true);
}

#[cfg(feature = "smithay-session")]
#[test]
fn resumed_same_code_press_keeps_its_release_after_disable() {
    // 经独立会话实际的暂停入口清理 XKB。内部复位不能充当恢复后的物理 release。
    same_code_after_revocation(NestedCompositor::pause_seat, false);
}

/// 推进合成器时钟而不延迟发键。没有抓取时只回退给仍然拥有焦点的应用。
#[test]
fn expired_edges_are_delivered_only_once_even_when_the_grab_arrives_late() {
    let mut x = late_panel();
    let mut app = x.editor();
    x.activate(&mut app);
    x.key(&mut app);
    assert!(app.app.events.key_edges.is_empty());
    let future = Instant::now() + Duration::from_secs(1);
    x.state.expire_activation(future);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES);
    x.state.expire_activation(future);
    accept_keys(&mut x, &mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES);
    assert!(x.panel_events().grab.is_empty());
}

/// 同代新抓取已到而引擎未应答，超时只结束暂存，不能绕过现有按放归属。
#[test]
fn a_fresh_grab_keeps_its_held_press_across_the_engine_deadline() {
    let mut x = late_panel();
    x.state.ime.start_policy = crate::linux_nested::ime::StartPolicy::Preedit;
    let mut app = x.editor();
    let serial = x.activate(&mut app);
    accept_keys(&mut x, &mut app);
    x.state.dispatch_key(53u32.into(), KeyState::Pressed, 71);
    x.pump(&mut app);
    assert!(x.panel_events().grab.is_empty());
    x.state
        .expire_activation(Instant::now() + Duration::from_secs(1));
    ready_preedit(&mut x, &mut app, serial);
    x.state.dispatch_key(53u32.into(), KeyState::Released, 72);
    x.pump(&mut app);
    assert!(app.app.events.key_edges.is_empty());
    assert_eq!(x.panel_events().grab, [(71, 45, 1), (72, 45, 0)]);
}

/// 持久抓取可以跨代复用，但必须有这一代的响应。到期不能给旧对象新权限。
#[test]
fn a_retained_grab_needs_this_editors_response_even_after_expiry() {
    let mut x = late_panel();
    x.state.ime.start_policy = crate::linux_nested::ime::StartPolicy::Preedit;
    alt(&mut x.state, XKB_KEY_G);
    let mut first = x.editor();
    let old = x.activate(&mut first);
    accept_keys(&mut x, &mut first);
    ready_preedit(&mut x, &mut first, old);
    let mut second = x.editor();
    let fresh = x.activate(&mut second);
    x.key(&mut second);
    x.state
        .expire_activation(Instant::now() + Duration::from_secs(1));
    x.pump(&mut second);
    assert!(
        x.panel_events().grab.is_empty(),
        "到期把首键交给了上一个抓取"
    );
    assert_eq!(second.app.events.key_edges, X_EDGES);
    ready_preedit(&mut x, &mut second, old);
    x.key(&mut second);
    assert!(x.panel_events().grab.is_empty());
    assert_eq!(second.app.events.key_edges, X_EDGES.repeat(2));
    ready_preedit(&mut x, &mut second, fresh);
    x.key(&mut second);
    assert_eq!(x.panel_events().grab, [(77, 45, 1), (78, 45, 0)]);
    assert_eq!(second.app.events.key_edges, X_EDGES.repeat(2));
}

/// 编辑器资源与键盘焦点各有生命周期。只销毁文本对象时，原窗口依旧可以收键。
#[test]
fn destroying_the_active_text_keeps_the_same_keyboard_delivery() {
    for held_down in [false, true] {
        let mut x = late_panel();
        let mut app = x.editor();
        x.activate(&mut app);
        if held_down {
            x.state.dispatch_key(53u32.into(), KeyState::Pressed, 77);
        } else {
            x.key(&mut app);
        }
        app.input.destroy();
        x.pump(&mut app);
        if held_down {
            x.state.dispatch_key(53u32.into(), KeyState::Released, 78);
            x.pump(&mut app);
        }
        assert_eq!(app.app.events.key_edges, X_EDGES, "held_down={held_down}");
        accept_keys(&mut x, &mut app);
        assert!(x.panel_events().grab.is_empty());
    }
}

/// 敏感属性和重启在同一批时，前一上下文的字符不能写入新字段或转给服务。
#[test]
fn switching_to_password_cancels_held_text_and_its_pending_release() {
    for enable in [false, true] {
        let mut x = late_panel();
        let mut app = x.editor();
        x.activate(&mut app);
        x.state.dispatch_key(53u32.into(), KeyState::Pressed, 77);
        if enable {
            app.input.enable();
        }
        app.input
            .set_content_type(ContentHint::empty(), ContentPurpose::Password);
        app.input.commit();
        x.pump(&mut app);
        accept_keys(&mut x, &mut app);
        x.state.dispatch_key(53u32.into(), KeyState::Released, 78);
        x.pump(&mut app);
        assert!(app.app.events.key_edges.is_empty(), "enable={enable}");
        x.key(&mut app);
        assert_eq!(app.app.events.key_edges, X_EDGES);
        assert!(x.panel_events().grab.is_empty());
    }
}
