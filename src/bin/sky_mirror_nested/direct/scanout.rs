//! 仅管理一条 KMS 连接。两个 dumb buffer 交替扫描，既不把真实设备交给
//! Core，也不要求 VM 驱动能把 EGL 纹理直接导出为可扫描的 DMA-BUF。

use std::{
    cell::Cell,
    io,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    path::Path,
    rc::Rc,
    time::{Duration, Instant},
};

use memmap2::{Advice, MmapMut, MmapOptions};
use smithay::{
    backend::session::{Session, libseat::LibSeatSession},
    reexports::{
        calloop::{
            Interest, LoopHandle, Mode as PollMode, PostAction, RegistrationToken, generic::Generic,
        },
        drm::{
            self, Device as _, DriverCapability,
            buffer::{Buffer, DrmFourcc},
            control::{
                Device as _, Event, Mode, ModeFlags, ModeTypeFlags, PageFlipFlags, connector, crtc,
                dumbbuffer::DumbBuffer, framebuffer,
            },
        },
        rustix::fs::OFlags,
    },
    utils::{Physical, Size},
};

use super::{Batch, Result, configure_device};

/// ioctl 只借用 libseat 发出的描述符。不能自行 open、抢占 DRM master 或绕过 seat 权限。
struct Card<'a>(BorrowedFd<'a>);

impl AsFd for Card<'_> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0
    }
}

impl drm::Device for Card<'_> {}
impl drm::control::Device for Card<'_> {}

/// 最后一个所有者释放时把原始 fd 交回 libseat。中途初始化失败也走同一条退出路径。
struct Lease {
    session: LibSeatSession,
    fd: Option<OwnedFd>,
    revoked: Cell<bool>,
}

impl Lease {
    fn open(session: &LibSeatSession, path: &Path) -> Result<Rc<Self>> {
        let mut session = session.clone();
        let fd = session.open(path, OFlags::RDWR | OFlags::CLOEXEC | OFlags::NONBLOCK)?;
        let lease = Rc::new(Self {
            session,
            fd: Some(fd),
            revoked: Cell::new(false),
        });
        let card = lease.card()?;
        // 配置失败由上方的租约 owner 归还原 fd，事件源的副本由 try_clone_to_owned 带 CLOEXEC。
        configure_device(&card)?;
        if card.get_driver_capability(DriverCapability::DumbBuffer)? == 0 {
            return Err("当前 DRM 设备不支持 dumb buffer".into());
        }
        Ok(lease)
    }

    fn card(&self) -> io::Result<Card<'_>> {
        if self.revoked.get() || !self.session.is_active() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "DRM seat 已暂停",
            ));
        }
        self.fd
            .as_ref()
            .map(|fd| Card(fd.as_fd()))
            .ok_or_else(|| io::Error::other("设备已关闭"))
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(fd) = self.fd.take()
            && let Err(error) = self.session.close(fd)
        {
            eprintln!("[Sky Mirror] 归还 DRM 设备失败: {error}");
        }
    }
}

/// 在同一 DRM 节点上恢复时固定原连接器和扫描尺寸，不推断 EDID 或物理屏幕身份。
#[derive(Clone, Copy)]
pub(super) struct OutputTarget {
    connector: connector::Handle,
    pub(super) size: Size<i32, Physical>,
}

impl OutputTarget {
    fn accepts(self, id: connector::Handle, size: Size<i32, Physical>) -> bool {
        self.connector == id && self.size == size
    }
}

/// 记录本次接手的连接与原有 CRTC 状态；只还原由本会话改动过的 CRTC。
struct Route {
    connector: connector::Handle,
    previous: crtc::Info,
    mode: Mode,
}

