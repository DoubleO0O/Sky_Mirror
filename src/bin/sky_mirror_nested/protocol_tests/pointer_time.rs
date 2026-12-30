//! 从真实协议流核对时间与坐标。宿主边沿由夹具提供，不需要真实桌面。
use super::*;
use smithay::utils::{Clock, Monotonic};
use wl_pointer::Event::{Frame, Motion};

// 对未带时间、也没有宿主积压的调用，实际采样必须位于调用前后的同钟区间。
// 用模差覆盖 u32 回绕，允许合法零值和同毫秒事件，不等待时钟跳变。
pub(super) fn during_retarget(action: impl FnOnce()) -> (u32, u32) {
    let clock = Clock::<Monotonic>::new();
    let before = clock.now().as_millis();
    action();
    (before, clock.now().as_millis())
}

pub(super) fn assert_in_interval(time: u32, (before, after): (u32, u32)) {
    assert!(
        time.wrapping_sub(before) <= after.wrapping_sub(before),
        "重命中时间 {time} 不在单调时钟区间 {before}..={after}"
    );
}

#[test]
fn idle_retarget_uses_input_clock_and_keeps_explicit_zero() {
    let (mut d, mut s, [mut a, mut b], _windows) = split_pointer_windows();
    let interval = during_retarget(|| s.sync_pointer_focus());
    s.handle_pointer_motion((110., 120.).into(), 0);
    a.sync_frames(&mut d, &mut s);
    b.sync_frames(&mut d, &mut s);
    let events = &a.events.pointer_events;
    let [
        Motion {
            time,
            surface_x: 92.,
            surface_y: 112.,
        },
        Frame,
        Motion {
            time: 0,
            surface_x: 102.,
            surface_y: 112.,
        },
        Frame,
    ] = events.as_slice()
    else {
        panic!("同面重命中和真实移动应各自闭帧 {events:?}")
    };
    assert_in_interval(*time, interval);
    assert!(b.events.pointer_events.is_empty());
}

#[test]
fn idle_resize_retargets_the_same_surface_on_the_input_clock() {
    let (mut d, mut s, [mut a, mut b], _windows) = split_pointer_windows();
    s.handle_pointer_motion((600., 120.).into(), 810);
    for client in [&mut a, &mut b] {
        client.sync_frames(&mut d, &mut s);
        client.events.pointer_events.clear();
    }
    let interval = during_retarget(|| s.resize_host((900, 600).into()));
    s.resize_host((900, 600).into());
    s.handle_pointer_motion((600., 120.).into(), 813);
    a.sync_frames(&mut d, &mut s);
    b.sync_frames(&mut d, &mut s);
    let events = &b.events.pointer_events;
    let [
        Motion {
            time,
            surface_x: 142.,
            surface_y: 112.,
        },
        Frame,
        Motion {
            time: 813,
            surface_x: 142.,
            surface_y: 112.,
        },
        Frame,
    ] = events.as_slice()
    else {
        panic!("原点改变只应生成一次重命中 {events:?}")
    };
    assert_in_interval(*time, interval);
    assert!(a.events.pointer_events.is_empty());
}

use crate::host::tests::scripted;
use smithay::reexports::winit::platform::pump_events::PumpStatus;

fn resize() -> WinitEvent {
    WinitEvent::Resized {
        size: (900, 600).into(),
        scale_factor: 1.0,
    }
}

#[test]
fn queued_resize_retains_arrival_time_and_consumes_no_duplicate_frame() {
    let (mut d, mut s, [mut a, mut b], _windows) = split_pointer_windows();
    s.handle_pointer_motion((600., 120.).into(), 810);
    for client in [&mut a, &mut b] {
        client.sync_frames(&mut d, &mut s);
        client.events.pointer_events.clear();
    }
    s.retarget_time = scripted(&[811, 812, 999]);
    let mut queue = s.retarget_time.queue();
    assert!(queue.pump(|q| {
        q.push(resize());
        q.push(resize());
        PumpStatus::Continue
    }));
    assert_eq!(s.retarget_time.millis(), 811);
    let mut seen = Vec::new();
    let action = queue
        .dispatch(
            true,
            |_| unreachable!(),
            |event| {
                s.handle_host_event(event);
                seen.push(s.retarget_time.millis());
            },
        )
        .unwrap();
    assert!(matches!(action, PostAction::Continue));
    assert_eq!(seen, [811, 812]);
    assert_eq!(s.retarget_time.millis(), 999);
    s.handle_pointer_motion((600., 120.).into(), 813);
    a.sync_frames(&mut d, &mut s);
    b.sync_frames(&mut d, &mut s);
    assert!(a.events.pointer_events.is_empty());
    assert!(
        matches!(
            b.events.pointer_events.as_slice(),
            [
                Motion {
                    time: 811,
                    surface_x: 142.,
                    surface_y: 112.
                },
                Frame,
                Motion {
                    time: 813,
                    surface_x: 142.,
                    surface_y: 112.
                },
                Frame
            ]
        ),
        "{:?}",
        b.events.pointer_events
    );
}

