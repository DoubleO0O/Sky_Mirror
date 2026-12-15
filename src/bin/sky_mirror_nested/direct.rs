//! 单输出直接会话。启动者必须是登录器授予活动 seat 的普通用户。
//!
//! 此模块只持有 Linux 资源，将输入和提交结果返回共用的 Wayland 运行循环。
//! KMS 只接收 XRGB8888 图像，不依赖客户缓冲区、EGL 或物理 GPU 加速。

#[path = "direct/launcher.rs"]
mod launcher;
#[path = "direct/offscreen.rs"]
mod offscreen;
#[path = "direct/scanout.rs"]
mod scanout;

pub(crate) use launcher::{LaunchAction, Launcher};
pub(crate) use offscreen::Offscreen;

use std::{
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
        session::{Event as SessionEvent, Session, libseat::LibSeatSession},
        udev::{UdevBackend, UdevEvent, primary_gpu},
    },
    reexports::{
        calloop::{EventLoop, LoopHandle, RegistrationToken},
        input::{Libinput, LibinputInterface},
        rustix::{
            self,
            fs::{OFlags, fcntl_getfl, fcntl_setfl},
            io::{FdFlags, fcntl_getfd, fcntl_setfd},
        },
    },
    utils::{Physical, Size},
};

use scanout::Output;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// 直接后端向主循环交付的事件。设备事件不能直接修改 Core。
pub(crate) enum DirectEvent {
    /// 已由 Smithay 归一化的输入，键码已经包含 XKB 偏移量。
    Input(InputEvent<LibinputInputBackend>),
    /// 当前会话失去设备权限，调用者必须同步撤销下游焦点。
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
    changed: bool,
    removed: bool,
}

impl Batch {
    fn dispatch(events: &mut EventLoop<'_, Self>, timeout: Duration) -> Result<Self> {
        let mut batch = Self::default();
        events.dispatch(timeout, &mut batch)?;
        // libseat 的 fd 就绪只把通知写入独立 channel。再分发一次，不等下个输入或
        // 翻页唤醒。即使首批只有 seat fd，也不能在下一次绘制时继续使用旧授权。
        events.dispatch(Duration::ZERO, &mut batch)?;
        if batch.paused || batch.removed {
            batch.events.clear();
            batch.flipped = false;
        }
        Ok(batch)
    }
}

/// Smithay 的 libseat 后端忽略 open flags。设备交给事件循环或 libinput 之前，
/// 必须在原 fd 上显式阻止 exec 继承。O_NONBLOCK 单独作用于打开文件的状态。
fn configure_device(fd: &impl AsFd) -> rustix::io::Result<()> {
    fcntl_setfd(fd, fcntl_getfd(fd)? | FdFlags::CLOEXEC)?;
    fcntl_setfl(fd, fcntl_getfl(fd)? | OFlags::NONBLOCK)
}

/// 保留 Smithay 的 libseat 打开与归还路径，覆盖启动时和后续热插拔申请的每个设备。
struct PrivateInput(LibinputSessionInterface<LibSeatSession>);

impl LibinputInterface for PrivateInput {
    fn open_restricted(&mut self, path: &Path, flags: i32) -> std::result::Result<OwnedFd, i32> {
        let fd = self.0.open_restricted(path, flags)?;
        if let Err(error) = configure_device(&fd) {
            // 不能仅 drop fd，否则 libseat 内仍会保留已失效的设备登记。
            self.0.close_restricted(fd);
            return Err(error.raw_os_error());
        }
        Ok(fd)
    }

    fn close_restricted(&mut self, fd: OwnedFd) {
        self.0.close_restricted(fd);
    }
}

/// 只在 seat 可用时存在的一组输入和显示资源。
struct ActiveSeat {
    output: Output,
    input: Libinput,
    input_token: RegistrationToken,
    handle: LoopHandle<'static, Batch>,
}