impl Route {
    fn find(card: &Card<'_>, target: Option<OutputTarget>) -> Result<Self> {
        let resources = card.resource_handles()?;
        let mut connected = None;
        for &id in resources.connectors() {
            let info = card.get_connector(id, true)?;
            if info.state() == connector::State::Connected && connected.replace(info).is_some() {
                return Err("直接会话当前只支持一个已连接输出，未接管多个屏幕".into());
            }
        }
        let connector = connected.ok_or("没有已连接的 DRM 输出")?;
        let current = connector
            .current_encoder()
            .map(|enc| card.get_encoder(enc))
            .transpose()?
            .and_then(|encoder| encoder.crtc());

        // 沿用该连接器的当前 CRTC，或在允许的 encoder 掩码中找未占用的 CRTC。
        let previous = if let Some(crtc) = current {
            card.get_crtc(crtc)?
        } else {
            let mut available = None;
            'search: for &id in connector.encoders() {
                for handle in resources.filter_crtcs(card.get_encoder(id)?.possible_crtcs()) {
                    let crtc = card.get_crtc(handle)?;
                    if crtc.mode().is_none() && crtc.framebuffer().is_none() {
                        available = Some(crtc);
                        break 'search;
                    }
                }
            }
            available.ok_or("连接器没有可以安全使用的 CRTC")?
        };
        let mode = connector
            .modes()
            .iter()
            .copied()
            .filter(|mode| {
                target.is_none_or(|expected| expected.accepts(connector.handle(), mode_size(*mode)))
            })
            .max_by_key(|mode| {
                (
                    Some(*mode) == previous.mode(),
                    mode.mode_type().contains(ModeTypeFlags::PREFERRED),
                    u32::from(mode.size().0) * u32::from(mode.size().1),
                    mode.vrefresh(),
                )
            })
            .ok_or(if target.is_some() {
                "恢复失败：原 DRM 连接器或原扫描尺寸已不可用"
            } else {
                "当前 DRM 输出没有可用的显示模式"
            })?;
        Ok(Self {
            connector: connector.handle(),
            previous,
            mode,
        })
    }

    fn restore(&self, card: &Card<'_>) -> io::Result<()> {
        match (self.previous.framebuffer(), self.previous.mode()) {
            (Some(fb), Some(mode)) => card.set_crtc(
                self.previous.handle(),
                Some(fb),
                self.previous.position(),
                &[self.connector],
                Some(mode),
            ),
            _ => card.set_crtc(self.previous.handle(), None, (0, 0), &[], None),
        }
    }
}

fn mode_size(mode: Mode) -> Size<i32, Physical> {
    let (w, h) = mode.size();
    (i32::from(w), i32::from(h)).into()
}

/// 像素时钟单位为 kHz，扫描总量包含消隐区。沿用 Smithay 的隔行、双扫与 vscan
/// 语义，保留完整分数至最后一步再舍入至 mHz，不用取整后的 vrefresh 猜测。
fn mode_millihz(
    clock_khz: u32,
    htotal: u16,
    vtotal: u16,
    flags: ModeFlags,
    vscan: u16,
) -> Option<u32> {
    // u32 像素时钟和三个 u16 扫描量分别提升到 u64 后，相乘及最终舍入均不会溢出。
    let mut clock = u64::from(clock_khz) * 1_000_000;
    let mut pixels = u64::from(htotal) * u64::from(vtotal) * u64::from(vscan.max(1));
    if flags.contains(ModeFlags::INTERLACE) {
        clock *= 2;
    }
    if flags.contains(ModeFlags::DBLSCAN) {
        pixels *= 2;
    }
    let refresh = (clock + pixels / 2).checked_div(pixels)?;
    u32::try_from(refresh).ok().filter(|rate| *rate != 0)
}

/// 一块扫描缓冲的 CPU 映射。不能跨缓冲或跨租约复用，更不能把映射当作写权限。
#[derive(Default)]
enum ScanPages {
    #[default]
    Vacant,
    Mapped(MmapMut),
    /// 驱动不支持该映射范围或无法禁止继承、转储时，每次复制后立即解除临时映射。
    Transient,
}

