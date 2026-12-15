//! 覆盖内存布局、提交次序和设备边界，不打开 seat、输入设备或图形会话。

use super::super::{
    Batch, DirectEvent, ExitKeyboards, configure_device, supports_exit, wait_readable,
};
use super::{FLIP_TIMEOUT, FrameState, OutputTarget, copy_rows};
use smithay::backend::libinput::LibinputSessionInterface;
use smithay::reexports::{
    calloop::{EventLoop, channel},
    input::Libinput,
    rustix::{
        event::{PollFd, PollFlags},
        io::{FdFlags, fcntl_getfd, fcntl_setfd},
    },
    wayland_server::Display,
};
use std::{
    io::{self, Read, Write},
    num::NonZeroU32,
    os::unix::net::UnixStream,
    sync::Arc,
    time::{Duration, Instant},
};

#[test]
fn polling_leaves_seat_and_wayland_work_for_their_respective_owners() {
    // calloop 队列和本地 Wayland display 均使用真实 fd。匿名 socket 模拟监听源，
    // 不占用用户桌面的名称、不写文件，也不连接任何现有会话。
    let mut events = EventLoop::<Batch>::try_new().unwrap();
    let (send, source) = channel::channel();
    events
        .handle()
        .insert_source(source, |_, _, batch| batch.changed = true)
        .unwrap();
    let mut display = Display::<()>::new().unwrap();
    let (peer, stream) = UnixStream::pair().unwrap();
    display
        .handle()
        .insert_client(stream, Arc::new(()))
        .unwrap();
    let (mut listener, mut writer) = UnixStream::pair().unwrap();
    send.send(()).unwrap();
    drop(peer);
    writer.write_all(&[1]).unwrap();
    let mut sources = [
        PollFd::new(&events, PollFlags::IN),
        PollFd::new(&display, PollFlags::IN),
        PollFd::new(&listener, PollFlags::IN),
    ];
    wait_readable(&mut sources, Duration::ZERO).unwrap();
    assert!(
        sources
            .iter()
            .all(|fd| fd.revents().contains(PollFlags::IN))
    );
    // 同步等待只观察就绪状态。每个 owner 都能继续消费自己的消息。
    assert!(
        Batch::dispatch(&mut events, Duration::ZERO)
            .unwrap()
            .changed
    );
    display.dispatch_clients(&mut ()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut data = [0];
    listener.read_exact(&mut data).unwrap();
    assert_eq!(data, [1]);
}

#[test]
fn a_keyboard_must_offer_the_whole_session_exit_chord() {
    // 使用 evdev 键码覆盖左右修饰键、仅有媒体键和缺少一种修饰键的设备。
    for keys in [[1, 42, 56], [1, 54, 100], [1, 42, 100], [1, 54, 56]] {
        assert!(supports_exit(|key| keys.contains(&key)));
    }
    for keys in [[116, 113, 114], [1, 42, 54], [1, 56, 100], [28, 42, 56]] {
        assert!(!supports_exit(|key| keys.contains(&key)));
    }
}

#[test]
fn an_empty_libinput_queue_cannot_pass_the_first_modeset_gate() {
    // path context 没有自动枚举，且空 Session 拒绝所有设备。已到期时仍取一次初始队列，
    // 然后必须以超时返回，不等待宿主的输入或真实时钟推进。
    let mut input = Libinput::new_from_path(LibinputSessionInterface::from(()));
    let mut events = EventLoop::try_new().unwrap();
    let error = ExitKeyboards::wait(&mut input, &mut events, || true, Instant::now())
        .err()
        .expect("no input device was added");
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::TimedOut
    );
    assert!(error.to_string().contains("Alt+Shift+Esc"));
}

#[test]
fn a_seat_without_an_exit_keyboard_must_not_deliver_a_redraw() {
    // 模拟同批移除结束后的空集合，不访问真实键盘。输出仍有权限，应走正常退出。
    let error = ExitKeyboards::default()
        .check(&[DirectEvent::Redraw])
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotConnected);
    assert!(error.to_string().contains("Alt+Shift+Esc"));
}

#[test]
fn resume_rejects_a_different_connector_even_with_the_same_size() {
    // 相同显卡、相同模式也可能是另一根线。不能静默接管新出现的输出。
    let current = OutputTarget {
        connector: NonZeroU32::new(3).unwrap().into(),
        size: (1280, 720).into(),
    };
    assert!(current.accepts(current.connector, current.size));
    assert!(!current.accepts(current.connector, (1024, 768).into()));
    assert!(!current.accepts(NonZeroU32::new(4).unwrap().into(), current.size));
}

