//! 用脚本代替 Winit 泵，入队、取时、关闭、派发和异常清理均走生产队列。
use super::*;
use WinitEvent::{CloseRequested, Focus, Redraw};
use smithay::backend::{
    input::Event,
    winit::{WinitInput, WinitVirtualDevice},
};
use std::{cell::RefCell, collections::VecDeque};

thread_local! {
    static SAMPLES: RefCell<VecDeque<u32>> = const { RefCell::new(VecDeque::new()) };
}

pub(crate) fn scripted(values: &[u32]) -> RetargetTime {
    SAMPLES.with_borrow_mut(|q| {
        assert!(q.is_empty());
        q.extend(values);
    });
    RetargetTime::new(|| SAMPLES.with_borrow_mut(|q| q.pop_front().expect("意外采样")))
}

// Winit 输入字段非公开，使用 Smithay 原始微秒转毫秒的默认实现。
struct Sample(u64);
impl Event<WinitInput> for Sample {
    fn time(&self) -> u64 {
        self.0
    }
    fn device(&self) -> WinitVirtualDevice {
        WinitVirtualDevice
    }
}

fn no_pump(_: &mut HostQueue) -> PumpStatus {
    panic!("唤醒或关闭后不能再次泵送")
}

#[test]
fn queued_time_is_the_head_until_dispatch_then_the_current_event() {
    let time = scripted(&[102, 104, 910, 911]);
    let mut q = time.queue();
    assert!(!q.pump(|_| PumpStatus::Continue));
    assert!(q.pump(|q| {
        q.enqueue(Redraw, Some(Sample(101999).time_msec()));
        q.push(Focus(true));
        assert_eq!(time.millis(), 101);
        q.enqueue(Redraw, Some(Sample(103001).time_msec()));
        q.push(Focus(false));
        PumpStatus::Continue
    }));
    SAMPLES.with_borrow(|q| assert_eq!(q.len(), 2));
    assert_eq!(time.millis(), 101);
    let mut seen = Vec::new();
    let status = q
        .dispatch(true, no_pump, |_| {
            seen.push((time.millis(), time.millis()));
        })
        .unwrap();
    assert!(matches!(status, PostAction::Continue));
    assert_eq!(seen, [(101, 101), (102, 102), (103, 103), (104, 104)]);
    assert_eq!(time.active.get(), None);
    assert_eq!((time.millis(), time.millis()), (910, 911));
}

#[test]
fn appending_or_empty_pump_keeps_the_first_timestamp_including_zero() {
    for append in [true, false] {
        let time = scripted(&[0, 201, 202, 203]);
        let mut q = time.queue();
        assert!(q.pump(|q| {
            q.push(Focus(false));
            q.push(Redraw);
            PumpStatus::Continue
        }));
        assert_eq!(time.millis(), 0);
        let mut seen = Vec::new();
        let status = q
            .dispatch(
                false,
                |q| {
                    if append {
                        q.push(WinitEvent::Input(InputEvent::DeviceAdded {
                            device: WinitVirtualDevice,
                        }));
                    }
                    assert_eq!(time.millis(), 0);
                    PumpStatus::Continue
                },
                |_| seen.push(time.millis()),
            )
            .unwrap();
        assert!(matches!(status, PostAction::Continue));
        if append {
            assert_eq!(seen, [0, 201, 202]);
        } else {
            assert_eq!(seen, [0, 201]);
            assert_eq!(time.millis(), 202);
        }
        let _ = q
            .dispatch(true, no_pump, |_| panic!("旧 wake 重放了事件"))
            .unwrap();
        assert_eq!(time.millis(), 203);
    }
}

#[test]
fn wrapping_and_equal_input_times_are_neither_adjusted_nor_collapsed() {
    let time = scripted(&[88, 0]);
    let mut q = time.queue();
    let mut seen = Vec::new();
    let _ = q
        .dispatch(
            false,
            |q| {
                for us in [
                    4_294_967_294_000,
                    4_294_967_295_999,
                    4_294_967_296_000,
                    4_294_967_297_000,
                    4_294_967_297_999,
                ] {
                    q.enqueue(Redraw, Some(Sample(us).time_msec()));
                }
                PumpStatus::Continue
            },
            |_| seen.push(time.millis()),
        )
        .unwrap();
    assert_eq!(seen, [u32::MAX - 1, u32::MAX, 0, 1, 1]);
    q.enqueue(Redraw, Some(0));
    assert_eq!(time.active.get(), Some(0));
    let _ = q
        .dispatch(true, no_pump, |_| assert_eq!(time.millis(), 0))
        .unwrap();
    assert_eq!((time.millis(), time.millis()), (88, 0));
}

