//! 单输出直接会话。启动者必须是登录器授予活动 seat 的普通用户。
//!
//! 此模块只持有 Linux 资源，将输入和提交结果返回共用的 Wayland 运行循环。
//! KMS 只接收 XRGB8888 图像，不依赖客户缓冲区、EGL 或物理 GPU 加速。

#[path = "direct/keyboard.rs"]
mod keyboard;
#[path = "direct/launcher.rs"]
mod launcher;
#[path = "direct/offscreen.rs"]
mod offscreen;
#[path = "direct/scanout.rs"]
mod scanout;

pub(crate) use launcher::{Control, LaunchAction, Launcher, StatusBar};
pub(crate) use offscreen::Offscreen;

use std::{
    collections::HashSet,
    error::Error,
    io,
    os::fd::{AsFd, OwnedFd},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use smithay::{
    backend::{
        input::InputEvent,
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        renderer::sync::SyncPoint,
        session::{Event as SessionEvent, Session, libseat::LibSeatSession},
        udev::{UdevBackend, UdevEvent, primary_gpu},
    },
    reexports::{
        calloop::{EventLoop, LoopHandle, RegistrationToken},
        input::{
            Device, DeviceCapability, Event as RawEvent, Libinput, LibinputInterface,
            SendEventsMode,
            event::{DeviceEvent, EventTrait},
        },
        rustix::{
            self,
            event::{PollFd, PollFlags, Timespec, poll},
            fs::{OFlags, fcntl_getfl, fcntl_setfl},
            io::{Errno, FdFlags, fcntl_getfd, fcntl_setfd},
        },
        wayland_server::{Display, ListeningSocket},
    },
    utils::{Physical, Size},
};

use scanout::{Output, OutputTarget};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// 直接后端向主循环交付的事件。设备事件不能直接修改 Core。
pub(crate) enum DirectEvent {
    /// 已由 Smithay 归一化的输入，键码已经包含 XKB 偏移量。
    Input(InputEvent<LibinputInputBackend>),
    /// 当前设备已撤权或正在等待撤权确认，调用者必须同步撤销下游焦点。
    Pause,
    /// 已经重新申请设备，旧帧和输入状态均已失效。
    Resume,
    /// 需要从当前场景重绘，不能复用暂停前的扫描缓冲。
    Redraw,
    /// 首次同步 modeset 已被内核接受，或后续翻页收到匹配的完成事件。
    /// 不测量显示器发光时间，也不表示某个客户端已处理 frame 回调。
    Presented,
    /// 当前唯一的显示设备或连接器丢失，调用者应记录原因并以错误退出。
    Quit,
}

/// 在同一次 dispatch 内，暂停与拔出优先于输入、翻页，防止旧设备的回调跨越重入。
#[derive(Default)]
struct Batch {
    events: Vec<DirectEvent>,
    paused: bool,
    flipped: bool,
    output_error: Option<io::Error>,
    changed: bool,
    removed: bool,
}

impl Batch {
    /// 设备真移除不可恢复。暂停与同批重新激活都会使本次申请失效，必须重做。
    fn may_acquire(&self, active: bool) -> io::Result<bool> {
        if self.removed {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "申请期间原 DRM 设备已移除",
            ));
        }
        Ok(active && !self.paused)
    }

    fn discard_device_work(&mut self) {
        self.events.clear();
        self.flipped = false;
        self.changed = false;
        self.output_error = None;
    }

    /// 这里只从设备读取。完成两次轮询并检查授权之前，不能分发到窗口。
    fn pump(&mut self, events: &mut EventLoop<'_, Self>, timeout: Duration) -> io::Result<()> {
        events.dispatch(timeout, self).map_err(io::Error::other)
    }

    /// libseat 的 fd 先唤醒 notifier，再由独立 channel 交付暂停。
    /// 最终提交与通常的设备分发都必须取到第二跳，也不能丢掉此前已读的通知。
    fn settle(&mut self, events: &mut EventLoop<'_, Self>, timeout: Duration) -> io::Result<()> {
        self.pump(events, timeout)?;
        self.pump(events, Duration::ZERO)
    }

    fn lease_invalidated(&self) -> bool {
        self.paused || self.removed || self.output_error.as_ref().is_some_and(drm_access_denied)
    }

    fn may_submit(&self) -> bool {
        !self.paused
            && !self.removed
            && !self.flipped
            && !self.changed
            && self.output_error.is_none()
            && !self
                .events
                .iter()
                .any(|event| matches!(event, DirectEvent::Input(InputEvent::DeviceRemoved { .. })))
    }

    /// 复制期间只允许会话接走整个普通键批次。若发生转发，必须重新检查
    /// 授权，不能让发送期间排队的暂停越过即将执行的复制或翻页。
    fn copy_checkpoint(
        &mut self,
        events: &mut EventLoop<'_, Self>,
        active: impl Fn() -> bool,
        keyboard: bool,
        offer: &mut impl FnMut(&mut Vec<DirectEvent>) -> Result<()>,
    ) -> Result<bool> {
        let mut ready = |batch: &mut Self| -> io::Result<bool> {
            batch.settle(events, Duration::ZERO)?;
            batch.paused |= !active();
            Ok(batch.may_submit())
        };
        if !ready(self)? {
            return Ok(false);
        }
        if keyboard && !self.events.is_empty() {
            offer(&mut self.events)?;
            if self.events.is_empty() {
                return Ok(ready(self)?);
            }
        }
        Ok(true)
    }

    fn dispatch(events: &mut EventLoop<'_, Self>, timeout: Duration) -> Result<Self> {
        Self::default().finish(events, timeout)
    }

    fn finish(&mut self, events: &mut EventLoop<'_, Self>, timeout: Duration) -> Result<Self> {
        self.settle(events, timeout)?;
        if self.paused || self.removed {
            self.discard_device_work();
        }
        Ok(std::mem::take(self))
    }
}

