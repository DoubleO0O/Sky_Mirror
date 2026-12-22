//! 在撤权通知先后两个位置核对同键释放。后者仅模拟拒绝交付的边界，
//! 不表示真实用户能在同步刷新帮助遮罩的调用中插入一次点击。
use super::*;

/// 两个客户端、键盘和输入法连接都随各自的 Exchange 销毁。
fn click_during_revocation(notify_first: bool) {
    let mut x = late_panel();
    x.state.config.animation.enabled = false;
    alt(&mut x.state, XKB_KEY_G);
    let mut next = x.editor();
    let mut old = x.editor();
    x.pump(&mut next);
    x.activate(&mut old);

    // 仅有 X↓X↑ 不产生待撤销释放。再按住同码，取消时必须保留最后一次按下的归属。
    let code = 45u32 + 8;
    x.key(&mut old);
    x.state.dispatch_key(code.into(), KeyState::Pressed, 79);
    x.pump(&mut old);
    assert!(x.state.ime.has_held_keys());
    assert!(old.app.events.key_edges.is_empty());
    assert!(x.panel_events().grab.is_empty());

    x.state.move_pointer((100., 100.).into(), 80);
    x.state.help_visible = true;
    if notify_first {
        // 正控沿用正常帮助遮罩的调用顺序，先整批取消，再切换格位。
        x.state.refresh_text_focus();
        assert!(!x.state.ime.has_held_keys());
    }
    // 另一组仅置拒绝标记，保留完整原队列给跨格处理入口。不能提前抽走
    // 末尾的 X↓，否则取消较早的 X↑ 时可能抹去仍欠的释放。
    x.state.bar_pointer_button(83, ButtonState::Pressed);
    x.state.bar_pointer_button(84, ButtonState::Released);
    x.state.help_visible = false;
    x.state.refresh_text_focus();
    x.pump(&mut old);
    x.pump(&mut next);
    assert!(old.app.events.enter_serial.is_none());
    assert!(next.app.events.enter_serial.is_some());
    assert!(!x.state.ime.has_held_keys());
    assert!(old.app.events.key_edges.is_empty());

    x.activate(&mut next);
    accept_keys(&mut x, &mut next);
    x.state.dispatch_key(code.into(), KeyState::Released, 85);
    x.pump(&mut next);
    assert!(
        next.app.events.key_edges.is_empty(),
        "旧键的孤立释放泄漏到新编辑器 {:?}",
        next.app.events.key_edges
    );
    assert!(x.panel_events().grab.is_empty());

    // 真正属于新焦点的同码按放仍须完整交给新抓取。
    x.state.dispatch_key(code.into(), KeyState::Pressed, 86);
    x.state.dispatch_key(code.into(), KeyState::Released, 87);
    x.pump(&mut next);
    x.pump(&mut old);
    assert_eq!(x.panel_events().grab, [(86, 45, 1), (87, 45, 0)]);
    assert!(old.app.events.key_edges.is_empty());
    assert!(next.app.events.key_edges.is_empty());
}

#[test]
fn prior_text_revocation_keeps_the_last_same_code_release() {
    click_during_revocation(true);
}

#[test]
fn refused_click_fallback_keeps_the_last_same_code_release() {
    click_during_revocation(false);
}
