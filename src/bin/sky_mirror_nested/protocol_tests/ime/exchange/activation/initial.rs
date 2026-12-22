//! 真实 v2/v3 双端回执。引擎启动响应不能凭空启动客户端组合输入，
//! 也不能吞掉正文、删除、选区替换、真实的预编辑取消或激活握手。
use super::*;

mod choice;
mod selection;

fn enable(x: &mut Exchange, editor: &mut Editor, context: Option<(&str, i32, i32)>) -> u32 {
    editor.input.enable();
    if let Some((value, cursor, anchor)) = context {
        editor
            .input
            .set_surrounding_text(value.into(), cursor, anchor);
    }
    editor.input.commit();
    x.pump(editor);
    x.panel_events().done
}

fn empty(x: &mut Exchange, editor: &mut Editor, serial: u32) -> Vec<Edit> {
    x.method.set_preedit_string(String::new(), 0, 0);
    x.method.commit(serial);
    x.pump(editor);
    std::mem::take(&mut editor.app.events.ime_events.edits)
}

fn clear() -> Edit {
    Edit::Preedit(Some(String::new()), 0, 0)
}

#[test]
fn initial_empty_response_completes_handshake_without_starting_composition() {
    let mut x = late_panel();
    x.state.ime.start_policy = crate::linux_nested::ime::StartPolicy::Preedit;
    let mut app = x.editor();
    let serial = enable(&mut x, &mut app, Some(("", 0, 0)));
    x.key(&mut app);
    accept_keys(&mut x, &mut app);
    assert!(x.panel_events().grab.is_empty());
    // 旧代响应不能释放暂存按键。当前代第一个空状态只需要结束本批。
    assert!(empty(&mut x, &mut app, serial.wrapping_sub(1)).is_empty());
    assert!(x.panel_events().grab.is_empty());
    assert_eq!(empty(&mut x, &mut app, serial), [Edit::Done(1)]);
    assert_eq!(x.panel_events().grab, [(77, 45, 1), (78, 45, 0)]);
    assert!(app.app.events.key_edges.is_empty());
    app.input.set_surrounding_text(String::new(), 0, 0);
    app.input.commit();
    x.pump(&mut app);
    let updated = x.panel_events().done;
    assert_eq!(empty(&mut x, &mut app, updated), [Edit::Done(2)]);
    assert_eq!(x.panel_events().grab.len(), 2);
}

#[test]
fn preserve_clear_after_preedit_until_next_enable() {
    let mut x = Exchange::new();
    let mut app = x.editor();
    let serial = enable(&mut x, &mut app, Some(("", 0, 0)));
    x.method.set_preedit_string("中".into(), 3, 3);
    x.method.commit(serial);
    assert_eq!(
        empty(&mut x, &mut app, serial),
        [
            Edit::Preedit(Some("中".into()), 3, 3),
            Edit::Done(1),
            clear(),
            Edit::Done(1)
        ]
    );
    assert_eq!(empty(&mut x, &mut app, serial), [clear(), Edit::Done(1)]);
    app.input.disable();
    app.input.commit();
    x.pump(&mut app);
    let next = enable(&mut x, &mut app, Some(("", 0, 0)));
    assert!(empty(&mut x, &mut app, serial).is_empty());
    assert_eq!(empty(&mut x, &mut app, next), [Edit::Done(3)]);
}

#[test]
fn unknown_context_and_reported_selection_keep_the_explicit_preedit() {
    for context in [None, Some(("中文", 3, 0)), Some(("中文", 0, 3))] {
        let mut x = Exchange::new();
        let mut app = x.editor();
        let serial = enable(&mut x, &mut app, context);
        assert_eq!(
            empty(&mut x, &mut app, serial),
            [clear(), Edit::Done(1)],
            "{context:?}"
        );
    }
}

#[test]
fn invalid_surrounding_never_reuses_a_previous_empty_context() {
    // 同批覆盖与跨批失效都须在应用 commit 边界生效。不得向服务发送非法 UTF-8 偏移。
    for same_batch in [false, true] {
        let mut x = Exchange::new();
        let mut app = x.editor();
        app.input.enable();
        app.input.set_surrounding_text(String::new(), 0, 0);
        if !same_batch {
            app.input.commit();
            x.pump(&mut app);
        }
        let sent = x.panel_events().surrounding.len();
        app.input.set_surrounding_text("中".into(), 1, 0);
        app.input.commit();
        x.pump(&mut app);
        let serial = x.panel_events().done;
        assert_eq!(x.panel_events().surrounding.len(), sent);
        assert_eq!(
            empty(&mut x, &mut app, serial),
            [clear(), Edit::Done(if same_batch { 1 } else { 2 })]
        );
    }
}