#[test]
fn device_flags_prevent_client_inheritance_even_when_open_flags_were_ignored() {
    // 用匿名 socket 模拟未带 CLOEXEC 的受管 fd，仅调整本测试拥有的描述符。
    let (fd, _peer) = UnixStream::pair().unwrap();
    fcntl_setfd(&fd, FdFlags::empty()).unwrap();
    configure_device(&fd).unwrap();
    assert!(fcntl_getfd(&fd).unwrap().contains(FdFlags::CLOEXEC));
}

#[test]
fn queued_pause_invalidates_the_same_batch_before_another_frame() {
    // 复现 libseat 的两级投递。第一路就绪后才写入第二路，旧翻页与重绘不得交付。
    let mut events = EventLoop::<Batch>::try_new().unwrap();
    let (notify, source) = channel::channel();
    let (disable, paused) = channel::channel();
    events
        .handle()
        .insert_source(source, move |_, _, batch| {
            batch.events.push(DirectEvent::Redraw);
            batch.flipped = true;
            disable.send(()).unwrap();
        })
        .unwrap();
    events
        .handle()
        .insert_source(paused, |_, _, batch| batch.paused = true)
        .unwrap();
    notify.send(()).unwrap();
    let batch = Batch::dispatch(&mut events, Duration::ZERO).unwrap();
    assert!(batch.paused);
    assert!(!batch.flipped && batch.events.is_empty());
}

#[test]
fn row_copy_honors_both_strides_and_orientation() {
    // 两行来源都有独立内容；首行后的填充不应进入目标，最后一行不要求额外尾部。
    let src = [
        1, 2, 3, 4, 5, 6, 7, 8, 31, 32, 9, 10, 11, 12, 13, 14, 15, 16,
    ];
    for flip in [false, true] {
        let mut dst = [255; 20];
        copy_rows(&mut dst, 12, &src, 10, (2, 2), flip).unwrap();
        let (top, bottom) = if flip { (10, 0) } else { (0, 10) };
        assert_eq!(&dst[..8], &src[top..top + 8]);
        assert_eq!(&dst[8..12], &[255; 4]);
        assert_eq!(&dst[12..], &src[bottom..bottom + 8]);
    }
}

#[test]
fn row_bounds_are_checked_before_writing_a_single_pixel() {
    // 前几种不合法的跨度在第一行仍可复制；逐行检查会在失败前破坏目标前缀。
    for (pitch, stride, size) in [
        (3, 4, (1, 2)),
        (4, 3, (1, 2)),
        (5, 4, (1, 2)),
        (4, 5, (1, 2)),
        (4, 4, (1, 0)),
        (4, 4, (0, 1)),
        (usize::MAX, 4, (1, 3)),
        (4, usize::MAX, (1, 2)),
        (4, 4, (usize::MAX, 1)),
    ] {
        let mut dst = [0; 8];
        let error = copy_rows(&mut dst, pitch, &[1; 8], stride, size, true).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(dst, [0; 8]);
    }
}

#[test]
fn modeset_is_reported_once_and_unmatched_events_do_not_free_a_buffer() {
    // 初始没有在途提交。同步 modeset 后只能在下一轮分发一次完成通知。
    let now = Instant::now();
    let mut frame = FrameState::Cold;
    assert_eq!(frame.available(), Some(0));
    assert!(!frame.complete(true, now).unwrap());
    frame = FrameState::Modeset;
    assert_eq!(frame.available(), None);
    assert_eq!(
        frame.wait_bound(Duration::from_secs(1), now),
        Duration::ZERO
    );
    assert!(frame.complete(false, now).unwrap());
    assert!(!frame.complete(true, now).unwrap());
    assert_eq!(frame.available(), Some(1));
}

#[test]
fn queued_flip_requires_completion_before_reusing_the_old_front() {
    // 两个缓冲轮换，直到收到目标 CRTC 的完成通知才允许覆盖旧前台。
    let now = Instant::now();
    for next in [1, 0] {
        let mut frame = FrameState::Pending {
            next,
            submitted: now,
        };
        assert!(!frame.complete(false, now).unwrap());
        assert_eq!(frame.available(), None);
        assert!(frame.complete(true, now).unwrap());
        assert_eq!(frame.available(), Some(1 - next));
        assert!(!frame.complete(true, now).unwrap());
    }
}

#[test]
fn stalled_flip_bounds_the_wait_and_cannot_masquerade_as_presented() {
    // 用同一单调时间点驱动期限，不 sleep、不依赖宿主调度或实际显卡。
    let submitted = Instant::now();
    let mut frame = FrameState::Pending { next: 1, submitted };
    let deadline = submitted + FLIP_TIMEOUT;
    let tick = Duration::from_millis(1);
    assert_eq!(frame.wait_bound(FLIP_TIMEOUT, deadline - tick), tick);
    assert_eq!(frame.wait_bound(tick, submitted), tick);
    assert!(!frame.complete(false, deadline - tick).unwrap());
    assert_eq!(
        frame.complete(false, deadline).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    assert_eq!(frame.available(), None);
}
