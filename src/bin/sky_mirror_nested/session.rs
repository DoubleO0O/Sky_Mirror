//! 普通用户的单输出独立会话。登录器负责分配 seat，libseat 负责设备授权。
//! 不启动 Winit，不向其它合成器申请窗口，也不改变设备节点权限。

use super::*;
use crate::direct::{DirectBackend, DirectEvent, Offscreen};
use std::{
    os::unix::fs::MetadataExt,
    sync::atomic::{AtomicBool, Ordering},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

static EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn request_exit(_: libc::c_int) {
    // 信号上下文不能记录日志、调用 EGL、分配内存或等待子进程。
    EXIT_REQUESTED.store(true, Ordering::Relaxed);
}

fn listen_for_exit() -> std::io::Result<()> {
    // SAFETY: 独立会话在创建渲染线程前安装进程级处理器。仅写原子标记，不阻塞信号；
    // exec 后子进程恢复默认处置。正常退出与运行错误都通过主线程执行清理。
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = request_exit as *const () as libc::sighandler_t;
        if libc::sigemptyset(&mut action.sa_mask) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

/// 独立会话必须使用登录器提供的私有运行目录，不能落入 Nested 的临时目录后备路径。
fn validate_runtime(path: &Path, uid: u32) -> Result<()> {
    if uid == 0 || !path.is_absolute() {
        return Err("独立会话要求普通用户和绝对路径 XDG_RUNTIME_DIR".into());
    }
    let meta = path.symlink_metadata()?;
    if !meta.is_dir()
        || meta.uid() != uid
        || meta.mode() & 0o7777 != 0o700
        || path.canonicalize()? != path
    {
        return Err("XDG_RUNTIME_DIR 必须是当前用户所有的 0700 真实目录".into());
    }
    Ok(())
}

impl NestedCompositor {
    /// 设备重建不会补发暂停期间的释放事件。先撤销焦点，再清空 seat 内的按键状态。
    pub(super) fn pause_seat(&mut self) {
        self.clear_host_focus();
        let time = self.start_time.elapsed().as_millis() as u32;
        if let Some(keyboard) = self.seat.get_keyboard() {
            for key in keyboard.pressed_keys() {
                keyboard.input::<(), _>(
                    self,
                    key,
                    KeyState::Released,
                    SERIAL_COUNTER.next_serial(),
                    time,
                    |_, _, _| FilterResult::Forward,
                );
            }
        }
        if let Some(pointer) = self.seat.get_pointer() {
            for button in std::mem::take(&mut self.forwarded_buttons) {
                pointer.button(
                    self,
                    &ButtonEvent {
                        button,
                        state: ButtonState::Released,
                        serial: SERIAL_COUNTER.next_serial(),
                        time,
                    },
                );
            }
            pointer.frame(self);
        }
    }
}

impl SceneClock {
    /// KMS 可在相同分辨率下重选刷新率。时序未知时向客户端报告 0，
    /// 内部使用原有的调度上限，实际提交仍须等待扫描缓冲空闲。
    pub(super) fn sync_direct_mode(&mut self, state: &NestedCompositor, millihz: Option<u32>) {
        let refresh = millihz.and_then(|r| i32::try_from(r).ok()).unwrap_or(0);
        let size = state.output_size;
        state.replace_output_mode(Mode {
            size: (size.width as i32, size.height as i32).into(),
            refresh,
        });
        self.frame_interval = 1_000_000_000_000u64
            .checked_div(refresh as u64)
            .map(Duration::from_nanos)
            .unwrap_or(Self::FRAME_INTERVAL);
        self.last_frame = None;
    }
}

/// 独立登录与同一账户下的 Nested 可以并行，不能交替覆盖同一个布局文件。
fn session_path() -> PathBuf {
    default_session_path().with_file_name("session-kms.json")
}

/// 布局可从 USERPROFILE 或相对路径恢复。可信输入法只认本次登录的绝对 XDG/HOME。
fn login_directory<'a>(
    layout: &'a Path,
    xdg: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<&'a Path> {
    let source = xdg.filter(|value| !value.is_empty()).or(home)?;
    if !Path::new(source).is_absolute() {
        return None;
    }
    layout.parent()
}

/// 未确认过一次实际呈现的登录不具备可保存的桌面状态。
fn finish_display(presented: bool) -> Result<()> {
    if presented {
        Ok(())
    } else {
        Err("独立会话在首帧呈现前退出，保留原会话文件".into())
    }
}

/// 新窗口接管焦点前给旧焦点一次已就绪输入的处理机会。首图提交中断时，
/// 保留已通过设备校验的事件，等该场景提交后再发，撤权时整批作废。
#[derive(Default)]
pub(super) struct FrameInput {
    checked: bool,
    input_until: Option<Instant>,
    deadline: Option<Instant>,
    retry_on_resume: bool,
    held: Vec<DirectEvent>,
    last_target: Option<WlSurface>,
}

impl FrameInput {
    const FOCUS_TIMEOUT: Duration = Duration::from_secs(2);

    /// 只在输出接受提交后记住实际键盘目标。暂停时清空，不能跨租约复用。
    pub(super) fn remember_target(&mut self, state: &NestedCompositor) {
        self.last_target = state.typing_surface();
    }

    /// 只记录本轮确实要首次导入的唯一根窗口。提交被打断不能产生完成凭据。
    pub(super) fn first_import(&self, state: &NestedCompositor) -> Option<WindowId> {
        if !self.checked || state.windows.len() != 1 || state.pending_imports.len() != 1 {
            return None;
        }
        let id = *state.pending_imports.front()?;
        let window = state.windows.get(&id)?;
        (window.views.current.is_none() && window.pending_buffer.is_some()).then_some(id)
    }

    /// 只由已接受帧的 Presented 消费。空批、失效回调、其它窗口或弹层都不适用。
    pub(super) fn first_presented(
        flight: &mut Option<WindowId>,
        batch: &FrameBatch,
    ) -> Option<WindowId> {
        flight.take().filter(|id| {
            !batch.0.is_empty()
                && batch.1.is_empty()
                && batch
                    .0
                    .iter()
                    .all(|(owner, cb)| *owner == Some(*id) && cb.is_alive())
        })
    }

    /// 绘制前和 fence 后都要验证。导入会清空 pending_imports，不能只做事后判断。
    pub(super) fn plain_redraw(
        &self,
        state: &NestedCompositor,
        clock: &SceneClock,
        id: WindowId,
    ) -> bool {
        state.needs_redraw
            && !state.should_quit
            && !EXIT_REQUESTED.load(Ordering::Relaxed)
            && clock.last_frame.is_none()
            && state.core.compositor.focus.window == Some(id)
            && state.windows.len() == 1
            && state.pending_imports.is_empty()
            && state.windows.get(&id).is_some_and(|window| {
                window.pending_buffer.is_none()
                    && window.pending_callbacks.is_empty()
                    && window.last_buffer_error.is_none()
            })
            && state.xdg_shell_state.popup_surfaces().is_empty()
            && !state.dragging_divider
            && state.forwarded_buttons.is_empty()
            && state.seat.get_pointer().is_none_or(|p| !p.is_grabbed())
            && state
                .desktop
                .as_ref()
                .is_some_and(|desktop| desktop.pointer_idle())
            && self.may_type(state, std::iter::empty())
    }

    /// Display 的可读标记覆盖所有客户。仅限已核对的键盘目标独占连接时使用；
    /// backend 在枚举时持锁，闭包只能比较已取得的连接 ID，不能回调协议接口。
    fn only_target_client(&self, display: &Display<NestedCompositor>) -> bool {
        let Some(client) = self
            .last_target
            .as_ref()
            .and_then(|surface| surface.client())
        else {
            return false;
        };
        let target = client.id();
        let mut found = false;
        let mut foreign = false;
        display.handle().backend_handle().with_all_clients(|id| {
            if id == target {
                found = true;
            } else {
                foreign = true;
            }
        });
        found && !foreign
    }

    /// 设备轮询与 fence 等待已经结束。超时不等于 fence 成功，仍走同步读回。
    /// 可读只表示值得回原循环检查；是否有新内容要由下一轮按原序分发后才知道。
    pub(super) fn readback_allowed(
        &self,
        state: &NestedCompositor,
        clock: &SceneClock,
        display: &Display<NestedCompositor>,
        candidate: Option<WindowId>,
        fence: &SyncPoint,
    ) -> Result<bool> {
        if let Some(id) = candidate
            && self.plain_redraw(state, clock, id)
            && crate::direct::display_readable(display)?
            && self.only_target_client(display)
            && fence.is_reached()
        {
            return Ok(false);
        }
        Ok(true)
    }

    /// 一次检查整个批次。非键盘事件对应 None，不能让键盘越过指针或设备通知。
    pub(super) fn may_type(
        &self,
        state: &NestedCompositor,
        keys: impl IntoIterator<Item = Option<u32>>,
    ) -> bool {
        !self.checked
            && self.deadline.is_none()
            && self.held.is_empty()
            && self.last_target.is_some()
            && self.last_target == state.typing_surface()
            && keys
                .into_iter()
                .all(|key| key.is_some_and(|code| !matches!(code, XKB_KEY_ALT_L | XKB_KEY_ALT_R)))
    }

    /// 如果已经收到同一焦点的连续普通键，先回到原设备分发入口。
    pub(super) fn yield_to_keys(
        &mut self,
        state: &NestedCompositor,
        keys: impl ExactSizeIterator<Item = Option<u32>>,
        now: Instant,
        interval: Duration,
    ) -> bool {
        // 两对按放就可能是一次突发。只为积压开一次时间窗，此后每轮仍需有键。
        // 高刷新率用较短的帧间隔，低刷新率最多允许让出约 16.7 ms，不睡眠。
        let enough = match self.input_until {
            Some(end) => keys.len() > 0 && now < end,
            None => keys.len() >= 4,
        };
        if !enough || !self.may_type(state, keys) {
            return false;
        }
        self.input_until
            .get_or_insert_with(|| now + interval.min(SceneClock::FRAME_INTERVAL));
        true
    }

    fn key_code(event: &DirectEvent) -> Option<u32> {
        match event {
            DirectEvent::Input(SmithayInputEvent::Keyboard { event }) => {
                Some(event.key_code().raw())
            }
            _ => None,
        }
    }

    /// 渲染前、栅栏等待和扫描缓冲复制共用整批判定，不能让按键越过抓取或换焦。
    fn offer_keys(
        &self,
        state: &mut NestedCompositor,
        events: &mut Vec<DirectEvent>,
    ) -> Result<()> {
        if EXIT_REQUESTED.load(Ordering::Relaxed)
            || !self.may_type(state, events.iter().map(Self::key_code))
        {
            return Ok(());
        }
        // 此处没有活动的渲染帧。不派发客户端请求，不重入绘制，也不摘取帧回调。
        // 先取走整批再发送，发送失败沿原入口退出，不在下一轮重复按键。
        for event in events.drain(..) {
            if let DirectEvent::Input(key) = event {
                state.handle_input(key);
            }
        }
        state.flush_client_events()
    }

    /// 只为可能换焦的首图再分发一次。持续按键不能无限推迟提交。
    pub(super) fn before_map(&mut self, state: &NestedCompositor) -> bool {
        if self.checked || self.deadline.is_some() {
            return false;
        }
        self.checked = state.pending_imports.iter().any(|id| {
            state
                .windows
                .get(id)
                .is_some_and(|w| w.views.current.is_none())
        });
        self.checked
    }

    /// 新通知先通过设备授权检查。丢弃旧 seat 的暂存事件，避免跨会话补发。
    pub(super) fn ready(
        &mut self,
        events: Vec<DirectEvent>,
        now: Instant,
    ) -> Result<Vec<DirectEvent>> {
        if let Some(transition) = events.iter().rev().find(|event| {
            matches!(
                event,
                DirectEvent::Pause | DirectEvent::Resume | DirectEvent::Quit
            )
        }) {
            // 暂停不会回滚 Core 已选中的新窗口。只保留“首图尚未提交”这件事，
            // 不保留旧按键、表面或期限。后端已丢弃旧设备事件，可能同批恢复。
            let pending = self.retry_on_resume || self.deadline.is_some();
            *self = Self::default();
            match transition {
                DirectEvent::Pause => self.retry_on_resume = pending,
                DirectEvent::Resume if pending => self.deadline = Some(now + Self::FOCUS_TIMEOUT),
                _ => {}
            }
            return Ok(events);
        }
        if self.deadline.is_none() && self.held.is_empty() {
            return Ok(events);
        }
        if let Some(deadline) = self.deadline {
            // 尚未开始 KMS 翻页，不能依赖翻页超时。持续热拔时有界失败并交还登录器。
            if now >= deadline || self.held.len().saturating_add(events.len()) > 4096 {
                return Err("焦点首帧持续无法提交，停止收集输入".into());
            }
            self.held.extend(events);
            return Ok(Vec::new());
        }
        self.held.extend(events);
        Ok(std::mem::take(&mut self.held))
    }

    /// 只有已切换焦点且尚未提交的帧阻塞输入。重试同一幅画面不再重复换焦。
    pub(super) fn submitted(&mut self, accepted: bool, focus_changed: bool, now: Instant) {
        self.checked = false;
        self.input_until = None;
        if accepted {
            self.deadline = None;
        } else if focus_changed {
            self.deadline.get_or_insert(now + Self::FOCUS_TIMEOUT);
        }
    }
}

impl NestedCompositor {
    /// 将 Core 焦点与 Seat 实际持有的表面对齐。快捷键、抓取和动画都交给常规分发。
    fn typing_surface(&self) -> Option<WlSurface> {
        if !self.host_focused
            || self.help_visible
            || self.popup_owner().is_some()
            || self.anim.is_animating()
            || self.modifiers.alt()
            || !self.consumed_shortcuts.is_empty()
        {
            return None;
        }
        let id = self.core.compositor.focus.window?;
        let window = self.windows.get(&id)?;
        let surface = window.toplevel.wl_surface();
        let keyboard = self.seat.get_keyboard()?;
        (!keyboard.is_grabbed()
            && window.mapped
            && window.views.current.is_some()
            && surface.is_alive()
            && keyboard.current_focus().as_ref() == Some(surface))
        .then(|| surface.clone())
    }
}

/// 单独保存已提交批次，绝不在收到完成通知时从新一轮客户端请求中摘取回调。
/// 暂停使旧的提交失效，待恢复后的新帧确认完成，才允许向仍存活的客户端发回调。
fn drive(
    backend: &mut DirectBackend,
    offscreen: &mut Offscreen,
    display: &mut Display<NestedCompositor>,
    listener: &ListeningSocket,
    state: &mut NestedCompositor,
    clock: &mut SceneClock,
) -> Result<()> {
    let size = backend.size();
    let mut batch = FrameBatch::default();
    let mut submitted = false;
    let mut first_in_flight = None;
    let mut presented = false;
    let mut input = FrameInput::default();
    while !EXIT_REQUESTED.load(Ordering::Relaxed) {
        let timeout = clock.timeout(state, backend.can_present());
        let events = if let Some(deadline) = input.deadline {
            // 重试期间不处理新的客户端请求，不能被未消费的可读 fd 反复唤醒。
            backend.dispatch(timeout.min(deadline.saturating_duration_since(Instant::now())))?
        } else {
            let wait = if input.held.is_empty() {
                timeout
            } else {
                Duration::ZERO
            };
            backend.dispatch_with_clients(wait, display, listener)?
        };
        // 首图的这个机会不跨事件循环迭代。原迭代没有绘制也不能顺延。
        let mut first_done = None;
        for event in input.ready(events, Instant::now())? {
            match event {
                DirectEvent::Pause => {
                    first_in_flight = None;
                    first_done = None;
                    submitted = false;
                    clock.last_frame = None;
                    state.pause_seat();
                }
                DirectEvent::Resume => {
                    first_in_flight = None;
                    first_done = None;
                    clock.sync_direct_mode(state, backend.refresh_millihz());
                    state.restore_host_focus();
                }
                DirectEvent::Redraw => state.needs_redraw = true,
                DirectEvent::Input(input) if state.host_focused => state.handle_input(input),
                DirectEvent::Input(_) => {}
                DirectEvent::Presented if submitted => {
                    first_done = FrameInput::first_presented(&mut first_in_flight, &batch);
                    batch.presented(state.start_time.elapsed());
                    presented = true;
                    submitted = false;
                }
                DirectEvent::Presented => return Err("收到没有对应提交的翻页完成事件".into()),
                DirectEvent::Quit => return Err("直接会话失去原显示设备或连接器".into()),
            }
            if state.should_quit {
                return finish_display(presented);
            }
        }
        if EXIT_REQUESTED.load(Ordering::Relaxed) {
            break;
        }
        // 首图重试期间不能让另一个客户端的提交替换这次输入所等待的画面。
        if input.deadline.is_none() {
            accept_clients(listener, state.display_handle.clone())?;
            state.dispatch_clients(display)?;
            if let Some(desktop) = &mut state.desktop {
                desktop.clients.reap();
            }
            if backend.can_present() && input.before_map(state) {
                state.flush_client_events()?;
                continue;
            }
        }
        if clock.prepare(state, backend.can_present())? {
            let focus = state.core.compositor.focus.window;
            if !input.checked {
                backend.poll_devices()?;
                if backend.ready_inputs().is_some_and(|batch| {
                    input.yield_to_keys(
                        state,
                        batch.iter().map(FrameInput::key_code),
                        Instant::now(),
                        clock.frame_interval,
                    )
                }) {
                    // 保持待绘制标记，不摘取回调。下一轮先复查设备，再按原序分发。
                    continue;
                }
            }
            let first = input.first_import(state);
            let candidate = first_done.filter(|id| input.plain_redraw(state, clock, *id));
            let pixels = offscreen.draw_checked(|renderer, target| {
                let fence = state.paint_with_fence(renderer, target, size, |state| {
                    backend.poll_for_paint(|events| input.offer_keys(state, events))
                })?;
                backend.wait_for_drawing(&fence, |events| input.offer_keys(state, events))?;
                input.readback_allowed(state, clock, display, candidate, &fence)
            })?;
            // 拒绝访问或中断复制均没有提交本帧。保留待绘制状态和回调，
            // 下一轮由后端确认是否撤权，不能把拒绝提交当成已在途的翻页。
            // 放弃读回沿用未提交路径。脏标记保留、无动画时钟，下一轮等待为零。
            // 仍按原序处理设备和客户端，不能拿新请求补确认旧的画面。
            let accepted = match pixels {
                Some(pixels) => {
                    backend.present(pixels.pixels, pixels.stride, pixels.flip_y, |events| {
                        input.offer_keys(state, events)
                    })?
                }
                None => false,
            };
            input.submitted(
                accepted,
                focus != state.core.compositor.focus.window,
                Instant::now(),
            );
            if !accepted {
                state.needs_redraw = true;
            } else {
                input.remember_target(state);
                state.collect_frame_callbacks(&mut batch);
                first_in_flight = first;
                submitted = true;
                clock.submitted(state);
            }
            // SHM buffer 在导入后就可复用。frame 回调仍须等本批提交的完成通知。
            state.display_handle.flush_clients()?;
        }
    }
    finish_display(presented)
}

/// 显式独立入口。任一初始化失败都交回登录器，不尝试改走宿主窗口。
pub(super) fn run() -> Result<()> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").ok_or("独立会话缺少 XDG_RUNTIME_DIR")?;
    // SAFETY: 只读取本进程的有效用户 ID，无指针或外部资源。
    validate_runtime(Path::new(&runtime), unsafe { libc::geteuid() })?;
    listen_for_exit()?;
    let mut clock = SceneClock::new();
    let mut display = Display::new()?;
    let (listener, socket) = bind_wayland_socket()?;
    let mut backend = DirectBackend::open()?;
    let size = backend.size();
    let mut offscreen = Offscreen::new(size)?;
    let mut state = NestedCompositor::new_on_output(
        display.handle(),
        clock.watcher.config().clone(),
        socket,
        OutputSize {
            width: size.w as u32,
            height: size.h as u32,
        },
        "sky-mirror-kms-0",
        "Single-output KMS",
    )?;
    clock.sync_direct_mode(&state, backend.refresh_millihz());
    state.desktop = Some(desktop::Desktop::on_display(&state.display_handle));
    state.pointer_location = (f64::from(size.w) * 0.5, f64::from(size.h) * 0.5).into();
    let path = session_path();
    state.start_input_method(login_directory(
        &path,
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    ));
    let restored = state.load_session_from_path(&path);
    eprintln!("[Sky Mirror] 独立会话已初始化，Alt+Shift+Esc 退出");
    let outcome = drive(
        &mut backend,
        &mut offscreen,
        &mut display,
        &listener,
        &mut state,
        &mut clock,
    );
    // 停止接受新连接，尽力通知现有客户端，保留实际运行错误与保存错误。
    drop(listener);
    state.stop_input_method();
    for window in state.windows.values().filter(|w| w.toplevel.alive()) {
        window.toplevel.send_close();
    }
    if let Err(error) = state.display_handle.flush_clients() {
        eprintln!("[Sky Mirror] 退出前发送关闭请求失败: {error}");
    }
    let result = state.finish_session(&path, outcome.and(restored));
    let mut clients = state.desktop.take().map(|desktop| desktop.clients);
    drop(state);
    drop(display);
    drop(offscreen);
    drop(backend);
    if let Some(clients) = &mut clients {
        clients.shutdown();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_focus_waits_for_a_successful_frame_on_the_new_seat() {
        // 用 Redraw 代表一个已通过设备检查的队列项。只验证批次先后，
        // 真实键盘与翻页另由独立会话覆盖。
        let now = Instant::now();
        for same_batch in [false, true] {
            let mut gate = FrameInput::default();
            gate.submitted(false, true, now);
            let old = vec![DirectEvent::Redraw, DirectEvent::Redraw];
            assert!(gate.ready(old, now).unwrap().is_empty());

            let resumed = now + Duration::from_secs(10);
            let mut batch = Vec::new();
            if same_batch {
                batch.push(DirectEvent::Pause);
            } else {
                // 长时间切走不应耗尽恢复后的重试预算，重复撤权也不能抹掉屏障。
                for _ in 0..2 {
                    let pause = gate.ready(vec![DirectEvent::Pause], now).unwrap();
                    assert!(matches!(pause.as_slice(), [DirectEvent::Pause]));
                    assert!(gate.ready(Vec::new(), resumed).unwrap().is_empty());
                }
            }
            batch.extend([DirectEvent::Resume, DirectEvent::Redraw]);
            let controls = gate.ready(batch, resumed).unwrap();
            assert_eq!(controls.len(), if same_batch { 3 } else { 2 });
            assert!(gate.held.is_empty());

            // 已导入的首图不会再次换焦。恢复后又拒绝提交时仍须挡住新输入。
            gate.submitted(false, false, resumed);
            let new = gate.ready(vec![DirectEvent::Redraw], resumed).unwrap();
            assert!(new.is_empty(), "首次提交仍未成功，恢复后却放行了新批次");
            assert_eq!(gate.deadline, Some(resumed + Duration::from_secs(2)));
            gate.submitted(true, false, resumed);
            let released = gate.ready(Vec::new(), resumed).unwrap();
            assert!(matches!(released.as_slice(), [DirectEvent::Redraw]));
            assert!(gate.ready(Vec::new(), resumed).unwrap().is_empty());
        }
    }

    #[test]
    fn blocked_first_image_has_a_deadline_and_a_queue_limit() {
        // 连续热拔不能靠每次重试延长窗口，也不能使尚未提交的画面无限积压输入。
        let now = Instant::now();
        let mut gate = FrameInput::default();
        gate.submitted(false, true, now);
        gate.submitted(false, false, now + Duration::from_secs(1));
        assert!(
            gate.ready(Vec::new(), now + Duration::from_secs(2))
                .is_err()
        );
        let mut gate = FrameInput::default();
        gate.submitted(false, true, now);
        let burst = (0..4096).map(|_| DirectEvent::Redraw).collect();
        assert!(gate.ready(burst, now).unwrap().is_empty());
        assert!(gate.ready(vec![DirectEvent::Redraw], now).is_err());
        // 即使到时，已经收到的撤权仍须优先传给会话，旧事件不能在重新登录后重发。
        let reset = gate
            .ready(vec![DirectEvent::Pause], now + Duration::from_secs(3))
            .unwrap();
        assert!(matches!(reset.as_slice(), [DirectEvent::Pause]));
        assert!(gate.ready(Vec::new(), now).unwrap().is_empty());
    }

    #[test]
    fn login_profile_rejects_legacy_or_relative_layout_roots() {
        // 布局文件仍按旧规则兼容 USERPROFILE。仅布局兼容路径不能启用输入法。
        let empty = OsStr::new("");
        let home = OsStr::new("/home/test");
        for (xdg, user) in [
            (None, None),
            (Some(empty), Some(empty)),
            (Some(OsStr::new("relative")), Some(home)),
        ] {
            let layout = default_session_path_from_env(xdg, user, Some(home));
            assert!(login_directory(&layout, xdg, user).is_none());
        }
        for (xdg, user) in [(None, Some(home)), (Some(home), None)] {
            let layout = default_session_path_from_env(xdg, user, None);
            assert_eq!(login_directory(&layout, xdg, user), layout.parent());
        }
    }

    #[test]
    fn direct_state_requires_a_presented_frame_and_has_a_separate_path() {
        let direct = session_path();
        let nested = default_session_path();
        assert_eq!(direct.parent(), nested.parent());
        assert_ne!(direct, nested);
        assert_eq!(direct.file_name().unwrap(), "session-kms.json");
        assert!(finish_display(false).is_err());
        assert!(finish_display(true).is_ok());
    }

    #[test]
    fn public_or_unowned_runtime_is_rejected_before_opening_devices() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let path = std::env::temp_dir().join(format!("session-runtime-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        let uid = path.metadata().unwrap().uid();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(validate_runtime(&path, uid).is_ok(), uid != 0);
        assert!(validate_runtime(&path, uid.wrapping_add(1)).is_err());
        assert!(validate_runtime(&path, 0).is_err());
        assert!(validate_runtime(Path::new("relative"), uid).is_err());
        let link = path.join("link");
        symlink(&path, &link).unwrap();
        assert!(validate_runtime(&link, uid).is_err());
        std::fs::remove_file(&link).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o750)).unwrap();
        assert!(validate_runtime(&path, uid).is_err());
        std::fs::remove_dir(&path).unwrap();
    }
}
