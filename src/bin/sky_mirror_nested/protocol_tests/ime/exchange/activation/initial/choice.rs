//! 用真实的 v2 服务和 v3 编辑器检查选词后的两笔事务。IBus 给出上屏后会
//! 紧接着清空预编辑。Firefox 将单独的空预编辑解释为一轮新的组合输入。
use super::*;

fn composed(context: Option<(&str, i32, i32)>) -> (Exchange, Editor, u32) {
    let mut x = Exchange::new();
    let mut app = x.editor();
    let serial = enable(&mut x, &mut app, context);
    x.method.set_preedit_string("好".into(), 3, 3);
    x.method.commit(serial);
    x.pump(&mut app);
    assert_eq!(
        std::mem::take(&mut app.app.events.ime_events.edits),
        [Edit::Preedit(Some("好".into()), 3, 3), Edit::Done(1)]
    );
    (x, app, serial)
}

fn insert() -> Edit {
    Edit::Commit(Some("好".into()))
}

fn accept(x: &Exchange, serial: u32) {
    x.method.commit_string("好".into());
    x.method.commit(serial);
}

#[test]
fn uncommitted_editor_transitions_do_not_change_how_a_choice_is_delivered() {
    for case in ["enable", "disable", "selection", "invalid", "password"] {
        let (mut x, mut app, serial) = composed(Some(("", 0, 0)));
        match case {
            "enable" => app.input.enable(),
            "disable" => app.input.disable(),
            "selection" => app.input.set_surrounding_text("文".into(), 0, 3),
            "invalid" => app.input.set_surrounding_text("文".into(), 1, 0),
            _ => app
                .input
                .set_content_type(ContentHint::empty(), ContentPurpose::Password),
        }
        x.pump(&mut app);
        // 未 commit 的 v3 请求不能抢先撤销服务，但失去了合并的依据。
        assert_eq!(x.panel_events().deactivated, 0);
        accept(&x, serial);
        assert_eq!(
            empty(&mut x, &mut app, serial),
            [insert(), Edit::Done(1), clear(), Edit::Done(1)],
            "{case}"
        );
        app.input.commit();
        x.pump(&mut app);
        if matches!(case, "disable" | "password") {
            assert_eq!(x.panel_events().deactivated, 1);
            assert!(empty(&mut x, &mut app, serial).is_empty());
        }
    }
}

#[test]
fn accepted_insertion_is_settled_once_even_if_the_method_is_destroyed_next() {
    let (mut x, mut app, serial) = composed(Some(("", 0, 0)));
    accept(&x, serial);
    // 第二笔只有 setter，方法销毁前并未提交，不能凭这个请求补出空预编辑。
    x.method.set_preedit_string(String::new(), 0, 0);
    x.method.destroy();
    x.pump(&mut app);
    x.key(&mut app);
    assert_eq!(app.app.events.ime_events.edits, [insert(), Edit::Done(1)]);
    assert_eq!(app.app.events.key_edges, X_EDGES);
}

#[test]
fn choice_cannot_continue_into_a_new_activation_of_the_same_editor() {
    for case in ["disable", "blur", "switch"] {
        let (mut x, mut app, old) = composed(Some(("", 0, 0)));
        accept(&x, old);
        x.method.set_preedit_string(String::new(), 0, 0);
        x.pump(&mut app);
        assert_eq!(
            std::mem::take(&mut app.app.events.ime_events.edits),
            [insert(), Edit::Done(1)]
        );
        let mut other = None;
        match case {
            "disable" => {
                app.input.disable();
                app.input.commit();
                x.pump(&mut app);
            }
            "blur" => {
                x.state.clear_host_focus();
                x.pump(&mut app);
                x.state.restore_host_focus();
                x.pump(&mut app);
            }
            _ => {
                let mut next = x.editor();
                x.activate(&mut next);
                x.method.commit(old);
                x.pump(&mut next);
                assert!(next.app.events.ime_events.edits.is_empty());
                alt(&mut x.state, XKB_KEY_1);
                x.pump(&mut app);
                other = Some(next);
            }
        }
        let now = enable(&mut x, &mut app, Some(("好", 3, 3)));
        assert_ne!(now, old);
        x.method.commit(old);
        x.pump(&mut app);
        assert!(app.app.events.ime_events.edits.is_empty(), "{case}");
        let seq = if case == "disable" { 3 } else { 2 };
        accept(&x, now);
        assert_eq!(
            empty(&mut x, &mut app, now),
            [insert(), Edit::Done(seq), clear(), Edit::Done(seq)],
            "{case}"
        );
        if let Some(mut next) = other {
            x.pump(&mut next);
            assert!(next.app.events.ime_events.edits.is_empty());
        }
    }
}