/// Smithay 的 libseat 后端忽略 open flags。设备交给事件循环或 libinput 之前，
/// 必须在原 fd 上显式阻止 exec 继承。O_NONBLOCK 单独作用于打开文件的状态。
fn configure_device(fd: &impl AsFd) -> rustix::io::Result<()> {
    fcntl_setfd(fd, fcntl_getfd(fd)? | FdFlags::CLOEXEC)?;
    fcntl_setfl(fd, fcntl_getfl(fd)? | OFlags::NONBLOCK)
}

/// 保留 Smithay 的 libseat 打开与归还路径，覆盖启动时和后续热插拔申请的每个设备。
struct PrivateInput {
    session: LibinputSessionInterface<LibSeatSession>,
    keyboards: keyboard::KeyboardMasks,
}

impl LibinputInterface for PrivateInput {
    fn open_restricted(&mut self, path: &Path, flags: i32) -> std::result::Result<OwnedFd, i32> {
        let fd = self.session.open_restricted(path, flags)?;
        if let Err(error) = configure_device(&fd) {
            // 不能仅 drop fd，否则 libseat 内仍会保留已失效的设备登记。
            self.session.close_restricted(fd);
            return Err(error.raw_os_error());
        }
        self.keyboards.install(fd.as_fd());
        Ok(fd)
    }

    fn close_restricted(&mut self, fd: OwnedFd) {
        self.keyboards.restore(fd.as_fd());
        self.session.close_restricted(fd);
    }
}