#[test]
fn dispatch_and_other_sources_use_current_head_and_idle_time_in_order() {
    for first in [861, 0] {
        let (mut d, mut s, [mut a, mut b], _windows) = split_pointer_windows();
        s.retarget_time = scripted(&[first, 862, 863]);
        let mut queue = s.retarget_time.queue();
        assert!(queue.pump(|q| {
            q.push(WinitEvent::Redraw);
            q.push(WinitEvent::Redraw);
            PumpStatus::Continue
        }));
        // 模拟异源先于已泵送的宿主队列运行。显式真值不得覆盖队首。
        s.sync_pointer_focus();
        s.handle_pointer_motion((110., 120.).into(), 509);
        s.sync_pointer_focus();
        let _ = queue
            .dispatch(
                true,
                |_| unreachable!(),
                |event| {
                    s.handle_host_event(event);
                    s.sync_pointer_focus();
                },
            )
            .unwrap();
        s.sync_pointer_focus();
        a.sync_frames(&mut d, &mut s);
        b.sync_frames(&mut d, &mut s);
        let events = &a.events.pointer_events;
        assert!(
            matches!(events.as_slice(),[
            Motion{time:head,surface_x:92.,surface_y:112.},Frame,
            Motion{time:509,surface_x:102.,surface_y:112.},Frame,
            Motion{time:saved,surface_x:102.,surface_y:112.},Frame,
            Motion{time:current,surface_x:102.,surface_y:112.},Frame,
            Motion{time:862,surface_x:102.,surface_y:112.},Frame,
            Motion{time:863,surface_x:102.,surface_y:112.},Frame
        ] if (*head,*saved,*current)==(first,first,first)),
            "{events:?}"
        );
        assert!(b.events.pointer_events.is_empty());
    }
}

#[test]
fn layout_shortcut_uses_its_own_callback_time_and_close_is_last() {
    let (mut d, mut s, [mut a, mut b], _windows) = split_pointer_windows();
    s.handle_pointer_motion((600., 120.).into(), 829);
    for client in [&mut a, &mut b] {
        client.sync_frames(&mut d, &mut s);
        client.events.pointer_events.clear();
    }
    // Winit 的键事件字段不公开。借同一派发回调注入键沿，走原快捷键入口。
    s.retarget_time = scripted(&[830, 831, 832, 833, 834, 999]);
    let mut queue = s.retarget_time.queue();
    let keys = [
        (XKB_KEY_ALT_L, KeyState::Pressed),
        (XKB_KEY_RIGHT_BRACE, KeyState::Pressed),
        (XKB_KEY_RIGHT_BRACE, KeyState::Pressed),
        (XKB_KEY_RIGHT_BRACE, KeyState::Released),
        (XKB_KEY_ALT_L, KeyState::Released),
    ];
    queue.pump(|q| {
        q.push(WinitEvent::CloseRequested);
        for _ in &keys {
            q.push(WinitEvent::Redraw);
        }
        PumpStatus::Continue
    });
    let mut it = keys.into_iter().zip(830..=834);
    let result = queue
        .dispatch(
            false,
            |_| unreachable!(),
            |event| {
                if let Some(((key, edge), stamp)) = it.next() {
                    assert!(matches!(event, WinitEvent::Redraw));
                    s.handle_keyboard_edge(key.into(), edge, || stamp);
                } else {
                    assert!(matches!(event, WinitEvent::CloseRequested));
                    assert_eq!(s.retarget_time.millis(), 999);
                    s.handle_host_event(event);
                }
            },
        )
        .unwrap();
    assert!(matches!(result, PostAction::Remove));
    assert!(s.should_quit_after_dispatch().unwrap());
    // 最终 flush 后只读，不再进行 display 派发。
    b.receive_pending();
    assert!(
        matches!(
            b.events.pointer_events.as_slice(),
            [
                Motion {
                    time: 831,
                    surface_x: 152.,
                    surface_y: 112.
                },
                Frame
            ]
        ),
        "{:?}",
        b.events.pointer_events
    );
}