impl ScanPages {
    /// 只有后备面能借出可写切片。建立映射的权限错误必须交回原撤权路径。
    fn writable(
        &mut self,
        open: impl FnOnce() -> io::Result<Option<MmapMut>>,
    ) -> io::Result<Option<&mut [u8]>> {
        if matches!(self, Self::Vacant) {
            *self = match open()? {
                Some(view) => Self::Mapped(view),
                None => Self::Transient,
            };
        }
        match self {
            Self::Mapped(view) => Ok(Some(view)),
            _ => Ok(None),
        }
    }

    /// 只解除当前映射。驱动不支持长期保留的结论随本块缓冲失效。
    fn release(&mut self) {
        if matches!(self, Self::Mapped(_)) {
            *self = Self::Vacant;
        }
    }
}

/// 只映射可见像素和中间的行填充，不把设备 fd 的文件长度当作平面容量。
fn scan_span(width: u32, height: u32, pitch: u32) -> io::Result<usize> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "无效的 DRM 映射跨度");
    let row = width
        .checked_mul(4)
        .filter(|&n| n != 0 && n <= pitch)
        .ok_or_else(invalid)?;
    (height.checked_sub(1).ok_or_else(invalid)? as usize)
        .checked_mul(pitch as usize)
        .and_then(|n| n.checked_add(row as usize))
        .filter(|&n| n <= isize::MAX as usize)
        .ok_or_else(invalid)
}

/// 使用与 drm-rs 临时映射相同的 MAP_DUMB。映射独立拥有，避免延长句柄借用。
fn map_scan_pages(card: &Card<'_>, pixels: &DumbBuffer) -> io::Result<Option<MmapMut>> {
    let (width, height) = pixels.size();
    let span = scan_span(width, height, pixels.pitch())?;
    let info = drm_ffi::mode::dumbbuffer::map(card.as_fd(), pixels.handle().into(), 0, 0)?;
    // SAFETY: sysconf 只查询常量，不接收指针。拒绝隐式向前取整的设备偏移。
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page <= 0
        || !info.offset.is_multiple_of(page as u64)
        || info
            .offset
            .checked_add(span as u64)
            .is_none_or(|end| end > i64::MAX as u64)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "无效的 DRM 映射偏移",
        ));
    }
    // SAFETY: 长度和偏移属于同一租约创建的私有缓冲。不会另建可写别名或交给
    // 外部写者，仅在无在途翻页时借用后备面。销毁缓冲或关闭设备前解除映射。
    let mapping = unsafe {
        MmapOptions::new()
            .offset(info.offset)
            .len(span)
            .map_mut(&card.as_fd())
    };
    retain_scan_mapping(mapping)
}

/// 有的驱动只接受按完整分配长度映射。仅在 mmap 报参数或能力不兼容时
/// 回到 drm-rs 的完整映射。MAP_DUMB、授权和设备故障仍沿原错误路径传播。
fn retain_scan_mapping(mapping: io::Result<MmapMut>) -> io::Result<Option<MmapMut>> {
    let view = match mapping {
        Err(error) if matches!(error.raw_os_error(), Some(libc::EINVAL | libc::EOPNOTSUPP)) => {
            return Ok(None);
        }
        result => result?,
    };
    if view.advise(Advice::DontFork).is_err() || view.advise(Advice::DontDump).is_err() {
        return Ok(None);
    }
    Ok(Some(view))
}

/// 每块缓冲独占一个 framebuffer 和可选映射。可写切片只存在于后备面复制期间。
struct ScanBuffer {
    lease: Rc<Lease>,
    pixels: DumbBuffer,
    pages: ScanPages,
    fb: framebuffer::Handle,
}