/// 只借用事件源，既不读取数据也不产生跨越本次等待的 fd 副本。
fn wait_readable(sources: &mut [PollFd<'_>], timeout: Duration) -> Result<()> {
    match poll(sources, Some(&Timespec::try_from(timeout)?)) {
        Ok(_) => {
            if sources.iter().any(|fd| {
                fd.revents()
                    .intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
            }) {
                return Err("直接会话的事件源已断开".into());
            }
            Ok(())
        }
        // 交还上层重新计算剩余期限，不能按原始超时无限重试。
        Err(Errno::INTR) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// 只看现有客户端是否已就绪，不读取请求、不分发，也不延长 fd 生命周期。
pub(crate) fn display_readable<D: 'static>(display: &Display<D>) -> Result<bool> {
    let mut source = [PollFd::new(display, PollFlags::IN)];
    wait_readable(&mut source, Duration::ZERO)?;
    Ok(source[0].revents().contains(PollFlags::IN))
}

/// libinput 的能力查询使用 Linux evdev 键码，没有 XKB 的 +8 偏移。
/// 电源键、媒体键等也可声明 Keyboard，须在同一设备上具备完整退出组合键。
fn supports_exit(has: impl Fn(u32) -> bool) -> bool {
    const ESC: u32 = 1;
    const ALT: [u32; 2] = [56, 100];
    const SHIFT: [u32; 2] = [42, 54];
    has(ESC) && ALT.into_iter().any(&has) && SHIFT.into_iter().any(has)
}

/// logind 可能先撤销 evdev 或 DRM，再通过 libseat 通知 VT 暂停。
const PAUSE_GRACE: Duration = Duration::from_secs(1);

#[derive(Debug, PartialEq, Eq)]
enum SeatStep {
    /// 当前设备仍可用于输入和呈现。
    Live,
    /// 立即冻结旧设备，保留输出租约等待撤权或有权还原的正常退出。
    AwaitPause,
    /// 已确认撤权，释放旧设备，禁止用旧租约还原 CRTC。
    Revoke,
}

/// 屏幕提交可在两轮 dispatch 之间失权，需要记录下一轮是否已向上层送出 Pause。
struct PendingPause {
    deadline: Instant,
    notified: bool,
    /// DRM 暂时拒绝操作时保留原始错误。只有键盘消失时该字段才为空。
    denial: Option<io::Error>,
}

/// 跟踪一个 seat 的退出键盘和待确认撤权。设备按 libinput 身份去重，不依赖路径。
#[derive(Default)]
struct SeatAccess {
    devices: HashSet<Device>,
    pending: Option<PendingPause>,
}

/// 析构与正常等待共用内核错误判定，避免把普通 I/O 故障当成撤权。
fn drm_access_denied(error: &io::Error) -> bool {
    error.raw_os_error().is_some_and(|code| {
        code == Errno::ACCESS.raw_os_error() || code == Errno::PERM.raw_os_error()
    })
}

impl SeatAccess {
    /// 复制检查点既能发现撤权，也能返回客户端发送错误。先中断输出并取回原错，
    /// 只把输出层自己的错误交给 DRM 授权判定，避免将客户端 EACCES 当成暂停。
    fn submit_checked(
        &mut self,
        mut checkpoint: impl FnMut() -> Result<bool>,
        submit: impl FnOnce(&mut dyn FnMut() -> io::Result<bool>) -> io::Result<bool>,
    ) -> Result<Option<bool>> {
        let mut checkpoint_error = None;
        let submitted = submit(&mut || match checkpoint() {
            Ok(ready) => Ok(ready),
            Err(error) => {
                checkpoint_error = Some(error);
                Ok(false)
            }
        });
        if let Some(error) = checkpoint_error {
            return Err(error);
        }
        Ok(self.observe_drm(submitted, Instant::now())?)
    }

    /// 仅内核返回的 EACCES 与 EPERM 会暂缓判错。None 明确表示这次 DRM 操作未成功，
    /// 不能据此摘取帧回调、开始计时或重试向可能已经失权的旧输出提交。
    fn observe_drm<T>(&mut self, result: io::Result<T>, now: Instant) -> io::Result<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(error) if drm_access_denied(&error) => {
                self.pending.get_or_insert(PendingPause {
                    deadline: now + PAUSE_GRACE,
                    notified: false,
                    denial: Some(error),
                });
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// 只有没有待确认撤权且至少一个退出键盘仍在场时才允许转发。
    fn has_keyboard_lease(&self) -> bool {
        self.pending.is_none() && !self.devices.is_empty()
    }

    fn pause_wait(&self, now: Instant) -> Option<Duration> {
        self.pending.as_ref().map(|pending| {
            if pending.notified {
                pending.deadline.saturating_duration_since(now)
            } else {
                Duration::ZERO
            }
        })
    }

    fn add(&mut self, device: &Device) {
        if device.has_capability(DeviceCapability::Keyboard)
            && device.config_send_events_mode() == SendEventsMode::ENABLED
            && supports_exit(|key| device.keyboard_has_key(key) == Ok(true))
        {
            self.devices.insert(device.clone());
        }
    }

    /// 绑定 seat 成功并不保证任何设备成功打开。先消费已经排队的枚举事件，
    /// 此后才等待输入或授权变更。初始化阶段的旧按键不投递给新会话。
    fn wait(
        input: &mut Libinput,
        events: &mut EventLoop<'static, Batch>,
        is_active: impl Fn() -> bool,
        deadline: Instant,
    ) -> Result<Option<Self>> {
        let mut keyboards = Self::default();
        loop {
            let dispatched = input.dispatch();
            let batch = Batch::dispatch(events, Duration::ZERO)?;
            if !batch.may_acquire(is_active())? {
                return Ok(None);
            }
            dispatched?;
            for event in input.by_ref() {
                match event {
                    RawEvent::Device(DeviceEvent::Added(event)) => keyboards.add(&event.device()),
                    RawEvent::Device(DeviceEvent::Removed(event)) => {
                        keyboards.devices.remove(&event.device());
                    }
                    _ => {}
                }
            }
            if !keyboards.devices.is_empty() {
                return Ok(Some(keyboards));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut,
                    "3 秒内未检测到可用的 Alt+Shift+Esc 键盘，拒绝接管屏幕，请检查键盘与登录 seat 权限").into());
            }
            wait_readable(
                &mut [
                    PollFd::new(input, PollFlags::IN),
                    PollFd::new(events, PollFlags::IN),
                ],
                remaining,
            )?;
        }
    }

    /// 只在 dispatch 后判断授权。撤权确认优先于到期，即使同批再次激活，
    /// 也要先释放旧租约。等待期间不依赖旧设备的输入、翻页或热插拔恢复。
    fn check(&mut self, batch: &mut Batch, active: bool, now: Instant) -> io::Result<SeatStep> {
        let revoked = batch.paused || !active;
        if !revoked && let Some(error) = batch.output_error.take() {
            self.observe_drm::<()>(Err(error), now)?;
        }
        if !revoked && self.pending.is_none() {
            for event in &batch.events {
                match event {
                    DirectEvent::Input(InputEvent::DeviceAdded { device }) => self.add(device),
                    DirectEvent::Input(InputEvent::DeviceRemoved { device }) => {
                        self.devices.remove(device);
                    }
                    _ => {}
                }
            }
            if self.has_keyboard_lease() {
                return Ok(SeatStep::Live);
            }
        }

        // 首次冻结就通知上层清空按键与在途帧，后续真正收到 Pause 不再重复通知。
        batch.discard_device_work();
        if self
            .pending
            .as_ref()
            .is_none_or(|pending| !pending.notified)
        {
            batch.events.push(DirectEvent::Pause);
        }
        if revoked {
            return Ok(SeatStep::Revoke);
        }
        let pending = self.pending.get_or_insert(PendingPause {
            deadline: now + PAUSE_GRACE,
            notified: false,
            denial: None,
        });
        pending.notified = true;
        if now >= pending.deadline {
            return Err(pending.denial.take().unwrap_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    "最后一个可用的 Alt+Shift+Esc 键盘已移除，未收到 seat 暂停，结束直接会话",
                )
            }));
        }
        Ok(SeatStep::AwaitPause)
    }
}