impl ActiveSeat {
    /// 每次恢复都新建 libinput context 和扫描缓冲，不复用已被 logind 收回的设备。
    fn open(
        handle: LoopHandle<'static, Batch>,
        session: &LibSeatSession,
        path: &Path,
        size: Option<Size<i32, Physical>>,
    ) -> Result<Self> {
        let output = Output::open(handle.clone(), session, path, size)?;
        let mut input = Libinput::new_with_udev(PrivateInput(session.clone().into()));
        input
            .udev_assign_seat(&session.seat())
            .map_err(|()| io::Error::other("libinput 无法绑定当前登录会话的 seat"))?;
        let input_token = handle
            .insert_source(
                LibinputInputBackend::new(input.clone()),
                |event, _, batch| {
                    batch.events.push(DirectEvent::Input(event));
                },
            )
            .map_err(|e| e.error)?;
        Ok(Self {
            output,
            input,
            input_token,
            handle,
        })
    }
}

impl Drop for ActiveSeat {
    fn drop(&mut self) {
        // 先撤销回调，再经 LibinputSessionInterface 把设备交还给仍然存活的 libseat。
        self.handle.remove(self.input_token);
        self.input.suspend();
    }
}

/// 唯一的直接会话 owner。字段按声明顺序释放，最后销毁持有 libseat 强引用的事件循环。
pub(crate) struct DirectBackend {
    active: Option<ActiveSeat>,
    session: LibSeatSession,
    events: EventLoop<'static, Batch>,
    device: PathBuf,
    size: Size<i32, Physical>,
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

        let active = ActiveSeat::open(handle, &session, &device, None)?;
        let size = active.output.size();
        eprintln!(
            "[Sky Mirror] seat={seat} DRM={} {}x{} XRGB8888",
            device.display(),
            size.w,
            size.h
        );
        Ok(Self {
            active: Some(active),
            session,
            events,
            device,
            size,
        })
    }

    /// 当前单输出的物理像素尺寸。恢复时要求设备仍支持该分辨率。
    pub(crate) fn size(&self) -> Size<i32, Physical> {
        self.size
    }

    /// 当前没有在途翻页且仍获授权时，主循环才需要为此输出绘制下一帧。
    pub(crate) fn can_present(&self) -> bool {
        self.session.is_active()
            && self
                .active
                .as_ref()
                .is_some_and(|seat| seat.output.can_present())
    }

    /// 一次有界事件分发。暂停后整批旧事件失效，先交还所有资源再考虑重新进入。
    pub(crate) fn dispatch(&mut self, timeout: Duration) -> Result<Vec<DirectEvent>> {
        let timeout = self
            .active
            .as_ref()
            .map_or(timeout, |seat| seat.output.wait_bound(timeout));
        let mut batch = Batch::dispatch(&mut self.events, timeout)?;
        if batch.removed {
            self.revoke();
            return Ok(vec![DirectEvent::Quit]);
        }
        if batch.paused || !self.session.is_active() {
            batch.events.clear();
            if self.active.is_some() {
                self.revoke();
                batch.events.push(DirectEvent::Pause);
            }
            if !self.session.is_active() {
                return Ok(batch.events);
            }
        }
        if let Some(seat) = &mut self.active {
            if batch.changed {
                if !seat.output.connected()? {
                    self.revoke();
                    return Ok(vec![DirectEvent::Quit]);
                }
                batch.events.push(DirectEvent::Redraw);
            }
            if seat.output.complete(batch.flipped)? {
                batch.events.push(DirectEvent::Presented);
            }
        } else {
            self.active = Some(ActiveSeat::open(
                self.events.handle(),
                &self.session,
                &self.device,
                Some(self.size),
            )?);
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

    /// 只拷贝本次输入的可见像素，stride 是源图每行字节数。翻页完成另由 dispatch 返回。
    pub(crate) fn present(&mut self, pixels: &[u8], stride: usize, flip_y: bool) -> Result<()> {
        let seat = self.active.as_mut().ok_or("seat 已暂停，拒绝向 DRM 提交")?;
        seat.output.present(pixels, stride, flip_y)?;
        Ok(())
    }
}