impl ScanBuffer {
    fn new(lease: &Rc<Lease>, mode: Mode) -> io::Result<Self> {
        let card = lease.card()?;
        let (w, h) = mode.size();
        let pixels = card.create_dumb_buffer((w.into(), h.into()), DrmFourcc::Xrgb8888, 32)?;
        let fb = match card.add_framebuffer(&pixels, 24, 32) {
            Ok(fb) => fb,
            Err(error) => {
                // framebuffer 未创建，只有 CREATE_DUMB 的 handle 需要补偿。
                if let Err(cleanup) = card.destroy_dumb_buffer(pixels) {
                    eprintln!("[Sky Mirror] 释放未注册的扫描缓冲失败: {cleanup}");
                }
                return Err(error);
            }
        };
        Ok(Self {
            lease: Rc::clone(lease),
            pixels,
            pages: ScanPages::default(),
            fb,
        })
    }

    fn copy(
        &mut self,
        src: &[u8],
        stride: usize,
        flip_y: bool,
        checkpoint: impl FnMut() -> io::Result<bool>,
    ) -> io::Result<bool> {
        let card = self.lease.card()?;
        let (width, height) = self.pixels.size();
        let pitch = self.pixels.pitch() as usize;
        // 即使命中缓存也已经经过 lease.card()。临时与常驻映射不能重叠。
        let mut transient;
        let dst = match self
            .pages
            .writable(|| map_scan_pages(&card, &self.pixels))?
        {
            Some(view) => view,
            None => {
                transient = self.lease.card()?.map_dumb_buffer(&mut self.pixels)?;
                &mut transient[..]
            }
        };
        copy_rows(
            dst,
            pitch,
            src,
            stride,
            (width as usize, height as usize),
            flip_y,
            checkpoint,
        )
    }
}

impl Drop for ScanBuffer {
    fn drop(&mut self) {
        self.pages.release();
        // 授权已收回时不再执行 ioctl；最后关闭 fd 由内核收回该文件的 framebuffer 和 GEM 对象。
        let Ok(card) = self.lease.card() else { return };
        if let Err(error) = card.destroy_framebuffer(self.fb) {
            eprintln!("[Sky Mirror] 注销 framebuffer 失败: {error}");
        }
        if let Err(error) = card.destroy_dumb_buffer(self.pixels) {
            eprintln!("[Sky Mirror] 销毁扫描缓冲失败: {error}");
        }
    }
}

/// 先审核两个平面的最后一个可读写字节，再开始逐行复制，避免错误输入留下半帧。
fn copy_rows(
    dst: &mut [u8],
    pitch: usize,
    src: &[u8],
    stride: usize,
    (width, height): (usize, usize),
    flip_y: bool,
    mut checkpoint: impl FnMut() -> io::Result<bool>,
) -> io::Result<bool> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "XRGB8888 尺寸、步幅或缓冲区长度无效",
        )
    };
    let bytes = width.checked_mul(4).ok_or_else(invalid)?;
    let last = height.checked_sub(1).ok_or_else(invalid)?;
    let fits = |step: usize, len: usize| {
        step >= bytes
            && last
                .checked_mul(step)
                .and_then(|offset| offset.checked_add(bytes))
                .is_some_and(|end| end <= len)
    };
    if bytes == 0 || !fits(pitch, dst.len()) || !fits(stride, src.len()) {
        return Err(invalid());
    }
    // 首次写入映射页可能很慢。每批行之间处理设备，暂停仅使后备缓冲失效。
    // 下次提交仍会完整覆盖；不能在这里注销设备或变更扫描面。
    for y in 0..height {
        if y.is_multiple_of(128) && !checkpoint()? {
            return Ok(false);
        }
        let from = if flip_y { last - y } else { y } * stride;
        let to = y * pitch;
        dst[to..to + bytes].copy_from_slice(&src[from..from + bytes]);
    }
    Ok(true)
}

/// 首次 modeset 同步返回，后续只允许一个在途 page flip。未收到完成事件前不重用任何一面。
#[derive(Default)]
enum FrameState {
    #[default]
    Cold,
    Modeset,
    Visible(usize),
    Pending {
        next: usize,
        submitted: Instant,
    },
}

