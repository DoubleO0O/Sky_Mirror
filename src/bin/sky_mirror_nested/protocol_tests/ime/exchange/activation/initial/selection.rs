//! 真实协议连接只核对应用实收事件。Firefox 的 DOM 和选区仍须来宾实测。
//! 每例的服务、编辑器和连接都由独立夹具在作用域结束时回收。
use super::*;

#[test]
fn reentering_nonempty_text_at_a_collapsed_cursor_does_not_start_a_composition() {
    // 失焦前整段或尾部被选中。重新聚焦时应用只报告相同偏移，不能沿用旧选区。
    for (value, caret) in [("你好吗世界abc", 0), ("sel821abc", 6), ("有", 3)] {
        let mut x = Exchange::new();
        let mut app = x.editor();
        let old = enable(&mut x, &mut app, Some((value, caret, value.len() as i32)));
        x.state.clear_host_focus();
        x.pump(&mut app);
        assert!(app.app.events.enter_serial.is_none());
        x.state.restore_host_focus();
        x.pump(&mut app);
        assert!(app.app.events.enter_serial.is_some());

        // 同一次应用提交前重复设置上下文，与来宾重新进入输入框时的顺序相同。
        app.input.enable();
        for _ in 0..2 {
            app.input.set_surrounding_text(value.into(), caret, caret);
            app.input.set_text_change_cause(text::ChangeCause::Other);
        }
        app.input.set_cursor_rectangle(89, 161, 0, 48);
        app.input.commit();
        x.pump(&mut app);
        let current = x.panel_events().done;
        assert_ne!(current, old);
        assert_eq!(
            x.panel_events().surrounding.last().map(String::as_str),
            Some(value)
        );

        // 第一批只有默认预编辑，第二批连预编辑请求也没有。旧实现会在第一个
        // done 前多发空 preedit。两批都必须以本编辑器的提交计数结束。
        x.method.set_preedit_string(String::new(), 0, 0);
        x.method.commit(current);
        x.pump(&mut app);
        app.input.set_surrounding_text(value.into(), caret, caret);
        app.input.commit();
        x.pump(&mut app);
        let updated = x.panel_events().done;
        assert_ne!(updated, current);
        x.method.commit(updated);
        x.pump(&mut app);
        assert_eq!(
            app.app.events.ime_events.edits,
            [Edit::Done(2), Edit::Done(3)],
            "重新进入时的偏移 {caret}"
        );
        assert!(x.panel_events().grab.is_empty());
        assert!(app.app.events.key_edges.is_empty());
    }
}

#[test]
fn another_editors_composition_and_stale_response_cannot_spoil_a_fresh_default() {
    let mut x = Exchange::new();
    let mut first = x.editor();
    let old = enable(&mut x, &mut first, Some(("首", 3, 3)));
    x.method.set_preedit_string("旧".into(), 3, 3);
    x.method.commit(old);
    x.pump(&mut first);
    assert_eq!(
        std::mem::take(&mut first.app.events.ime_events.edits),
        [Edit::Preedit(Some("旧".into()), 3, 3), Edit::Done(1)]
    );

    // 旧客户端曾经组合，第二个客户端没有。旧代提交不得投给任何一方，
    // 也不能把新代的第一次默认应答变成取消先前组合的操作。
    let mut next = x.editor();
    let now = enable(&mut x, &mut next, Some(("正文abc", 6, 6)));
    assert_ne!(now, old);
    x.method.set_preedit_string("迟".into(), 3, 3);
    x.method.commit(old);
    assert_eq!(empty(&mut x, &mut next, now), [Edit::Done(1)]);
    x.pump(&mut first);
    assert!(first.app.events.ime_events.edits.is_empty());
}

#[test]
fn last_pending_preedit_wins_but_a_committed_composition_still_needs_a_clear() {
    let mut x = Exchange::new();
    let mut app = x.editor();
    let serial = enable(&mut x, &mut app, Some(("正文abc", 6, 6)));

    // 第一批的非空值在提交前已被覆盖。第二批的非空值真正交付，第三批必须显式清空。
    // 三批只分发一次，区别在服务的 commit 边界，与显示帧或服务请求次数无关。
    x.method.set_preedit_string("暂".into(), 3, 3);
    x.method.set_preedit_string(String::new(), 0, 0);
    x.method.commit(serial);
    x.method.set_preedit_string(String::new(), 0, 0);
    x.method.set_preedit_string("中".into(), 3, 3);
    x.method.commit(serial);
    assert_eq!(
        empty(&mut x, &mut app, serial),
        [
            Edit::Done(1),
            Edit::Preedit(Some("中".into()), 3, 3),
            Edit::Done(1),
            clear(),
            Edit::Done(1),
        ]
    );
}

#[test]
fn default_preedit_cannot_hide_a_commit_or_deletion_in_the_same_batch() {
    for insertion in [true, false] {
        let mut x = Exchange::new();
        let mut app = x.editor();
        let serial = enable(&mut x, &mut app, Some(("正文abc", 6, 6)));
        let edit = if insertion {
            x.method.commit_string("新".into());
            Edit::Commit(Some("新".into()))
        } else {
            // 光标位于两个汉字之后，向前删除一个完整汉字的 UTF-8 字节。
            x.method.delete_surrounding_text(3, 0);
            Edit::Delete(3, 0)
        };
        assert_eq!(
            empty(&mut x, &mut app, serial),
            [edit, clear(), Edit::Done(1)]
        );
        // 同代已发生实质编辑，随后独立清空仍要原样交付。
        assert_eq!(empty(&mut x, &mut app, serial), [clear(), Edit::Done(1)]);
    }
}

#[test]
fn only_committed_context_can_end_the_initial_collapsed_cursor_state() {
    // 同批覆盖尚未生效的选区无妨，已提交的选区、未知或无效偏移则不能
    // 在同一次启用中靠下一份有效文本恢复初始状态。每个分支独立建立连接。
    for (first, keep_initial) in [
        (Some((3, 3)), true),
        (Some((6, 0)), false),
        (Some((1, 1)), false),
        (None, false),
    ] {
        let mut x = Exchange::new();
        let mut app = x.editor();
        let before = enable(&mut x, &mut app, first.map(|(c, a)| ("正文abc", c, a)));
        app.input.set_surrounding_text("正文abc".into(), 6, 9);
        app.input.set_surrounding_text("正文abc".into(), 6, 6);
        app.input.commit();
        x.pump(&mut app);
        let latest = x.panel_events().done;
        assert_ne!(latest, before);

        // 同代旧序号仍可应答，应用侧两批均使用最新提交计数。清空一次后
        // 仍处于默认状态的场合，再次确认也不应凭空发起组合。
        for serial in [before, latest] {
            let edits = empty(&mut x, &mut app, serial);
            if keep_initial {
                assert_eq!(edits, [Edit::Done(2)], "{first:?}");
            } else {
                assert_eq!(edits, [clear(), Edit::Done(2)], "{first:?}");
            }
        }
    }
}