#[test]
fn context_changes_only_at_commit_and_cursor_updates_preserve_known_empty() {
    let mut x = Exchange::new();
    let mut app = x.editor();
    enable(&mut x, &mut app, Some(("", 0, 0)));
    app.input.set_cursor_rectangle(5, 6, 1, 15);
    app.input.commit();
    x.pump(&mut app);
    let serial = x.panel_events().done;
    // 等待应用确认前，编辑器仍是上一份已提交的空上下文。
    app.input.set_surrounding_text("中".into(), 0, 3);
    x.pump(&mut app);
    assert_eq!(empty(&mut x, &mut app, serial), [Edit::Done(2)]);
    app.input.commit();
    x.pump(&mut app);
    let updated = x.panel_events().done;
    assert_eq!(empty(&mut x, &mut app, updated), [clear(), Edit::Done(3)]);
}

#[test]
fn old_response_cannot_reclassify_an_edited_field_as_a_new_empty_field() {
    let mut x = Exchange::new();
    let mut app = x.editor();
    let before = enable(&mut x, &mut app, Some(("有", 0, 3)));
    app.input.set_surrounding_text(String::new(), 0, 0);
    app.input.commit();
    x.pump(&mut app);
    // 同一轮激活允许在途响应，交付用文本对象当前的计数。
    assert_eq!(empty(&mut x, &mut app, before), [clear(), Edit::Done(2)]);
}

#[test]
fn valid_last_request_wins_and_late_response_does_not_replay_expired_keys() {
    let mut x = late_panel();
    x.state.ime.start_policy = crate::linux_nested::ime::StartPolicy::Preedit;
    let mut app = x.editor();
    app.input.enable();
    app.input.set_surrounding_text("中".into(), 1, 0);
    app.input.set_surrounding_text(String::new(), 0, 0);
    app.input.commit();
    x.pump(&mut app);
    let serial = x.panel_events().done;
    assert_eq!(x.panel_events().surrounding, [""]);
    x.key(&mut app);
    x.state
        .expire_activation(Instant::now() + Duration::from_secs(1));
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES);
    accept_keys(&mut x, &mut app);
    assert_eq!(empty(&mut x, &mut app, serial), [Edit::Done(1)]);
    assert!(x.panel_events().grab.is_empty());
    x.key(&mut app);
    assert_eq!(x.panel_events().grab, [(77, 45, 1), (78, 45, 0)]);
    assert_eq!(app.app.events.key_edges, X_EDGES);
    x.state.clear_host_focus();
    x.pump(&mut app);
    assert!(empty(&mut x, &mut app, serial).is_empty());
    assert_eq!(x.panel_events().grab.len(), 2);
}

#[test]
fn explicit_edits_and_hidden_cursor_are_not_initial_state() {
    for mode in ["commit", "delete", "hidden"] {
        let mut x = Exchange::new();
        let mut app = x.editor();
        let serial = enable(&mut x, &mut app, Some(("", 0, 0)));
        let mut expected = vec![];
        match mode {
            "commit" => {
                x.method.commit_string("你".into());
                expected.push(Edit::Commit(Some("你".into())));
            }
            "delete" => {
                x.method.delete_surrounding_text(0, 0);
                expected.push(Edit::Delete(0, 0));
            }
            _ => {}
        }
        let offset = if mode == "hidden" { -1 } else { 0 };
        x.method.set_preedit_string(String::new(), offset, offset);
        x.method.commit(serial);
        x.pump(&mut app);
        expected.extend([
            Edit::Preedit(Some(String::new()), offset, offset),
            Edit::Done(1),
        ]);
        assert_eq!(app.app.events.ime_events.edits, expected, "{mode}");
        app.app.events.ime_events.edits.clear();
        assert_eq!(empty(&mut x, &mut app, serial), [clear(), Edit::Done(1)]);
    }
}