const FLIP_TIMEOUT: Duration = Duration::from_secs(2);

impl FrameState {
    fn available(&self) -> Option<usize> {
        match self {
            Self::Cold => Some(0),
            Self::Visible(front) => Some(1 - front),
            _ => None,
        }
    }

    fn wait_bound(&self, timeout: Duration, now: Instant) -> Duration {
        match self {
            Self::Modeset => Duration::ZERO,
            Self::Pending { submitted, .. } => {
                timeout.min(FLIP_TIMEOUT.saturating_sub(now.saturating_duration_since(*submitted)))
            }
            _ => timeout,
        }
    }

    fn complete(&mut self, flipped: bool, now: Instant) -> io::Result<bool> {
        let front = match *self {
            Self::Modeset => 0,
            Self::Pending { next, .. } if flipped => next,
            Self::Pending { submitted, .. }
                if now.saturating_duration_since(submitted) >= FLIP_TIMEOUT =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "DRM 翻页完成事件超时",
                ));
            }
            _ => return Ok(false),
        };
        *self = Self::Visible(front);
        Ok(true)
    }
}

/// 仅为当前激活周期持有显示路由、双缓冲和翻页事件源。
pub(super) struct Output {
    lease: Rc<Lease>,
    route: Route,
    buffers: [ScanBuffer; 2],
    frame: FrameState,
    token: Option<RegistrationToken>,
    handle: LoopHandle<'static, Batch>,
}