/// 恢复期间再次暂停时，把控制交还原主循环；同批重新激活时先等待事件，
/// 避免反复打开设备。首次登录还没有输出尺寸，必须在同一预算内等待授权。
fn retry_acquisition(
    events: &mut EventLoop<'static, Batch>,
    active: impl Fn() -> bool,
    resuming: bool,
    deadline: Instant,
) -> Result<bool> {
    const BACKOFF: Duration = Duration::from_millis(40);
    let mut retry_at = Instant::now() + BACKOFF;
    loop {
        let enabled = active();
        if resuming && !enabled {
            return Ok(false);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(
                io::Error::new(io::ErrorKind::TimedOut, "等待稳定的登录 seat 授权超时").into(),
            );
        }
        if enabled && now >= retry_at {
            return Ok(true);
        }
        let wake = if enabled {
            retry_at.min(deadline)
        } else {
            deadline
        };
        let batch = Batch::dispatch(events, wake.saturating_duration_since(now))?;
        if !batch.may_acquire(active())? {
            retry_at = Instant::now() + BACKOFF;
        }
    }
}

/// 只在 seat 可用时存在的一组输入和显示资源。
struct ActiveSeat {
    output: Output,
    access: SeatAccess,
    input: Libinput,
    input_token: Option<RegistrationToken>,
    handle: LoopHandle<'static, Batch>,
}