#[test]
fn choice_closes_preedit_in_the_insertion_batch_and_preserves_both_done_events() {
    // 既有正文以及预编辑期间的光标更新均不能阻止正确匹配。
    for context in [("", 0, 0), ("前", 3, 3)] {
        let (mut x, mut app, _) = composed(Some(context));
        app.input.set_cursor_rectangle(5, 6, 1, 15);
        app.input.commit();
        x.pump(&mut app);
        let serial = x.panel_events().done;
        accept(&x, serial);
        assert_eq!(
            empty(&mut x, &mut app, serial),
            [insert(), clear(), Edit::Done(2), Edit::Done(2)],
            "{context:?}"
        );
        // 没有新的预编辑，第二次上屏不应再次进入合并路径。
        accept(&x, serial);
        assert_eq!(
            empty(&mut x, &mut app, serial),
            [insert(), Edit::Done(2), clear(), Edit::Done(2)]
        );
    }
}

#[test]
fn choices_do_not_cross_selection_or_unknown_context() {
    for context in [None, Some(("前", 3, 0)), Some(("前", 1, 1))] {
        let (mut x, mut app, serial) = composed(context);
        accept(&x, serial);
        assert_eq!(
            empty(&mut x, &mut app, serial),
            [insert(), Edit::Done(1), clear(), Edit::Done(1)],
            "{context:?}"
        );
    }
}

#[test]
fn lone_choice_completes_in_this_dispatch_even_without_another_request() {
    let (mut x, mut app, serial) = composed(Some(("", 0, 0)));
    accept(&x, serial);
    // 仅一次服务分发再直接收包，不能依赖下一轮事件或下一次空预编辑。
    x.panel.pump(&mut x.display, &mut x.state);
    x.display
        .backend()
        .flush(Some(app.app.server_id.clone()))
        .unwrap();
    app.app.receive_pending();
    assert_eq!(
        std::mem::take(&mut app.app.events.ime_events.edits),
        [insert(), Edit::Done(1)]
    );
    assert_eq!(empty(&mut x, &mut app, serial), [clear(), Edit::Done(1)]);
}

#[test]
fn a_different_serial_or_interleaved_request_preserves_independent_edits() {
    for case in [
        "bare",
        "hidden",
        "twice",
        "other-preedit",
        "delete",
        "earlier",
        "future",
        "release",
        "vk",
        "vk-after-clear",
        "empty-commit",
        "double-insert",
        "split-setter",
    ] {
        let (mut x, mut app, serial) = composed(Some(("", 0, 0)));
        let vk = x.virtual_keyboard();
        app.input.set_cursor_rectangle(12, 7, 2, 18);
        app.input.commit();
        x.pump(&mut app);
        let current = x.panel_events().done;
        assert_ne!(serial, current);
        let mut want = vec![insert(), Edit::Done(2)];
        if case == "double-insert" {
            x.method.commit_string("原".into());
        }
        if case == "empty-commit" {
            x.method.commit_string(String::new());
            x.method.commit(current);
            want[0] = Edit::Commit(Some(String::new()));
        } else {
            accept(&x, current);
        }
        match case {
            "release" => x.grab.take().unwrap().release(),
            "vk" => vk.modifiers(0, 0, 0, 0),
            "other-preedit" => x.method.set_preedit_string("换".into(), 3, 3),
            "delete" => {
                x.method.delete_surrounding_text(0, 0);
                want.push(Edit::Delete(0, 0));
            }
            "twice" => x.method.set_preedit_string(String::new(), 0, 0),
            _ => {}
        }
        let cursor = if case == "hidden" { -1 } else { 0 };
        if case != "bare" {
            x.method.set_preedit_string(String::new(), cursor, cursor);
            if case == "split-setter" {
                x.pump(&mut app);
            }
        }
        if case == "vk-after-clear" {
            vk.modifiers(0, 0, 0, 0);
        }
        x.method.commit(match case {
            "earlier" => serial,
            "future" => current.wrapping_add(1),
            _ => current,
        });
        x.pump(&mut app);
        if case != "future" {
            if case != "bare" {
                want.push(Edit::Preedit(Some(String::new()), cursor, cursor));
            }
            want.push(Edit::Done(2));
        }
        assert_eq!(app.app.events.ime_events.edits, want, "{case}");
    }
}