#[test]
fn close_follows_the_whole_batch_without_borrowing_an_input_time() {
    for exit in [PumpStatus::Continue, PumpStatus::Exit(0)] {
        let time = scripted(&[701, 702]);
        let mut q = time.queue();
        assert!(q.pump(|q| {
            q.push(CloseRequested);
            q.push(Focus(false));
            q.push(CloseRequested);
            q.push(Focus(true));
            exit
        }));
        assert_eq!(time.millis(), 701);
        let mut seen = Vec::new();
        let status = q
            .dispatch(false, no_pump, |event| {
                let tag = match event {
                    Focus(on) => Some(on),
                    CloseRequested => None,
                    _ => unreachable!(),
                };
                seen.push((tag, time.active.get()));
            })
            .unwrap();
        assert!(matches!(status, PostAction::Remove));
        assert_eq!(
            seen,
            [
                (Some(false), Some(701)),
                (Some(true), Some(702)),
                (None, None)
            ]
        );
    }
    for close in [false, true] {
        let time = scripted(&[]);
        let mut q = time.queue();
        assert!(q.pump(|q| {
            if close {
                q.push(CloseRequested);
                PumpStatus::Continue
            } else {
                PumpStatus::Exit(0)
            }
        }));
        let mut calls = 0;
        let status = q
            .dispatch(true, no_pump, |event| {
                assert!(matches!(event, CloseRequested));
                assert_eq!(time.active.get(), None);
                calls += 1;
            })
            .unwrap();
        assert!(matches!(status, PostAction::Remove));
        assert_eq!(calls, 1);
    }
}

#[test]
fn fatal_exit_revokes_the_head_before_dispatch_and_suppresses_close() {
    for prior in [false, true] {
        let time = scripted(&[722, 723]);
        let mut q = time.queue();
        if prior {
            q.enqueue(Redraw, Some(721));
        }
        assert!(q.pump(|q| {
            q.push(CloseRequested);
            q.push(Focus(true));
            q.enqueue(Redraw, Some(723));
            PumpStatus::Exit(17)
        }));
        assert_eq!(time.active.get(), None);
        assert_eq!(time.millis(), 723);
        assert!(q.pending.is_empty());
        let error = q
            .dispatch(false, no_pump, |_| panic!("异常批次不得派发"))
            .err()
            .unwrap();
        assert!(error.to_string().contains("17"));
        assert_eq!(time.active.get(), None);
    }
}

#[test]
fn discard_clears_pending_input_and_active_time_even_if_queue_survives() {
    let time = scripted(&[0, 734, 0, 735]);
    let mut q = time.queue();
    q.push(Redraw);
    assert_eq!(time.active.get(), Some(0));
    // 走显式注销调用的清理入口，队列对象和外部读端均保留。
    q.discard();
    assert_eq!(time.active.get(), None);
    assert_eq!(time.millis(), 734);
    let _ = q
        .dispatch(true, no_pump, |_| panic!("注销后不得重放"))
        .unwrap();
    q.push(Redraw);
    assert_eq!(time.active.get(), Some(0));
    drop(q);
    assert_eq!(time.millis(), 735);
}

#[cfg(panic = "unwind")]
#[test]
fn panicking_dispatch_or_pump_clears_the_slot_and_never_replays_the_tail() {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    for in_dispatch in [false, true] {
        let time = scripted(&[731, 732, 733]);
        let mut q = time.queue();
        let mut seen = Vec::new();
        q.push(Redraw);
        let result = catch_unwind(AssertUnwindSafe(|| {
            let _ = q.dispatch(
                false,
                |q| {
                    q.push(Redraw);
                    q.push(Redraw);
                    assert!(in_dispatch, "模拟泵送失败");
                    PumpStatus::Continue
                },
                |_| {
                    seen.push(time.millis());
                    assert_ne!(seen.len(), 2, "模拟第二次回调失败");
                },
            );
        }));
        assert!(result.is_err());
        if in_dispatch {
            assert_eq!(seen, [731, 732])
        } else {
            assert!(seen.is_empty())
        }
        assert!(q.pending.is_empty());
        assert_eq!(time.active.get(), None);
        let _ = q.dispatch(true, no_pump, |_| panic!("不得重放")).unwrap();
    }
}