impl Output {
    /// 在分配好双缓冲之后注册翻页通知。首次真正改变输出须等到提交了有效像素。
    pub(super) fn open(
        handle: LoopHandle<'static, Batch>,
        session: &LibSeatSession,
        path: &Path,
        target: Option<OutputTarget>,
    ) -> Result<Self> {
        let lease = Lease::open(session, path)?;
        let card = lease.card()?;
        let route = Route::find(&card, target)?;
        let buffers = [
            ScanBuffer::new(&lease, route.mode)?,
            ScanBuffer::new(&lease, route.mode)?,
        ];
        let crtc = route.previous.handle();
        let session = session.clone();
        let source = Generic::new(
            card.as_fd().try_clone_to_owned()?,
            Interest::READ,
            PollMode::Level,
        );
        let token = handle
            .insert_source(source, move |ready, fd, batch| {
                // 同批零等待 drain 不再次读取已失败的 fd，保留第一次内核错误的 errno。
                if !session.is_active() || batch.output_error.is_some() {
                    return Ok(PostAction::Continue);
                }
                // 旧 fd 的错误也可能先于撤权通知到达。由主循环合并当前批次后裁决，
                // 仍有授权且未冻结的真实读错误照常返回，不能使旧 fd 的错误越过 Pause。
                if ready.error {
                    batch.output_error = Some(io::Error::other("DRM 事件源已失效"));
                    return Ok(PostAction::Continue);
                }
                let device = Card(fd.as_fd());
                match device.receive_events() {
                    Ok(mut events) => {
                        batch.flipped |= events.any(
                            |event| matches!(event, Event::PageFlip(done) if done.crtc == crtc),
                        );
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    Err(e) => batch.output_error = Some(e),
                }
                Ok(PostAction::Continue)
            })
            .map_err(|e| e.error)?;
        Ok(Self {
            lease,
            route,
            buffers,
            frame: FrameState::Cold,
            token: Some(token),
            handle,
        })
    }

    /// 记录初次选择的连接器与扫描尺寸，暂停时不保留任何设备引用。
    pub(super) fn target(&self) -> OutputTarget {
        OutputTarget {
            connector: self.route.connector,
            size: mode_size(self.route.mode),
        }
    }

    /// 当前选择的 KMS 模式标称刷新率，不代表实际完成翻页或客户端绘制的速率。
    pub(super) fn refresh_millihz(&self) -> Option<u32> {
        let mode = self.route.mode;
        mode_millihz(
            mode.clock(),
            mode.hsync().2,
            mode.vsync().2,
            mode.flags(),
            mode.vscan(),
        )
    }

    /// 热插拔后只复核原有输出，不能悄悄接管新设备。
    pub(super) fn connected(&self) -> io::Result<bool> {
        let info = self
            .lease
            .card()?
            .get_connector(self.route.connector, true)?;
        Ok(info.state() == connector::State::Connected && info.modes().contains(&self.route.mode))
    }

    /// 有空闲的后缓冲时才允许绘制下一帧。
    pub(super) fn can_present(&self) -> bool {
        self.frame.available().is_some()
    }

    /// 将外层等待时间限制在剩余的翻页期限内。
    pub(super) fn wait_bound(&self, timeout: Duration) -> Duration {
        self.frame.wait_bound(timeout, Instant::now())
    }

    /// 仅消费已同步返回的 modeset 或匹配本 CRTC 的翻页完成通知。
    pub(super) fn complete(&mut self, flipped: bool) -> io::Result<bool> {
        self.frame.complete(flipped, Instant::now())
    }

    /// 旧租约永久失效。即使同一批事件内马上重获 seat，也不得再通过旧 fd 操作显示器。
    pub(super) fn revoke(&mut self) {
        self.lease.revoked.set(true);
        self.release_pages();
    }

    /// 冻结、撤权或中断复制时立即解除两面的映射，不等待下次 modeset。
    fn release_pages(&mut self) {
        for buffer in &mut self.buffers {
            buffer.pages.release();
        }
    }

    /// 事件源持有 dup fd。冻结期间先停止接收旧翻页，最终是否还原由租约授权决定。
    pub(super) fn stop_events(&mut self) {
        self.release_pages();
        if let Some(token) = self.token.take() {
            self.handle.remove(token);
        }
    }

    /// 写入未在扫描的缓冲。只有 KMS 接受操作后才改变提交状态。
    pub(super) fn present(
        &mut self,
        src: &[u8],
        stride: usize,
        flip_y: bool,
        mut checkpoint: impl FnMut() -> io::Result<bool>,
    ) -> io::Result<bool> {
        let index = self
            .frame
            .available()
            .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "上一帧尚未完成"))?;
        let copied = self.buffers[index]
            .copy(src, stride, flip_y, &mut checkpoint)
            .and_then(|done| if done { checkpoint() } else { Ok(false) });
        if !matches!(copied, Ok(true)) {
            self.release_pages();
            return copied;
        }
        let buffer = &self.buffers[index];
        let card = self.lease.card()?;
        let crtc = self.route.previous.handle();
        if matches!(self.frame, FrameState::Cold) {
            card.set_crtc(
                crtc,
                Some(buffer.fb),
                (0, 0),
                &[self.route.connector],
                Some(self.route.mode),
            )?;
            self.frame = FrameState::Modeset;
        } else {
            card.page_flip(crtc, buffer.fb, PageFlipFlags::EVENT, None)?;
            self.frame = FrameState::Pending {
                next: index,
                submitted: Instant::now(),
            };
        }
        Ok(true)
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        // 事件源持有 dup fd。先注销它，再还原本会话接手的 CRTC，最后释放缓冲与原 fd。
        self.stop_events();
        if matches!(self.frame, FrameState::Cold) {
            return;
        }
        let Ok(card) = self.lease.card() else { return };
        match card.get_crtc(self.route.previous.handle()) {
            Ok(current)
                if self
                    .buffers
                    .iter()
                    .any(|buf| Some(buf.fb) == current.framebuffer()) =>
            {
                if let Err(error) = self.route.restore(&card) {
                    eprintln!("[Sky Mirror] 恢复原显示模式失败: {error}");
                }
            }
            Ok(_) => {} // 已被其他 owner 接管，不能覆盖其模式。
            Err(error) => eprintln!("[Sky Mirror] 退出前读取 CRTC 失败: {error}"),
        }
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
