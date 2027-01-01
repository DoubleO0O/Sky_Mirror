//! 两场都先把 A 叠到 B 上，再切回 B，弹层只在栈稳定后创建。
use super::*;
use crate::core::workspace::SlotContent;

#[test]
fn covered_parent_repositions_before_returning_to_top() {
    exercise(Case::Covered);
}

#[test]
fn stack_outside_split_stays_out_of_reposition_fallback() {
    exercise(Case::Outside);
}

// 数字 2/3 用 Alt+Shift 移窗，1 与 J/K 只用 Alt。走与宿主相同的按放入口。
pub(super) fn shortcut(
    s: &mut NestedCompositor,
    d: &mut Display<NestedCompositor>,
    a: &mut TestClient,
    b: &mut TestClient,
    key: u32,
) {
    use KeyState::{Pressed, Released};
    let shift = matches!(key, XKB_KEY_2 | XKB_KEY_3);
    s.handle_keyboard_edge(XKB_KEY_ALT_L.into(), Pressed, || 42);
    if shift {
        s.handle_keyboard_edge(XKB_KEY_SHIFT_L.into(), Pressed, || 42);
    }
    s.handle_keyboard_edge(key.into(), Pressed, || 42);
    assert!(s.consumed_shortcuts.contains(&key));
    s.handle_keyboard_edge(key.into(), Released, || 42);
    if shift {
        s.handle_keyboard_edge(XKB_KEY_SHIFT_L.into(), Released, || 42);
    }
    s.handle_keyboard_edge(XKB_KEY_ALT_L.into(), Released, || 42);
    assert!(s.consumed_shortcuts.is_empty() && !s.modifiers.alt() && !s.modifiers.shift());
    assert!(s.seat.get_keyboard().unwrap().pressed_keys().is_empty());
    settle(a, d, s);
    settle(b, d, s);
}

pub(super) fn top(s: &NestedCompositor, members: [WindowId; 2], slot: u8, active: usize) {
    let core = &s.core.compositor;
    let ws = core.current_workspace().unwrap();
    assert_eq!(ws.layout, LayoutMode::Split);
    let target = ws.slots.iter().find(|p| p.id == slot).unwrap();
    let SlotContent::Stack(stack) = &target.content else {
        panic!("预期双窗栈");
    };
    assert_eq!(stack.windows, members);
    assert_eq!(stack.active, active);
    assert_eq!(ws.slot_window(slot), Some(members[active]));
    assert!(
        ws.slots
            .iter()
            .all(|p| p.id == slot || matches!(p.content, SlotContent::Empty))
    );
    let placed = s.current_placements();
    if slot == 1 {
        let id = members[active];
        assert_eq!((core.focus.slot, core.focus.window), (1, Some(id)));
        let rect = Rect {
            x: 408,
            y: 8,
            width: 384,
            height: 584,
        };
        assert_eq!(placed, [(1, id, rect)]);
    } else {
        assert_eq!(slot, 2);
        assert!(placed.is_empty() && core.focus.window.is_none());
    }
}

pub(super) fn flip(
    s: &NestedCompositor,
    members: [WindowId; 2],
    direction: StackCycleDirection,
    active: usize,
) {
    top(s, members, 1, active);
    let outcome = s.core.last_stack_cycle().unwrap();
    assert_eq!(
        (outcome.slot, outcome.stack_len, outcome.new_index),
        (1, 2, active)
    );
    assert_eq!(
        (outcome.from_window, outcome.to_window),
        (members[1 - active], members[active])
    );
    assert_eq!(outcome.direction, direction);
}

// 先移走 B，A 回到单窗，校焦后第二个移动键才会移走 A。
pub(super) fn separated(s: &NestedCompositor, [b, a]: [WindowId; 2]) {
    let core = &s.core.compositor;
    let ws = core.current_workspace().unwrap();
    assert_eq!(ws.layout, LayoutMode::Split);
    assert_eq!((core.focus.slot, core.focus.window), (1, Some(a)));
    for (id, expected) in [(1, a), (2, b)] {
        let slot = ws.slots.iter().find(|slot| slot.id == id).unwrap();
        assert!(matches!(slot.content, SlotContent::Single(w) if w == expected));
    }
    let placed = s.current_placements();
    assert_eq!(placed.len(), 1);
    assert_eq!((placed[0].0, placed[0].1), (1, a));
}