impl ActiveSeat {
    /// 同一次申请共用三秒预算，暂停后的下一次真实激活由外层事件循环触发。
    fn open(
        events: &mut EventLoop<'static, Batch>,
        session: &LibSeatSession,
        path: &Path,
        target: Option<OutputTarget>,
    ) -> Result<Option<Self>> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(seat) = Self::try_open(events, session, path, target, deadline)? {
                return Ok(Some(seat));
            }
            if !retry_acquisition(events, || session.is_active(), target.is_some(), deadline)? {
                return Ok(None);
            }
        }
    }

    /// 每次恢复都新建 libinput context 和扫描缓冲，不复用已被 logind 收回的设备。
    fn try_open(
        events: &mut EventLoop<'static, Batch>,
        session: &LibSeatSession,
        path: &Path,
        target: Option<OutputTarget>,
        deadline: Instant,
    ) -> Result<Option<Self>> {
        let mut input = Libinput::new_with_udev(PrivateInput {
            session: session.clone().into(),
            keyboards: keyboard::KeyboardMasks::default(),
        });
        if input.udev_assign_seat(&session.seat()).is_err() {
            if !Batch::dispatch(events, Duration::ZERO)?.may_acquire(session.is_active())? {
                return Ok(None);
            }
            return Err(io::Error::other("libinput 无法绑定当前登录会话的 seat").into());
        }
        let Some(keyboards) =
            SeatAccess::wait(&mut input, events, || session.is_active(), deadline)?
        else {
            input.suspend();
            return Ok(None);
        };
        let handle = events.handle();
        let mut candidate = Output::open(handle.clone(), session, path, target);
        // 打开 DRM 和分配缓冲也可能跨一次 VT 切换。候选输出还没有 modeset，
        // 必须先处理通知并确认授权，才能注册输入源和向上层发送 Resume。
        let batch = Batch::dispatch(events, Duration::ZERO)?;
        let allowed = batch.may_acquire(session.is_active());
        if !matches!(allowed, Ok(true)) {
            if let Ok(output) = &mut candidate {
                output.revoke();
            }
            input.suspend();
            allowed?;
            return Ok(None);
        }
        let output = candidate?;
        if let Some(error) = batch.output_error {
            return Err(error.into());
        }
        if batch.changed && !output.connected()? {
            return Err("申请期间原 DRM 连接器已断开".into());
        }
        let input_token = handle
            .insert_source(
                LibinputInputBackend::new(input.clone()),
                |event, _, batch| {
                    batch.events.push(DirectEvent::Input(event));
                },
            )
            .map_err(|e| e.error)?;
        Ok(Some(Self {
            output,
            access: keyboards,
            input,
            input_token: Some(input_token),
            handle,
        }))
    }

    /// 先注销两个事件源，再挂起输入。冻结与最终 Drop 共用这条幂等路径。
    fn stop_events(&mut self) {
        self.output.stop_events();
        if let Some(token) = self.input_token.take() {
            self.handle.remove(token);
            self.input.suspend();
        }
    }

    /// 权限拒绝后的旧输出不能再执行 ioctl，即使等待最终超时也不可尝试还原 CRTC。
    fn freeze(&mut self) {
        if self.input_token.is_none() {
            return;
        }
        if let Some(error) = self.access.pending.as_ref().and_then(|p| p.denial.as_ref()) {
            self.output.revoke();
            eprintln!("[Sky Mirror] DRM 操作被拒绝，冻结旧设备并等待 seat 暂停：{error}");
        } else {
            eprintln!("[Sky Mirror] 退出键盘已离线，冻结旧设备并等待 seat 暂停");
        }
        self.stop_events();
    }
}

impl Drop for ActiveSeat {
    fn drop(&mut self) {
        self.stop_events();
    }
}

/// 唯一的直接会话 owner。字段按声明顺序释放，最后销毁持有 libseat 强引用的事件循环。
pub(crate) struct DirectBackend {
    /// 绘制过程中已取走的事件必须先于下一批交付。旧设备撤权时整批作废。
    pending: Batch,
    active: Option<ActiveSeat>,
    session: LibSeatSession,
    events: EventLoop<'static, Batch>,
    device: PathBuf,
    target: OutputTarget,
}

impl Drop for DirectBackend {
    fn drop(&mut self) {
        // 若绘制或 flush 失败，可能来不及回到主循环处理已到达的撤权。
        // 即使 seat 此时又处于活动状态，也不能用已失效的旧租约还原 CRTC。
        if self.pending.lease_invalidated() || !self.session.is_active() {
            self.revoke();
        }
    }
}

impl DirectBackend {
    /// 请求当前登录 seat 的主显卡。只通过 libseat 打开受管设备，不自行打开设备路径。
    pub(crate) fn open() -> Result<Self> {
        let (session, notifier) = LibSeatSession::new()?;
        let mut events = EventLoop::<Batch>::try_new()?;
        let handle = events.handle();
        handle
            .insert_source(notifier, |event, _, batch| {
                if matches!(event, SessionEvent::PauseSession) {
                    batch.paused = true;
                }
            })
            .map_err(|e| e.error)?;

        // 激活通知可能稍晚于 open。拒绝在未获 seat 授权时申请设备或无限等待。
        let deadline = Instant::now() + Duration::from_secs(5);
        while !session.is_active() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(
                    io::Error::new(io::ErrorKind::TimedOut, "等待登录 seat 激活超时").into(),
                );
            }
            events.dispatch(remaining, &mut Batch::default())?;
        }

        let seat = session.seat();
        let udev = UdevBackend::new(&seat)?;
        let device = primary_gpu(&seat)?.ok_or("当前 seat 没有可用的 DRM 主节点")?;
        let device_id = udev
            .device_list()
            .find_map(|(id, path)| (path == device).then_some(id))
            .ok_or("DRM 主节点未出现在当前 seat 的设备列表中")?;
        handle
            .insert_source(udev, move |event, _, batch| match event {
                UdevEvent::Removed { device_id: id } if id == device_id => batch.removed = true,
                UdevEvent::Changed { device_id: id } if id == device_id => batch.changed = true,
                _ => {}
            })
            .map_err(|e| e.error)?;

        let active = ActiveSeat::open(&mut events, &session, &device, None)?
            .ok_or("首次接管前未获得稳定的登录 seat 授权")?;
        let target = active.output.target();
        let backend = Self {
            pending: Batch::default(),
            active: Some(active),
            session,
            events,
            device,
            target,
        };
        backend.report_mode("初次申请");
        Ok(backend)
    }

    /// 当前单输出的物理像素尺寸。恢复时要求原连接器仍支持该分辨率。
    pub(crate) fn size(&self) -> Size<i32, Physical> {
        self.target.size
    }

    /// 活动输出所选模式的标称 mHz。暂停、待确认撤权或没有可用时序时不提供推测值。
    pub(crate) fn refresh_millihz(&self) -> Option<u32> {
        let seat = self.active.as_ref()?;
        if !self.session.is_active() || seat.access.pending.is_some() {
            return None;
        }
        seat.output.refresh_millihz()
    }

    fn report_mode(&self, state: &str) {
        let refresh = self
            .refresh_millihz()
            .map_or_else(|| "unknown".to_owned(), |rate| rate.to_string());
        eprintln!(
            "[Sky Mirror] seat={} DRM={} {}x{} XRGB8888 refresh_mHz={refresh} ({state})",
            self.session.seat(),
            self.device.display(),
            self.target.size.w,
            self.target.size.h
        );
    }

    /// 当前没有在途翻页且仍获授权时，主循环才需要为此输出绘制下一帧。
    pub(crate) fn can_present(&self) -> bool {
        self.session.is_active()
            && self
                .active
                .as_ref()
                .is_some_and(|seat| seat.access.pending.is_none() && seat.output.can_present())
    }

    /// 只借用仍获授权的待分发批次。让出绘制与渲染前交付都须先通过此检查。
    pub(crate) fn ready_inputs(&self) -> Option<&[DirectEvent]> {
        (!self.pending.events.is_empty()
            && self.pending.may_submit()
            && self.can_present()
            && self
                .active
                .as_ref()
                .is_some_and(|s| s.access.has_keyboard_lease()))
        .then_some(self.pending.events.as_slice())
    }

    /// 非阻塞地收集同一事件循环的通知，避免 SHM 导入、绘制和像素复制共用一次排空。
    pub(crate) fn poll_devices(&mut self) -> Result<()> {
        // 后续导入或绘制也可能失败，退出前不能只消耗 libseat 的第一跳。
        self.pending.settle(&mut self.events, Duration::ZERO)?;
        Ok(())
    }

    /// 两次设备分发结束后复查整批通知和键盘租约。窗口能否收键仍由会话判定。
    /// 不移动未接收的批次；若转发失败，沿原会话错误路径退出，不重放已发按键。
    pub(crate) fn poll_for_paint(
        &mut self,
        offer: impl FnOnce(&mut Vec<DirectEvent>) -> Result<()>,
    ) -> Result<()> {
        self.poll_devices()?;
        if self.ready_inputs().is_some() {
            offer(&mut self.pending.events)?;
        }
        Ok(())
    }

    /// 离屏绘制可能在 finish 返回后才完成。等待期间允许设备唤醒，不忙等、
    /// 不重入客户端。到期仍由原有的同步读回保证像素有效，不把超时当作完成。
    pub(crate) fn wait_for_drawing(
        &mut self,
        fence: &SyncPoint,
        mut offer: impl FnMut(&mut Vec<DirectEvent>) -> Result<()>,
    ) -> Result<()> {
        self.poll_devices()?;
        let start = Instant::now();
        // 每次 offer 前都已 settle。设备变化、旧翻页和失权批次留给常规 dispatch。
        // 会话只可接走整批普通键，混合批次一律保留原序。
        while self.pending.may_submit() && self.can_present() {
            if !self.pending.events.is_empty()
                && self
                    .active
                    .as_ref()
                    .is_some_and(|s| s.access.has_keyboard_lease())
            {
                offer(&mut self.pending.events)?;
            }
            if fence.is_reached() || start.elapsed() >= Duration::from_millis(20) {
                break;
            }
            self.pending
                .settle(&mut self.events, Duration::from_millis(1))?;
        }
        Ok(())
    }

    fn wait_bound(&self, timeout: Duration) -> Duration {
        if !self.pending.events.is_empty() || !self.pending.may_submit() {
            return Duration::ZERO;
        }
        self.active.as_ref().map_or(timeout, |seat| {
            // 冻结时旧翻页可能永远不会完成，不能让它的超时取代撤权期限或造成忙等。
            match seat.access.pause_wait(Instant::now()) {
                Some(delay) => timeout.min(delay),
                None => seat.output.wait_bound(timeout),
            }
        })
    }

    /// 同时等待底层设备、已连接客户端和新连接。只在本次调用中借用 fd，
    /// 不延长监听套接字寿命。返回后仍由主循环负责 accept、dispatch_clients 和 flush。
    pub(crate) fn dispatch_with_clients<D: 'static>(
        &mut self,
        timeout: Duration,
        display: &Display<D>,
        listener: &ListeningSocket,
    ) -> Result<Vec<DirectEvent>> {
        let timeout = self.wait_bound(timeout);
        if !timeout.is_zero() {
            wait_readable(
                &mut [
                    PollFd::new(&self.events, PollFlags::IN),
                    PollFd::new(display, PollFlags::IN),
                    PollFd::new(listener, PollFlags::IN),
                ],
                timeout,
            )?;
        }
        // 外侧 poll 已消耗等待预算，不能再按原 timeout 阻塞一次。
        self.dispatch(Duration::ZERO)
    }

    /// 一次有界事件分发。暂停后整批旧事件失效，先交还所有资源再考虑重新进入。
    pub(crate) fn dispatch(&mut self, timeout: Duration) -> Result<Vec<DirectEvent>> {
        let timeout = self.wait_bound(timeout);
        let mut batch = self.pending.finish(&mut self.events, timeout)?;
        if batch.removed {
            self.revoke();
            return Ok(vec![DirectEvent::Quit]);
        }
        let active = self.session.is_active();
        if let Some(seat) = &mut self.active {
            match seat.access.check(&mut batch, active, Instant::now()) {
                Ok(SeatStep::Live) => {
                    if batch.changed {
                        match seat
                            .access
                            .observe_drm(seat.output.connected(), Instant::now())?
                        {
                            Some(true) => batch.events.push(DirectEvent::Redraw),
                            Some(false) => {
                                self.revoke();
                                return Ok(vec![DirectEvent::Quit]);
                            }
                            None => {
                                seat.freeze();
                                return Ok(Vec::new());
                            }
                        }
                    }
                    if seat.output.complete(batch.flipped)? {
                        batch.events.push(DirectEvent::Presented);
                    }
                }
                Ok(SeatStep::AwaitPause) => {
                    seat.freeze();
                }
                Ok(SeatStep::Revoke) => {
                    self.revoke();
                    eprintln!("[Sky Mirror] seat 已暂停，丢弃旧输入和扫描缓冲");
                }
                Err(error) => {
                    // 只有仍持有有效租约的输出才允许在 Drop 时尝试恢复 CRTC。
                    self.active = None;
                    return Err(error.into());
                }
            }
        }
        if self.active.is_none()
            && active
            && let Some(seat) = ActiveSeat::open(
                &mut self.events,
                &self.session,
                &self.device,
                Some(self.target),
            )?
        {
            self.active = Some(seat);
            self.report_mode("seat 已恢复，已重建输入与原连接器的扫描缓冲");
            batch
                .events
                .extend([DirectEvent::Resume, DirectEvent::Redraw]);
        }
        Ok(batch.events)
    }

    /// 失去授权时禁止尝试 modeset 或还原另一个会话正在使用的屏幕。
    fn revoke(&mut self) {
        if let Some(mut seat) = self.active.take() {
            seat.output.revoke();
        }
    }

    /// true 仅表示 KMS 接受提交。撤权、输出变化或复制中断时保留帧回调，
    /// 由下一轮 dispatch 处理整个批次，不能把部分更新的后备缓冲交给 KMS。
    pub(crate) fn present(
        &mut self,
        pixels: &[u8],
        stride: usize,
        flip_y: bool,
        mut offer: impl FnMut(&mut Vec<DirectEvent>) -> Result<()>,
    ) -> Result<bool> {
        // 输出在复制时独占借用。本轮租约本身不会更新，新通知仍逐次检查。
        let keyboard = self
            .active
            .as_ref()
            .is_some_and(|seat| seat.access.has_keyboard_lease() && seat.output.can_present());
        let mut checkpoint = || {
            self.pending.copy_checkpoint(
                &mut self.events,
                || self.session.is_active(),
                keyboard,
                &mut offer,
            )
        };
        if !checkpoint()? {
            return Ok(false);
        }
        let seat = self
            .active
            .as_mut()
            .filter(|seat| seat.access.pending.is_none())
            .ok_or("seat 已暂停，拒绝向 DRM 提交")?;
        match seat.access.submit_checked(checkpoint, |check| {
            seat.output.present(pixels, stride, flip_y, check)
        })? {
            Some(accepted) => Ok(accepted),
            None => {
                seat.freeze();
                Ok(false)
            }
        }
    }
}
