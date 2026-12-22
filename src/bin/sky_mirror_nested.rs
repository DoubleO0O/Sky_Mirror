//! Sky Mirror 的 Nested 与可选独立 Wayland 会话入口。
//!
//! 本入口将纯数据 `Core`（X/Y/Z 空间槽位与循环栈）、手机卡片叠动画引擎
//! `CardAnimationEngine`、暗夜玻璃主题配置 `SkyMirrorConfig` 与 Smithay 0.7
//! 共享同一套 Wayland 客户端、输入与场景。默认使用 Winit 宿主，独立会话使用单输出 KMS。

#[path = "../backend/mod.rs"]
#[allow(dead_code)]
mod backend;
#[path = "../core/mod.rs"]
#[allow(dead_code)]
mod core;
#[path = "../smithay_backend/mod.rs"]
#[allow(dead_code)]
mod smithay_backend;

#[cfg(not(feature = "smithay-linux"))]
fn main() {
    eprintln!(
        "sky_mirror_nested 需要 Linux 与 `smithay-linux` feature：\n\
         cargo run --features smithay-linux --bin sky_mirror_nested"
    );
    std::process::exit(1);
}

#[cfg(feature = "smithay-linux")]
#[path = "sky_mirror_nested/host.rs"]
mod host;

#[cfg(feature = "smithay-session")]
#[path = "sky_mirror_nested/direct.rs"]
mod direct;

#[cfg(feature = "smithay-linux")]
#[path = "sky_mirror_nested"]
mod linux_nested {
    mod alt;
    #[cfg(feature = "smithay-session")]
    mod clients;
    #[cfg(feature = "smithay-session")]
    mod cursor_shape;
    #[cfg(feature = "smithay-session")]
    mod desktop;
    mod ime;
    mod ime_launcher;
    mod popups;
    #[cfg(feature = "smithay-session")]
    mod session;
    mod subsurfaces;
    mod view;
    use std::{
        collections::{HashMap, HashSet, VecDeque},
        ffi::OsStr,
        io::ErrorKind,
        path::{Path, PathBuf},
        process::Command,
        sync::Arc,
        thread,
        time::{Duration, Instant},
    };

    use smithay::{
        backend::{
            input::{
                AbsolutePositionEvent, Axis, ButtonState, Event as _, InputBackend,
                InputEvent as SmithayInputEvent, KeyState, KeyboardKeyEvent, PointerAxisEvent,
                PointerButtonEvent, PointerMotionEvent,
            },
            renderer::{
                Color32F, Frame, ImportMemWl, Renderer, Texture,
                element::{Id, Kind, texture::TextureRenderElement},
                gles::{GlesError, GlesFrame, GlesRenderer, GlesTarget, GlesTexture, ffi},
                sync::SyncPoint,
                utils::draw_render_elements,
            },
            winit::{self, WinitEvent},
        },
        input::{
            Seat, SeatHandler, SeatState,
            keyboard::{FilterResult, XkbConfig},
            pointer::{AxisFrame, ButtonEvent, ClickGrab, MotionEvent},
        },
        output::{Mode, Output, PhysicalProperties, Subpixel},
        reexports::{
            calloop::{EventLoop, Interest, Mode as PollMode, PostAction, generic::Generic},
            wayland_protocols::xdg::{
                decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
                shell::server::xdg_toplevel,
            },
            wayland_server::{
                Client, Display, DisplayHandle, ListeningSocket, Resource,
                backend::{ClientData, ClientId as WlClientId, DisconnectReason, ObjectId},
                protocol::{
                    wl_buffer::WlBuffer, wl_callback::WlCallback, wl_seat::WlSeat,
                    wl_surface::WlSurface,
                },
            },
        },
        utils::{Logical, Physical, Point, Rectangle, SERIAL_COUNTER, Serial, Size, Transform},
        wayland::{
            buffer::BufferHandler,
            compositor::{
                BufferAssignment, CompositorClientState, CompositorHandler, CompositorState,
                SurfaceAttributes, with_states,
            },
            output::{OutputHandler, OutputManagerState},
            selection::{
                SelectionHandler,
                data_device::{
                    ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
                    set_data_device_focus,
                },
            },
            shell::xdg::{
                PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
                XdgToplevelSurfaceData,
                decoration::{XdgDecorationHandler, XdgDecorationState},
            },
            shm::{ShmHandler, ShmState},
        },
    };

    use crate::core::{
        action::{Action, StackCycleDirection},
        backend_event::{BackendEvent, BackendEventTranslator},
        card_animation::{
            AnimRect, CardAnimationEngine, CardFlipDirection, CardFlipStyle, CardLayerTransform,
            compute_stack_dots,
        },
        command::CommandResult,
        config::{ConfigFileState, ConfigFileWatcher, RgbaColor, SkyMirrorConfig, ThemeConfig},
        focus::FocusState,
        layout::{OutputSize, Rect},
        pointer_geometry::{hit_divider, ratio_from_drag_x},
        session::{SessionState, workspace_from_session, workspace_to_session},
        state::State,
        theme_presets::ThemePreset,
        visual_overlay::{
            OverlayRect, clip_to_output, empty_desktop_panel, focus_glow_layers_rect,
            help_panel_geometry, outer_frame_edges,
        },
        window::ApplicationLabels,
        workspace::{LayoutMode, SlotContent, Stack, WindowId, Workspace},
    };

    /// Evdev 扫描码 + 8 = XKB keycode（Smithay Winit 键盘事件返回 xkb keycode）。
    const XKB_KEY_ALT_L: u32 = 56 + 8;
    const XKB_KEY_ALT_R: u32 = 100 + 8;
    const XKB_KEY_SHIFT_L: u32 = 42 + 8;
    const XKB_KEY_SHIFT_R: u32 = 54 + 8;
    const XKB_KEY_CTRL_L: u32 = 29 + 8;
    const XKB_KEY_CTRL_R: u32 = 97 + 8;
    const XKB_KEY_SUPER_L: u32 = 125 + 8;
    const XKB_KEY_SUPER_R: u32 = 126 + 8;
    const XKB_KEY_1: u32 = 2 + 8;
    const XKB_KEY_2: u32 = 3 + 8;
    const XKB_KEY_3: u32 = 4 + 8;
    const XKB_KEY_4: u32 = 5 + 8;
    const XKB_KEY_MINUS: u32 = 12 + 8;
    const XKB_KEY_EQUAL: u32 = 13 + 8;
    const XKB_KEY_Q: u32 = 16 + 8;
    const XKB_KEY_LEFT_BRACE: u32 = 26 + 8;
    const XKB_KEY_RIGHT_BRACE: u32 = 27 + 8;
    const XKB_KEY_ENTER: u32 = 28 + 8;
    #[cfg(feature = "smithay-session")]
    const XKB_KEY_E: u32 = 18 + 8;
    #[cfg(feature = "smithay-session")]
    const XKB_KEY_ESC: u32 = 1 + 8;
    const XKB_KEY_S: u32 = 31 + 8;
    const XKB_KEY_F: u32 = 33 + 8;
    const XKB_KEY_G: u32 = 34 + 8;
    const XKB_KEY_J: u32 = 36 + 8;
    const XKB_KEY_K: u32 = 37 + 8;
    const XKB_KEY_L: u32 = 38 + 8;
    const XKB_KEY_V: u32 = 47 + 8;
    const XKB_KEY_T: u32 = 20 + 8;
    const XKB_KEY_SPACE: u32 = 57 + 8;
    const XKB_KEY_SLASH: u32 = 53 + 8;

    /// Split 分割线的可抓取宽度（逻辑像素）。
    const DIVIDER_GRAB_WIDTH: u32 = 14;
    /// 配置文件热重载轮询间隔，避免主循环每帧读取磁盘与重复分配。
    const CONFIG_POLL_INTERVAL: Duration = Duration::from_millis(250);
    /// 会话恢复允许继承的最大 next_window_id 上限，远离 u64::MAX 以保障运行期充裕分配空间。
    const MAX_RESTORED_NEXT_WINDOW_ID: WindowId = WindowId::MAX / 2;
    /// `Alt+Shift+Enter` 期望新窗口进入指定槽位的最长等待窗口期。
    const PENDING_SPAWN_TTL: Duration = Duration::from_secs(5);

    /// 只有用户主动切格、改布局或翻卡时，才可能在换焦前结算原窗口的输入。
    /// 常规同步还用于撤权、销毁和恢复，不能借机补发按键。
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum LayoutChange {
        Reconcile,
        Navigation,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct WindowConfigureDecision {
        size: Option<(i32, i32)>,
        activated: bool,
    }

    /// Resolve a loaded theme to a built-in preset when it exactly matches one.
    /// Custom themes intentionally reset to Night Glass before Alt+T cycles.
    fn preset_for_theme(theme: ThemeConfig) -> ThemePreset {
        ThemePreset::all()
            .iter()
            .copied()
            .find(|preset| preset.to_theme() == theme)
            .unwrap_or(ThemePreset::NightGlass)
    }

    /// Pick the placement slot that actually owns the focused window. This handles
    /// Fullscreen's empty-focus fallback where the visible slot is not focus.slot.
    fn focused_placement_slot(
        placements: &[(u8, WindowId, Rect)],
        focused_window: Option<WindowId>,
        focus_slot: u8,
    ) -> Option<u8> {
        focused_window
            .and_then(|window| {
                placements
                    .iter()
                    .find(|(_, active_window, _)| *active_window == window)
                    .map(|(slot, _, _)| *slot)
            })
            .or_else(|| {
                placements
                    .iter()
                    .find(|(slot, _, _)| *slot == focus_slot)
                    .map(|(slot, _, _)| *slot)
            })
            .or_else(|| placements.first().map(|(slot, _, _)| *slot))
    }

    /// Convert a bounded overlay rectangle into a positive integer Smithay rectangle.
    fn overlay_rectangle(
        rect: OverlayRect,
        output: OutputSize,
    ) -> Option<Rectangle<i32, Physical>> {
        let rect = clip_to_output(rect, output);
        let output_w = output.width as i32;
        let output_h = output.height as i32;
        let left = (rect.x.round() as i32).clamp(0, output_w);
        let top = (rect.y.round() as i32).clamp(0, output_h);
        let right = ((rect.x + rect.width).round() as i32).clamp(left, output_w);
        let bottom = ((rect.y + rect.height).round() as i32).clamp(top, output_h);
        let width = right - left;
        let height = bottom - top;
        (width > 0 && height > 0)
            .then(|| Rectangle::new((left, top).into(), (width, height).into()))
    }

    #[derive(Debug, Default, Clone, Copy)]
    struct ModifierState {
        alt_left: bool,
        alt_right: bool,
        shift_left: bool,
        shift_right: bool,
        ctrl_left: bool,
        ctrl_right: bool,
        super_left: bool,
        super_right: bool,
    }

    impl ModifierState {
        fn update(&mut self, keycode: u32, state: KeyState) {
            let pressed = state == KeyState::Pressed;
            match keycode {
                XKB_KEY_ALT_L => self.alt_left = pressed,
                XKB_KEY_ALT_R => self.alt_right = pressed,
                XKB_KEY_SHIFT_L => self.shift_left = pressed,
                XKB_KEY_SHIFT_R => self.shift_right = pressed,
                XKB_KEY_CTRL_L => self.ctrl_left = pressed,
                XKB_KEY_CTRL_R => self.ctrl_right = pressed,
                XKB_KEY_SUPER_L => self.super_left = pressed,
                XKB_KEY_SUPER_R => self.super_right = pressed,
                _ => {}
            }
        }

        fn clear(&mut self) {
            *self = Self::default();
        }

        fn alt(self) -> bool {
            self.alt_left || self.alt_right
        }
        fn shift(self) -> bool {
            self.shift_left || self.shift_right
        }
        fn ctrl(self) -> bool {
            self.ctrl_left || self.ctrl_right
        }
        fn super_key(self) -> bool {
            self.super_left || self.super_right
        }
    }

    fn help_shortcut_allowed(alt: bool, shift: bool, ctrl: bool, super_key: bool) -> bool {
        alt && !shift && !ctrl && !super_key
    }

    fn shortcut_release_is_consumed(consumed: &mut HashSet<u32>, keycode: u32) -> bool {
        consumed.remove(&keycode)
    }

    fn scroll_flip_direction(alt: bool, vertical: f64) -> Option<StackCycleDirection> {
        if alt && vertical.abs() > 0.01 {
            Some(if vertical > 0.0 {
                StackCycleDirection::Next
            } else {
                StackCycleDirection::Prev
            })
        } else {
            None
        }
    }

    fn with_pointer_axis(
        mut frame: AxisFrame,
        axis: Axis,
        amount: Option<f64>,
        v120: Option<f64>,
    ) -> AxisFrame {
        // Winit 的 LineDelta 只有 v120。每格（120 单位）折算为 15 个逻辑像素，
        // 让只读取 wl_pointer.axis 的客户端也能滚动；PixelDelta 保留原始精度。
        if let Some(amount) = amount.or_else(|| v120.map(|value| value * 15.0 / 120.0)) {
            frame = frame.value(axis, amount);
        }
        if let Some(v120) = v120 {
            frame = frame.v120(axis, v120 as i32);
        }
        frame
    }

    fn clear_input_state_values(modifiers: &mut ModifierState, consumed: &mut HashSet<u32>) {
        modifiers.clear();
        consumed.clear();
    }

    fn retain_buffer_import_error(
        last_error: &mut Option<String>,
        window_id: WindowId,
        error: impl std::fmt::Display,
    ) {
        let message = format!("窗口 {window_id} SHM buffer 导入失败: {error}");
        eprintln!("[Sky Mirror] {message}");
        *last_error = Some(message);
    }

    /// 为 client 排队 `wl_buffer.release`，并在受控 smoke 中记录 server 侧调用事实。
    /// 该标记携带 Core 窗口身份，便于多 client harness 逐窗口核对。
    /// 标记只表示 release event 已排队，不代表 client 已经消费事件。
    fn release_buffer(window_id: WindowId, buffer: WlBuffer) {
        buffer.release();
        if smoke_evidence_enabled() {
            println!("SKY_MIRROR_SMOKE_BUFFER_RELEASE_QUEUED window={window_id}");
        }
    }

    const BTN_LEFT: u32 = 272;

    fn divider_press_allowed(button: u32) -> bool {
        button == BTN_LEFT
    }

    fn divider_release_owned(owner_button: Option<u32>, button: u32) -> bool {
        owner_button == Some(button)
    }

    /// nested 指针命中复用 Core 几何的半开矩形约束，避免边界重复命中。
    fn pointer_point_in_rect(pos: Point<f64, Logical>, rect: Rect) -> bool {
        pos.x.is_finite()
            && pos.y.is_finite()
            && pos.x >= rect.x as f64
            && pos.y >= rect.y as f64
            && pos.x < rect.x as f64 + rect.width as f64
            && pos.y < rect.y as f64 + rect.height as f64
    }

    /// 通过稳定的 Wayland `ObjectId` 判断待导入 resource 是否就是 destroy callback
    /// 指向的对象。比较 object identity 本身，避免把不同 client 的数值 ID 混为一谈。
    fn destroyed_buffer_matches_pending_id(
        pending_id: Option<&ObjectId>,
        destroyed_id: &ObjectId,
    ) -> bool {
        pending_id.is_some_and(|pending| pending == destroyed_id)
    }

    /// 计算单个窗口是否需要发送新的 configure（含离开布局后的 Activated 清除与防重复发送）。
    fn decide_window_configure(
        last_configured_size: Option<(i32, i32)>,
        last_configured_activated: Option<bool>,
        placement_size: Option<(i32, i32)>,
        is_focused: bool,
    ) -> Option<WindowConfigureDecision> {
        let target_activated = placement_size.is_some() && is_focused;
        let target_size = placement_size.or(last_configured_size);
        let size_changed = placement_size.is_some() && last_configured_size != placement_size;
        let activated_changed = last_configured_activated != Some(target_activated);

        if size_changed || activated_changed {
            Some(WindowConfigureDecision {
                size: target_size,
                activated: target_activated,
            })
        } else {
            None
        }
    }

    struct PendingSpawn {
        slot: Option<u8>,
        pid: u32,
        child: Option<std::process::Child>,
        created_at: Instant,
    }

    /// 释放 pending 记录前必须终止并 reap 仍在运行的子进程，避免遗留孤儿客户端。
    fn cleanup_pending_spawn(pending: &mut Option<PendingSpawn>) {
        let Some(mut entry) = pending.take() else {
            return;
        };
        let Some(mut child) = entry.child.take() else {
            return;
        };
        if matches!(child.try_wait(), Ok(None)) {
            let _ = child.kill();
        }
        let _ = child.wait();
    }

    /// 将已匹配 toplevel 的子进程交给后台 wait，避免 Drop Child 造成未 reap 的僵尸。
    fn reap_spawn_child(child: Option<std::process::Child>) {
        let Some(mut child) = child else {
            return;
        };
        thread::spawn(move || {
            let _ = child.wait();
        });
    }

    /// 每次触发终端启动时先回收旧 pending；只要进程成功拉起就记录，包含未指定槽位的 Alt+Enter。
    fn apply_spawn_attempt(
        pending: &mut Option<PendingSpawn>,
        requested_slot: Option<u8>,
        spawn_result: Option<(u32, Option<std::process::Child>)>,
        now: Instant,
    ) {
        cleanup_pending_spawn(pending);
        if let Some((pid, child)) = spawn_result {
            *pending = Some(PendingSpawn {
                slot: requested_slot,
                pid,
                child,
                created_at: now,
            });
        }
    }

    /// 清理已超时或子进程已退出但未创建 toplevel 的待分配槽位记录。
    fn prune_pending_spawn(pending: &mut Option<PendingSpawn>, now: Instant) {
        let Some(entry) = pending.as_mut() else {
            return;
        };
        let expired = now.saturating_duration_since(entry.created_at) > PENDING_SPAWN_TTL;
        let exited = entry
            .child
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(Some(_))));
        if expired || exited {
            cleanup_pending_spawn(pending);
        }
    }

    /// 匹配成功时消费整个 pending 条目，并把仍存活的子进程交给后台 wait/reap。
    fn resolve_pending_spawn_slot(
        pending: &mut Option<PendingSpawn>,
        client_pid: Option<u32>,
        now: Instant,
    ) -> Option<u8> {
        prune_pending_spawn(pending, now);
        let expected_pid = pending.as_ref()?.pid;
        if client_pid != Some(expected_pid) {
            return None;
        }
        let entry = pending.take()?;
        reap_spawn_child(entry.child);
        entry.slot
    }

    /// 每个 Wayland 客户端的私有数据，持有 Smithay compositor 所需状态。
    #[derive(Default)]
    struct NestedClientData {
        compositor_state: CompositorClientState,
        /// 普通客户端始终为 None。断连回调只能撤权，不能授予权限。
        input_method_closed: Option<Arc<std::sync::atomic::AtomicBool>>,
        #[cfg(test)]
        disconnected_reason: std::sync::OnceLock<DisconnectReason>,
    }

    impl ClientData for NestedClientData {
        fn initialized(&self, _client_id: WlClientId) {}
        fn disconnected(&self, _client_id: WlClientId, _reason: DisconnectReason) {
            #[cfg(test)]
            let _ = self.disconnected_reason.set(_reason);
            if let Some(closed) = &self.input_method_closed {
                closed.store(true, std::sync::atomic::Ordering::Release);
            }
        }
    }

    /// 单个已接入客户端窗口在合成器侧的运行时资源。
    struct ManagedWindow {
        window_id: WindowId,
        toplevel: ToplevelSurface,
        surface_id: ObjectId,
        /// 表示协议上仍有非空 attach。实际能否占用槽位还取决于是否存在可用视图。
        mapped: bool,
        /// 客户端首次映射时消费一次，重新映射不重复执行启动请求。
        launch_slot: Option<u8>,
        pending_buffer: Option<WlBuffer>,
        texture: Option<GlesTexture>,
        views: view::Views,
        last_buffer_error: Option<String>,
        pending_callbacks: Vec<WlCallback>,
        last_configured_size: Option<(i32, i32)>,
        last_configured_activated: Option<bool>,
        _client_id: Option<WlClientId>,
    }

    /// 一次或多次等待重新提交的帧回调。仅在显示后端确认成功后交付。
    /// 回调持有 Wayland 资源身份，晚来的 commit 不会改变已捕获的批次。
    #[derive(Default)]
    struct FrameBatch(
        Vec<(Option<WindowId>, WlCallback)>,
        subsurfaces::ChildFrames,
    );

    impl FrameBatch {
        fn presented(&mut self, time: Duration) {
            self.1.presented(time);
            for (window, callback) in self.0.drain(..) {
                if !callback.is_alive() {
                    continue;
                }
                callback.done(time.as_millis() as u32);
                if let Some(id) = window
                    && smoke_evidence_enabled()
                {
                    println!("SKY_MIRROR_SMOKE_FRAME_CALLBACK_DONE_QUEUED window={id}");
                }
            }
        }
    }

    /// Sky Mirror 合成器运行时状态。平台资源由对应显示后端独立持有。
    struct NestedCompositor {
        compositor_state: CompositorState,
        shm_state: ShmState,
        xdg_shell_state: XdgShellState,
        _xdg_decoration_state: XdgDecorationState,
        seat_state: SeatState<Self>,
        data_device_state: DataDeviceState,
        popups: popups::Popups,
        subsurfaces: subsurfaces::Subsurfaces,
        ime: ime::InputMethod,
        _output_manager_state: OutputManagerState,
        seat: Seat<Self>,
        output: Output,
        display_handle: DisplayHandle,

        core: State,
        config: SkyMirrorConfig,
        anim: CardAnimationEngine,
        flip_style: CardFlipStyle,
        theme_preset: ThemePreset,
        host_focused: bool,
        dragging_divider: bool,
        divider_drag_button: Option<u32>,
        pending_spawn: Option<PendingSpawn>,
        #[cfg(feature = "smithay-session")]
        desktop: Option<desktop::Desktop>,

        windows: HashMap<WindowId, ManagedWindow>,
        /// 每个待导入窗口只入队一次。按第一次非空提交顺序映射，替换内容不抢位。
        pending_imports: VecDeque<WindowId>,
        surface_to_window: HashMap<ObjectId, WindowId>,
        toplevel_to_window: HashMap<ObjectId, WindowId>,

        output_size: OutputSize,
        pointer_location: Point<f64, Logical>,
        modifiers: ModifierState,
        alt: alt::ShortcutPrefix,
        consumed_shortcuts: HashSet<u32>,
        /// 仅追踪经由 seat 发送的按钮。取消隐式抓取后吞掉迟到的物理释放。
        forwarded_buttons: HashSet<u32>,
        help_visible: bool,
        last_scroll_flip: Option<Instant>,
        socket_name: String,
        needs_redraw: bool,
        /// 只由 Nested 成功提交首个获焦窗口时设置，独立会话不进入合并路径。
        first_refresh: Option<FirstRefresh>,
        should_quit: bool,
        start_time: Instant,
    }

    /// 已提交首图后，宿主重绘和客户端空提交可能先于激活后的新图到达。
    /// 只记录已经提交的表面身份，重复请求不能延长这一帧的截止时间。
    struct FirstRefresh {
        surface: ObjectId,
        deadline: Instant,
        requested: bool,
    }

    impl FirstRefresh {
        /// 只为实际收到的请求安排唤醒，不能推迟输入、动画或已有的更短期限。
        fn limit_wait(&self, wait: Duration, now: Instant) -> Duration {
            if self.requested {
                wait.min(self.deadline.saturating_duration_since(now))
            } else {
                wait
            }
        }
    }

    impl NestedCompositor {
        fn new(
            display_handle: DisplayHandle,
            config: SkyMirrorConfig,
            socket_name: String,
            initial_size: OutputSize,
        ) -> Result<Self, Box<dyn std::error::Error>> {
            Self::new_on_output(
                display_handle,
                config,
                socket_name,
                initial_size,
                "sky-mirror-nested-0",
                "Nested Winit",
            )
        }

        /// 逻辑输出、全局协议与 Core 属于当前 Display，显示后端独立持有实际设备。
        fn new_on_output(
            display_handle: DisplayHandle,
            config: SkyMirrorConfig,
            socket_name: String,
            initial_size: OutputSize,
            name: &str,
            model: &str,
        ) -> Result<Self, Box<dyn std::error::Error>> {
            let compositor_state = CompositorState::new::<Self>(&display_handle);
            let shm_state = ShmState::new::<Self>(&display_handle, vec![]);
            let xdg_shell_state = XdgShellState::new::<Self>(&display_handle);
            let xdg_decoration_state = XdgDecorationState::new::<Self>(&display_handle);
            let mut seat_state = SeatState::new();
            let data_device_state = DataDeviceState::new::<Self>(&display_handle);
            let output_manager_state =
                OutputManagerState::new_with_xdg_output::<Self>(&display_handle);

            let mut seat = seat_state.new_wl_seat(&display_handle, "sky-mirror-seat");
            seat.add_keyboard(XkbConfig::default(), 200, 25)?;
            seat.add_pointer();

            let output = Output::new(
                name.to_owned(),
                PhysicalProperties {
                    size: (0, 0).into(),
                    subpixel: Subpixel::Unknown,
                    make: "Sky Mirror".to_owned(),
                    model: model.to_owned(),
                },
            );
            let mode = Mode {
                size: (initial_size.width as i32, initial_size.height as i32).into(),
                refresh: 60_000,
            };
            output.change_current_state(
                Some(mode),
                Some(Transform::Normal),
                None,
                Some((0, 0).into()),
            );
            output.set_preferred(mode);
            let _global = output.create_global::<Self>(&display_handle);

            let mut core = State::new_empty(initial_size);
            core.adjust_split_ratio(config.default_split_ratio);

            Ok(Self {
                compositor_state,
                shm_state,
                xdg_shell_state,
                _xdg_decoration_state: xdg_decoration_state,
                seat_state,
                data_device_state,
                popups: popups::Popups::default(),
                subsurfaces: subsurfaces::Subsurfaces::default(),
                ime: ime::InputMethod::default(),
                _output_manager_state: output_manager_state,
                seat,
                output,
                display_handle,
                core,
                flip_style: config.animation.flip_style,
                theme_preset: preset_for_theme(config.theme.clone()),
                host_focused: true,
                dragging_divider: false,
                divider_drag_button: None,
                pending_spawn: None,
                #[cfg(feature = "smithay-session")]
                desktop: None,
                config,
                anim: CardAnimationEngine::new(),
                windows: HashMap::new(),
                pending_imports: VecDeque::new(),
                surface_to_window: HashMap::new(),
                toplevel_to_window: HashMap::new(),
                output_size: initial_size,
                pointer_location: (0.0, 0.0).into(),
                modifiers: ModifierState::default(),
                alt: alt::ShortcutPrefix::default(),
                consumed_shortcuts: HashSet::new(),
                forwarded_buttons: HashSet::new(),
                help_visible: false,
                last_scroll_flip: None,
                socket_name,
                needs_redraw: true,
                first_refresh: None,
                should_quit: false,
                start_time: Instant::now(),
            })
        }

        /// 将宿主窗口的物理像素尺寸同步到嵌套输出和客户端布局。
        fn resize_host(&mut self, size: Size<i32, Physical>) {
            let size = Size::from((size.w.max(1), size.h.max(1)));
            let new_size = OutputSize {
                width: size.w as u32,
                height: size.h as u32,
            };
            if new_size == self.output_size {
                return;
            }
            let event = BackendEvent::OutputResized {
                width: new_size.width,
                height: new_size.height,
            };
            self.core
                .handle_command(BackendEventTranslator::translate(event));
            self.replace_output_mode(Mode {
                size,
                refresh: 60_000,
            });
            self.sync_layout_and_configure();
        }

        /// 仅公布当前可用模式。宿主尺寸和直接会话的刷新率都可能单独变化。
        fn replace_output_mode(&self, mode: Mode) {
            if let Some(old) = self.output.current_mode() {
                if old == mode {
                    return;
                }
                self.output.delete_mode(old);
            }
            self.output.set_preferred(mode);
            self.output
                .change_current_state(Some(mode), None, None, None);
        }

        /// 独立会话从输出顶部预留状态栏。嵌套窗口和小输出仍使用完整客户区。
        fn bar_height(&self) -> u32 {
            #[cfg(feature = "smithay-session")]
            if self.desktop.is_some() && crate::direct::StatusBar::fits(self.output_size) {
                return crate::direct::StatusBar::HEIGHT as u32;
            }
            0
        }

        fn layout_size(&self) -> OutputSize {
            OutputSize {
                width: self.output_size.width,
                height: self.output_size.height - self.bar_height(),
            }
        }

        /// 布局结果以工作区为原点。配置、渲染、动画与命中都在这里转为输出坐标。
        fn inset_rect(&self, mut rect: Rect) -> Rect {
            rect.y += self.bar_height() as i32;
            let gap = self.config.theme.slot_gap_px;
            let double_gap = gap.saturating_mul(2);
            if rect.width <= double_gap + 16 || rect.height <= double_gap + 16 {
                return rect;
            }
            Rect {
                x: rect.x + gap as i32,
                y: rect.y + gap as i32,
                width: rect.width - double_gap,
                height: rect.height - double_gap,
            }
        }

        /// 完整工作区的客户区大小。首次全屏握手和输出变化都要扣除同一份顶栏与间距。
        fn content_bounds(&self) -> (i32, i32) {
            let area = self.layout_size();
            let bounds = self.inset_rect(Rect {
                x: 0,
                y: 0,
                width: area.width,
                height: area.height,
            });
            (bounds.width as i32, bounds.height as i32)
        }

        /// 计算当前工作区全部可见槽位布局。
        fn current_placements(&self) -> Vec<(u8, WindowId, Rect)> {
            self.core
                .compositor
                .current_layout(self.layout_size())
                .into_iter()
                .map(|p| (p.slot, p.window, self.inset_rect(p.rect)))
                .collect()
        }

        /// 根据最新布局向所有受管窗口同步尺寸与 `Activated` 状态，并更新动画目标矩形。
        fn sync_layout_and_configure(&mut self) {
            self.sync_layout_for(LayoutChange::Reconcile);
        }

        /// 以 Core 校准后的可见窗口为准，避免对仍留在原窗口的快捷键提前结束输入法交接。
        fn sync_layout_for(&mut self, change: LayoutChange) {
            let size = self.core.compositor.current_output_size();
            // 只在输出尺寸变化时强制通知所有窗口。隐藏窗口先取输出内容区，
            // 重新可见时再由 placement 给出槽位的精确尺寸。
            let resized = size != self.output_size;
            self.output_size = size;
            let area = self.layout_size();
            let resized_bounds = resized.then(|| self.content_bounds());
            // 先在 Core 中校准可见焦点。Activated、键盘、关闭请求和边框共用同一个窗口。
            // 隐藏槽位可能刚被新窗口或快捷键选中。旧的键盘目标只作候选，
            // 由 Core 用本次布局判断它是否仍可见。
            let previous = self.popup_owner().or_else(|| {
                self.seat
                    .get_keyboard()
                    .and_then(|keyboard| keyboard.current_focus())
                    .and_then(|surface| self.surface_to_window.get(&surface.id()).copied())
            });
            let placements = self
                .core
                .compositor
                .layout_with_visible_focus(area, previous);
            let focused_win = self.core.compositor.focus.window;
            // 此时 Core 已选定新目标，Seat 还没有向原窗口发送 leave。
            // 弹窗及其抓取仍走原有撤权路径，不能按父窗口身份为弹窗结算。
            if change == LayoutChange::Navigation
                && previous.is_some()
                && previous != focused_win
                && self.popup_owner().is_none()
            {
                self.finish_keys_before_focus_change();
            }
            let mut placed_sizes: Vec<(WindowId, (i32, i32))> =
                Vec::with_capacity(placements.len());

            for placement in placements {
                let win_id = placement.window;
                let rect = self.inset_rect(placement.rect);
                if self.config.animation.enabled {
                    self.anim.set_layout_target(win_id, rect_to_anim(rect));
                }
                placed_sizes.push((
                    win_id,
                    (rect.width.max(1) as i32, rect.height.max(1) as i32),
                ));
            }

            for (&win_id, managed) in &mut self.windows {
                if !managed.mapped {
                    // 未映射的角色只响应初始化握手，不能跟着其它窗口接收布局和焦点。
                    continue;
                }
                let placement_size = placed_sizes
                    .iter()
                    .find(|(id, _)| *id == win_id)
                    .map(|(_, size)| *size);
                let is_focused = self.host_focused && focused_win == Some(win_id);

                let decision = if let Some(bounds) = resized_bounds {
                    Some(WindowConfigureDecision {
                        size: Some(placement_size.unwrap_or(bounds)),
                        activated: placement_size.is_some() && is_focused,
                    })
                } else {
                    decide_window_configure(
                        managed.last_configured_size,
                        managed.last_configured_activated,
                        placement_size,
                        is_focused,
                    )
                };
                if let Some(decision) = decision {
                    managed.toplevel.with_pending_state(|state| {
                        if let Some((target_w, target_h)) = decision.size {
                            state.size = Some((target_w, target_h).into());
                        }
                        if decision.activated {
                            state.states.set(xdg_toplevel::State::Activated);
                        } else {
                            state.states.unset(xdg_toplevel::State::Activated);
                        }
                    });
                    managed.toplevel.send_configure();
                    if let Some(size) = decision.size {
                        managed.last_configured_size = Some(size);
                    }
                    managed.last_configured_activated = Some(decision.activated);
                }
            }
            self.reconcile_popups();
            self.sync_keyboard_focus();
            self.position_candidate();
            // 布局会在静止指针下移动或隐藏窗口，下一次点击不会自带 motion。
            self.sync_pointer_focus();
            self.needs_redraw = true;
        }

        /// 将 Smithay Seat 的键盘焦点同步到 Core 当前聚焦窗口的 `WlSurface`。
        fn sync_keyboard_focus(&mut self) {
            let target_surface = self
                .host_focused
                .then(|| {
                    if let Some(surface) = self.popup_focus() {
                        return Some(surface);
                    }
                    self.core
                        .compositor
                        .focus
                        .window
                        .and_then(|id| self.windows.get(&id))
                        .map(|w| w.toplevel.wl_surface().clone())
                })
                .flatten();

            if let Some(keyboard) = self.seat.get_keyboard() {
                let serial = SERIAL_COUNTER.next_serial();
                keyboard.set_focus(self, target_surface, serial);
                // Smithay 0.7 的 leave 分支没有 focus_changed(None) 回调。
                if keyboard.current_focus().is_none() {
                    self.alt.revoke();
                    set_data_device_focus(&self.display_handle, &self.seat, None);
                    self.sync_text_focus(None);
                }
            }
        }

        /// 只有仍可见的顶层或弹窗树能保留按下时的隐式抓取。角色销毁时
        /// wl_surface 可能仍存活。显式的弹窗抓取和拖放仍由各自的 owner 收尾。
        fn cancel_hidden_click(&mut self) {
            let Some(pointer) = self.seat.get_pointer() else {
                return;
            };
            if pointer.with_grab(|_, grab| grab.is::<ClickGrab<Self>>()) != Some(true) {
                return;
            }
            if self.host_focused {
                let Some((owner, _)) = pointer.grab_start_data().and_then(|data| data.focus) else {
                    return;
                };
                if owner.is_alive() && self.click_owner_visible(&owner) {
                    return;
                }
            }
            let time = self.start_time.elapsed().as_millis() as u32;
            pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), time);
            pointer.motion(
                self,
                None,
                &MotionEvent {
                    location: self.pointer_location,
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                },
            );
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

        fn sync_pointer_focus(&mut self) {
            self.cancel_hidden_click();
            self.send_pointer_motion(0);
        }

        fn send_pointer_motion(&mut self, time: u32) {
            let location = self.pointer_location;
            if let Some(pointer) = self.seat.get_pointer() {
                // ClickGrab 将移动交给起点。不要把拖过的相邻窗口存作临时焦点，
                // 否则撤销抓取会先恢复它，清理按钮时又离开它。正常松开和撤销
                // 都在按钮归属处理完毕后按当时布局重新命中一次。
                let (under, location) =
                    if pointer.with_grab(|_, grab| grab.is::<ClickGrab<Self>>()) == Some(true) {
                        (None, location + self.click_offset(location))
                    } else {
                        (
                            self.host_focused
                                .then(|| self.surface_under(location))
                                .flatten(),
                            location,
                        )
                    };
                let serial = SERIAL_COUNTER.next_serial();
                pointer.motion(
                    self,
                    under,
                    &MotionEvent {
                        location,
                        serial,
                        time,
                    },
                );
                pointer.frame(self);
            }
        }

        /// 执行 Z 轴卡片叠循环翻页，并触发手机卡片叠翻页动画。
        fn trigger_z_stack_flip(&mut self, direction: StackCycleDirection) {
            let Some(outcome) = self.core.cycle_focused_stack(direction) else {
                return;
            };
            if self.config.animation.enabled {
                if let Some((_, _, rect)) = self
                    .current_placements()
                    .into_iter()
                    .find(|(slot, _, _)| *slot == outcome.slot)
                {
                    let anim_dir = match outcome.direction {
                        StackCycleDirection::Next => CardFlipDirection::Next,
                        StackCycleDirection::Prev => CardFlipDirection::Prev,
                    };
                    self.anim.trigger_card_flip_with_style_and_curve(
                        outcome.slot,
                        outcome.from_window,
                        outcome.to_window,
                        anim_dir,
                        rect_to_anim(rect),
                        self.flip_style,
                        self.flip_style.default_curve(),
                        self.config.animation.card_flip_duration_ms,
                    );
                }
            }
            self.sync_layout_for(LayoutChange::Navigation);
        }

        /// 应用合法热重载后的配置，并同步翻页风格、Split 比例及布局重绘。
        fn apply_config(&mut self, new_config: SkyMirrorConfig) {
            let prev_split = self.config.default_split_ratio;
            self.flip_style = new_config.animation.flip_style;
            // Hot reload may replace the theme with a built-in preset or a custom
            // palette. Keep Alt+T deterministic by deriving the cycle origin now.
            self.theme_preset = preset_for_theme(new_config.theme.clone());
            if (new_config.default_split_ratio - prev_split).abs() > f32::EPSILON {
                self.core.adjust_split_ratio(new_config.default_split_ratio);
            }
            self.config = new_config;
            self.sync_layout_and_configure();
        }

        /// 只恢复仍有真实 surface 的窗口。文件不存在时允许新建，读取失败时仍能使用
        /// 默认工作区，但退出时必须把错误交还调用方，保留无法解析的原文件。
        fn load_session_from_path(
            &mut self,
            path: &Path,
        ) -> Result<(), Box<dyn std::error::Error>> {
            let session = match SessionState::load_from_path(path) {
                Ok(session) => session,
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    println!(
                        "[Session] 未找到历史会话 {}，保留空布局与默认焦点",
                        path.display()
                    );
                    return Ok(());
                }
                Err(err) => {
                    eprintln!(
                        "[Session] 读取历史会话 {} 失败: {err}；保留空布局与默认焦点",
                        path.display()
                    );
                    return Err(format!(
                        "停止保存会话 {}，读取历史文件失败: {err}",
                        path.display()
                    )
                    .into());
                }
            };

            let Some(sanitized) =
                sanitize_session_for_live_windows(&session, |id| self.windows.contains_key(&id))
            else {
                eprintln!(
                    "[Session] 历史会话 {} 不包含有效工作区，保留空布局与默认焦点",
                    path.display()
                );
                return Err(format!("停止保存会话 {}，历史工作区无效", path.display()).into());
            };

            self.core.compositor.replace_session_state(
                sanitized.current_workspace,
                sanitized.focus,
                sanitized.workspaces,
            );
            let next_id = sanitized
                .next_window_id
                .min(MAX_RESTORED_NEXT_WINDOW_ID)
                .max(self.core.registry.next_id());
            self.core.registry.set_next_id(next_id);

            if sanitized.dropped_windows > 0 {
                println!(
                    "[Session] 已恢复会话 {} (workspace={}, 保留活动窗口={}, 跳过 {} 个无法跨进程恢复的历史窗口并保留空布局/焦点)",
                    path.display(),
                    sanitized.current_workspace,
                    sanitized.kept_windows,
                    sanitized.dropped_windows
                );
            } else {
                println!(
                    "[Session] 已恢复会话 {} (workspace={}, 保留活动窗口={})",
                    path.display(),
                    sanitized.current_workspace,
                    sanitized.kept_windows
                );
            }

            self.sync_layout_and_configure();
            Ok(())
        }

        /// 将当前纯数据工作区、布局与焦点状态保存到会话文件。
        fn save_session_to_path(&mut self, path: &Path) -> std::io::Result<()> {
            self.prune_disconnected_windows();
            let session = SessionState {
                current_workspace: self.core.compositor.current_workspace,
                focus: self.core.compositor.focus.into(),
                workspaces: self
                    .core
                    .compositor
                    .workspaces
                    .iter()
                    .map(workspace_to_session)
                    .collect(),
                next_window_id: self.core.registry.next_id(),
            };
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
            session.save_to_path(path)
        }

        /// 所有路径均回收启动中的子进程，只有正常结束且原文件可用时才保存工作区。
        fn finish_session(
            &mut self,
            path: &Path,
            outcome: Result<(), Box<dyn std::error::Error>>,
        ) -> Result<(), Box<dyn std::error::Error>> {
            self.cleanup_pending_spawn();
            outcome?;
            self.save_session_to_path(path)
                .map_err(|error| format!("保存会话 {} 失败: {error}", path.display()))?;
            println!("[Session] 已保存会话到 {}", path.display());
            Ok(())
        }

        /// 一键启动配置中的终端程序并连接到当前 Sky Mirror Wayland socket。
        fn spawn_terminal(&self) -> Option<(u32, std::process::Child)> {
            let cmd = self.config.terminal_command.trim();
            if cmd.is_empty() {
                eprintln!("[Sky Mirror] terminal_command 为空，跳过启动客户端");
                return None;
            }
            let mut parts = cmd.split_whitespace();
            let bin = parts.next()?;
            let args: Vec<&str> = parts.collect();
            match Command::new(bin)
                .args(args)
                .env("WAYLAND_DISPLAY", &self.socket_name)
                .spawn()
            {
                Ok(child) => {
                    let pid = child.id();
                    println!(
                        "[Sky Mirror] 已启动客户端 `{cmd}` (pid={pid}) -> WAYLAND_DISPLAY={}",
                        self.socket_name
                    );
                    Some((pid, child))
                }
                Err(err) => {
                    eprintln!("[Sky Mirror] 启动客户端 `{cmd}` 失败: {err}");
                    None
                }
            }
        }

        /// 清理已断开连接客户端残留的窗口，并回收过期或已退出的待分配终端进程。
        fn prune_disconnected_windows(&mut self) {
            prune_pending_spawn(&mut self.pending_spawn, Instant::now());
            self.cleanup_popups();
            let dead_windows: Vec<WindowId> = self
                .windows
                .iter()
                .filter_map(|(&win_id, managed)| {
                    if !managed.toplevel.alive() || !managed.toplevel.wl_surface().is_alive() {
                        Some(win_id)
                    } else {
                        None
                    }
                })
                .collect();
            if dead_windows.is_empty() {
                return;
            }
            for win_id in dead_windows {
                self.remove_managed_window(win_id);
            }
            self.sync_layout_and_configure();
        }

        /// 退出或待分配超时时终止并回收尚未创建 toplevel 的子进程。
        fn cleanup_pending_spawn(&mut self) {
            cleanup_pending_spawn(&mut self.pending_spawn);
        }

        fn remove_managed_window(&mut self, win_id: WindowId) {
            if let Some(managed) = self.windows.remove(&win_id) {
                self.surface_to_window.remove(&managed.surface_id);
                self.toplevel_to_window
                    .remove(&managed.toplevel.xdg_toplevel().id());
                if let Some(buf) = managed.pending_buffer {
                    self.pending_imports.retain(|id| *id != win_id);
                    release_buffer(win_id, buf);
                }
                if smoke_evidence_enabled() {
                    println!("SKY_MIRROR_SMOKE_WINDOW_CLEANED window={win_id}");
                }
            }
            self.core.handle_command(BackendEventTranslator::translate(
                BackendEvent::WindowClosed { window: win_id },
            ));
            self.needs_redraw = true;
        }

        /// 先核对角色身份，再在短暂持锁期间复制有界文本。释放协议锁后才交给 Core。
        fn update_application_labels(&mut self, surface: &ToplevelSurface) {
            let Some(&window) = self.toplevel_to_window.get(&surface.xdg_toplevel().id()) else {
                return;
            };
            let Some(labels) = with_states(surface.wl_surface(), |states| {
                let role = states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()?
                    .lock()
                    .ok()?;
                Some(ApplicationLabels::new(
                    role.title.as_deref(),
                    role.app_id.as_deref(),
                ))
            }) else {
                return;
            };
            let event = BackendEvent::ApplicationLabelsChanged { window, labels };
            let changed = self
                .core
                .handle_command(BackendEventTranslator::translate(event));
            if matches!(changed, CommandResult::ApplicationLabelsUpdated(true))
                && self.bar_height() > 0
                && self.core.compositor.focus.window == Some(window)
            {
                self.needs_redraw = true;
            }
        }

        /// 映射只通过 Core 分配槽位，保持同一角色在取消映射与重映射之间的身份。
        fn map_window(&mut self, id: WindowId, launch_slot: Option<u8>) {
            #[cfg(feature = "smithay-session")]
            if let Some(desktop) = &mut self.desktop {
                desktop.cancel_press();
            }
            if !self.core.compositor.assign_window_to_current_workspace(id) {
                return;
            }
            if let Some(slot) = self
                .core
                .compositor
                .current_workspace()
                .and_then(|workspace| {
                    (0..workspace.slots.len() as u8).find(|&s| workspace.slot_window(s) == Some(id))
                })
            {
                self.core.dispatch_action(Action::FocusSlot(slot));
                if let Some(target) = launch_slot.filter(|&t| t != slot) {
                    self.core.move_focused_window_to_slot(target);
                }
            }
        }

        /// 没有可绘制区域的角色不能占有槽位、抓取或焦点。仅 null attach 重置
        /// 协议握手，丢帧时角色与注册身份仍然有效，可以靠下一次提交恢复。
        fn sync_window_view(&mut self, id: WindowId, previous: Option<view::SurfaceView>) {
            let Some(window) = self.windows.get_mut(&id) else {
                return;
            };
            let current = window.views.current;
            match (previous, current) {
                (None, Some(_)) => {
                    let requested = window.launch_slot.take();
                    self.map_window(id, requested);
                    self.sync_layout_and_configure();
                }
                (Some(_), None) => {
                    self.core.compositor.remove_window(id);
                    self.sync_layout_and_configure();
                }
                // 客户区只改变该根表面内的坐标变换，格子边界不变。抓取期间
                // 发送目标可能不同于悬停目标，仍由 Smithay 重新投递。
                _ if previous != current
                    && self.seat.get_pointer().is_some_and(|pointer| {
                        pointer.is_grabbed()
                            || pointer.current_focus().as_ref()
                                == Some(window.toplevel.wl_surface())
                    }) =>
                {
                    self.sync_pointer_focus();
                }
                _ => {}
            }
            if previous != current {
                self.position_candidate();
            }
        }

        /// 丢弃已经收到 destroy callback 的待导入 buffer。
        ///
        /// `wl_buffer` 可能在 commit 与下一次渲染之间被 client 销毁。Wayland
        /// resource 的 destroy callback 是 backend owner 的最后清理入口，不能让
        /// `pending_buffer` 继续把失效 resource 带入 renderer。
        fn discard_destroyed_pending_buffer(&mut self, destroyed: &WlBuffer) {
            let destroyed_id = destroyed.id();
            // 同一个缓冲区可能挂在多个角色上。失效资源不再 release，
            // 也不改变上一次成功导入后已公开的视图和键盘目标。
            self.pending_imports.retain(|id| {
                let Some(window) = self.windows.get_mut(id) else {
                    return false;
                };
                let pending_id = window.pending_buffer.as_ref().map(|pending| pending.id());
                if destroyed_buffer_matches_pending_id(pending_id.as_ref(), &destroyed_id) {
                    window.pending_buffer = None;
                    window.views.lost();
                    return false;
                }
                true
            });
        }

        /// 处理合成器级快捷键；若消费了按键返回 `true`，否则继续转发给客户端。
        fn handle_compositor_shortcut(&mut self, keycode: u32, state: KeyState) -> bool {
            let is_modifier = alt::is_modifier(keycode);
            self.modifiers.update(keycode, state);

            if state == KeyState::Released
                && shortcut_release_is_consumed(&mut self.consumed_shortcuts, keycode)
            {
                return true;
            }
            if keycode == XKB_KEY_SLASH
                && state == KeyState::Pressed
                && help_shortcut_allowed(
                    self.modifiers.alt(),
                    self.modifiers.shift(),
                    self.modifiers.ctrl(),
                    self.modifiers.super_key(),
                )
            {
                #[cfg(feature = "smithay-session")]
                if self.desktop.is_some() {
                    self.set_direct_help(!self.help_visible);
                    self.consumed_shortcuts.insert(keycode);
                    return true;
                }
                self.help_visible = !self.help_visible;
                self.refresh_text_focus();
                self.needs_redraw = true;
                self.consumed_shortcuts.insert(keycode);
                return true;
            }
            #[cfg(feature = "smithay-session")]
            let from_direct_help = self.desktop.is_some()
                && self.help_visible
                && state == KeyState::Pressed
                && !is_modifier;
            #[cfg(feature = "smithay-session")]
            if from_direct_help {
                // 普通按键只关闭帮助，不能输入到面板下面。Alt 组合仍走既有快捷键，
                // 未识别的组合也不转发给被遮住的窗口。
                self.set_direct_help(false);
                if !self.modifiers.alt() {
                    self.consumed_shortcuts.insert(keycode);
                    return true;
                }
            }
            if is_modifier || state != KeyState::Pressed || !self.modifiers.alt() {
                return false;
            }

            let handled = match keycode {
                #[cfg(feature = "smithay-session")]
                XKB_KEY_ESC
                    if self.desktop.is_some()
                        && self.modifiers.shift()
                        && !self.modifiers.ctrl()
                        && !self.modifiers.super_key() =>
                {
                    self.should_quit = true;
                    true
                }
                #[cfg(feature = "smithay-session")]
                XKB_KEY_E
                    if self.desktop.is_some()
                        && !self.modifiers.shift()
                        && !self.modifiers.ctrl()
                        && !self.modifiers.super_key() =>
                {
                    self.launch(crate::direct::LaunchAction::Files, None);
                    true
                }
                #[cfg(feature = "smithay-session")]
                XKB_KEY_ENTER if self.desktop.is_some() => {
                    let slot = self
                        .modifiers
                        .shift()
                        .then_some(self.core.compositor.focus.slot);
                    self.launch(crate::direct::LaunchAction::Terminal, slot);
                    true
                }
                XKB_KEY_1 => {
                    if self.modifiers.shift() {
                        self.core.move_focused_window_to_slot(0);
                    } else {
                        self.core.dispatch_action(Action::FocusSlot(0));
                    }
                    self.sync_layout_for(LayoutChange::Navigation);
                    true
                }
                XKB_KEY_2 => {
                    if self.modifiers.shift() {
                        self.core.move_focused_window_to_slot(1);
                    } else {
                        self.core.dispatch_action(Action::FocusSlot(1));
                    }
                    self.sync_layout_for(LayoutChange::Navigation);
                    true
                }
                XKB_KEY_3 => {
                    if self.modifiers.shift() {
                        self.core.move_focused_window_to_slot(2);
                    } else {
                        self.core.dispatch_action(Action::FocusSlot(2));
                    }
                    self.sync_layout_for(LayoutChange::Navigation);
                    true
                }
                XKB_KEY_4 => {
                    if self.modifiers.shift() {
                        self.core.move_focused_window_to_slot(3);
                    } else {
                        self.core.dispatch_action(Action::FocusSlot(3));
                    }
                    self.sync_layout_for(LayoutChange::Navigation);
                    true
                }
                XKB_KEY_SPACE | XKB_KEY_L => {
                    self.core.dispatch_action(Action::CycleLayout);
                    if let Some(ws) = self.core.compositor.current_workspace() {
                        println!("[Sky Mirror] 布局已切换为: {:?}", ws.layout);
                    }
                    self.sync_layout_for(LayoutChange::Navigation);
                    true
                }
                XKB_KEY_F => {
                    self.core.dispatch_action(Action::SetLayoutFullscreen);
                    println!("[Sky Mirror] 布局已切换为: Fullscreen");
                    self.sync_layout_for(LayoutChange::Navigation);
                    true
                }
                XKB_KEY_S => {
                    self.core.dispatch_action(Action::SetLayoutSplit);
                    println!("[Sky Mirror] 布局已切换为: Split");
                    self.sync_layout_for(LayoutChange::Navigation);
                    true
                }
                XKB_KEY_G => {
                    self.core.dispatch_action(Action::SetLayoutGrid);
                    println!("[Sky Mirror] 布局已切换为: Grid");
                    self.sync_layout_for(LayoutChange::Navigation);
                    true
                }
                XKB_KEY_V => {
                    self.flip_style = self.flip_style.next();
                    println!(
                        "[Sky Mirror] 翻页特效已切换为: {}",
                        self.flip_style.display_name()
                    );
                    true
                }
                XKB_KEY_T => {
                    self.theme_preset = self.theme_preset.next();
                    self.config.theme = self.theme_preset.to_theme();
                    println!(
                        "[Sky Mirror] 主题已切换为: {}",
                        self.theme_preset.display_name()
                    );
                    self.sync_layout_and_configure();
                    self.needs_redraw = true;
                    true
                }
                XKB_KEY_LEFT_BRACE | XKB_KEY_MINUS => {
                    let cur = self
                        .core
                        .compositor
                        .current_workspace()
                        .map(|w| w.effective_split_ratio())
                        .unwrap_or(0.5);
                    let next = (cur - 0.05).clamp(0.25, 0.75);
                    self.core.adjust_split_ratio(next);
                    println!(
                        "[Sky Mirror] Split 比例: {:.0}% / {:.0}%",
                        next * 100.0,
                        (1.0 - next) * 100.0
                    );
                    self.sync_layout_and_configure();
                    true
                }
                XKB_KEY_RIGHT_BRACE | XKB_KEY_EQUAL => {
                    let cur = self
                        .core
                        .compositor
                        .current_workspace()
                        .map(|w| w.effective_split_ratio())
                        .unwrap_or(0.5);
                    let next = (cur + 0.05).clamp(0.25, 0.75);
                    self.core.adjust_split_ratio(next);
                    println!(
                        "[Sky Mirror] Split 比例: {:.0}% / {:.0}%",
                        next * 100.0,
                        (1.0 - next) * 100.0
                    );
                    self.sync_layout_and_configure();
                    true
                }
                XKB_KEY_J => {
                    self.trigger_z_stack_flip(StackCycleDirection::Next);
                    true
                }
                XKB_KEY_K => {
                    self.trigger_z_stack_flip(StackCycleDirection::Prev);
                    true
                }
                XKB_KEY_ENTER => {
                    let requested_slot = self
                        .modifiers
                        .shift()
                        .then_some(self.core.compositor.focus.slot);
                    let spawned = self.spawn_terminal().map(|(pid, child)| (pid, Some(child)));
                    apply_spawn_attempt(
                        &mut self.pending_spawn,
                        requested_slot,
                        spawned,
                        Instant::now(),
                    );
                    true
                }
                XKB_KEY_Q => {
                    // 客户端可推迟或取消关闭。映射、buffer 和 Core 窗口由 destroy/断连路径回收。
                    if let Some(managed) = self
                        .core
                        .compositor
                        .focus
                        .window
                        .and_then(|id| self.windows.get(&id))
                    {
                        managed.toplevel.send_close();
                    }
                    true
                }
                #[cfg(feature = "smithay-session")]
                _ if from_direct_help => true,
                _ => false,
            };
            if handled {
                self.consumed_shortcuts.insert(keycode);
            }
            handled
        }

        fn clear_input_state(&mut self) {
            self.alt.revoke();
            self.alt.retire(&self.consumed_shortcuts);
            #[cfg(feature = "smithay-session")]
            if let Some(desktop) = &mut self.desktop {
                desktop.reset_input();
                self.help_visible = false;
            }
            clear_input_state_values(&mut self.modifiers, &mut self.consumed_shortcuts);
            self.dragging_divider = false;
            self.divider_drag_button = None;
        }

        /// 宿主窗口失焦时撤销下游 seat focus，并同步 Activated 与 pointer focus。
        fn clear_host_focus(&mut self) {
            self.clear_input_state();
            self.host_focused = false;
            self.sync_layout_and_configure();
            self.release_unfocused_keys();
        }

        /// 宿主窗口恢复焦点时恢复 Activated、keyboard focus 和 pointer focus。
        fn restore_host_focus(&mut self) {
            self.host_focused = true;
            self.sync_layout_and_configure();
        }

        /// 只接收未被面板或分隔条消费的按钮。释放必须与送入 seat 的按下配对。
        fn forward_pointer_button(&mut self, mut event: ButtonEvent) {
            let Some(pointer) = self.seat.get_pointer() else {
                return;
            };
            if event.state == ButtonState::Pressed {
                // 同一表面的点击也可能切换编辑框。先给原键盘焦点结算未交付的键，
                // 再分配实际按钮序号，避免补发键覆盖菜单抓取凭据。跨窗时已经撤权。
                if self.ime.has_held_keys() {
                    self.forward_unclaimed_keys();
                    event.serial = SERIAL_COUNTER.next_serial();
                }
                self.forwarded_buttons.insert(event.button);
                self.remember_press(event.serial, pointer.current_focus());
            } else if !self.forwarded_buttons.remove(&event.button) {
                return;
            }
            // 延后发起拖放时，原有 ClickGrab 已抑制了过渡焦点。如果之后没有
            // motion，Smithay 在拖放结束时可能无焦点可恢复。仅此时补一次命中，
            // 有后续移动的拖放仍沿用其已恢复的目标，不能干涉显式菜单抓取。
            let (click, drag) = if event.state == ButtonState::Released {
                use smithay::wayland::selection::data_device::DnDGrab;
                pointer
                    .with_grab(|_, g| (g.is::<ClickGrab<Self>>(), g.is::<DnDGrab<Self>>()))
                    .unwrap_or_default()
            } else {
                (false, false)
            };
            pointer.button(self, &event);
            pointer.frame(self);
            if (click || (drag && pointer.current_focus().is_none())) && !pointer.is_grabbed() {
                self.send_pointer_motion(event.time);
            }
        }

        /// 快捷键先于输入法。普通键和修饰键都由实际的 Seat 维护按放状态。
        fn dispatch_key(
            &mut self,
            keycode: smithay::input::keyboard::Keycode,
            state: KeyState,
            time: u32,
        ) {
            if let Some(keyboard) = self.seat.get_keyboard() {
                // Smithay 的分段接口只更新一次物理键态。仅显式交接时解析文本键，
                // 不在 Seat 回调中重入键盘或重放 XKB 输入。
                let ((mods, text), changed) =
                    keyboard.input_intercept(self, keycode, state, |this, mods, sym| {
                        (
                            *mods,
                            this.ime.awaiting_keyboard().then(|| sym.modified_sym()),
                        )
                    });
                if let Some(sym) = text {
                    if !changed
                        && !keyboard.is_grabbed()
                        && self.ime.hold_first_key(keycode, state, time, mods, sym)
                    {
                        return;
                    }
                    // 当前边沿不属于暂存序列，先按旧状态交付更早的文本。
                    // 空队列上的旧按键释放不终止下一次交接。
                    if self.ime.has_held_keys() {
                        self.finish_activation();
                    }
                }
                let serial = SERIAL_COUNTER.next_serial();
                if self.finish_revoked_key(keycode, state, serial, &mods, changed)
                    || self.ime.route_key(keycode, state, time, serial, &mods)
                {
                    return;
                }
                if state == KeyState::Pressed {
                    self.remember_press(serial, keyboard.current_focus());
                }
                keyboard.input_forward(self, keycode, state, serial, time, changed);
            }
        }

        fn handle_input<B: InputBackend>(&mut self, event: SmithayInputEvent<B>) {
            match event {
                SmithayInputEvent::Keyboard { event } => {
                    self.handle_key_edge(event.key_code(), event.state(), event.time_msec());
                }
                SmithayInputEvent::PointerMotionAbsolute { event } => {
                    let size = (
                        self.output_size.width as i32,
                        self.output_size.height as i32,
                    )
                        .into();
                    self.move_pointer(event.position_transformed(size), event.time_msec());
                }
                SmithayInputEvent::PointerMotion { event } => {
                    self.move_pointer(self.pointer_location + event.delta(), event.time_msec());
                }
                SmithayInputEvent::PointerButton { event } => {
                    #[cfg(feature = "smithay-session")]
                    if self.launcher_button(event.button_code(), event.state()) {
                        // 按下时决定桌面使用的前缀，释放只结束抓取。
                        // 再次消费会吞掉点击期间后来按下的 Shift。
                        if event.state() == ButtonState::Pressed {
                            self.consume_alt();
                        }
                        return;
                    }
                    // 点击另一个窗口时按正常点击顺序转移键盘焦点，布局同步会先撤销
                    // 原有菜单抓取。命中跨槽的菜单本身则绝不向下穿透。
                    let menu = self.popup_under(self.pointer_location).is_some();
                    let divider_owned = match event.state() {
                        ButtonState::Pressed => {
                            !menu
                                && self.popup_owner().is_none()
                                && self.begin_divider_drag(event.button_code())
                        }
                        ButtonState::Released => {
                            divider_release_owned(self.divider_drag_button, event.button_code())
                        }
                    };
                    if event.state() == ButtonState::Released && divider_owned {
                        self.dragging_divider = false;
                        self.divider_drag_button = None;
                    }
                    if event.state() == ButtonState::Pressed {
                        if divider_owned || menu {
                            // 弹窗可跨槽位，不能先把键盘焦点交给背后的窗口。
                        } else if let Some(slot) = self.slot_at(self.pointer_location)
                            && self.core.compositor.focus.slot != slot
                        {
                            // 只有明确点击另一可见格时，才在旧焦点仍有权收键时结算。
                            // 宿主失焦、席位暂停、菜单和销毁仍沿用原撤权路径。
                            self.finish_keys_before_focus_change();
                            self.core.dispatch_action(Action::FocusSlot(slot));
                            self.sync_layout_and_configure();
                        }
                    }
                    if divider_owned {
                        // 释放只结束本次抓取，不能吞掉最后一次移动后新按的修饰键。
                        if event.state() == ButtonState::Pressed {
                            self.consume_alt();
                        }
                    } else {
                        // 换焦已经撤销旧前缀。同一目标的 Alt 点击须先收到修饰键，
                        // 再为按钮分配序号，保持菜单抓取凭据的实际交付顺序。
                        if event.state() == ButtonState::Pressed {
                            self.forward_pointer_alt();
                        }
                        let serial = SERIAL_COUNTER.next_serial();
                        self.forward_pointer_button(ButtonEvent {
                            button: event.button_code(),
                            state: event.state(),
                            serial,
                            time: event.time_msec(),
                        });
                    }
                }
                SmithayInputEvent::PointerAxis { event } => {
                    #[cfg(feature = "smithay-session")]
                    if self.desktop.is_some() && self.help_visible {
                        // 面板截住了滚动，不能让底下的编辑器只收到 Alt 点按。
                        // 没有位移的停止事件不代表一次新组合。
                        if self.modifiers.alt()
                            && [Axis::Horizontal, Axis::Vertical].into_iter().any(|axis| {
                                event.amount(axis).is_some_and(|v| v != 0.0)
                                    || event.amount_v120(axis).is_some_and(|v| v != 0.0)
                            })
                        {
                            self.consume_alt();
                        }
                        return;
                    }
                    let vertical = event
                        .amount_v120(Axis::Vertical)
                        .filter(|delta| *delta != 0.0)
                        .or_else(|| event.amount(Axis::Vertical))
                        .unwrap_or_default();
                    if let Some(dir) = scroll_flip_direction(self.modifiers.alt(), vertical) {
                        self.consume_alt();
                        let cooldown = Duration::from_millis(u64::from(
                            self.config.animation.scroll_cooldown_ms,
                        ));
                        let now = Instant::now();
                        let allowed = self
                            .last_scroll_flip
                            .map(|last| now.saturating_duration_since(last) >= cooldown)
                            .unwrap_or(true);
                        if allowed {
                            self.last_scroll_flip = Some(now);
                            self.trigger_z_stack_flip(dir);
                        }
                        return;
                    }

                    if let Some(pointer) = self.seat.get_pointer() {
                        // 一次 Alt 翻卡之后的零位移停止通知不能把 Alt 当成新按键送出。
                        let mut frame = AxisFrame::new(event.time_msec()).source(event.source());
                        for axis in [Axis::Horizontal, Axis::Vertical] {
                            frame = with_pointer_axis(
                                frame,
                                axis,
                                event.amount(axis),
                                event.amount_v120(axis),
                            );
                        }
                        if frame.axis != (0.0, 0.0) || frame.v120.is_some_and(|v| v != (0, 0)) {
                            self.forward_pointer_alt();
                        }
                        pointer.axis(self, frame);
                        pointer.frame(self);
                    }
                }
                _ => {}
            }
        }

        /// 两种输入源都以输出逻辑坐标命中。右边缘与下边缘属于半开区间之外。
        fn move_pointer(&mut self, pos: Point<f64, Logical>, time: u32) {
            if !pos.x.is_finite() || !pos.y.is_finite() {
                return;
            }
            let location = Point::from((
                pos.x
                    .clamp(0., self.output_size.width.saturating_sub(1) as f64),
                pos.y
                    .clamp(0., self.output_size.height.saturating_sub(1) as f64),
            ));
            self.pointer_location = location;
            #[cfg(feature = "smithay-session")]
            if self.desktop.is_some() {
                self.needs_redraw = true;
            }
            if self.dragging_divider {
                self.update_divider_drag();
                return;
            }
            self.send_pointer_motion(time);
        }

        /// 当前工作区是否处于 Split 布局。
        fn is_split_layout(&self) -> bool {
            self.core
                .compositor
                .current_workspace()
                .map(|ws| ws.layout == LayoutMode::Split)
                .unwrap_or(false)
        }

        /// 当前工作区生效中的 Split 比例。
        fn current_split_ratio(&self) -> f32 {
            self.core
                .compositor
                .current_workspace()
                .map(|ws| ws.effective_split_ratio())
                .unwrap_or(0.5)
        }

        /// 若指针位于 Split 分割线抓取区内，进入拖拽状态。
        fn begin_divider_drag(&mut self, button: u32) -> bool {
            if !divider_press_allowed(button)
                || !self.is_split_layout()
                || self.pointer_location.y < f64::from(self.bar_height())
            {
                return false;
            }
            let hit = hit_divider(
                self.pointer_location.x,
                self.pointer_location.y,
                self.output_size,
                self.current_split_ratio(),
                DIVIDER_GRAB_WIDTH,
            );
            self.dragging_divider = hit;
            self.divider_drag_button = hit.then_some(button);
            hit
        }

        /// 按指针水平位置更新 Split 比例，仅在比例实际变化时重排。
        fn update_divider_drag(&mut self) {
            let next = ratio_from_drag_x(self.pointer_location.x, self.output_size);
            if (next - self.current_split_ratio()).abs() < 0.002 {
                return;
            }
            // 开始抓取后才按住的 Alt 也归这次实际改变比例的拖动。
            self.consume_alt();
            self.core.adjust_split_ratio(next);
            self.sync_layout_and_configure();
            self.needs_redraw = true;
        }

        fn slot_at(&self, pos: Point<f64, Logical>) -> Option<u8> {
            self.current_placements()
                .into_iter()
                .rev()
                .find(|(_, _, rect)| pointer_point_in_rect(pos, *rect))
                .map(|(slot, _, _)| slot)
        }

        fn surface_under(
            &self,
            pos: Point<f64, Logical>,
        ) -> Option<(WlSurface, Point<f64, Logical>)> {
            #[cfg(feature = "smithay-session")]
            if self.desktop.is_some() && self.help_visible {
                return None;
            }
            if let Some(hit) = self.popup_under(pos) {
                return Some(hit);
            }
            for (_slot, win_id, rect) in self.current_placements().into_iter().rev() {
                if pointer_point_in_rect(pos, rect) {
                    if let Some(managed) = self.windows.get(&win_id)
                        && let Some(view) = managed.views.current
                    {
                        return Some((
                            managed.toplevel.wl_surface().clone(),
                            view.origin(pos, rect),
                        ));
                    }
                }
            }
            None
        }

        /// 成功导入才允许新窗口占槽和获取输入。此时已有可绘制纹理，仍须等显示后端提交。
        fn accept_image(&mut self, id: WindowId, size: Size<i32, smithay::utils::Buffer>) {
            let Some(window) = self.windows.get_mut(&id) else {
                return;
            };
            let previous = window.views.current;
            window.views.accepted_size = Some(size);
            window.update_view();
            window.last_buffer_error = None;
            self.sync_window_view(id, previous);
        }

        /// 按待导入顺序消费各窗口的最新 SHM buffer。导入尝试结束后客户端即可复用缓冲区。
        fn import_pending_buffers(&mut self, renderer: &mut GlesRenderer) {
            while let Some(id) = self.pending_imports.pop_front() {
                let Some(managed) = self.windows.get_mut(&id) else {
                    continue;
                };
                let Some(buffer) = managed.pending_buffer.take() else {
                    continue;
                };
                let import_result = renderer.import_shm_buffer(&buffer, None, &[]);
                release_buffer(id, buffer);
                match import_result {
                    Ok(texture) => {
                        if smoke_evidence_enabled() {
                            println!("SKY_MIRROR_SMOKE_BUFFER_IMPORTED window={id}");
                        }
                        let size = texture.size();
                        managed.texture = Some(texture);
                        self.accept_image(id, size);
                    }
                    Err(err) => {
                        // 当前纹理仍可用时保留旧的绘制和命中，首帧失败不消费启动槽位。
                        managed.views.lost();
                        retain_buffer_import_error(&mut managed.last_buffer_error, id, err);
                    }
                }
            }
        }

        /// 封存本次绘制的回调。Nested 在再次分发前封存，独立会话在接受提交后
        /// 封存。只有显示后端确认成功才能交付，不能在翻页完成时摘取新请求。
        fn collect_frame_callbacks(&mut self, batch: &mut FrameBatch) {
            self.collect_popup_frames(batch);
            self.subsurfaces.collect(batch);
            for managed in self.windows.values_mut().filter(|window| window.mapped) {
                let id = managed.window_id;
                batch
                    .0
                    .extend(managed.pending_callbacks.drain(..).map(|cb| (Some(id), cb)));
            }
        }

        /// 在绘制或再次分发前刷出排队的输入和 configure，不保证对端已经处理。
        fn flush_client_events(&mut self) -> Result<(), Box<dyn std::error::Error>> {
            self.display_handle
                .flush_clients()
                .map_err(|error| format!("发送 Wayland 事件失败: {error}").into())
        }

        /// 只在绘制命令尚未完成时让出线程。等待和分发次数都有上限，
        /// 到限仍由宿主正常提交。这里既不宣称已经呈现，也不发送帧回调。
        fn wait_for_nested_drawing(
            &mut self,
            events: &mut EventLoop<'_, Self>,
            mut ready: impl FnMut(&Self) -> bool,
        ) -> Result<(), Box<dyn std::error::Error>> {
            let deadline = Instant::now() + Duration::from_millis(20);
            for _ in 0..20 {
                if self.should_quit || ready(self) {
                    break;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                events.dispatch(remaining.min(Duration::from_micros(500)), self)?;
                self.flush_client_events()?;
            }
            Ok(())
        }

        /// 绑定和绘制期间不能重入事件循环。等待开始前先封存这次绘制对应的
        /// 回调，避免稍后的客户端提交被旧画面提前确认。
        fn draw_nested(
            &mut self,
            backend: &mut winit::WinitGraphicsBackend<GlesRenderer>,
            size: Size<i32, Physical>,
            batch: &mut FrameBatch,
        ) -> Result<SyncPoint, Box<dyn std::error::Error>> {
            let (renderer, mut target) = backend.bind()?;
            let fence = self.paint_with_fence(renderer, &mut target, size, |_| Ok(()))?;
            self.collect_frame_callbacks(batch);
            Ok(fence)
        }

        /// 只处理单独获焦的根窗口，弹出层、换焦和动画均由原绘制流程处理。
        fn can_share_first_frame(&self, surface: &ObjectId) -> bool {
            self.host_focused
                && self.windows.len() == 1
                && self.surface_to_window.contains_key(surface)
                && !self.anim.is_animating()
                && self.xdg_shell_state.popup_surfaces().is_empty()
        }

        /// 合并首图之后没有新内容的请求。其它来源的绘制、输入和回调不受限制。
        fn request_unchanged_frame(&mut self) {
            if let Some(mut first) = self.first_refresh.take()
                && Instant::now() < first.deadline
                && self.can_share_first_frame(&first.surface)
            {
                first.requested = true;
                self.first_refresh = Some(first);
            } else {
                self.needs_redraw = true;
            }
        }

        /// 宿主事件与客户端请求共用一个事件循环，关闭和焦点变化沿原有路径处理。
        fn handle_host_event(&mut self, event: WinitEvent) {
            match event {
                WinitEvent::Resized { size, .. } => self.resize_host(size),
                WinitEvent::Input(input) => self.handle_input(input),
                WinitEvent::Redraw => self.request_unchanged_frame(),
                WinitEvent::CloseRequested => self.should_quit = true,
                WinitEvent::Focus(false) => self.clear_host_focus(),
                WinitEvent::Focus(true) => self.restore_host_focus(),
            }
        }

        /// Nested 的帧只由宿主窗口提交。提交失败或宿主已关闭时不确认帧。
        fn render_frame(
            &mut self,
            backend: &mut winit::WinitGraphicsBackend<GlesRenderer>,
            events: &mut EventLoop<'_, Self>,
            clock: &mut SceneClock,
        ) -> Result<(), Box<dyn std::error::Error>> {
            let keyboard = self.seat.get_keyboard();
            let focus = || keyboard.as_ref().and_then(|kbd| kbd.current_focus());
            let before = focus();
            let mut size = backend.window_size();
            let mut batch = FrameBatch::default();
            let fence = self.draw_nested(backend, size, &mut batch)?;
            let painted = focus();
            let animating = self.anim.is_animating();
            let mut redraw = false;
            // 首图导入可能转移焦点。先发出已排队的配置，让客户端准备下一帧。
            // 不把旧窗口上已就绪的输入交给正在换焦、尚未提交的画面。
            if before == painted && self.popup_owner().is_none() {
                self.needs_redraw = false;
                let changed = |state: &Self| {
                    backend.window_size() != size
                        || focus() != painted
                        || state.anim.is_animating() != animating
                        || state.popup_owner().is_some()
                };
                // 已经需要重新绑定时不再等旧图，下一轮分发留到提交后。
                self.wait_for_nested_drawing(events, |state| changed(state) || fence.is_reached())?;
                if self.should_quit {
                    return Ok(());
                }
                if changed(self) {
                    // 宿主尺寸、焦点或动画起点已经改变。只重画一次，避免持续
                    // resize 饿死提交。成功提交后按原顺序交付两个批次。
                    size = backend.window_size();
                    let _ = self.draw_nested(backend, size, &mut batch)?;
                } else {
                    // 等待中新到的 buffer 未参与本帧绘制，不能清空它的重绘请求。
                    redraw = self.needs_redraw;
                }
            } else {
                self.flush_client_events()?;
            }
            backend.submit(Some(&[Rectangle::from_size(size)]))?;
            let first = painted
                .filter(|_| before.is_none())
                .map(|surface| surface.id());
            self.finish_nested_frame(clock, batch, redraw, first);
            Ok(())
        }

        /// 只在宿主接受提交后归还该帧的回调。等待中新到的重绘仍由下一帧处理。
        fn finish_nested_frame(
            &mut self,
            clock: &mut SceneClock,
            mut batch: FrameBatch,
            redraw: bool,
            first: Option<ObjectId>,
        ) {
            clock.submitted(self);
            // 本次成功提交已覆盖之前的补绘请求，只有新获焦的首图可能再等一帧。
            self.first_refresh = first
                .filter(|surface| self.can_share_first_frame(surface))
                .map(|surface| FirstRefresh {
                    surface,
                    deadline: Instant::now() + clock.frame_interval,
                    requested: false,
                });
            self.needs_redraw |= redraw;
            batch.presented(self.start_time.elapsed());
        }

        /// 布局过渡与翻卡可以同时发生。候选框和纹理必须从同一动画时钟取样。
        fn sampled_cards(&self, slot: u8, active: WindowId, rect: Rect) -> Vec<CardLayerTransform> {
            let target = rect_to_anim(rect);
            if self.config.animation.enabled {
                let current = self.anim.sample_window_rect(active, target);
                return self.anim.sample_slot_cards(slot, active, current);
            }
            vec![CardLayerTransform {
                window_id: active,
                rect: target,
                offset_x: 0.0,
                offset_y: 0.0,
                scale: 1.0,
                opacity: 1.0,
                z_order: 1,
            }]
        }

        /// 保留纹理原点的小数部分。目标尺寸取整后也用于客户区和光标换算。
        fn card_geometry(card: &CardLayerTransform) -> (f32, f32, Size<i32, Logical>) {
            let w = (card.rect.width * card.scale).max(1.0);
            let h = (card.rect.height * card.scale).max(1.0);
            let x = card.rect.x + (card.rect.width - w) * 0.5 + card.offset_x;
            let y = card.rect.y + (card.rect.height - h) * 0.5 + card.offset_y;
            (x, y, Size::from((w.round() as i32, h.round() as i32)))
        }

        /// 软件离屏测试只读取绘制结果，提交与翻页由各自的显示后端负责。
        #[cfg(all(test, feature = "smithay-session"))]
        fn paint_scene(
            &mut self,
            renderer: &mut GlesRenderer,
            target: &mut GlesTarget<'_>,
            output_phys: Size<i32, Physical>,
        ) -> Result<(), Box<dyn std::error::Error>> {
            self.paint_with_fence(renderer, target, output_phys, |_| Ok(()))
                .map(drop)
        }

        /// 独立会话在导入后和开始渲染前检查设备。仅交付获准的普通键，不重入场景或发送帧回调。
        /// 返回的同步点只表示绘制进度，不能代替显示后端的提交结果。
        fn paint_with_fence(
            &mut self,
            renderer: &mut GlesRenderer,
            target: &mut GlesTarget<'_>,
            output_phys: Size<i32, Physical>,
            mut poll_devices: impl FnMut(&mut Self) -> Result<(), Box<dyn std::error::Error>>,
        ) -> Result<SyncPoint, Box<dyn std::error::Error>> {
            let output_damage = Rectangle::from_size(output_phys);
            // 成功导入可能首次分配槽位，必须在读取布局和焦点前完成这一批导入。
            self.import_pending_buffers(renderer);
            self.configure_waiting_popups();
            poll_devices(self)?;
            let placements = self.current_placements();
            let summaries = self.core.slot_stack_summaries();

            {
                let mut sampled = self.refresh_candidate_frame(&placements);
                let menus = self.popup_elements(renderer);
                #[cfg(feature = "smithay-session")]
                let status = self.status_bar(&placements, &summaries);
                #[cfg(feature = "smithay-session")]
                let overlay = self
                    .desktop
                    .as_mut()
                    .map(|d| {
                        d.elements(
                            renderer,
                            output_phys,
                            self.pointer_location,
                            placements.is_empty() || self.help_visible,
                            status,
                        )
                    })
                    .transpose()?;

                poll_devices(self)?;
                // 按 z_order 收集需要绘制的卡片纹理元素。
                self.subsurfaces.begin();
                let mut draw_cards = Vec::new();
                for (slot, active_win, raw_rect) in &placements {
                    let cards = match sampled.take_if(|(sampled_slot, _)| sampled_slot == slot) {
                        Some((_, cards)) => cards,
                        None => self.sampled_cards(*slot, *active_win, *raw_rect),
                    };
                    for card in cards {
                        if let Some(managed) = self.windows.get(&card.window_id) {
                            if let (Some(tex), Some(view)) =
                                (managed.texture.clone(), managed.views.current)
                            {
                                let (draw_x, draw_y, dst) = Self::card_geometry(&card);
                                let elem = TextureRenderElement::from_static_texture(
                                    Id::new(),
                                    renderer.context_id(),
                                    (draw_x as f64, draw_y as f64),
                                    tex,
                                    view.scale,
                                    view.transform,
                                    Some(card.opacity.clamp(0.0, 1.0)),
                                    Some(view.element_src(dst)),
                                    Some(dst),
                                    None,
                                    Kind::Unspecified,
                                );
                                self.subsurfaces.append(
                                    &mut draw_cards,
                                    renderer,
                                    managed.toplevel.wl_surface(),
                                    view,
                                    card.z_order,
                                    elem,
                                );
                            }
                        }
                    }
                }
                // Smithay 按从前到后的列表计算遮挡，再反序绘制可见元素。
                draw_cards.sort_by(|a, b| b.0.cmp(&a.0));
                let elements: Vec<subsurfaces::CardElement> =
                    draw_cards.into_iter().map(|(_, e)| e).collect();

                let bg = rgba_to_color32f(self.config.theme.background);
                let focused_border = rgba_to_color32f(self.config.theme.focused_border);
                let unfocused_border = rgba_to_color32f(self.config.theme.unfocused_border);
                let dot_active = rgba_to_color32f(self.config.theme.dot_active);
                let dot_inactive = rgba_to_color32f(self.config.theme.dot_inactive);
                let glow_color = self.config.theme.focused_border;
                let panel_color = self.config.theme.unfocused_border;
                let bw = self.config.theme.border_width_px.max(1);

                let mut frame = renderer.render(target, output_phys, Transform::Flipped180)?;
                #[cfg(feature = "smithay-session")]
                let nested = self.desktop.is_none();
                #[cfg(not(feature = "smithay-session"))]
                let nested = true;
                clear_output(&mut frame, bg, output_damage, nested)?;

                let focused_slot = focused_placement_slot(
                    &placements,
                    self.core.compositor.focus.window,
                    self.core.compositor.focus.slot,
                );
                if nested && placements.is_empty() {
                    let panel = empty_desktop_panel(self.output_size);
                    for (rect, alpha) in [
                        (panel.panel, 0.94),
                        (panel.title_bar, 0.90),
                        (panel.body_bar, 0.72),
                        (panel.keycap, 0.86),
                    ] {
                        if let Some(rect) = overlay_rectangle(rect, self.output_size) {
                            frame.draw_solid(
                                rect,
                                &[output_damage],
                                overlay_color(panel_color, alpha),
                            )?;
                        }
                    }
                }

                for (slot, _, rect) in &placements {
                    let focused = focused_slot == Some(*slot);
                    let layers = focus_glow_layers_rect(*rect, focused, 1.0, bw);
                    for (edges, alpha) in layers.into_iter().zip([0.28, 0.20, 0.13]) {
                        let color = overlay_color(glow_color, alpha);
                        for edge in edges {
                            if let Some(edge) = overlay_rectangle(edge, self.output_size) {
                                frame.draw_solid(
                                    edge,
                                    &[Rectangle::from_size(edge.size)],
                                    color,
                                )?;
                            }
                        }
                    }
                    let color = if focused {
                        focused_border
                    } else {
                        unfocused_border
                    };
                    for edge in outer_frame_edges(rect_to_anim(*rect), 0.0, bw as f32) {
                        if let Some(edge) = overlay_rectangle(edge, self.output_size) {
                            frame.draw_solid(edge, &[Rectangle::from_size(edge.size)], color)?;
                        }
                    }
                }

                // 客户端纹理盖在所有槽位装饰之上，包括跨槽移动的动画帧。
                if !elements.is_empty() {
                    draw_render_elements::<GlesRenderer, _, _>(
                        &mut frame,
                        1.0,
                        &elements,
                        &[output_damage],
                    )?;
                    self.subsurfaces.mark_visible(&elements, output_damage);
                }

                if nested && self.help_visible {
                    let help = help_panel_geometry(self.output_size, true);
                    if let Some(rect) = overlay_rectangle(help.panel, self.output_size) {
                        frame.draw_solid(
                            rect,
                            &[output_damage],
                            overlay_color(panel_color, 0.96),
                        )?;
                    }
                    if let Some(rect) = overlay_rectangle(help.title_bar, self.output_size) {
                        frame.draw_solid(
                            rect,
                            &[output_damage],
                            overlay_color(glow_color, 0.90),
                        )?;
                    }
                    for keycap in help.keys {
                        if let Some(rect) = overlay_rectangle(keycap.key, self.output_size) {
                            frame.draw_solid(
                                rect,
                                &[output_damage],
                                overlay_color(glow_color, 0.78),
                            )?;
                        }
                        if let Some(rect) = overlay_rectangle(keycap.bar, self.output_size) {
                            frame.draw_solid(
                                rect,
                                &[output_damage],
                                overlay_color(glow_color, 0.52),
                            )?;
                        }
                    }
                }

                // 绘制 Z 轴叠层页码圆点（当某槽位叠层深度 > 1 时显示）。
                for summary in &summaries {
                    if summary.total_windows <= 1 {
                        continue;
                    }
                    if let Some((_, _, rect)) =
                        placements.iter().find(|(s, _, _)| *s == summary.slot)
                    {
                        let dots = compute_stack_dots(
                            rect_to_anim(*rect),
                            summary.active_index,
                            summary.total_windows,
                        );
                        for dot in dots {
                            let d = (dot.radius * 2.0).round().max(4.0) as i32;
                            let x = (dot.cx - dot.radius).round() as i32;
                            let y = (dot.cy - dot.radius).round() as i32;
                            let color = if dot.is_active {
                                dot_active
                            } else {
                                dot_inactive
                            };
                            frame.draw_solid(
                                Rectangle::new((x, y).into(), (d, d).into()),
                                &[output_damage],
                                color,
                            )?;
                        }
                    }
                }

                #[cfg(feature = "smithay-session")]
                if !nested && self.help_visible && !placements.is_empty() {
                    frame.draw_solid(
                        output_damage,
                        &[output_damage],
                        Color32F::new(0., 0., 0., 0.48),
                    )?;
                }
                // 菜单可跨窗口。若客户端不接受弹窗避让，仍按真实层次命中菜单，
                // 状态栏位于菜单下方，软件光标永远在最前。
                #[cfg(feature = "smithay-session")]
                if let Some((_, controls)) = &overlay {
                    draw_render_elements::<GlesRenderer, _, _>(
                        &mut frame,
                        1.0,
                        controls,
                        &[output_damage],
                    )?;
                }
                if !menus.is_empty() {
                    draw_render_elements::<GlesRenderer, _, _>(
                        &mut frame,
                        1.0,
                        &menus,
                        &[output_damage],
                    )?;
                }
                #[cfg(feature = "smithay-session")]
                if let Some((Some(cursor), _)) = overlay {
                    draw_render_elements::<GlesRenderer, _, _>(
                        &mut frame,
                        1.0,
                        &[cursor],
                        &[output_damage],
                    )?;
                }
                Ok(frame.finish()?)
            }
        }
    }

    fn rect_to_anim(rect: Rect) -> AnimRect {
        AnimRect {
            x: rect.x as f32,
            y: rect.y as f32,
            width: rect.width as f32,
            height: rect.height as f32,
        }
    }

    /// 仅在新帧刚绑定、裁剪框仍为整个输出时清屏。独立会话沿用原绘制路径。
    fn clear_output(
        frame: &mut GlesFrame<'_, '_>,
        bg: Color32F,
        full: Rectangle<i32, Physical>,
        nested: bool,
    ) -> Result<(), GlesError> {
        if !nested {
            return frame.clear(bg, &[full]);
        }
        frame.with_context(|gl| {
            // Smithay 0.7 的 Frame::clear 会绘制整屏矩形。此处用 GLES 的整帧清除，
            // 沿用 render 设置的全屏裁剪，并归还唯一修改的 GL 状态。
            let mut previous = [0.0; 4];
            // SAFETY: with_context 期间本线程独占当前 GLES 帧。COLOR_CLEAR_VALUE 写入
            // 四个 GLfloat，指针在调用内有效。输入颜色与原绘制路径一样已预乘透明度。
            unsafe {
                gl.GetFloatv(ffi::COLOR_CLEAR_VALUE, previous.as_mut_ptr());
                gl.ClearColor(bg.r(), bg.g(), bg.b(), bg.a());
                gl.Clear(ffi::COLOR_BUFFER_BIT);
                gl.ClearColor(previous[0], previous[1], previous[2], previous[3]);
            }
        })
    }

    fn rgba_to_color32f(c: RgbaColor) -> Color32F {
        Color32F::new(c.r * c.a, c.g * c.a, c.b * c.a, c.a)
    }

    fn overlay_color(base: RgbaColor, alpha: f32) -> Color32F {
        rgba_to_color32f(base) * alpha.clamp(0.0, 1.0)
    }

    impl CompositorHandler for NestedCompositor {
        fn compositor_state(&mut self) -> &mut CompositorState {
            &mut self.compositor_state
        }

        fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
            &client
                .get_data::<NestedClientData>()
                .expect("client must carry NestedClientData")
                .compositor_state
        }

        fn commit(&mut self, surface: &WlSurface) {
            self.ime.finish_choice();
            let sid = surface.id();
            let Some(&win_id) = self.surface_to_window.get(&sid) else {
                if !self.commit_content_child(surface) && !self.commit_candidate(surface) {
                    self.commit_popup(surface);
                }
                return;
            };
            let Some(managed) = self.windows.get_mut(&win_id) else {
                return;
            };

            let was_mapped = managed.mapped;
            let pixels_changed = with_states(surface, |states| {
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                let current = attrs.current();
                // 顶层自行导入整张 SHM 图像并重绘整帧，不经过 Smithay 的损伤消费路径。
                // 未映射时也要消费本次损伤。将来若做增量更新，须改为转交给渲染器。
                let changed = current.buffer.is_some() || !current.damage.is_empty();
                current.damage.clear();
                if let Some(assignment) = current.buffer.take() {
                    match assignment {
                        BufferAssignment::NewBuffer(buf) => {
                            managed.mapped = true;
                            // 同一对象仍在排队时不能先 release，否则客户端可能复写待导入的像素。
                            if managed.pending_buffer.as_ref() != Some(&buf) {
                                if let Some(old) = managed.pending_buffer.replace(buf) {
                                    release_buffer(managed.window_id, old);
                                } else {
                                    self.pending_imports.push_back(win_id);
                                }
                            }
                        }
                        BufferAssignment::Removed => {
                            managed.mapped = false;
                            if let Some(old) = managed.pending_buffer.take() {
                                self.pending_imports.retain(|id| *id != win_id);
                                release_buffer(managed.window_id, old);
                            }
                            managed.texture = None;
                        }
                    }
                }
                managed
                    .pending_callbacks
                    .extend(current.frame_callbacks.drain(..));
                changed
            });

            self.needs_redraw |= subsurfaces::commit_children(surface);
            let previous = managed.views.current;
            managed.update_view();
            if was_mapped && !managed.mapped {
                // 顶层走自管 SHM 导入，Smithay 的默认 renderer hook 不会替它重置握手。
                managed.toplevel.reset_initial_configure_sent();
                managed.last_configured_size = None;
                managed.last_configured_activated = None;
                // 空挂载终止当前映射周期。Smithay 按字段去重，若只清 Core，
                // 新周期相同的标题不会再通知，单改 app_id 还会带回旧标题。
                with_states(surface, |states| {
                    if let Some(data) = states.data_map.get::<XdgToplevelSurfaceData>()
                        && let Ok(mut role) = data.lock()
                    {
                        role.title = None;
                        role.app_id = None;
                    }
                });
                let event = BackendEvent::ApplicationLabelsChanged {
                    window: win_id,
                    labels: ApplicationLabels::new(None, None),
                };
                self.core
                    .handle_command(BackendEventTranslator::translate(event));
            } else if !managed.mapped {
                if managed.toplevel.is_initial_configure_sent() {
                    return;
                }
                // 全屏客户区不依赖槽号。先给出可用大小以避免客户端按默认尺寸绘制后立即改尺寸。
                // 这只是建议，不能占槽或激活。真正导入首图时仍按当时的布局重新配置。
                let toplevel = managed.toplevel.clone();
                let size = self
                    .core
                    .compositor
                    .current_workspace()
                    .filter(|ws| ws.layout == LayoutMode::Fullscreen)
                    .map(|_| self.content_bounds().into());
                toplevel.with_pending_state(|state| {
                    state.size = size;
                    state.states.unset(xdg_toplevel::State::Activated);
                });
                toplevel.send_configure();
                // 主循环在判断重绘前 flush。空提交不能清掉其它来源已经请求的帧。
                return;
            }
            // 只有同一幅已接受的图像和几何可以合并。导入失败冻结旧图、重复挂载
            // 同一缓冲、单独的损伤或帧回调都必须沿用原绘制路径。
            let unchanged = self
                .first_refresh
                .as_ref()
                .is_some_and(|first| first.surface == sid)
                && !pixels_changed
                && managed.mapped
                && previous.is_some()
                && previous == managed.views.current
                && managed.views.accepted_size.is_some()
                && managed.pending_buffer.is_none()
                && managed.pending_callbacks.is_empty();
            self.sync_window_view(win_id, previous);
            if unchanged {
                self.request_unchanged_frame();
            } else {
                self.needs_redraw = true;
            }
        }
    }

    impl BufferHandler for NestedCompositor {
        fn buffer_destroyed(&mut self, buffer: &WlBuffer) {
            self.discard_destroyed_pending_buffer(buffer);
        }
    }

    impl ShmHandler for NestedCompositor {
        fn shm_state(&self) -> &ShmState {
            &self.shm_state
        }
    }

    impl XdgShellHandler for NestedCompositor {
        fn xdg_shell_state(&mut self) -> &mut XdgShellState {
            &mut self.xdg_shell_state
        }

        fn new_toplevel(&mut self, surface: ToplevelSurface) {
            // 受信服务的 UI 只使用 input-popup。即使它误建普通窗口，也不能抢占
            // 编辑器、消耗待启动应用的槽位或得到普通客户端的键盘焦点。
            if surface
                .wl_surface()
                .client()
                .is_some_and(|c| self.ime.trusted(&c))
            {
                surface.send_close();
                return;
            }
            let CommandResult::ApplicationReserved(Some(win_id)) = self.core.handle_command(
                BackendEventTranslator::translate(BackendEvent::ApplicationCreated),
            ) else {
                eprintln!("[Sky Mirror] 窗口 ID 空间已耗尽，拒绝接管新 toplevel");
                return;
            };
            let client_pid = surface
                .wl_surface()
                .client()
                .and_then(|client| client.get_credentials(&self.display_handle).ok())
                .and_then(|creds| u32::try_from(creds.pid).ok());
            let target_slot =
                resolve_pending_spawn_slot(&mut self.pending_spawn, client_pid, Instant::now());
            #[cfg(feature = "smithay-session")]
            let target_slot = match &mut self.desktop {
                Some(desktop) => desktop.clients.take_slot(client_pid),
                None => target_slot,
            };
            let surface_id = surface.wl_surface().id();
            let toplevel_id = surface.xdg_toplevel().id();
            let client_id = surface.wl_surface().client().map(|c| c.id());

            self.surface_to_window.insert(surface_id.clone(), win_id);
            self.toplevel_to_window.insert(toplevel_id, win_id);
            self.windows.insert(
                win_id,
                ManagedWindow {
                    window_id: win_id,
                    toplevel: surface,
                    surface_id,
                    mapped: false,
                    launch_slot: target_slot,
                    pending_buffer: None,
                    texture: None,
                    views: view::Views::default(),
                    last_buffer_error: None,
                    pending_callbacks: Vec::new(),
                    last_configured_size: None,
                    last_configured_activated: None,
                    _client_id: client_id,
                },
            );

            if smoke_evidence_enabled() {
                println!("SKY_MIRROR_SMOKE_TOPLEVEL_ADMITTED window={win_id}");
            }
        }

        fn title_changed(&mut self, surface: ToplevelSurface) {
            self.update_application_labels(&surface);
        }

        fn app_id_changed(&mut self, surface: ToplevelSurface) {
            self.update_application_labels(&surface);
        }

        fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
            self.track_popup(surface, positioner);
        }

        fn grab(&mut self, surface: PopupSurface, seat: WlSeat, serial: Serial) {
            self.grab_popup(surface, seat, serial);
        }

        fn popup_destroyed(&mut self, _surface: PopupSurface) {
            self.popup_changed();
        }

        fn reposition_request(
            &mut self,
            surface: PopupSurface,
            positioner: PositionerState,
            token: u32,
        ) {
            self.position_popup(&surface, positioner);
            // Smithay 将原 token 和新几何放进同一轮 xdg_surface.configure。
            surface.send_repositioned(token);
        }

        fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
            let tid = surface.xdg_toplevel().id();
            if let Some(win_id) = self.toplevel_to_window.get(&tid).copied() {
                self.remove_managed_window(win_id);
                self.sync_layout_and_configure();
            }
        }
    }

    fn configure_server_decoration(toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|pending| {
            pending.decoration_mode = Some(DecorationMode::ServerSide)
        });
        // 初始空提交前只积累装饰状态。完成握手后即使有效模式不变也要答复每次请求。
        if toplevel.is_initial_configure_sent() {
            toplevel.send_configure();
        }
    }

    impl XdgDecorationHandler for NestedCompositor {
        fn new_decoration(&mut self, toplevel: ToplevelSurface) {
            configure_server_decoration(toplevel);
        }

        fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: DecorationMode) {
            configure_server_decoration(toplevel);
        }

        fn unset_mode(&mut self, toplevel: ToplevelSurface) {
            configure_server_decoration(toplevel);
        }
    }

    impl SeatHandler for NestedCompositor {
        type KeyboardFocus = WlSurface;
        type PointerFocus = WlSurface;
        type TouchFocus = WlSurface;

        fn seat_state(&mut self) -> &mut SeatState<Self> {
            &mut self.seat_state
        }

        fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
            // 回调已持有键盘锁。只撤销旧目标未获交付的前缀，不能回查 Seat。
            self.alt.revoke();
            self.sync_text_focus(focused);
            // 跟随实际键盘焦点，把 selection offer 交给该 surface 所属客户端。
            set_data_device_focus(
                &self.display_handle,
                seat,
                focused.and_then(Resource::client),
            );
        }
        fn cursor_image(
            &mut self,
            _seat: &Seat<Self>,
            image: smithay::input::pointer::CursorImageStatus,
        ) {
            #[cfg(not(feature = "smithay-session"))]
            let _ = image;
            // Smithay 在指针离开时可能仍持有内部锁。这里只更新绘制状态，不回查 seat。
            #[cfg(feature = "smithay-session")]
            if let Some(desktop) = &mut self.desktop
                && desktop.set_cursor(image)
            {
                self.needs_redraw = true;
            }
        }
    }

    impl SelectionHandler for NestedCompositor {
        type SelectionUserData = ();
    }

    impl ClientDndGrabHandler for NestedCompositor {}
    impl ServerDndGrabHandler for NestedCompositor {}

    impl DataDeviceHandler for NestedCompositor {
        fn data_device_state(&self) -> &DataDeviceState {
            &self.data_device_state
        }
    }

    impl OutputHandler for NestedCompositor {}

    smithay::delegate_compositor!(NestedCompositor);
    smithay::delegate_shm!(NestedCompositor);
    smithay::delegate_xdg_shell!(NestedCompositor);
    smithay::delegate_xdg_decoration!(NestedCompositor);
    #[cfg(not(feature = "smithay-session"))]
    smithay::delegate_seat!(NestedCompositor);
    smithay::delegate_data_device!(NestedCompositor);
    smithay::delegate_output!(NestedCompositor);

    /// 监听器独占 socket 和锁文件，释放时由 wayland-server 注销，不能再次按名字删除。
    fn bind_wayland_socket() -> Result<(ListeningSocket, String), Box<dyn std::error::Error>> {
        if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
            let fallback = PathBuf::from("/tmp/sky-mirror-runtime");
            std::fs::create_dir_all(&fallback)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o700));
            }
            // SAFETY: 单线程启动初始化阶段，尚无其他线程读取环境变量。
            unsafe {
                std::env::set_var("XDG_RUNTIME_DIR", &fallback);
            }
        }
        let socket = ListeningSocket::bind_auto("sky-mirror", 1..64)?;
        let socket_name = socket
            .socket_name()
            .and_then(|s| s.to_str())
            .ok_or("无法获取 Wayland socket 名称")?
            .to_owned();
        Ok((socket, socket_name))
    }

    /// 直接使用非阻塞监听器接入客户端。单个客户端注册失败只拒绝该连接；
    /// 监听器本身失效时返回错误，防止循环空转却不再接受客户端。
    fn accept_clients(
        listener: &ListeningSocket,
        mut display: DisplayHandle,
    ) -> std::io::Result<()> {
        loop {
            let stream = match listener.accept() {
                Ok(Some(stream)) => stream,
                Ok(None) => return Ok(()),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            match display.insert_client(stream, Arc::new(NestedClientData::default())) {
                Ok(_) if smoke_evidence_enabled() => println!("SKY_MIRROR_SMOKE_CLIENT_ACCEPTED"),
                Ok(_) => {}
                Err(error) => eprintln!("[Sky Mirror] 接入新客户端失败: {error}"),
            }
        }
    }

    /// 仅在受控 smoke harness 中输出可机器匹配的运行时证据标记。
    fn smoke_evidence_enabled() -> bool {
        std::env::var_os("SKY_MIRROR_SMOKE_EVIDENCE").is_some()
    }

    /// 按 HOME/XDG 规范解析会话文件路径（默认 `~/.config/sky-mirror/session.json`）。
    fn default_session_path_from_env(
        xdg_config_home: Option<&OsStr>,
        home: Option<&OsStr>,
        userprofile: Option<&OsStr>,
    ) -> PathBuf {
        if let Some(config_home) = xdg_config_home.filter(|v| !v.is_empty()) {
            return PathBuf::from(config_home).join("sky-mirror/session.json");
        }
        if let Some(home) = home.filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join(".config/sky-mirror/session.json");
        }
        if let Some(home) = userprofile.filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join(".config/sky-mirror/session.json");
        }
        PathBuf::from(".config/sky-mirror/session.json")
    }

    fn default_session_path() -> PathBuf {
        default_session_path_from_env(
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
            std::env::var_os("USERPROFILE").as_deref(),
        )
    }

    struct SanitizedSession {
        current_workspace: u32,
        focus: FocusState,
        workspaces: Vec<Workspace>,
        next_window_id: WindowId,
        kept_windows: usize,
        dropped_windows: usize,
    }

    /// 过滤历史会话中的 WindowId，仅保留当前真实存在的窗口引用，避免伪造客户端或幽灵槽位。
    fn sanitize_session_for_live_windows(
        session: &SessionState,
        is_live: impl Fn(WindowId) -> bool,
    ) -> Option<SanitizedSession> {
        if session.workspaces.is_empty() {
            return None;
        }

        let mut seen_workspace_ids = HashSet::new();
        let mut seen_window_ids = HashSet::new();
        let mut workspaces = Vec::with_capacity(session.workspaces.len());
        let mut kept_windows = 0usize;
        let mut dropped_windows = 0usize;

        for session_ws in &session.workspaces {
            if !seen_workspace_ids.insert(session_ws.id) {
                continue;
            }
            let mut ws = workspace_from_session(session_ws);
            for slot in &mut ws.slots {
                match &slot.content {
                    SlotContent::Empty => {}
                    SlotContent::Single(id) => {
                        if is_live(*id) && seen_window_ids.insert(*id) {
                            kept_windows += 1;
                        } else {
                            dropped_windows += 1;
                            slot.content = SlotContent::Empty;
                        }
                    }
                    SlotContent::Stack(stack) => {
                        let old_active = stack.active_window();
                        let mut kept = Vec::with_capacity(stack.windows.len());
                        for &id in &stack.windows {
                            if is_live(id) && seen_window_ids.insert(id) {
                                kept.push(id);
                                kept_windows += 1;
                            } else {
                                dropped_windows += 1;
                            }
                        }
                        slot.content = match kept.len() {
                            0 => SlotContent::Empty,
                            1 => SlotContent::Single(kept[0]),
                            _ => {
                                let active = old_active
                                    .and_then(|win| kept.iter().position(|&id| id == win))
                                    .unwrap_or(0);
                                SlotContent::Stack(Stack {
                                    windows: kept,
                                    active,
                                })
                            }
                        };
                    }
                }
            }
            workspaces.push(ws);
        }

        if workspaces.is_empty() {
            return None;
        }

        let current_workspace = if workspaces.iter().any(|w| w.id == session.current_workspace) {
            session.current_workspace
        } else {
            workspaces[0].id
        };

        let mut focus: FocusState = session.focus.into();
        focus.workspace = current_workspace;
        focus.slot = focus.slot.min(3);
        if let Some(current_ws) = workspaces.iter().find(|w| w.id == current_workspace) {
            if let Some(win) = current_ws.slot_window(focus.slot) {
                focus.window = Some(win);
            } else if let Some(next_slot) = current_ws.next_occupied_slot(focus.slot) {
                focus.slot = next_slot;
                focus.window = current_ws.slot_window(next_slot);
            } else {
                focus.slot = 0;
                focus.window = None;
            }
        } else {
            focus.slot = 0;
            focus.window = None;
        }

        Some(SanitizedSession {
            current_workspace,
            focus,
            workspaces,
            next_window_id: session.next_window_id.min(MAX_RESTORED_NEXT_WINDOW_ID),
            kept_windows,
            dropped_windows,
        })
    }

    /// 仅在配置文件状态发生变化时打印诊断并决定是否应应用新配置。
    fn process_config_poll(
        config_path: &Path,
        watcher: &mut ConfigFileWatcher,
        last_state: &mut Option<ConfigFileState>,
    ) -> Option<SkyMirrorConfig> {
        let reload = watcher.poll();
        match &reload.state {
            ConfigFileState::Reloaded => {
                println!("[Config] 已热重载配置: {}", config_path.display());
                *last_state = Some(ConfigFileState::Reloaded);
                Some(reload.config)
            }
            ConfigFileState::Unchanged => {
                if matches!(
                    last_state,
                    Some(
                        ConfigFileState::Invalid { .. }
                            | ConfigFileState::Missing
                            | ConfigFileState::ReadError { .. }
                    )
                ) {
                    println!("[Config] 配置文件已恢复有效内容: {}", config_path.display());
                }
                *last_state = Some(ConfigFileState::Unchanged);
                None
            }
            ConfigFileState::Invalid { error } => {
                if last_state.as_ref() != Some(&reload.state) {
                    eprintln!(
                        "[Config] 配置文件无效 ({}): {error}；保留旧配置",
                        config_path.display()
                    );
                    *last_state = Some(reload.state);
                }
                None
            }
            ConfigFileState::Missing => {
                if last_state.as_ref() != Some(&reload.state) {
                    eprintln!(
                        "[Config] 配置文件不存在 ({})；保留当前配置",
                        config_path.display()
                    );
                    *last_state = Some(reload.state);
                }
                None
            }
            ConfigFileState::ReadError { error } => {
                if last_state.as_ref() != Some(&reload.state) {
                    eprintln!(
                        "[Config] 读取配置文件失败 ({}): {error}；保留旧配置",
                        config_path.display()
                    );
                    *last_state = Some(reload.state);
                }
                None
            }
        }
    }

    /// 两个显示后端共用配置热重载、客户端清理和动画时钟。设备等待由后端负责。
    struct SceneClock {
        config_path: PathBuf,
        watcher: ConfigFileWatcher,
        last_config_state: Option<ConfigFileState>,
        last_config_poll: Instant,
        last_frame: Option<Instant>,
        frame_interval: Duration,
    }

    impl SceneClock {
        const FRAME_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 60);

        fn new() -> Self {
            let config_path = SkyMirrorConfig::default_config_path();
            Self {
                watcher: ConfigFileWatcher::load(&config_path),
                config_path,
                last_config_state: None,
                last_config_poll: Instant::now(),
                last_frame: None,
                frame_interval: Self::FRAME_INTERVAL,
            }
        }

        /// 没有可写扫描缓冲或设备暂停时，待绘制标记不能把 poll 逼成忙等。
        fn timeout(&self, state: &NestedCompositor, can_render: bool) -> Duration {
            let mut timeout = CONFIG_POLL_INTERVAL.saturating_sub(self.last_config_poll.elapsed());
            if let Some(spawn) = &state.pending_spawn {
                timeout = timeout.min(PENDING_SPAWN_TTL.saturating_sub(spawn.created_at.elapsed()));
            }
            if can_render {
                if let Some(frame) = self.last_frame {
                    timeout = timeout.min(self.frame_interval.saturating_sub(frame.elapsed()));
                } else if state.needs_redraw {
                    return Duration::ZERO;
                }
            }
            state.ime.limit_activation_wait(timeout)
        }

        /// 只有显示后端接受帧后才清除重绘请求。导入新图可能在 prepare 之后开始动画，
        /// 此时补记首帧时钟，已有动画继续沿用本轮采样时刻。
        fn submitted(&mut self, state: &mut NestedCompositor) {
            state.needs_redraw = false;
            if self.last_frame.is_none() && state.anim.is_animating() {
                self.last_frame = Some(Instant::now());
            }
        }

        /// 先发送输入与 configure。即使此时不能绘制，也不能延迟客户端的协议往返。
        fn prepare(
            &mut self,
            state: &mut NestedCompositor,
            can_render: bool,
        ) -> Result<bool, Box<dyn std::error::Error>> {
            state.check_input_method();
            state.needs_redraw |= state.subsurfaces.detached();
            state.prune_disconnected_windows();
            let now = Instant::now();
            if now.saturating_duration_since(self.last_config_poll) >= CONFIG_POLL_INTERVAL {
                self.last_config_poll = now;
                if let Some(config) = process_config_poll(
                    &self.config_path,
                    &mut self.watcher,
                    &mut self.last_config_state,
                ) {
                    state.apply_config(config);
                }
            }
            state.flush_client_events()?;
            if !can_render {
                return Ok(false);
            }
            if state.anim.is_animating() {
                if let Some(previous) = self.last_frame {
                    let elapsed = now.saturating_duration_since(previous);
                    if elapsed < self.frame_interval {
                        return Ok(false);
                    }
                    state.anim.tick(elapsed.as_secs_f32());
                }
                // 首帧不计入之前的空闲时间，结束时仍绘制收敛后的末帧。
                state.needs_redraw = true;
            }
            self.last_frame = state.anim.is_animating().then_some(now);
            Ok(state.needs_redraw)
        }
    }

    /// 无参数仍运行 Nested。只有显式 --session 才允许尝试获取本地 seat。
    pub fn run() -> Result<(), Box<dyn std::error::Error>> {
        const USAGE: &str = "用法: sky-mirror [--session | --help]\n无参数使用 Nested 宿主窗口。--session 需要 smithay-session 和本地登录会话。";
        let mut args = std::env::args_os().skip(1);
        let flag = args.next();
        if args.next().is_some() {
            return Err(USAGE.into());
        }
        match flag.as_deref() {
            None => run_nested(),
            Some(arg) if arg == "--help" || arg == "-h" => {
                println!("{USAGE}");
                Ok(())
            }
            Some(arg) if arg == "--session" => {
                #[cfg(feature = "smithay-session")]
                {
                    session::run()
                }
                #[cfg(not(feature = "smithay-session"))]
                {
                    Err("当前程序未启用 smithay-session，无法启动独立会话".into())
                }
            }
            _ => Err(USAGE.into()),
        }
    }

    /// 在 Nested 里，事件分发失败或收到关闭请求都必须先于绘制进入原有的清理路径。
    fn prepare_nested_frame(
        events: &mut EventLoop<'_, NestedCompositor>,
        clock: &mut SceneClock,
        state: &mut NestedCompositor,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let mut dispatch = |timeout, state: &mut NestedCompositor| {
            events
                .dispatch(timeout, state)
                .map_err(|error| format!("分发宿主或 Wayland 事件失败: {error}"))
        };
        let mut timeout = clock.timeout(state, true);
        if let Some(first) = &state.first_refresh {
            timeout = first.limit_wait(timeout, Instant::now());
        }
        dispatch(timeout, state)?;
        // 宿主可能将快捷键和紧随的普通键分批送达。先发出首批已有事件，避免
        // 下一批关闭或出错时丢失它们，再给所有已就绪事件源一次首帧前的机会。
        // 零超时只限制等待。不能循环排空，否则持续输入会推迟绘制。
        if !state.should_quit && clock.last_frame.is_none() && state.anim.is_animating() {
            state.flush_client_events()?;
            dispatch(Duration::ZERO, state)?;
        }
        if state.should_quit {
            // 宿主先交付同批输入，再通知关闭。退出会跳过常规帧准备，
            // 两批都要在这里刷出最后排队的事件，不等待客户端处理。
            state.flush_client_events()?;
            return Ok(false);
        }
        // 没有替换图也不能丢掉宿主的重绘请求。无人请求时到期不产生额外帧。
        if let Some(first) = &state.first_refresh
            && Instant::now() >= first.deadline
        {
            state.needs_redraw |= first.requested;
            state.first_refresh = None;
        }
        clock.prepare(state, true)
    }

    fn run_nested() -> Result<(), Box<dyn std::error::Error>> {
        let mut clock = SceneClock::new();
        let config = clock.watcher.config().clone();
        let session_path = default_session_path();

        let (mut backend, winit_loop) = winit::init::<GlesRenderer>()?;
        backend.window().set_title("Sky Mirror — X/Y/Z Card Stack");

        let phys = backend.window_size();
        let initial_size = OutputSize {
            width: phys.w.max(1) as u32,
            height: phys.h.max(1) as u32,
        };

        let display: Display<NestedCompositor> = Display::new()?;
        let display_handle = display.handle();

        let (listening_socket, socket_name) = bind_wayland_socket()?;
        let mut state =
            NestedCompositor::new(display_handle, config, socket_name.clone(), initial_size)?;
        // Nested 不继承独立登录的预设，避免在同一用户下启动第二个输入法。
        state.start_input_method(None);
        let restored = state.load_session_from_path(&session_path);

        // 把 Winit 和客户端的可读事件交给同一个 poll，不再让新输入等下一次固定休眠。
        let mut events = EventLoop::<NestedCompositor>::try_new()?;
        let handle = events.handle();
        handle
            .insert_source(
                crate::host::HostEvents::new(winit_loop),
                |event, _, state| state.handle_host_event(event),
            )
            .map_err(|error| error.error)?;
        handle
            .insert_source(
                Generic::new(listening_socket, Interest::READ, PollMode::Level),
                |_, socket, state| {
                    accept_clients(socket, state.display_handle.clone())?;
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|error| error.error)?;
        handle
            .insert_source(
                Generic::new(display, Interest::READ, PollMode::Level),
                |_, display, state| {
                    // SAFETY: 仅分发协议请求，不移动、替换或释放已向 calloop 注册的 Display。
                    state.dispatch_clients(unsafe { display.get_mut() })?;
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|error| error.error)?;

        println!("============================================================");
        println!("  Sky Mirror (Nested) 已启动！");
        println!("  SKY_MIRROR_WAYLAND_DISPLAY={socket_name}");
        println!("  当前翻页特效: {}", state.flip_style.display_name());
        println!("  快捷键：Alt+Enter 开终端 | Alt+Shift+Enter 在当前槽位新叠一张卡片");
        println!("          Alt+J/K 或 Alt+滚轮 循环翻页 | Alt+V 实时切换 6 种翻页特效");
        println!("          Alt+L 切布局 (Alt+F/S/G 直达) | Alt+[ / ] 或 Alt+- / = 调分屏比例");
        println!("          Alt+1..4 切槽位 (加 Shift 移窗) | Alt+Q 关窗");
        println!("============================================================");

        let outcome: Result<(), Box<dyn std::error::Error>> = loop {
            let render = match prepare_nested_frame(&mut events, &mut clock, &mut state) {
                Ok(_) if state.should_quit => break Ok(()),
                Ok(render) => render,
                Err(error) => break Err(error),
            };
            if render {
                if let Err(error) = state.render_frame(&mut backend, &mut events, &mut clock) {
                    break Err(format!("帧渲染失败: {error}").into());
                }
                if state.should_quit {
                    break Ok(());
                }
                if let Err(error) = state.display_handle.flush_clients() {
                    break Err(format!("发送帧回调失败: {error}").into());
                }
            }
        };

        // 先解除 poll 注册并停止接受连接，再落盘和回收启动中的子进程。
        state.stop_input_method();
        let flush = state.flush_client_events();
        drop(handle);
        drop(events);
        state.finish_session(&session_path, outcome.and(flush).and(restored))?;
        println!("[Sky Mirror] 已优雅退出。");
        Ok(())
    }

    #[cfg(test)]
    mod protocol_tests {
        use super::*;
        use std::io::{Read, Write};
        use std::os::{fd::AsFd, unix::net::UnixStream};
        use wayland_client::{
            Connection, Dispatch, EventQueue, QueueHandle,
            backend::WaylandError,
            protocol::{
                wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager,
                wl_data_offer, wl_data_source, wl_keyboard, wl_pointer, wl_registry, wl_seat,
                wl_shm, wl_shm_pool, wl_surface,
            },
        };
        #[cfg(feature = "smithay-session")]
        use wayland_protocols::wp::cursor_shape::v1::client::{
            wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1,
        };
        use wayland_protocols::xdg::{
            decoration::zv1::client::{zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1},
            shell::client::{xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base},
        };

        const MIME: &str = "text/plain;charset=utf-8";
        const TEXT: &[u8] = "Sky Mirror 剪贴板".as_bytes();

        #[derive(Default)]
        struct ClientEvents {
            compositor: Option<wl_compositor::WlCompositor>,
            shm: Option<wl_shm::WlShm>,
            shell: Option<xdg_wm_base::XdgWmBase>,
            seat: Option<wl_seat::WlSeat>,
            manager: Option<wl_data_device_manager::WlDataDeviceManager>,
            selection: Option<wl_data_offer::WlDataOffer>,
            enter_serial: Option<u32>,
            #[cfg(feature = "smithay-session")]
            shape_manager: Option<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1>,
            #[cfg(feature = "smithay-session")]
            shape_registry: Option<(wl_registry::WlRegistry, u32)>,
            ime_registry: ime::Registry,
            ime_events: ime::Events,
            pressed: Vec<u32>,
            // 记录客户端实收顺序，不能由一次按下推断释放也已到达。
            key_edges: Vec<(u32, wl_keyboard::KeyState)>,
            last_press_serial: Option<u32>,
            keyboard_mods: Vec<(u32, u32, u32, u32)>,
            // 合并序号可还原原始顺序，不能从两张独立列表推断按键与修饰键的先后。
            keyboard_timeline: Vec<(usize, usize)>,
            pointer_enter: Option<u32>,
            pointer_enters: usize,
            pointer_leaves: usize,
            pointer_releases: usize,
            pointer_presses: usize,
            pointer_motions: usize,
            pointer_position: Option<(f64, f64)>,
            activated: bool,
            sizes: Vec<(i32, i32)>,
            closes: usize,
            decorations: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,
            decoration_modes: Vec<wayland_client::WEnum<zxdg_toplevel_decoration_v1::Mode>>,
            popup_geometry: Vec<(i32, i32, i32, i32)>,
            popup_done: usize,
            repositioned: Vec<u32>,
            configures: usize,
            frames: Vec<u32>,
            released: Vec<wl_buffer::WlBuffer>,
        }

        impl Dispatch<wl_callback::WlCallback, u32> for ClientEvents {
            fn event(
                state: &mut Self,
                _: &wl_callback::WlCallback,
                _: wl_callback::Event,
                tag: &u32,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                state.frames.push(*tag);
            }
        }

        impl Dispatch<wl_pointer::WlPointer, ()> for ClientEvents {
            fn event(
                state: &mut Self,
                _: &wl_pointer::WlPointer,
                event: wl_pointer::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    wl_pointer::Event::Enter {
                        serial,
                        surface_x,
                        surface_y,
                        ..
                    } => {
                        state.pointer_enter = Some(serial);
                        state.pointer_enters += 1;
                        state.pointer_position = Some((surface_x, surface_y));
                    }
                    wl_pointer::Event::Motion {
                        surface_x,
                        surface_y,
                        ..
                    } => {
                        state.pointer_motions += 1;
                        state.pointer_position = Some((surface_x, surface_y));
                    }
                    wl_pointer::Event::Leave { .. } => {
                        state.pointer_leaves += 1;
                        state.pointer_enter = None;
                        state.pointer_position = None;
                    }
                    wl_pointer::Event::Button {
                        state: wayland_client::WEnum::Value(wl_pointer::ButtonState::Pressed),
                        ..
                    } => state.pointer_presses += 1,
                    wl_pointer::Event::Button {
                        state: wayland_client::WEnum::Value(wl_pointer::ButtonState::Released),
                        ..
                    } => state.pointer_releases += 1,
                    _ => {}
                }
            }
        }

        impl Dispatch<wl_registry::WlRegistry, ()> for ClientEvents {
            fn event(
                state: &mut Self,
                registry: &wl_registry::WlRegistry,
                event: wl_registry::Event,
                _: &(),
                _: &Connection,
                qh: &QueueHandle<Self>,
            ) {
                if let wl_registry::Event::Global {
                    name,
                    interface,
                    version,
                } = event
                {
                    state.ime_registry.observe(registry, name, &interface);
                    match interface.as_str() {
                        // wl_surface 的 transform、scale、damage_buffer 分别从 v2、v3、v4 起可用。
                        "wl_compositor" => {
                            state.compositor = Some(registry.bind(name, version.min(4), qh, ()))
                        }
                        "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
                        "xdg_wm_base" => {
                            state.shell = Some(registry.bind(name, version.min(3), qh, ()))
                        }
                        "zxdg_decoration_manager_v1" => {
                            state.decorations = Some(registry.bind(name, 1, qh, ()))
                        }
                        "wl_seat" => state.seat = Some(registry.bind(name, 1, qh, ())),
                        #[cfg(feature = "smithay-session")]
                        "wp_cursor_shape_manager_v1" => {
                            state.shape_registry = Some((registry.clone(), name));
                            state.shape_manager = Some(registry.bind(name, version.min(2), qh, ()))
                        }
                        "wl_data_device_manager" => {
                            state.manager = Some(registry.bind(name, 1, qh, ()))
                        }
                        _ => {}
                    }
                }
            }
        }

        wayland_client::delegate_noop!(ClientEvents: ignore wl_compositor::WlCompositor);
        wayland_client::delegate_noop!(ClientEvents: ignore wl_shm::WlShm);
        wayland_client::delegate_noop!(ClientEvents: ignore wl_shm_pool::WlShmPool);
        impl Dispatch<wl_buffer::WlBuffer, ()> for ClientEvents {
            fn event(
                state: &mut Self,
                buffer: &wl_buffer::WlBuffer,
                event: wl_buffer::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let wl_buffer::Event::Release = event {
                    state.released.push(buffer.clone());
                }
            }
        }
        wayland_client::delegate_noop!(ClientEvents: ignore wl_surface::WlSurface);
        wayland_client::delegate_noop!(ClientEvents: ignore xdg_wm_base::XdgWmBase);
        wayland_client::delegate_noop!(ClientEvents: ignore wl_seat::WlSeat);
        #[cfg(feature = "smithay-session")]
        wayland_client::delegate_noop!(ClientEvents: ignore wp_cursor_shape_manager_v1::WpCursorShapeManagerV1);
        #[cfg(feature = "smithay-session")]
        wayland_client::delegate_noop!(ClientEvents: ignore wp_cursor_shape_device_v1::WpCursorShapeDeviceV1);
        wayland_client::delegate_noop!(ClientEvents: ignore wl_data_device_manager::WlDataDeviceManager);
        wayland_client::delegate_noop!(ClientEvents: ignore wl_data_offer::WlDataOffer);

        wayland_client::delegate_noop!(ClientEvents: ignore zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
        wayland_client::delegate_noop!(ClientEvents: ignore xdg_positioner::XdgPositioner);

        impl Dispatch<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1, ()> for ClientEvents {
            fn event(
                state: &mut Self,
                _: &zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
                event: zxdg_toplevel_decoration_v1::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let zxdg_toplevel_decoration_v1::Event::Configure { mode } = event {
                    state.decoration_modes.push(mode);
                }
            }
        }

        impl Dispatch<xdg_popup::XdgPopup, ()> for ClientEvents {
            fn event(
                state: &mut Self,
                _: &xdg_popup::XdgPopup,
                event: xdg_popup::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    xdg_popup::Event::Configure {
                        x,
                        y,
                        width,
                        height,
                    } => state.popup_geometry.push((x, y, width, height)),
                    xdg_popup::Event::Repositioned { token } => state.repositioned.push(token),
                    xdg_popup::Event::PopupDone => state.popup_done += 1,
                    _ => {}
                }
            }
        }

        impl Dispatch<xdg_surface::XdgSurface, ()> for ClientEvents {
            fn event(
                state: &mut Self,
                surface: &xdg_surface::XdgSurface,
                event: xdg_surface::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let xdg_surface::Event::Configure { serial } = event {
                    state.configures += 1;
                    surface.ack_configure(serial);
                }
            }
        }

        impl Dispatch<xdg_toplevel::XdgToplevel, ()> for ClientEvents {
            fn event(
                state: &mut Self,
                _: &xdg_toplevel::XdgToplevel,
                event: xdg_toplevel::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    xdg_toplevel::Event::Close => state.closes += 1,
                    xdg_toplevel::Event::Configure {
                        width,
                        height,
                        states,
                    } => {
                        state.sizes.push((width, height));
                        state.activated = states.chunks_exact(4).any(|bytes| {
                            bytes == (xdg_toplevel::State::Activated as u32).to_ne_bytes()
                        });
                    }
                    _ => {}
                }
            }
        }

        impl Dispatch<wl_keyboard::WlKeyboard, ()> for ClientEvents {
            fn event(
                state: &mut Self,
                _: &wl_keyboard::WlKeyboard,
                event: wl_keyboard::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    wl_keyboard::Event::Enter { serial, .. } => state.enter_serial = Some(serial),
                    wl_keyboard::Event::Leave { .. } => state.enter_serial = None,
                    wl_keyboard::Event::Modifiers {
                        mods_depressed,
                        mods_latched,
                        mods_locked,
                        group,
                        ..
                    } => {
                        state.keyboard_mods.push((
                            mods_depressed,
                            mods_latched,
                            mods_locked,
                            group,
                        ));
                        state
                            .keyboard_timeline
                            .push((state.key_edges.len(), state.keyboard_mods.len()));
                    }
                    wl_keyboard::Event::Key {
                        serial,
                        key,
                        state: wayland_client::WEnum::Value(edge),
                        ..
                    } => {
                        state.key_edges.push((key, edge));
                        state
                            .keyboard_timeline
                            .push((state.key_edges.len(), state.keyboard_mods.len()));
                        if edge == wl_keyboard::KeyState::Pressed {
                            state.last_press_serial = Some(serial);
                            state.pressed.push(key);
                        }
                    }
                    _ => {}
                }
            }
        }

        impl Dispatch<wl_data_device::WlDataDevice, ()> for ClientEvents {
            wayland_client::event_created_child!(ClientEvents, wl_data_device::WlDataDevice, [
                wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ())
            ]);
            fn event(
                state: &mut Self,
                _: &wl_data_device::WlDataDevice,
                event: wl_data_device::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let wl_data_device::Event::Selection { id } = event {
                    state.selection = id;
                }
            }
        }

        impl Dispatch<wl_data_source::WlDataSource, ()> for ClientEvents {
            fn event(
                _: &mut Self,
                _: &wl_data_source::WlDataSource,
                event: wl_data_source::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let wl_data_source::Event::Send { mime_type, fd } = event {
                    assert_eq!(mime_type, MIME);
                    std::fs::File::from(fd).write_all(TEXT).unwrap();
                }
            }
        }

        struct TestClient {
            conn: Connection,
            server_id: WlClientId,
            queue: EventQueue<ClientEvents>,
            events: ClientEvents,
        }

        impl TestClient {
            /// 每个客户端独占一个 socketpair，作用域结束时关闭；测试无需 Winit 或外部 socket。
            fn connect(
                display: &mut Display<NestedCompositor>,
                state: &mut NestedCompositor,
            ) -> Self {
                let (server, client) = UnixStream::pair().unwrap();
                let server_id = display
                    .handle()
                    .insert_client(server, Arc::new(NestedClientData::default()))
                    .unwrap()
                    .id();
                let conn = Connection::from_socket(client).unwrap();
                let queue = conn.new_event_queue();
                conn.display().get_registry(&queue.handle(), ());
                let mut client = Self {
                    conn,
                    server_id,
                    queue,
                    events: ClientEvents::default(),
                };
                client.pump(display, state);
                client
            }

            /// 同一线程交替驱动两端；无事件时立即返回，使漏发协议事件表现为断言失败。
            fn pump(
                &mut self,
                display: &mut Display<NestedCompositor>,
                state: &mut NestedCompositor,
            ) {
                self.conn.flush().unwrap();
                state.dispatch_clients(display).unwrap();
                // 逐客户端 flush 才能保留底层 socket 的写入错误。
                display
                    .backend()
                    .flush(Some(self.server_id.clone()))
                    .unwrap();
                self.receive_pending();
            }

            /// 只接收服务端已经写出的事件，避免测试额外执行分发或刷出缓冲。
            fn receive_pending(&mut self) {
                if let Some(guard) = self.queue.prepare_read() {
                    match guard.read() {
                        Ok(_) => {}
                        Err(WaylandError::Io(err)) if err.kind() == ErrorKind::WouldBlock => {}
                        Err(err) => panic!("读取 Wayland 事件失败: {err}"),
                    }
                }
                self.queue.dispatch_pending(&mut self.events).unwrap();
            }

            fn xdg_surface(&self) -> (wl_surface::WlSurface, xdg_surface::XdgSurface) {
                let qh = self.queue.handle();
                let surface = self
                    .events
                    .compositor
                    .as_ref()
                    .unwrap()
                    .create_surface(&qh, ());
                let xdg = self
                    .events
                    .shell
                    .as_ref()
                    .unwrap()
                    .get_xdg_surface(&surface, &qh, ());
                (surface, xdg)
            }

            /// 只在收到初始 configure 后提交真实的共享内存 buffer。匿名文件随连接回收。
            fn attach_buffer(&self, surface: &wl_surface::WlSurface) {
                self.attach_shm(surface, 1, 1);
            }

            fn attach_shm(
                &self,
                surface: &wl_surface::WlSurface,
                w: i32,
                h: i32,
            ) -> wl_buffer::WlBuffer {
                use smithay::reexports::rustix::fs::{MemfdFlags, memfd_create};
                let fd = memfd_create(c"sky-mirror-pixel", MemfdFlags::CLOEXEC).unwrap();
                let file = std::fs::File::from(fd);
                let bytes = w * h * 4;
                file.set_len(bytes as u64).unwrap();
                let qh = self.queue.handle();
                let pool =
                    self.events
                        .shm
                        .as_ref()
                        .unwrap()
                        .create_pool(file.as_fd(), bytes, &qh, ());
                let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
                pool.destroy();
                surface.attach(Some(&buffer), 0, 0);
                surface.commit();
                buffer
            }

            /// 不建立 EGL 的协议单测显式模拟一次成功上传，只证明后续焦点和协议契约。
            /// 普通 pump 不导入图片，真实的首帧回归单独使用软件 GLES。
            fn pump_accepted_image(
                &mut self,
                display: &mut Display<NestedCompositor>,
                state: &mut NestedCompositor,
            ) {
                self.pump(display, state);
                let id = state.pending_imports.pop_front().expect("没有待上传图像");
                let window = state.windows.get_mut(&id).unwrap();
                assert_eq!(window._client_id.as_ref(), Some(&self.server_id));
                let buffer = window.pending_buffer.take().unwrap();
                let size = smithay::backend::renderer::buffer_dimensions(&buffer).unwrap();
                release_buffer(id, buffer);
                state.accept_image(id, size);
                self.pump(display, state);
            }

            fn open_window(
                &mut self,
                display: &mut Display<NestedCompositor>,
                state: &mut NestedCompositor,
            ) -> xdg_toplevel::XdgToplevel {
                let (surface, xdg) = self.xdg_surface();
                let window = xdg.get_toplevel(&self.queue.handle(), ());
                surface.commit();
                self.pump(display, state);
                self.attach_buffer(&surface);
                self.pump_accepted_image(display, state);
                window
            }

            fn bind_data_device(&self) -> wl_data_device::WlDataDevice {
                let seat = self.events.seat.as_ref().unwrap();
                seat.get_keyboard(&self.queue.handle(), ());
                self.events.manager.as_ref().unwrap().get_data_device(
                    seat,
                    &self.queue.handle(),
                    (),
                )
            }
        }

        fn server() -> (Display<NestedCompositor>, NestedCompositor) {
            let display = Display::new().unwrap();
            let state = NestedCompositor::new(
                display.handle(),
                SkyMirrorConfig::default(),
                "test".into(),
                OutputSize {
                    width: 800,
                    height: 600,
                },
            )
            .unwrap();
            (display, state)
        }

        #[test]
        fn decoration_requests_keep_server_side_mode_and_receive_configure() {
            use zxdg_toplevel_decoration_v1::Mode;
            let (mut display, mut state) = server();
            let mut client = TestClient::connect(&mut display, &mut state);
            let qh = client.queue.handle();
            let (surface, xdg) = client.xdg_surface();
            let window = xdg.get_toplevel(&qh, ());
            let decoration = client
                .events
                .decorations
                .as_ref()
                .expect("装饰协议 global")
                .get_toplevel_decoration(&window, &qh, ());
            // 新装饰只能更新 pending，初始空 commit 之前不得抢发 configure。
            client.pump(&mut display, &mut state);
            assert_eq!(client.events.configures, 0);
            assert!(client.events.decoration_modes.is_empty());
            surface.commit();
            client.pump(&mut display, &mut state);
            assert_eq!(client.events.configures, 1);
            assert!(!client.events.activated);
            assert_eq!(
                client.events.decoration_modes,
                [wayland_client::WEnum::Value(Mode::ServerSide)]
            );

            // 即使有效模式相同，set_mode 和 unset_mode 也各自需要 xdg_surface.configure。
            for request in [Some(Mode::ClientSide), None] {
                let before = client.events.configures;
                match request {
                    Some(mode) => decoration.set_mode(mode),
                    None => decoration.unset_mode(),
                }
                client.pump(&mut display, &mut state);
                assert_eq!(client.events.configures, before + 1);
                assert!(
                    client
                        .events
                        .decoration_modes
                        .iter()
                        .all(|mode| *mode == wayland_client::WEnum::Value(Mode::ServerSide))
                );
            }
        }

        #[test]
        fn a_popup_cannot_grab_without_an_input_serial_from_its_parent() {
            // 真实协议请求没有对应的按键或按钮。必须拒绝，并保留原窗口的键盘焦点。
            let (mut display, mut state) = server();
            let mut client = TestClient::connect(&mut display, &mut state);
            let qh = client.queue.handle();
            let (root, parent) = client.xdg_surface();
            let _window = parent.get_toplevel(&qh, ());
            root.commit();
            client.pump(&mut display, &mut state);
            client.attach_buffer(&root);
            client.pump_accepted_image(&mut display, &mut state);
            let keyboard = state.seat.get_keyboard().unwrap();
            let previous = keyboard.current_focus().unwrap();
            let (_surface, shell) = client.xdg_surface();
            let pos = client
                .events
                .shell
                .as_ref()
                .unwrap()
                .create_positioner(&qh, ());
            pos.set_size(80, 30);
            pos.set_anchor_rect(3, 4, 20, 10);
            let popup = shell.get_popup(Some(&parent), &pos, &qh, ());
            popup.grab(client.events.seat.as_ref().unwrap(), 0);
            client.pump(&mut display, &mut state);
            assert_eq!(client.events.popup_done, 1);
            assert_eq!(keyboard.current_focus(), Some(previous));
            assert!(!keyboard.is_grabbed());
            assert!(!state.seat.get_pointer().unwrap().is_grabbed());
        }

        #[test]
        fn nested_menus_return_both_grabs_when_the_parent_becomes_hidden() {
            // 两个不同连接。第二个窗口拥有一个菜单和复用同一按下序号的子菜单。
            let (mut display, mut state) = server();
            let mut first = TestClient::connect(&mut display, &mut state);
            first.open_window(&mut display, &mut state);
            first.pump(&mut display, &mut state);
            let mut client = TestClient::connect(&mut display, &mut state);
            let qh = client.queue.handle();
            let (root, parent) = client.xdg_surface();
            let _role = parent.get_toplevel(&qh, ());
            root.commit();
            client.pump(&mut display, &mut state);
            client.attach_buffer(&root);
            client.pump_accepted_image(&mut display, &mut state);
            let keyboard = state.seat.get_keyboard().unwrap();
            let pointer = state.seat.get_pointer().unwrap();
            let root_focus = keyboard.current_focus().unwrap();
            assert_eq!(root_focus.client().unwrap().id(), client.server_id);
            // 先让父窗口满足直连输入条件，再用真实菜单抓取验证提前分发会关闭。
            #[cfg(feature = "smithay-session")]
            let input = {
                for _ in 0..10 {
                    state.anim.tick(0.1);
                }
                let mut input = session::FrameInput::default();
                input.remember_target(&state);
                assert!(input.may_type(&state, [Some(53)]));
                input
            };
            let serial = SERIAL_COUNTER.next_serial();
            state.remember_press(serial, Some(root_focus.clone()));
            let pos = client
                .events
                .shell
                .as_ref()
                .unwrap()
                .create_positioner(&qh, ());
            pos.set_size(64, 24);
            pos.set_anchor_rect(4, 4, 20, 12);
            let mut parent_role = parent;
            let mut stack = Vec::new();
            for _ in 0..2 {
                let (surface, shell) = client.xdg_surface();
                let popup = shell.get_popup(Some(&parent_role), &pos, &qh, ());
                popup.grab(client.events.seat.as_ref().unwrap(), serial.into());
                surface.commit();
                client.pump(&mut display, &mut state);
                assert!(keyboard.has_grab(serial));
                assert!(pointer.has_grab(serial));
                #[cfg(feature = "smithay-session")]
                assert!(!input.may_type(&state, [Some(53)]));
                assert_ne!(keyboard.current_focus().unwrap(), root_focus);
                stack.push((popup, surface, parent_role));
                parent_role = shell;
            }
            // 切至第一个客户端后，旧菜单既不能截获键盘，也不能在将来恢复时重现。
            alt(&mut state, XKB_KEY_1);
            alt(&mut state, XKB_KEY_F);
            client.pump(&mut display, &mut state);
            assert_eq!(client.events.popup_done, 2);
            assert!(!keyboard.is_grabbed());
            assert!(!pointer.is_grabbed());
            assert_eq!(
                keyboard.current_focus().unwrap().client().unwrap().id(),
                first.server_id
            );
            assert!(state.popup_owner().is_none());
            // 客户端按子菜单在前的协议顺序解除角色并结束连接。
            for (popup, _, _) in stack.into_iter().rev() {
                popup.destroy();
            }
            client.pump(&mut display, &mut state);
        }

        #[test]
        fn scaled_parent_moves_the_menu_anchor_but_not_the_submenu_or_menu_size() {
            // 真实 SHM 客户区只有全屏槽的一半。菜单尺寸是自己的逻辑大小，不能一起放大。
            let (mut display, mut state) = server();
            let mut client = TestClient::connect(&mut display, &mut state);
            let qh = client.queue.handle();
            let (root, mut parent) = client.xdg_surface();
            let _top = parent.get_toplevel(&qh, ());
            root.commit();
            client.pump(&mut display, &mut state);
            parent.set_window_geometry(8, 12, 392, 292);
            client.attach_shm(&root, 408, 316);
            client.pump_accepted_image(&mut display, &mut state);
            let rect = state.current_placements()[0].2;
            assert_eq!((rect.width, rect.height), (784, 584));
            let pos = client
                .events
                .shell
                .as_ref()
                .unwrap()
                .create_positioner(&qh, ());
            pos.set_size(90, 60);
            pos.set_anchor_rect(15, 10, 10, 8);
            pos.set_anchor(xdg_positioner::Anchor::BottomRight);
            pos.set_gravity(xdg_positioner::Gravity::BottomRight);
            let mut active = Vec::new();
            for expected in [(50, 36, 90, 60), (25, 18, 90, 60)] {
                let (surface, shell) = client.xdg_surface();
                let popup = shell.get_popup(Some(&parent), &pos, &qh, ());
                surface.commit();
                client.pump(&mut display, &mut state);
                assert_eq!(client.events.popup_geometry.last(), Some(&expected));
                client.attach_shm(&surface, 90, 60);
                client.pump(&mut display, &mut state);
                active.push((popup, parent, surface));
                parent = shell;
            }
            // 两层弹窗的累计位置参与真实 surface-tree 命中，覆盖区最上层是子菜单。
            let (_, origin) = state.popup_under((84., 63.).into()).unwrap();
            assert_eq!(origin, (83., 62.).into());
        }

        #[test]
        fn popup_initial_configure_and_reposition_reach_client() {
            let (mut display, mut state) = server();
            let mut client = TestClient::connect(&mut display, &mut state);
            let qh = client.queue.handle();
            let (parent_surface, parent) = client.xdg_surface();
            let _window = parent.get_toplevel(&qh, ());
            parent_surface.commit();
            client.pump(&mut display, &mut state);
            // 此用例保持 1:1，锚框完全位于父窗口客户区内。
            client.attach_shm(&parent_surface, 784, 584);
            client.pump_accepted_image(&mut display, &mut state);
            let (surface, xdg) = client.xdg_surface();
            let positioner = client
                .events
                .shell
                .as_ref()
                .unwrap()
                .create_positioner(&qh, ());
            positioner.set_size(20, 10);
            positioner.set_anchor_rect(2, 3, 10, 10);
            positioner.set_anchor(xdg_positioner::Anchor::BottomRight);
            positioner.set_gravity(xdg_positioner::Gravity::BottomRight);
            let popup = xdg.get_popup(Some(&parent), &positioner, &qh, ());
            client.pump(&mut display, &mut state);
            assert!(client.events.popup_geometry.is_empty());
            let before = client.events.configures;
            surface.commit();
            client.pump(&mut display, &mut state);
            assert_eq!(client.events.popup_geometry, [(12, 13, 20, 10)]);
            assert_eq!(client.events.configures, before + 1);

            // 复用 positioner 并改变尺寸和偏移，检查回包携带原 token 与新几何。
            positioner.set_offset(-4, 5);
            positioner.set_size(30, 15);
            popup.reposition(&positioner, 42);
            client.pump(&mut display, &mut state);
            assert_eq!(client.events.repositioned, [42]);
            assert_eq!(
                client.events.popup_geometry,
                [(12, 13, 20, 10), (8, 18, 30, 15)]
            );
            assert_eq!(client.events.configures, before + 2);
        }

        #[cfg(feature = "smithay-session")]
        mod first_image;
        mod ime;

        mod alt_shortcuts;
        mod click_grab;

        #[cfg(feature = "smithay-session")]
        mod subsurfaces;

        #[cfg(feature = "smithay-session")]
        mod desktop_bar;

        #[cfg(feature = "smithay-session")]
        mod cursor_shape;

        #[test]
        fn xdg_labels_do_not_survive_unmap_or_revive_on_single_field_updates() {
            let (mut display, mut state) = server();
            let mut client = TestClient::connect(&mut display, &mut state);
            let (surface, shell) = client.xdg_surface();
            let top = shell.get_toplevel(&client.queue.handle(), ());
            top.set_title("OldTitle".into());
            top.set_app_id("org.example.Old".into());
            surface.commit();
            client.pump(&mut display, &mut state);
            client.attach_shm(&surface, 60, 50);
            client.pump_accepted_image(&mut display, &mut state);
            let id = state.core.compositor.focus.window.unwrap();
            assert_eq!(state.core.registry.get(id).unwrap().title, "OldTitle");

            // 空挂载后先不重设文本，再只改 app_id。不能从 Smithay 角色里读回旧标题。
            surface.attach(None, 0, 0);
            surface.commit();
            client.pump(&mut display, &mut state);
            surface.commit();
            client.pump(&mut display, &mut state);
            client.attach_shm(&surface, 60, 50);
            client.pump_accepted_image(&mut display, &mut state);
            assert_eq!(state.core.compositor.focus.window, Some(id));
            let record = state.core.registry.get(id).unwrap();
            assert!(record.title.is_empty() && record.app_id.is_none());
            top.set_app_id("org.example.New".into());
            client.pump(&mut display, &mut state);
            let record = state.core.registry.get(id).unwrap();
            assert!(record.title.is_empty());
            assert_eq!(record.app_id.as_deref(), Some("org.example.New"));
            // 同样的标题在新的映射周期仍应触发通知。
            top.set_title("OldTitle".into());
            client.pump(&mut display, &mut state);
            assert_eq!(state.core.registry.get(id).unwrap().title, "OldTitle");
        }

        #[test]
        fn xdg_labels_follow_their_live_role_without_stealing_focus_or_leaking_to_disk() {
            // 两个独立连接。第二个角色提交标题时还没有交给合成器任何可见内容。
            let (mut display, mut state) = server();
            let mut first = TestClient::connect(&mut display, &mut state);
            let a = first.open_window(&mut display, &mut state);
            let active = state.core.compositor.focus.window.unwrap();
            let mut second = TestClient::connect(&mut display, &mut state);
            let (surface, shell) = second.xdg_surface();
            let b = shell.get_toplevel(&second.queue.handle(), ());
            b.set_title("  资料\u{202e}窗口\n  ".into());
            b.set_app_id("org.example.Reader".into());
            surface.commit();
            second.pump(&mut display, &mut state);
            let id = *state.windows.keys().find(|&&w| w != active).unwrap();
            let labels = state.core.registry.get(id).unwrap();
            assert_eq!(labels.title, "资料窗口");
            assert_eq!(labels.app_id.as_deref(), Some("org.example.Reader"));
            assert_eq!(state.core.compositor.focus.window, Some(active));
            assert!(state.current_placements().iter().all(|(_, w, _)| *w != id));

            // 接受图像后再改名，无须补交画面。另一个连接的改名不能影响焦点。
            second.attach_shm(&surface, 100, 80);
            second.pump_accepted_image(&mut display, &mut state);
            b.set_title("PrivateNote".into());
            b.set_app_id("org.example.Note".into());
            second.pump(&mut display, &mut state);
            a.set_title("Terminal".into());
            first.pump(&mut display, &mut state);
            assert_eq!(state.core.registry.get(active).unwrap().title, "Terminal");
            let labels = state.core.registry.get(id).unwrap();
            assert_eq!(labels.title, "PrivateNote");
            assert_eq!(labels.app_id.as_deref(), Some("org.example.Note"));
            assert_eq!(state.core.compositor.focus.window, Some(id));

            // 只读诊断、正常会话存档都不得泄漏应用私有文本。仅回收本测试独占的文件。
            let diagnostic = state.core.debug_snapshot().pretty_print();
            let path = std::env::temp_dir().join(format!("sky-labels-{}.json", std::process::id()));
            drop(std::fs::File::create_new(&path).unwrap());
            state.save_session_to_path(&path).unwrap();
            let session = std::fs::read_to_string(&path).unwrap();
            std::fs::remove_file(path).unwrap();
            let registry = format!("{:?}", state.core.registry);
            let rendering = format!("{:?}", state.core.current_render_frame_for_current_output());
            for text in [&diagnostic, &session, &registry, &rendering] {
                assert!(!text.contains("PrivateNote"));
                assert!(!text.contains("org.example.Note"));
            }
            let old = state.windows[&id].toplevel.clone();
            b.destroy();
            second.pump(&mut display, &mut state);
            state.title_changed(old);
            let closed = state.core.registry.get(id).unwrap();
            assert!(!closed.alive);
            assert!(closed.title.is_empty() && closed.app_id.is_none());
            assert_eq!(state.core.compositor.focus.window, Some(active));
        }

        #[test]
        fn discarded_first_buffer_cannot_keep_a_slot_or_keyboard_and_can_recover() {
            // 一个正常窗口在场。第二个角色首帧在导入前销毁，但角色和连接继续存活。
            let (mut display, mut state) = server();
            let mut first = TestClient::connect(&mut display, &mut state);
            first.open_window(&mut display, &mut state);
            first.pump(&mut display, &mut state);
            let first_id = state.core.compositor.focus.window.unwrap();
            let mut client = TestClient::connect(&mut display, &mut state);
            let qh = client.queue.handle();
            client.events.seat.as_ref().unwrap().get_keyboard(&qh, ());
            let (surface, xdg) = client.xdg_surface();
            let _window = xdg.get_toplevel(&qh, ());
            surface.commit();
            client.pump(&mut display, &mut state);
            let buffer = client.attach_shm(&surface, 100, 80);
            client.pump(&mut display, &mut state);
            let id = *state.pending_imports.front().unwrap();
            assert_ne!(id, first_id);
            assert_eq!(state.core.compositor.focus.window, Some(first_id));
            assert!(client.events.enter_serial.is_none());
            buffer.destroy();
            client.pump(&mut display, &mut state);
            assert!(state.pending_imports.is_empty());
            assert!(state.windows[&id].pending_buffer.is_none());
            assert!(state.core.registry.is_alive(id));
            assert_eq!(state.core.compositor.focus.window, Some(first_id));
            assert!(state.current_placements().iter().all(|(_, w, _)| *w != id));
            assert!(client.events.enter_serial.is_none());

            // 未提交 null attach，不应重置初始握手。相同角色的新缓冲可以直接恢复映射。
            client.attach_shm(&surface, 100, 80);
            client.pump_accepted_image(&mut display, &mut state);
            assert_eq!(state.core.compositor.focus.window, Some(id));
            assert!(client.events.enter_serial.is_some());
            // 无交集几何也没有可见像素，修正几何即可恢复，不需要换角色或重连。
            xdg.set_window_geometry(101, 0, 8, 8);
            surface.commit();
            client.pump(&mut display, &mut state);
            assert_eq!(state.core.compositor.focus.window, Some(first_id));
            xdg.set_window_geometry(1, 1, 98, 78);
            surface.commit();
            client.pump(&mut display, &mut state);
            assert_eq!(state.core.compositor.focus.window, Some(id));
        }

        #[test]
        fn initial_size_uses_only_known_fullscreen_bounds_without_assigning_focus() {
            // 首个无图 commit 只能谈尺寸。分屏和四格要等入槽后才知道窗口位置。
            for (layout, bar) in [
                (LayoutMode::Fullscreen, 0),
                #[cfg(feature = "smithay-session")]
                (
                    LayoutMode::Fullscreen,
                    crate::direct::StatusBar::HEIGHT as i32,
                ),
                (LayoutMode::Split, 0),
                (LayoutMode::Grid, 0),
            ] {
                let (mut display, mut state) = server();
                #[cfg(feature = "smithay-session")]
                if bar != 0 {
                    state.desktop = Some(desktop::Desktop::default());
                }
                state
                    .core
                    .compositor
                    .current_workspace_mut()
                    .unwrap()
                    .layout = layout;
                let mut client = TestClient::connect(&mut display, &mut state);
                let qh = client.queue.handle();
                client.events.seat.as_ref().unwrap().get_keyboard(&qh, ());
                let (surface, xdg) = client.xdg_surface();
                let _role = xdg.get_toplevel(&qh, ());
                state.needs_redraw = false;
                surface.commit();
                client.pump(&mut display, &mut state);

                // Red：全屏原先给出 0×0，终端会先按自己的默认大小绘图，再按工作区重建。
                let gap = 2 * state.config.theme.slot_gap_px as i32;
                let initial = if layout == LayoutMode::Fullscreen {
                    (800 - gap, 600 - gap - bar)
                } else {
                    (0, 0)
                };
                assert_eq!(client.events.sizes, [initial], "{layout:?}");
                assert!(!client.events.activated && client.events.enter_serial.is_none());
                assert!(state.current_placements().is_empty());
                assert_eq!(state.core.compositor.focus.window, None);
                assert!(!state.needs_redraw);

                // 客户端可能晚于输出变化才上传。新 placement 的尺寸和焦点始终优先。
                state.resize_host((1000, 700).into());
                client.pump(&mut display, &mut state);
                assert_eq!(client.events.sizes, [initial]);
                client.attach_buffer(&surface);
                client.pump_accepted_image(&mut display, &mut state);
                let [(_, _, rect)] = state.current_placements()[..] else {
                    panic!("导入完成后首个窗口应当可见");
                };
                assert_eq!(
                    client.events.sizes.last(),
                    Some(&(rect.width as i32, rect.height as i32))
                );
                assert!(client.events.activated && client.events.enter_serial.is_some());
            }
        }

        /// 单窗口协议用例直接检查 Smithay 保存的当前损伤，不能用是否重画推测它已被消费。
        fn committed_damage_count(state: &NestedCompositor) -> usize {
            assert_eq!(state.windows.len(), 1);
            let surface = state.windows.values().next().unwrap().toplevel.wl_surface();
            with_states(surface, |states| {
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                attrs.current().damage.len()
            })
        }

        #[test]
        fn empty_role_commits_configure_without_scheduling_a_frame() {
            // 清掉启动时的首帧请求。未映射角色没有像素，仍须及时响应 XDG 握手。
            let (mut display, mut state) = server();
            let mut clock = SceneClock::new();
            let mut client = TestClient::connect(&mut display, &mut state);
            let qh = client.queue.handle();
            let (surface, xdg) = client.xdg_surface();
            let _role = xdg.get_toplevel(&qh, ());
            state.needs_redraw = false;
            surface.frame(&qh, 63);
            for _ in 0..3 {
                surface.damage(0, 0, 1, 1);
                surface.commit();
                client.pump(&mut display, &mut state);
                assert_eq!(client.events.configures, 1);
                assert!(
                    !clock.prepare(&mut state, true).unwrap(),
                    "无图角色重复要求整帧绘制"
                );
                assert!(client.events.frames.is_empty());
            }

            assert_eq!(committed_damage_count(&state), 0, "无图提交遗留了损伤");

            // 其它事件已经请求的帧不能被清除，首次提交像素仍要调度并保留等待中的回调。
            state.needs_redraw = true;
            surface.commit();
            client.pump(&mut display, &mut state);
            assert!(state.needs_redraw);
            state.needs_redraw = false;
            client.attach_buffer(&surface);
            client.pump_accepted_image(&mut display, &mut state);
            assert!(clock.prepare(&mut state, true).unwrap());
            let mut batch = FrameBatch::default();
            state.collect_frame_callbacks(&mut batch);
            batch.presented(state.start_time.elapsed());
            client.pump(&mut display, &mut state);
            assert_eq!(client.events.frames, [63]);

            // 已有图像的 frame-only 提交、取消映射都必须让显示后端工作。
            state.needs_redraw = false;
            surface.frame(&qh, 64);
            surface.commit();
            client.pump(&mut display, &mut state);
            assert!(state.needs_redraw);
            state.needs_redraw = false;
            surface.attach(None, 0, 0);
            surface.damage_buffer(0, 0, 1, 1);
            surface.commit();
            client.pump(&mut display, &mut state);
            assert!(state.needs_redraw);
            assert_eq!(committed_damage_count(&state), 0, "取消映射遗留了损伤");
            state.needs_redraw = false;
            let count = client.events.configures;
            surface.commit();
            client.pump(&mut display, &mut state);
            assert_eq!(client.events.configures, count + 1);
            assert!(!state.needs_redraw);
        }

        #[test]
        fn unmapped_toplevel_cannot_hold_focus_or_a_slot_and_can_map_again() {
            let (mut display, mut state) = server();
            let mut client = TestClient::connect(&mut display, &mut state);
            let qh = client.queue.handle();
            client.events.seat.as_ref().unwrap().get_keyboard(&qh, ());
            let (surface, xdg) = client.xdg_surface();
            let _role = xdg.get_toplevel(&qh, ());
            surface.commit();
            client.pump(&mut display, &mut state);
            assert!(client.events.configures > 0);
            assert!(state.current_placements().is_empty(), "角色尚未提交像素");
            assert!(client.events.enter_serial.is_none());
            let id = *state.windows.keys().next().unwrap();
            for _ in 0..2 {
                client.attach_buffer(&surface);
                client.pump_accepted_image(&mut display, &mut state);
                assert_eq!(state.current_placements()[0].1, id);
                assert_eq!(state.core.compositor.focus.window, Some(id));
                assert!(client.events.enter_serial.is_some());
                state.move_pointer((100.0, 100.0).into(), 10);
                assert!(state.seat.get_pointer().unwrap().current_focus().is_some());
                let pointer = state.seat.get_pointer().unwrap();
                let button = |state, time| ButtonEvent {
                    button: 0x110,
                    state,
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                };
                state.forwarded_buttons.insert(0x110);
                pointer.button(&mut state, &button(ButtonState::Pressed, 11));
                assert!(pointer.is_grabbed());
                // 显式 null attach 只撤销映射，不结束仍存活的角色和连接。
                surface.attach(None, 0, 0);
                surface.commit();
                client.pump(&mut display, &mut state);
                assert!(state.current_placements().is_empty());
                assert!(client.events.enter_serial.is_none());
                assert!(state.seat.get_pointer().unwrap().current_focus().is_none());
                assert!(!pointer.is_grabbed());
                assert!(state.forwarded_buttons.is_empty());
                assert!(state.core.registry.is_alive(id));
                let before = client.events.configures;
                surface.commit();
                client.pump(&mut display, &mut state);
                assert_eq!(client.events.configures, before + 1);
            }
        }

        #[test]
        fn presentation_completes_only_the_callbacks_captured_at_submission() {
            // 在第一次提交到显示设备之后、翻页完成之前，客户端又提交了下一批回调。
            let (mut display, mut state) = server();
            let mut client = TestClient::connect(&mut display, &mut state);
            let qh = client.queue.handle();
            let (surface, xdg) = client.xdg_surface();
            let _top = xdg.get_toplevel(&qh, ());
            surface.commit();
            client.pump(&mut display, &mut state);
            client.attach_buffer(&surface);
            surface.frame(&qh, 1);
            surface.commit();
            client.pump(&mut display, &mut state);
            assert!(client.events.frames.is_empty());
            let mut batch = FrameBatch::default();
            state.collect_frame_callbacks(&mut batch);
            surface.frame(&qh, 2);
            surface.commit();
            client.pump(&mut display, &mut state);
            batch.presented(state.start_time.elapsed());
            client.pump(&mut display, &mut state);
            assert_eq!(client.events.frames, [1]);
            state.collect_frame_callbacks(&mut batch);
            batch.presented(state.start_time.elapsed());
            client.pump(&mut display, &mut state);
            assert_eq!(client.events.frames, [1, 2]);
        }

        #[test]
        fn paused_frames_wait_for_a_fresh_presentation_and_ignore_a_disconnected_client() {
            // 暂停时不能假报已经翻页。保留待发批次，在恢复成功后合并交付。
            let (mut display, mut state) = server();
            let mut client = TestClient::connect(&mut display, &mut state);
            let qh = client.queue.handle();
            let (surface, xdg) = client.xdg_surface();
            let _top = xdg.get_toplevel(&qh, ());
            surface.commit();
            client.pump(&mut display, &mut state);
            client.attach_buffer(&surface);
            let mut batch = FrameBatch::default();
            for tag in 1..=2 {
                surface.frame(&qh, tag);
                surface.commit();
                client.pump(&mut display, &mut state);
                state.collect_frame_callbacks(&mut batch);
                assert!(client.events.frames.is_empty());
            }
            batch.presented(state.start_time.elapsed());
            client.pump(&mut display, &mut state);
            assert_eq!(client.events.frames, [1, 2]);
            surface.frame(&qh, 3);
            surface.commit();
            client.pump(&mut display, &mut state);
            state.collect_frame_callbacks(&mut batch);
            assert_eq!(batch.0.len(), 1);
            // 主动断开 socket 后销毁客户端的全部协议资源，批次仍应可安全清空。
            client
                .conn
                .as_fd()
                .try_clone_to_owned()
                .map(UnixStream::from)
                .unwrap()
                .shutdown(std::net::Shutdown::Both)
                .unwrap();
            state.dispatch_clients(&mut display).unwrap();
            assert!(!batch.0[0].1.is_alive());
            batch.presented(state.start_time.elapsed());
            assert!(batch.0.is_empty());
        }

        #[test]
        #[cfg(feature = "smithay-session")]
        fn exit_shortcut_is_reserved_only_inside_a_direct_session() {
            let (_display, mut state) = server();
            for direct in [false, true] {
                state.desktop = direct.then(desktop::Desktop::default);
                state.clear_input_state();
                state.handle_compositor_shortcut(XKB_KEY_ALT_L, KeyState::Pressed);
                assert!(!state.handle_compositor_shortcut(XKB_KEY_ESC, KeyState::Pressed));
                state.handle_compositor_shortcut(XKB_KEY_SHIFT_R, KeyState::Pressed);
                assert_eq!(
                    state.handle_compositor_shortcut(XKB_KEY_ESC, KeyState::Pressed),
                    direct
                );
                assert_eq!(state.should_quit, direct);
            }
        }

        #[test]
        fn pending_scanout_does_not_spin_or_consume_a_redraw() {
            let (_display, mut state) = server();
            let mut clock = SceneClock::new();
            clock.last_config_poll = Instant::now();
            assert!(state.needs_redraw);
            assert!(clock.timeout(&state, false) > Duration::ZERO);
            assert!(!clock.prepare(&mut state, false).unwrap());
            assert!(state.needs_redraw);
            assert_eq!(clock.timeout(&state, true), Duration::ZERO);
            assert!(clock.prepare(&mut state, true).unwrap());
        }

        #[test]
        fn nested_starts_with_unallocated_window_ids() {
            let (_display, state) = server();
            assert!(state.windows.is_empty());
            assert_eq!(state.core.registry.next_id(), 1);
            assert!(state.core.registry.get(1).is_none());
        }

        #[test]
        fn failed_run_leaves_the_saved_layout_untouched() {
            // 准备独占的临时路径，运行错误后不能拿半初始化的工作区覆盖之前的内容。
            let (_display, mut state) = server();
            let path = std::env::temp_dir()
                .join(format!("sky-session-preserve-{}.json", std::process::id()));
            std::fs::File::create_new(&path)
                .unwrap()
                .write_all(b"previous session")
                .unwrap();
            let failure = state.finish_session(&path, Err("设备已撤权".into()));
            let restored = state.load_session_from_path(&path);
            let rejected = state.finish_session(&path, restored);
            let after = std::fs::read(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            assert_eq!(failure.unwrap_err().to_string(), "设备已撤权");
            assert!(rejected.unwrap_err().to_string().contains("停止保存会话"));
            assert!(after == b"previous session", "失败的会话覆盖了已有文件");
        }

        #[test]
        fn shutdown_preserves_dispatch_error_and_rejects_failed_save() {
            // 可执行文件是普通文件，不可能在其下创建会话目录，无需修改真实用户配置。
            let (_display, mut state) = server();
            let invalid = std::env::current_exe().unwrap().join("session.json");
            let saved = state.finish_session(&invalid, Ok(())).unwrap_err();
            assert!(saved.to_string().contains("保存会话"));

            // 渲染或协议出错后跳过保存，保留首个故障。资源由作用域回收。
            let failed = state.finish_session(&invalid, Err("帧渲染失败".into()));
            assert_eq!(failed.unwrap_err().to_string(), "帧渲染失败");
        }

        /// 经 Nested 的快捷键入口执行完整按下与释放，避免修饰键污染下一次断言。
        fn alt(state: &mut NestedCompositor, key: u32) {
            state.handle_compositor_shortcut(XKB_KEY_ALT_L, KeyState::Pressed);
            assert!(state.handle_compositor_shortcut(key, KeyState::Pressed));
            assert!(state.handle_compositor_shortcut(key, KeyState::Released));
            state.handle_compositor_shortcut(XKB_KEY_ALT_L, KeyState::Released);
        }

        /// 通过实际 Seat 发送 x 的一次按下或释放，允许跨事件批次检查客户端实收。
        fn send_test_x_edge(state: &mut NestedCompositor, edge: KeyState) {
            let keyboard = state.seat.get_keyboard().unwrap();
            keyboard.input::<(), _>(
                state,
                (45_u32 + 8).into(),
                edge,
                SERIAL_COUNTER.next_serial(),
                0,
                |_, _, _| FilterResult::Forward,
            );
        }

        fn send_test_x(state: &mut NestedCompositor) {
            send_test_x_edge(state, KeyState::Pressed);
            send_test_x_edge(state, KeyState::Released);
        }

        /// 逐条独立连接收取真实 wl_keyboard、xdg_toplevel 事件。按键从 Seat 送入，
        /// 只证明协议分发，宿主的物理输入和实际高亮另做图形验收。
        fn assert_key_target(
            display: &mut Display<NestedCompositor>,
            state: &mut NestedCompositor,
            clients: &mut [TestClient],
            expected: Option<usize>,
        ) {
            send_test_x(state);
            let mut recipients = Vec::new();
            for (index, client) in clients.iter_mut().enumerate() {
                client.pump(display, state);
                for key in client.events.pressed.drain(..) {
                    recipients.push((index, key));
                }
            }
            assert_eq!(
                recipients,
                expected.map(|i| (i, 45)).into_iter().collect::<Vec<_>>(),
                "x 应只送到当前可见的焦点客户端"
            );
            for (index, client) in clients.iter().enumerate() {
                assert_eq!(
                    client.events.enter_serial.is_some(),
                    expected == Some(index)
                );
                // 已销毁的 toplevel 不再收到用于撤销 Activated 的 configure。
                if state
                    .windows
                    .values()
                    .any(|w| w._client_id.as_ref() == Some(&client.server_id))
                {
                    assert_eq!(client.events.activated, expected == Some(index));
                }
            }
        }

        #[cfg(feature = "smithay-session")]
        #[test]
        fn a_keyboard_burst_yields_only_until_the_original_frame_deadline() {
            // 真实 Seat 和顶层建立焦点。这里仅模拟分类后的按放，整串实收另在独立会话验证。
            use crate::direct::DirectEvent;
            let (mut display, mut state) = server();
            let mut client = TestClient::connect(&mut display, &mut state);
            let _window = client.open_window(&mut display, &mut state);
            for _ in 0..10 {
                state.anim.tick(0.1);
            }
            let now = Instant::now();
            let burst = [Some(53), Some(53), Some(54), Some(54)];
            let mut gate = session::FrameInput::default();
            let frame = SceneClock::FRAME_INTERVAL;
            assert!(!gate.yield_to_keys(&state, burst.into_iter(), now, frame));
            gate.remember_target(&state);
            for tail in [None, Some(XKB_KEY_ALT_L), Some(XKB_KEY_ALT_R)] {
                let mut mixed = burst;
                mixed[3] = tail;
                assert!(!gate.yield_to_keys(&state, mixed.into_iter(), now, frame));
            }
            let keys = |n: usize| burst.into_iter().take(n);
            assert!(!gate.yield_to_keys(&state, keys(3), now, frame));
            assert!(!gate.yield_to_keys(&state, keys(1), now, frame));
            assert!(
                gate.yield_to_keys(&state, keys(4), now, frame),
                "绘制前没有让已有的连续输入先走常规分发"
            );
            assert!(!gate.yield_to_keys(&state, keys(0), now, frame));
            let mixed = [Some(53), None];
            assert!(!gate.yield_to_keys(&state, mixed.into_iter(), now, frame));
            // 最后一纳秒的新键不能续期。低刷新率也不能放宽硬上限。
            let at_end = now + frame;
            assert!(gate.yield_to_keys(&state, keys(1), at_end - Duration::from_nanos(1), frame));
            assert!(!gate.yield_to_keys(&state, keys(4), at_end, frame));
            for (reported, nanos) in [
                (Some(24_000), 16_666_666),
                (Some(60_000), 16_666_666),
                (Some(144_000), 6_944_444),
                (None, 16_666_666),
            ] {
                let mut clock = SceneClock::new();
                clock.sync_direct_mode(&state, reported);
                let interval = clock.frame_interval;
                gate.submitted(true, false, now);
                assert!(!gate.yield_to_keys(&state, keys(1), now, interval));
                assert!(gate.yield_to_keys(&state, keys(4), now, interval));
                let end = now + Duration::from_nanos(nanos);
                assert!(gate.yield_to_keys(
                    &state,
                    keys(1),
                    end - Duration::from_nanos(1),
                    interval
                ));
                assert!(!gate.yield_to_keys(&state, keys(4), end, interval));
            }

            // 提交失败和撤权都必须结束这一轮。跨租约不能复用旧焦点。
            gate.submitted(false, false, now);
            assert!(!gate.yield_to_keys(&state, keys(1), now, frame));
            assert!(gate.yield_to_keys(&state, keys(4), now, frame));
            gate.ready(vec![DirectEvent::Pause, DirectEvent::Resume], now)
                .unwrap();
            assert!(!gate.yield_to_keys(&state, keys(4), now, frame));
            gate.remember_target(&state);
            assert!(!gate.yield_to_keys(&state, keys(1), now, frame));
        }

        #[cfg(feature = "smithay-session")]
        #[test]
        fn only_ordinary_keys_for_the_submitted_surface_can_skip_the_readback() {
            // 用真实 wl_surface 和 Seat 验证判定。键码序列只模拟批次分类，
            // libinput 设备、KMS 提交和实际收字留给独立会话回归。
            let (mut display, mut state) = server();
            let mut first = TestClient::connect(&mut display, &mut state);
            let _old = first.open_window(&mut display, &mut state);
            for _ in 0..10 {
                state.anim.tick(0.1);
            }
            let mut gate = session::FrameInput::default();
            let normal = |gate: &session::FrameInput, state: &NestedCompositor| {
                gate.may_type(state, [Some(53), Some(53)])
            };
            assert!(!normal(&gate, &state), "尚无已提交的焦点");
            gate.remember_target(&state);
            assert!(normal(&gate, &state), "已稳定的普通键仍在等待像素读回");
            // 同批即使只有最后一个是快捷键或非键盘事件，也不能抽走前面的输入。
            for other in [Some(XKB_KEY_ALT_L), Some(XKB_KEY_ALT_R), None] {
                assert!(!gate.may_type(&state, [Some(53), other]));
            }
            state.modifiers.update(XKB_KEY_ALT_R, KeyState::Pressed);
            assert!(!normal(&gate, &state));
            state.modifiers.update(XKB_KEY_ALT_R, KeyState::Released);
            state.help_visible = true;
            assert!(!normal(&gate, &state));
            state.help_visible = false;
            assert!(normal(&gate, &state));

            // 新首图、重试和暂停都没有资格绕过队列。恢复后旧提交不再有效。
            let mut next = TestClient::connect(&mut display, &mut state);
            let (surface, xdg) = next.xdg_surface();
            let _top = xdg.get_toplevel(&next.queue.handle(), ());
            surface.commit();
            next.pump(&mut display, &mut state);
            next.attach_buffer(&surface);
            next.pump(&mut display, &mut state);
            assert!(gate.before_map(&state));
            assert!(!normal(&gate, &state));
            let now = Instant::now();
            gate.submitted(false, true, now);
            assert!(!normal(&gate, &state));
            gate.ready(vec![crate::direct::DirectEvent::Redraw], now)
                .unwrap();
            gate.submitted(true, false, now);
            assert!(!normal(&gate, &state));
            gate.ready(Vec::new(), now).unwrap();
            assert!(normal(&gate, &state));
            next.pump_accepted_image(&mut display, &mut state);
            for _ in 0..10 {
                state.anim.tick(0.1);
            }
            assert!(!normal(&gate, &state), "另一个窗口不能借用上次提交");
            gate.remember_target(&state);
            assert!(normal(&gate, &state));
            gate.ready(vec![crate::direct::DirectEvent::Pause], now)
                .unwrap();
            assert!(!normal(&gate, &state));
        }

        #[cfg(feature = "smithay-session")]
        #[test]
        fn direct_first_image_cannot_steal_queued_input_or_publish_a_partial_frame() {
            // 两条真实 Wayland 连接。只用 Redraw 代替设备唤醒，不伪造 libinput 对象。
            // 首次导入由测试夹具确认，按键和焦点经真正的 Seat 与 wl_keyboard 核对。
            use crate::direct::DirectEvent;
            let (mut display, mut state) = server();
            let mut first = TestClient::connect(&mut display, &mut state);
            let mut next = TestClient::connect(&mut display, &mut state);
            for client in [&first, &next] {
                client
                    .events
                    .seat
                    .as_ref()
                    .unwrap()
                    .get_keyboard(&client.queue.handle(), ());
            }
            let _old = first.open_window(&mut display, &mut state);
            let (surface, xdg) = next.xdg_surface();
            let _new = xdg.get_toplevel(&next.queue.handle(), ());
            surface.commit();
            next.pump(&mut display, &mut state);
            next.attach_buffer(&surface);
            next.pump(&mut display, &mut state);
            let mut gate = session::FrameInput::default();
            let now = Instant::now();
            let before = gate.before_map(&state);
            if before {
                send_test_x(&mut state);
            }
            assert!(!gate.before_map(&state), "持续输入不能饿死首图");
            next.pump_accepted_image(&mut display, &mut state);
            if !before {
                // 旧路径把已就绪的输入留到绘制之后，这时 Seat 已指向第二个窗口。
                send_test_x(&mut state);
            }
            first.pump(&mut display, &mut state);
            next.pump(&mut display, &mut state);
            assert!(next.events.pressed.is_empty(), "未提交的窗口截获了旧按键");
            assert_eq!(first.events.pressed, [45], "首图前的输入未交给原焦点");

            // 假设无关热拔使首图提交中断。重试不能提前投递，也不能让旧批次跨越暂停。
            gate.submitted(false, true, now);
            assert!(
                gate.ready(vec![DirectEvent::Redraw], now)
                    .unwrap()
                    .is_empty()
            );
            gate.submitted(false, false, now);
            assert!(gate.ready(Vec::new(), now).unwrap().is_empty());
            gate.submitted(true, false, now);
            let ready = gate.ready(Vec::new(), now).unwrap();
            assert!(matches!(ready.as_slice(), [DirectEvent::Redraw]));
            send_test_x(&mut state);
            next.pump(&mut display, &mut state);
            assert_eq!(next.events.pressed, [45]);
            gate.submitted(false, true, now);
            assert!(
                gate.ready(vec![DirectEvent::Redraw], now)
                    .unwrap()
                    .is_empty()
            );
            let paused = gate
                .ready(vec![DirectEvent::Pause, DirectEvent::Resume], now)
                .unwrap();
            assert!(matches!(
                paused.as_slice(),
                [DirectEvent::Pause, DirectEvent::Resume]
            ));
            gate.submitted(true, false, now);
            assert!(gate.ready(Vec::new(), now).unwrap().is_empty());
        }

        /// 用夹具标记一次已成功提交的首图。测试推进截止时间，不等待真实显示器。
        fn submitted_first_window(state: &mut NestedCompositor) -> SceneClock {
            let mut clock = SceneClock::new();
            clock.frame_interval = Duration::from_secs(10);
            let target = state.seat.get_keyboard().unwrap().current_focus().unwrap();
            assert!(!state.anim.is_animating());
            state.finish_nested_frame(&mut clock, FrameBatch::default(), false, Some(target.id()));
            assert!(state.first_refresh.is_some());
            clock
        }

        #[test]
        fn first_nested_refresh_stops_when_another_role_appears() {
            let (mut display, mut state) = server();
            let mut client = TestClient::connect(&mut display, &mut state);
            let _shown = client.open_window(&mut display, &mut state);
            let _clock = submitted_first_window(&mut state);
            // 第二个顶层还没有像素。清掉准备中的标记，单独检查宿主重绘不再被延后。
            let (surface, xdg) = client.xdg_surface();
            let _new = xdg.get_toplevel(&client.queue.handle(), ());
            surface.commit();
            client.pump(&mut display, &mut state);
            assert_eq!(state.windows.len(), 2);
            assert!(state.first_refresh.is_some());
            state.needs_redraw = false;
            state.handle_host_event(WinitEvent::Redraw);
            assert!(state.needs_redraw);
            assert!(state.first_refresh.is_none());
        }

        #[test]
        fn first_nested_frame_folds_only_unchanged_requests_into_the_next_image() {
            // 顶层与键盘走真实连接，首图上传和宿主提交由夹具替代。两种请求顺序都须覆盖。
            for host_first in [false, true] {
                let (mut display, mut state) = server();
                let mut client = TestClient::connect(&mut display, &mut state);
                let qh = client.queue.handle();
                client.events.seat.as_ref().unwrap().get_keyboard(&qh, ());
                let (surface, xdg) = client.xdg_surface();
                let _top = xdg.get_toplevel(&qh, ());
                surface.commit();
                client.pump(&mut display, &mut state);
                client.attach_shm(&surface, 8, 8);
                client.pump_accepted_image(&mut display, &mut state);
                let mut clock = submitted_first_window(&mut state);
                for host in [host_first, !host_first] {
                    if host {
                        state.handle_host_event(WinitEvent::Redraw);
                    } else {
                        surface.commit();
                        client.pump(&mut display, &mut state);
                    }
                    assert!(
                        !state.needs_redraw,
                        "首图后无变化的请求单独触发了绘制，host={host}"
                    );
                }

                // 等待时照常送键。新图可立即请求绘制，回调只能在成功提交后送达。
                send_test_x(&mut state);
                assert!(!clock.prepare(&mut state, true).unwrap());
                client.receive_pending();
                assert_eq!(client.events.pressed, [45]);
                surface.frame(&qh, 71);
                client.attach_shm(&surface, 8, 8);
                client.pump(&mut display, &mut state);
                assert!(clock.prepare(&mut state, true).unwrap());
                assert!(client.events.frames.is_empty());
                let mut batch = FrameBatch::default();
                state.collect_frame_callbacks(&mut batch);
                state.finish_nested_frame(&mut clock, batch, false, None);
                state.flush_client_events().unwrap();
                client.receive_pending();
                assert_eq!(client.events.frames, [71]);
                assert!(!state.needs_redraw);
                state.handle_host_event(WinitEvent::Redraw);
                assert!(state.needs_redraw, "普通帧不能继承首图的等待条件");
            }
        }

        #[test]
        fn first_nested_refresh_has_one_fixed_deadline_and_never_polls_by_itself() {
            // 协议夹具替代首图上传，直接推进截止时间，避免依赖线程调度和睡眠精度。
            for request in [false, true] {
                let (mut display, mut state) = server();
                let mut client = TestClient::connect(&mut display, &mut state);
                let _top = client.open_window(&mut display, &mut state);
                let mut clock = submitted_first_window(&mut state);
                let deadline = state.first_refresh.as_ref().unwrap().deadline;
                if request {
                    for _ in 0..3 {
                        state.handle_host_event(WinitEvent::Redraw);
                        assert!(!state.needs_redraw);
                        assert_eq!(state.first_refresh.as_ref().unwrap().deadline, deadline);
                    }
                }

                // 固定时刻验证 poll 上限，避免普通配置轮询晚到时也把测试跑绿。
                let first = state.first_refresh.as_ref().unwrap();
                let wait = Duration::from_millis(20);
                let left = Duration::from_millis(4);
                let now = deadline - left;
                assert_eq!(
                    first.limit_wait(wait, now),
                    if request { left } else { wait }
                );
                assert_eq!(first.limit_wait(left / 2, now), left / 2);
                assert_eq!(
                    first.limit_wait(wait, deadline),
                    if request { Duration::ZERO } else { wait }
                );

                // 收到过请求才在到期时补画。未请求时用就绪事件唤醒，不能凭空多画。
                let mut events = EventLoop::try_new().unwrap();
                state.first_refresh.as_mut().unwrap().deadline = Instant::now();
                if !request {
                    events.handle().insert_idle(|_| ());
                }
                assert_eq!(
                    prepare_nested_frame(&mut events, &mut clock, &mut state).unwrap(),
                    request
                );
                assert!(state.first_refresh.is_none());
                if request {
                    state.finish_nested_frame(&mut clock, FrameBatch::default(), false, None);
                }
                assert!(!state.needs_redraw);
                assert!(!clock.timeout(&state, true).is_zero());
            }
        }

        #[test]
        fn first_nested_refresh_never_masks_content_geometry_or_callback_work() {
            // 同一真实根表面上逐项改变提交条件。各例独立建连，避免借用上一例的重绘标记。
            for change in [
                "damage",
                "frame",
                "geometry",
                "scale",
                "transform",
                "attach",
                "detach",
                "pending",
                "lost",
                "other",
                "focus",
                "resize",
            ] {
                let (mut display, mut state) = server();
                let mut client = TestClient::connect(&mut display, &mut state);
                let qh = client.queue.handle();
                let (surface, xdg) = client.xdg_surface();
                let _top = xdg.get_toplevel(&qh, ());
                surface.commit();
                client.pump(&mut display, &mut state);
                let buffer = client.attach_shm(&surface, 8, 8);
                client.pump_accepted_image(&mut display, &mut state);
                let _clock = submitted_first_window(&mut state);
                state.handle_host_event(WinitEvent::Redraw);
                assert!(!state.needs_redraw);
                match change {
                    "damage" => surface.damage_buffer(0, 0, 1, 1),
                    "frame" => {
                        surface.frame(&qh, 72);
                    }
                    "geometry" => xdg.set_window_geometry(1, 1, 6, 6),
                    "scale" => surface.set_buffer_scale(2),
                    "transform" => surface
                        .set_buffer_transform(wayland_client::protocol::wl_output::Transform::_90),
                    "attach" => surface.attach(Some(&buffer), 0, 0),
                    "detach" => surface.attach(None, 0, 0),
                    "pending" => {
                        client.attach_shm(&surface, 8, 8);
                        client.pump(&mut display, &mut state);
                        state.needs_redraw = false;
                    }
                    "lost" => state.windows.values_mut().next().unwrap().views.lost(),
                    "other" => state.needs_redraw = true,
                    "focus" => state.handle_host_event(WinitEvent::Focus(false)),
                    "resize" => state.resize_host((640, 480).into()),
                    _ => unreachable!(),
                }
                surface.commit();
                client.pump(&mut display, &mut state);
                assert!(state.needs_redraw, "重绘被合并了，{change}");
                assert!(client.events.frames.is_empty(), "未提交就确认了帧回调");
            }
        }

        #[test]
        fn nested_unfinished_drawing_forwards_ready_keys_without_completing_new_frames() {
            // 准备一个已经映射的客户端。首图导入由夹具确认，后续走真实 Wayland 连接。
            let (mut display, mut state) = server();
            let mut client = TestClient::connect(&mut display, &mut state);
            let qh = client.queue.handle();
            client.events.seat.as_ref().unwrap().get_keyboard(&qh, ());
            let (surface, xdg) = client.xdg_surface();
            let _top = xdg.get_toplevel(&qh, ());
            surface.commit();
            client.pump(&mut display, &mut state);
            client.attach_buffer(&surface);
            client.pump_accepted_image(&mut display, &mut state);
            surface.frame(&qh, 1);
            surface.commit();
            client.pump(&mut display, &mut state);
            let mut batch = FrameBatch::default();
            state.collect_frame_callbacks(&mut batch);
            assert_eq!(batch.0.len(), 1);
            state.needs_redraw = false;

            // 等待期间才到达的请求不属于已画出的批次。用同一个事件源确保顺序，
            // 服务端不额外 flush。旧路径直接进入宿主提交，客户端此时收不到 x。
            surface.frame(&qh, 2);
            surface.commit();
            client.conn.flush().unwrap();
            let (reader, mut writer) = UnixStream::pair().unwrap();
            writer.write_all(b"x").unwrap();
            let mut events = EventLoop::<NestedCompositor>::try_new().unwrap();
            events
                .handle()
                .insert_source(
                    Generic::new(reader, Interest::READ, PollMode::Level),
                    move |_, fd, state| {
                        let mut cmd = [0];
                        (&**fd).read_exact(&mut cmd)?;
                        assert_eq!(cmd, [b'x']);
                        state.dispatch_clients(&mut display)?;
                        send_test_x(state);
                        Ok(PostAction::Remove)
                    },
                )
                .unwrap();
            let mut ready = false;
            state
                .wait_for_nested_drawing(&mut events, |_| std::mem::replace(&mut ready, true))
                .unwrap();
            client.receive_pending();
            assert_eq!(
                client.events.pressed,
                [45],
                "绘制期间可读的首键没有及时送达"
            );
            assert!(client.events.frames.is_empty(), "等待不能确认提交");
            assert!(state.needs_redraw, "新提交的重绘请求丢失");

            // 只模拟宿主已接受提交。用实际收尾和时钟证明迟到的请求能进入下一帧。
            let mut clock = SceneClock::new();
            let redraw = state.needs_redraw;
            state.finish_nested_frame(&mut clock, batch, redraw, None);
            state.flush_client_events().unwrap();
            client.receive_pending();
            assert_eq!(client.events.frames, [1]);
            assert!(state.needs_redraw, "旧帧提交清掉了新请求");
            for _ in 0..10 {
                state.anim.tick(0.1);
            }
            assert!(clock.prepare(&mut state, true).unwrap());
            let mut next = FrameBatch::default();
            state.collect_frame_callbacks(&mut next);
            state.finish_nested_frame(&mut clock, next, false, None);
            state.flush_client_events().unwrap();
            client.receive_pending();
            assert_eq!(client.events.frames, [1, 2]);
            assert!(!state.needs_redraw);
        }

        #[test]
        fn nested_drawing_wait_obeys_fence_exit_errors_and_dispatch_budget() {
            // 每次分发只消费一字节。已完成的绘制不能多泵一轮，关闭后不能继续分发。
            for command in [b'q', b'e', b'x'] {
                let (_display, mut state) = server();
                let mut events = EventLoop::<NestedCompositor>::try_new().unwrap();
                let (reader, mut writer) = UnixStream::pair().unwrap();
                writer.write_all(&[command; 21]).unwrap();
                let count = std::rc::Rc::new(std::cell::Cell::new(0));
                let seen = count.clone();
                events
                    .handle()
                    .insert_source(
                        Generic::new(reader, Interest::READ, PollMode::Level),
                        move |_, fd, state| {
                            let mut buf = [0];
                            (&**fd).read_exact(&mut buf)?;
                            seen.set(seen.get() + 1);
                            match buf[0] {
                                b'q' => state.should_quit = true,
                                b'e' => return Err(std::io::Error::other("绘制等待失败")),
                                _ => {}
                            }
                            Ok(PostAction::Continue)
                        },
                    )
                    .unwrap();
                state
                    .wait_for_nested_drawing(&mut events, |_| true)
                    .unwrap();
                assert_eq!(count.get(), 0);
                let result = state.wait_for_nested_drawing(&mut events, |_| false);
                match command {
                    b'q' => {
                        result.unwrap();
                        assert!(state.should_quit);
                        assert_eq!(count.get(), 1);
                    }
                    b'e' => assert!(result.unwrap_err().to_string().contains("绘制等待失败")),
                    _ => {
                        result.unwrap();
                        assert!((1..=20).contains(&count.get()));
                    }
                }
                // 每项独立创建 socket 和事件循环，退出作用域后释放，不共享注册状态。
            }
        }

        #[test]
        fn nested_close_flushes_the_last_key_release() {
            // 准备真实连接，先确认客户端已经收到按下。
            let (mut display, mut state) = server();
            let mut clock = SceneClock::new();
            let mut client = TestClient::connect(&mut display, &mut state);
            let qh = client.queue.handle();
            client.events.seat.as_ref().unwrap().get_keyboard(&qh, ());
            let _window = client.open_window(&mut display, &mut state);
            send_test_x_edge(&mut state, KeyState::Pressed);
            client.pump(&mut display, &mut state);
            assert_eq!(
                client.events.key_edges,
                [(45, wl_keyboard::KeyState::Pressed)]
            );

            // 模拟宿主在同一批里先转发释放再通知关闭。不能为此多画一帧。
            let mut events = EventLoop::<NestedCompositor>::try_new().unwrap();
            events.handle().insert_idle(|state| {
                send_test_x_edge(state, KeyState::Released);
                state.handle_host_event(WinitEvent::CloseRequested);
            });
            assert!(!prepare_nested_frame(&mut events, &mut clock, &mut state).unwrap());
            assert!(state.should_quit && clock.last_frame.is_none());

            // 只读客户端。若服务端直接退出，此处只能看到按下。各端随作用域释放。
            client.receive_pending();
            assert_eq!(
                client.events.key_edges,
                [
                    (45, wl_keyboard::KeyState::Pressed),
                    (45, wl_keyboard::KeyState::Released),
                ]
            );
        }

        /// 用可读的 socket 模拟相邻两个唤醒批次。第二条消息在首批回调内写入，
        /// 无需计时或睡眠。实际走 Nested 事件循环、Seat 和三个 wl_keyboard。
        #[test]
        fn nested_animation_handles_the_next_ready_input_before_paint() {
            for follow_up in [b'x', b'q', b'e'] {
                let (mut display, mut state) = server();
                let mut clock = SceneClock::new();
                alt(&mut state, XKB_KEY_G);
                let mut clients = Vec::new();
                let mut roles = Vec::new();
                for _ in 0..3 {
                    let mut client = TestClient::connect(&mut display, &mut state);
                    client
                        .events
                        .seat
                        .as_ref()
                        .unwrap()
                        .get_keyboard(&client.queue.handle(), ());
                    roles.push(client.open_window(&mut display, &mut state));
                    clients.push(client);
                }
                // 选中的第三格会被分屏隐藏。不能沿用切换前的键盘目标。
                alt(&mut state, XKB_KEY_3);
                for _ in 0..10 {
                    state.anim.tick(0.1);
                }
                assert!(!state.anim.is_animating());
                for client in &mut clients {
                    client.pump(&mut display, &mut state);
                    assert!(client.events.pressed.is_empty());
                }

                assert!(clients[2].events.enter_serial.is_some());

                // 每轮只读一个字节。首帧前若不再分发，x 仍留在 socket 中。
                let mut events = EventLoop::<NestedCompositor>::try_new().unwrap();
                let (reader, mut writer) = UnixStream::pair().unwrap();
                reader.set_nonblocking(true).unwrap();
                writer.write_all(b"s").unwrap();
                events
                    .handle()
                    .insert_source(
                        Generic::new(reader, Interest::READ, PollMode::Level),
                        move |_, fd, state| {
                            let mut command = [0];
                            (&**fd).read_exact(&mut command)?;
                            match command[0] {
                                b's' => {
                                    alt(state, XKB_KEY_S);
                                    assert!(state.anim.is_animating());
                                    if follow_up == b'q' {
                                        send_test_x_edge(state, KeyState::Pressed);
                                    } else if follow_up == b'e' {
                                        send_test_x(state);
                                    }
                                    writer.write_all(&[follow_up, b'!'])?;
                                }
                                b'x' => send_test_x(state),
                                b'q' => {
                                    send_test_x_edge(state, KeyState::Released);
                                    state.handle_host_event(WinitEvent::CloseRequested);
                                }
                                b'e' => return Err(std::io::Error::other("第二批错误")),
                                _ => panic!("不能为排空输入而无限推迟绘制"),
                            }
                            Ok(PostAction::Continue)
                        },
                    )
                    .unwrap();

                let result = prepare_nested_frame(&mut events, &mut clock, &mut state);
                match follow_up {
                    b'x' => assert!(result.unwrap()),
                    b'q' => assert!(!result.unwrap() && state.should_quit),
                    _ => assert!(result.unwrap_err().to_string().contains("第二批错误")),
                }
                // 只读客户端。不能在断言里替服务端 flush，否则会掩盖关闭前漏发。
                for (index, client) in clients.iter_mut().enumerate() {
                    client.receive_pending();
                    let focused = index == 0;
                    let expected: &[(u32, wl_keyboard::KeyState)] = if focused {
                        &[
                            (45, wl_keyboard::KeyState::Pressed),
                            (45, wl_keyboard::KeyState::Released),
                        ]
                    } else {
                        &[]
                    };
                    assert_eq!(client.events.enter_serial.is_some(), focused);
                    assert_eq!(client.events.activated, focused);
                    assert_eq!(
                        client.events.key_edges,
                        expected,
                        "第二批事件 {}，客户端 {index}",
                        char::from(follow_up)
                    );
                }
                assert_eq!(clock.last_frame.is_some(), follow_up == b'x');
                // 事件源、各客户端的私有连接和窗口角色随每个用例一并释放。
            }
        }

        #[test]
        fn split_focus_routes_keys_only_to_visible_clients() {
            // 准备四个独立客户端，按入场顺序各占一格，保留角色句柄测试主动关闭。
            let (mut display, mut state) = server();
            alt(&mut state, XKB_KEY_G);
            let mut clients = Vec::new();
            let mut windows = Vec::new();
            for _ in 0..4 {
                let mut client = TestClient::connect(&mut display, &mut state);
                client
                    .events
                    .seat
                    .as_ref()
                    .unwrap()
                    .get_keyboard(&client.queue.handle(), ());
                windows.push(client.open_window(&mut display, &mut state));
                client.pump(&mut display, &mut state);
                clients.push(client);
            }

            // 原缺陷在这里把 x 送给第 3/4 格。第 2 格切分屏时仍可见，必须保留。
            for (key, before, after) in [(XKB_KEY_3, 2, 0), (XKB_KEY_4, 3, 0), (XKB_KEY_2, 1, 1)] {
                alt(&mut state, XKB_KEY_G);
                alt(&mut state, key);
                assert_key_target(&mut display, &mut state, &mut clients, Some(before));
                alt(&mut state, XKB_KEY_S);
                assert_key_target(&mut display, &mut state, &mut clients, Some(after));
                assert_eq!(state.core.compositor.focus.slot as usize, after);
            }

            // 关掉可见窗口，留下两个隐藏客户端。焦点不可回落到隐藏格，恢复宿主焦点也一样。
            windows[1].destroy();
            clients[1].pump(&mut display, &mut state);
            assert_key_target(&mut display, &mut state, &mut clients, Some(0));
            windows[0].destroy();
            clients[0].pump(&mut display, &mut state);
            state.clear_host_focus();
            state.restore_host_focus();
            assert_key_target(&mut display, &mut state, &mut clients, None);
            assert!(state.core.compositor.focus.window.is_none());
            assert!(state.seat.get_keyboard().unwrap().current_focus().is_none());

            // 切回四宫格后按固定顺序选中第 3 格。其余角色和 socketpair 随作用域释放。
            alt(&mut state, XKB_KEY_G);
            assert_key_target(&mut display, &mut state, &mut clients, Some(2));
        }

        #[test]
        fn split_hidden_requests_do_not_displace_the_visible_second_window() {
            // 两格均有窗口时打开第三个窗口，再显式请求一个不可见槽位。
            let (mut display, mut state) = server();
            alt(&mut state, XKB_KEY_S);
            let mut clients = Vec::new();
            for i in 0..3 {
                let mut client = TestClient::connect(&mut display, &mut state);
                client
                    .events
                    .seat
                    .as_ref()
                    .unwrap()
                    .get_keyboard(&client.queue.handle(), ());
                client.open_window(&mut display, &mut state);
                client.pump(&mut display, &mut state);
                clients.push(client);
                assert_key_target(&mut display, &mut state, &mut clients, Some(i.min(1)));
            }
            alt(&mut state, XKB_KEY_3);
            assert_key_target(&mut display, &mut state, &mut clients, Some(1));
            // 四宫格允许显式切入第 3 格，不能把可用的导航也拦住。
            alt(&mut state, XKB_KEY_G);
            alt(&mut state, XKB_KEY_3);
            assert_key_target(&mut display, &mut state, &mut clients, Some(2));
        }

        #[test]
        fn committed_window_geometry_maps_hover_drag_and_stationary_pointer() {
            // 准备带阴影的真实 SHM 顶层，源与槽位不同大，暴露只平移、不缩放的错误。
            let (mut display, mut state) = server();
            let mut client = TestClient::connect(&mut display, &mut state);
            let qh = client.queue.handle();
            client.events.seat.as_ref().unwrap().get_pointer(&qh, ());
            let (surface, xdg) = client.xdg_surface();
            let _window = xdg.get_toplevel(&qh, ());
            surface.commit();
            client.pump(&mut display, &mut state);
            xdg.set_window_geometry(18, 16, 320, 200);
            client.attach_shm(&surface, 356, 236);
            client.pump_accepted_image(&mut display, &mut state);
            let rect = state.current_placements()[0].2;
            let point = |x: f64, y: f64| {
                Point::from((
                    rect.x as f64 + x * rect.width as f64,
                    rect.y as f64 + y * rect.height as f64,
                ))
            };
            let pointer = state.seat.get_pointer().unwrap();
            let click = |state: &mut NestedCompositor, value| {
                pointer.button(
                    state,
                    &ButtonEvent {
                        button: BTN_LEFT,
                        state: value,
                        serial: SERIAL_COUNTER.next_serial(),
                        time: 1,
                    },
                );
                pointer.frame(state);
            };

            // 客户端收到的是 surface 局部坐标。隐式抓取不得把缩放退回成 1:1。
            state.move_pointer(point(0.25, 0.25), 1);
            client.pump(&mut display, &mut state);
            assert_eq!(client.events.pointer_position, Some((98., 66.)));
            click(&mut state, ButtonState::Pressed);
            state.move_pointer(point(0.75, 0.75), 2);
            client.pump(&mut display, &mut state);
            assert_eq!(client.events.pointer_position, Some((258., 166.)));
            click(&mut state, ButtonState::Released);

            // 指针不动，只提交窗口几何。新旧 origin 与 size 都必须参与下一次命中。
            xdg.set_window_geometry(12, 10, 300, 180);
            surface.commit();
            client.pump(&mut display, &mut state);
            assert_eq!(client.events.pointer_position, Some((237., 145.)));
            // scale 与 transform 在同一份提交生效，缺省取变换后完整逻辑边界与几何的交集。
            surface.set_buffer_scale(2);
            surface.set_buffer_transform(wayland_client::protocol::wl_output::Transform::_90);
            xdg.set_window_geometry(8, 10, 108, 160);
            surface.commit();
            client.pump(&mut display, &mut state);
            assert_eq!(client.events.pointer_position, Some((89., 130.)));
        }

        #[test]
        fn only_the_hovered_root_receives_motion_for_geometry_changes() {
            // 两个独立客户端分屏。鼠标停在 A 的中心，只有 B 改变客户区。
            let (mut display, mut state) = server();
            alt(&mut state, XKB_KEY_S);
            let mut clients = Vec::new();
            let mut roles = Vec::new();
            for _ in 0..2 {
                let mut client = TestClient::connect(&mut display, &mut state);
                let qh = client.queue.handle();
                client.events.seat.as_ref().unwrap().get_pointer(&qh, ());
                let (surface, shell) = client.xdg_surface();
                let top = shell.get_toplevel(&qh, ());
                surface.commit();
                client.pump(&mut display, &mut state);
                client.attach_shm(&surface, 320, 240);
                client.pump_accepted_image(&mut display, &mut state);
                clients.push(client);
                roles.push((surface, shell, top));
            }
            state.move_pointer((200., 300.).into(), 1);
            clients[0].pump(&mut display, &mut state);
            assert_eq!(clients[0].events.pointer_position, Some((160., 120.)));
            let before = clients[0].events.pointer_motions;
            for x in 1..=12 {
                roles[1].1.set_window_geometry(x, 10, 200, 160);
                roles[1].0.commit();
                clients[1].pump(&mut display, &mut state);
                clients[0].pump(&mut display, &mut state);
            }
            assert_eq!(
                clients[0].events.pointer_motions, before,
                "B 更新几何不应给 A 发送重复移动"
            );
            // A 改几何时，静止指针的局部坐标必须仍能跟随更新。
            roles[0].1.set_window_geometry(16, 10, 200, 160);
            roles[0].0.commit();
            clients[0].pump(&mut display, &mut state);
            assert_eq!(clients[0].events.pointer_motions, before + 1);
            assert_eq!(clients[0].events.pointer_position, Some((116., 90.)));
        }

        #[test]
        fn stationary_pointer_follows_layout_before_next_click() {
            // 指针落在左下角。分屏后不移动，下一次按键不能投递到已隐藏的第 3 格。
            let (mut display, mut state) = server();
            alt(&mut state, XKB_KEY_G);
            let mut clients = Vec::new();
            for _ in 0..4 {
                let mut client = TestClient::connect(&mut display, &mut state);
                client
                    .events
                    .seat
                    .as_ref()
                    .unwrap()
                    .get_pointer(&client.queue.handle(), ());
                client.open_window(&mut display, &mut state);
                client.pump(&mut display, &mut state);
                clients.push(client);
            }
            state.pointer_location = (180.0, 450.0).into();
            state.sync_pointer_focus();
            let pointer = state.seat.get_pointer().unwrap();
            assert_eq!(
                pointer.current_focus().unwrap().client().unwrap().id(),
                clients[2].server_id
            );
            alt(&mut state, XKB_KEY_S);
            for button_state in [ButtonState::Pressed, ButtonState::Released] {
                pointer.button(
                    &mut state,
                    &ButtonEvent {
                        button: 0x110,
                        state: button_state,
                        serial: SERIAL_COUNTER.next_serial(),
                        time: 1,
                    },
                );
                pointer.frame(&mut state);
            }
            let observed: Vec<_> = clients
                .iter_mut()
                .map(|c| {
                    c.pump(&mut display, &mut state);
                    c.events.pointer_presses
                })
                .collect();
            assert_eq!(observed, [1, 0, 0, 0]);
        }

        #[test]
        fn alt_q_requests_close_only_from_focus_and_waits_for_destroy() {
            let (mut display, mut state) = server();
            let mut first = TestClient::connect(&mut display, &mut state);
            first.open_window(&mut display, &mut state);
            first.pump(&mut display, &mut state);
            let mut second = TestClient::connect(&mut display, &mut state);
            let window = second.open_window(&mut display, &mut state);
            second.pump(&mut display, &mut state);
            let focused = state.core.compositor.focus.window.unwrap();

            // 客户端可推迟响应 close；按下/释放 Q 后应只收到一个事件，窗口仍存活。
            state.handle_compositor_shortcut(XKB_KEY_ALT_L, KeyState::Pressed);
            assert!(state.handle_compositor_shortcut(XKB_KEY_Q, KeyState::Pressed));
            assert!(state.handle_compositor_shortcut(XKB_KEY_Q, KeyState::Released));
            second.pump(&mut display, &mut state);
            first.pump(&mut display, &mut state);
            assert_eq!((first.events.closes, second.events.closes), (0, 1));
            assert!(state.core.registry.is_alive(focused));
            assert!(state.windows.contains_key(&focused));

            // 客户端主动销毁角色后由同一 destroy 回调释放映射并写入 tombstone。
            window.destroy();
            second.pump(&mut display, &mut state);
            assert!(!state.core.registry.is_alive(focused));
            assert_eq!(state.windows.len(), 1);
            assert!(!state.surface_to_window.values().any(|id| *id == focused));
            assert!(!state.toplevel_to_window.values().any(|id| *id == focused));
        }

        #[cfg(feature = "smithay-session")]
        #[test]
        fn direct_mode_and_animation_follow_a_same_size_refresh_change() {
            let (_display, state) = server();
            let mut clock = SceneClock::new();
            assert_eq!(state.output.current_mode().unwrap().refresh, 60_000);
            for (reported, refresh, ns) in [
                (Some(59_940), 59_940, 16_683_350),
                (Some(120_000), 120_000, 8_333_333),
                (None, 0, 16_666_666),
            ] {
                clock.sync_direct_mode(&state, reported);
                let mode = state.output.current_mode().unwrap();
                assert_eq!(mode.size, (800, 600).into());
                assert_eq!(mode.refresh, refresh);
                assert_eq!(state.output.modes(), vec![mode]);
                assert_eq!(state.output.preferred_mode(), Some(mode));
                assert_eq!(clock.frame_interval, Duration::from_nanos(ns));
            }
        }

        #[test]
        fn resize_keeps_only_the_current_host_mode_and_ignores_repeats() {
            let (_display, mut state) = server();
            state.resize_host((1200, 800).into());
            state.resize_host((0, 0).into());

            // 宿主最小化时，Core 与输出 mode 都使用合法的最小尺寸。
            let mode = state.output.current_mode().unwrap();
            assert_eq!(mode.size, (1, 1).into());
            assert_eq!(state.output.preferred_mode(), Some(mode));
            assert_eq!(state.output.modes(), vec![mode]);
            assert_eq!(
                state.core.compositor.current_output_size(),
                OutputSize {
                    width: 1,
                    height: 1
                }
            );

            state.needs_redraw = false;
            state.resize_host((1, 1).into());
            assert!(!state.needs_redraw);
        }

        #[test]
        fn resize_configures_visible_and_hidden_toplevels() {
            let (mut display, mut state) = server();
            state
                .core
                .compositor
                .current_workspace_mut()
                .unwrap()
                .layout = LayoutMode::Fullscreen;
            let mut first = TestClient::connect(&mut display, &mut state);
            first.open_window(&mut display, &mut state);
            first.pump(&mut display, &mut state);
            let mut second = TestClient::connect(&mut display, &mut state);
            second.open_window(&mut display, &mut state);
            second.pump(&mut display, &mut state);

            // 全屏布局中第一个窗口已隐藏；两端都应看到扣除间距后的新尺寸。
            state.resize_host((1000, 700).into());
            first.pump(&mut display, &mut state);
            second.pump(&mut display, &mut state);
            let gap = 2 * state.config.theme.slot_gap_px as i32;
            let expected = (1000 - gap, 700 - gap);
            assert_eq!(second.events.sizes.last(), Some(&expected));
            assert_eq!(first.events.sizes.last(), Some(&expected));
            assert_eq!(
                state.output.current_mode().unwrap().size,
                (1000, 700).into()
            );
            assert_eq!(
                state.core.compositor.current_output_size(),
                OutputSize {
                    width: 1000,
                    height: 700
                }
            );
        }

        #[test]
        fn clipboard_transfers_bytes_after_keyboard_focus_changes_client() {
            let (mut display, mut state) = server();
            let mut first = TestClient::connect(&mut display, &mut state);
            let device = first.bind_data_device();
            first.open_window(&mut display, &mut state);
            first.pump(&mut display, &mut state);
            let source = first
                .events
                .manager
                .as_ref()
                .unwrap()
                .create_data_source(&first.queue.handle(), ());
            source.offer(MIME.into());
            device.set_selection(Some(&source), first.events.enter_serial.unwrap());
            first.pump(&mut display, &mut state);

            // 第二个连接取得键盘焦点后，用自己的 offer 和 fd 读取第一个连接写出的字节。
            let mut second = TestClient::connect(&mut display, &mut state);
            second.bind_data_device();
            second.open_window(&mut display, &mut state);
            second.pump(&mut display, &mut state);
            let offer = second
                .events
                .selection
                .as_ref()
                .expect("聚焦客户端应收到剪贴板 offer");
            let (mut reader, writer) = UnixStream::pair().unwrap();
            offer.receive(MIME.into(), writer.as_fd());
            drop(writer);
            second.pump(&mut display, &mut state);
            first.pump(&mut display, &mut state);
            reader.set_nonblocking(true).unwrap();
            let mut received = Vec::new();
            reader.read_to_end(&mut received).unwrap();
            assert_eq!(received, TEXT);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::core::session::{
            SessionFocus, SessionLayoutMode, SessionSlot, SessionSlotContent, SessionWorkspace,
        };
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};

        use smithay::backend::input::AxisSource;

        struct TempFileGuard(PathBuf);

        impl TempFileGuard {
            fn new(label: &str) -> Self {
                static SEQ: AtomicU64 = AtomicU64::new(0);
                let nanos = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .expect("clock after epoch")
                    .as_nanos();
                let seq = SEQ.fetch_add(1, Ordering::Relaxed);
                Self(std::env::temp_dir().join(format!(
                    "sky-mirror-nested-test-{label}-{}-{nanos}-{seq}.json",
                    std::process::id()
                )))
            }
        }

        impl Drop for TempFileGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        #[cfg(feature = "smithay-session")]
        #[test]
        fn nested_clear_preserves_gl_state_and_matches_the_composited_image()
        -> Result<(), Box<dyn std::error::Error>> {
            use crate::direct::Offscreen;

            Offscreen::test_with_software_egl(|| {
                // 独立子进程独占上下文。先覆盖旧画面，防止漏清时读回上一轮的正确像素。
                let size = (7, 5).into();
                let full = Rectangle::from_size(size);
                let mut output = Offscreen::new(size)?;
                for bg in [
                    Color32F::new(0.0, 0.0, 0.0, 1.0),
                    Color32F::new(0.125, 0.25, 0.375, 0.5),
                    Color32F::new(1.0, 0.5, 0.0, 1.0),
                ] {
                    let mut render = |native| -> Result<Vec<u8>, Box<dyn std::error::Error>> {
                        let image = output.draw(|renderer, target| {
                            let mut frame = renderer.render(target, size, Transform::Flipped180)?;
                            frame.clear(Color32F::new(0.0, 1.0, 1.0, 1.0), &[full])?;
                            if native {
                                // 原先的整屏矩形会绑定纯色着色器。清屏不应选择着色器或留下新清屏色。
                                frame.with_context(|gl| {
                                    // SAFETY: 本线程仍持有该离屏帧，0 表示解除程序绑定。
                                    unsafe {
                                        gl.UseProgram(0);
                                        gl.ClearColor(0.25, 0.5, 0.75, 1.0);
                                    }
                                })?;
                            }
                            clear_output(&mut frame, bg, full, native)?;
                            if native {
                                frame.with_context(|gl| {
                                    let mut program = -1;
                                    let mut color = [0.0; 4];
                                    // SAFETY: 查询分别写一个整数和四个浮点数，存储只在本次调用内借用。
                                    unsafe {
                                        gl.GetIntegerv(ffi::CURRENT_PROGRAM, &mut program);
                                        gl.GetFloatv(ffi::COLOR_CLEAR_VALUE, color.as_mut_ptr());
                                    }
                                    assert_eq!(program, 0, "清屏不应绑定绘制程序");
                                    assert_eq!(color, [0.25, 0.5, 0.75, 1.0]);
                                })?;
                            }
                            // 用半透明覆盖层同时检查后续混合和没有被覆盖的四周。
                            let rect = Rectangle::new((1, 1).into(), (4, 2).into());
                            frame.draw_solid(
                                rect,
                                &[Rectangle::from_size(rect.size)],
                                Color32F::new(0.0, 0.25, 0.0, 0.25),
                            )?;
                            let _ = frame.finish()?;
                            Ok(())
                        })?;
                        Ok(image.pixels.to_vec())
                    };
                    assert_eq!(render(false)?, render(true)?);
                }
                Ok(())
            })
        }

        #[test]
        fn focused_placement_uses_visible_fullscreen_fallback() {
            let placements = vec![(
                2,
                77,
                Rect {
                    x: 0,
                    y: 0,
                    width: 10,
                    height: 10,
                },
            )];
            assert_eq!(focused_placement_slot(&placements, None, 0), Some(2));
            assert_eq!(focused_placement_slot(&placements, Some(77), 0), Some(2));
        }

        #[test]
        fn hot_reload_theme_sync_resolves_builtin_and_custom_origins() {
            assert_eq!(
                preset_for_theme(ThemePreset::Aurora.to_theme()),
                ThemePreset::Aurora
            );
            assert_eq!(
                preset_for_theme(ThemeConfig::default()),
                ThemePreset::NightGlass
            );
        }

        #[test]
        fn scroll_shortcut_and_client_axes() {
            // Alt 纵向滚动按符号翻页；普通滚动以及纯横向滚动走指针帧。
            assert_eq!(
                scroll_flip_direction(true, 120.0),
                Some(StackCycleDirection::Next)
            );
            assert_eq!(
                scroll_flip_direction(true, -0.5),
                Some(StackCycleDirection::Prev)
            );
            assert_eq!(scroll_flip_direction(true, 0.0), None);
            assert_eq!(scroll_flip_direction(false, 120.0), None);

            // Winit 的按格滚动只有 v120；两个轴都必须同时有可供老客户端读取的位移。
            let frame = AxisFrame::new(17).source(AxisSource::Wheel);
            let frame = with_pointer_axis(frame, Axis::Horizontal, None, Some(-60.0));
            let frame = with_pointer_axis(frame, Axis::Vertical, None, Some(120.0));
            assert_eq!(frame.axis, (-7.5, 15.0));
            assert_eq!(frame.v120, Some((-60, 120)));

            let frame = AxisFrame::new(19).source(AxisSource::Continuous);
            let frame = with_pointer_axis(frame, Axis::Vertical, Some(-2.75), None);
            assert_eq!(frame.axis, (0.0, -2.75));
            assert_eq!(frame.v120, None);
        }

        #[test]
        fn help_keycode_is_alt_only_consumed_by_compositor() {
            assert_eq!(XKB_KEY_SLASH, 61);
        }

        #[test]
        fn destroyed_buffer_cleanup_matches_only_the_pending_object_identity() {
            let destroyed = ObjectId::null();
            assert!(destroyed_buffer_matches_pending_id(
                Some(&destroyed),
                &destroyed,
            ));
            assert!(!destroyed_buffer_matches_pending_id(None, &destroyed));
        }

        #[test]
        fn modifier_state_keeps_left_and_right_keys_independent() {
            let mut modifiers = ModifierState::default();
            modifiers.update(XKB_KEY_ALT_L, KeyState::Pressed);
            modifiers.update(XKB_KEY_ALT_R, KeyState::Pressed);
            modifiers.update(XKB_KEY_ALT_L, KeyState::Released);
            assert!(modifiers.alt());
            modifiers.update(XKB_KEY_ALT_R, KeyState::Released);
            assert!(!modifiers.alt());

            modifiers.update(XKB_KEY_SHIFT_L, KeyState::Pressed);
            modifiers.update(XKB_KEY_SHIFT_R, KeyState::Pressed);
            modifiers.update(XKB_KEY_SHIFT_L, KeyState::Released);
            assert!(modifiers.shift());

            modifiers.update(XKB_KEY_CTRL_L, KeyState::Pressed);
            modifiers.update(XKB_KEY_CTRL_R, KeyState::Pressed);
            modifiers.update(XKB_KEY_CTRL_L, KeyState::Released);
            assert!(modifiers.ctrl());
            modifiers.update(XKB_KEY_CTRL_R, KeyState::Released);
            assert!(!modifiers.ctrl());

            modifiers.update(XKB_KEY_SUPER_L, KeyState::Pressed);
            modifiers.update(XKB_KEY_SUPER_R, KeyState::Pressed);
            modifiers.update(XKB_KEY_SUPER_L, KeyState::Released);
            assert!(modifiers.super_key());
            modifiers.update(XKB_KEY_SUPER_R, KeyState::Released);
            assert!(!modifiers.super_key());
        }

        #[test]
        fn focus_loss_clears_all_modifiers_and_consumed_shortcuts() {
            let mut modifiers = ModifierState::default();
            modifiers.update(XKB_KEY_ALT_L, KeyState::Pressed);
            modifiers.update(XKB_KEY_CTRL_L, KeyState::Pressed);
            modifiers.update(XKB_KEY_SUPER_L, KeyState::Pressed);
            let mut consumed = HashSet::from([XKB_KEY_SLASH]);
            clear_input_state_values(&mut modifiers, &mut consumed);
            assert!(!modifiers.alt());
            assert!(!modifiers.ctrl());
            assert!(!modifiers.super_key());
            assert!(consumed.is_empty());
        }

        #[test]
        fn help_shortcut_requires_exact_alt_and_consumes_release() {
            assert!(help_shortcut_allowed(true, false, false, false));
            assert!(!help_shortcut_allowed(true, true, false, false));
            assert!(!help_shortcut_allowed(true, false, true, false));
            assert!(!help_shortcut_allowed(true, false, false, true));
            assert!(shortcut_release_is_consumed(
                &mut HashSet::from([XKB_KEY_SLASH]),
                XKB_KEY_SLASH
            ));
            assert!(!shortcut_release_is_consumed(
                &mut HashSet::new(),
                XKB_KEY_SLASH
            ));

            // 每个合成器快捷键都必须消费匹配的释放事件，避免客户端只收到释放而没有按下。
            let mut consumed = HashSet::from([XKB_KEY_1]);
            assert!(shortcut_release_is_consumed(&mut consumed, XKB_KEY_1));
            assert!(consumed.is_empty());
        }

        #[test]
        fn divider_drag_requires_left_press_and_matching_release() {
            // 准备：分割线拖拽只允许 Linux input event 的左键 BTN_LEFT 建立 owner。
            assert!(divider_press_allowed(BTN_LEFT));
            assert!(!divider_press_allowed(BTN_LEFT + 1));

            // 执行：释放事件必须匹配建立拖拽的同一个 button code。
            assert!(divider_release_owned(Some(BTN_LEFT), BTN_LEFT));
            assert!(!divider_release_owned(Some(BTN_LEFT), BTN_LEFT + 1));
            assert!(!divider_release_owned(None, BTN_LEFT));
        }

        #[test]
        fn pointer_hit_uses_half_open_window_bounds() {
            let rect = Rect {
                x: 10,
                y: 20,
                width: 30,
                height: 40,
            };

            // 准备：槽位矩形左上角包含，右下角排除。
            assert!(pointer_point_in_rect((10.0, 20.0).into(), rect));
            assert!(pointer_point_in_rect((39.999, 59.999).into(), rect));
            // 执行：边界点不能同时命中相邻槽位或已结束的 surface。
            assert!(!pointer_point_in_rect((40.0, 30.0).into(), rect));
            assert!(!pointer_point_in_rect((20.0, 60.0).into(), rect));
            assert!(!pointer_point_in_rect((f64::NAN, 20.0).into(), rect));
        }

        #[test]
        fn focused_decoration_stays_outside_client_pixels() {
            let output = OutputSize {
                width: 120,
                height: 90,
            };
            for (x, y) in [(15, 12), (0, 0), (-4, 38), (119, 89)] {
                let slot = Rect {
                    x,
                    y,
                    width: 80,
                    height: 60,
                };
                let rect = rect_to_anim(slot);
                let client = Rectangle::new((x, y).into(), (80, 60).into());
                // 走实际的裁剪、取整路径，检查整个内容区，包含中心和紧贴四条边的像素。
                let border = outer_frame_edges(rect, 0.0, 2.0);
                let glow = focus_glow_layers_rect(slot, true, 1.0, 2);
                for edge in border.into_iter().chain(glow.into_iter().flatten()) {
                    if let Some(visible) = overlay_rectangle(edge, output) {
                        assert!(!client.overlaps(visible), "{client:?} overlaps {visible:?}");
                    }
                }
            }
        }

        #[test]
        fn overlay_color_premultiplies_rgb_with_effective_alpha() {
            let base = RgbaColor {
                r: 1.0,
                g: 0.5,
                b: 0.25,
                a: 0.5,
            };
            assert_eq!(
                overlay_color(base, 0.5).components(),
                [0.25, 0.125, 0.0625, 0.25]
            );
        }

        #[test]
        fn rounded_overlay_rectangle_stays_inside_output_and_rejects_empty_size() {
            let output = OutputSize {
                width: 100,
                height: 80,
            };
            let rect = overlay_rectangle(OverlayRect::new(0.6, 0.6, 99.4, 79.4), output)
                .expect("positive clipped rectangle");
            assert!(rect.loc.x >= 0 && rect.loc.y >= 0);
            assert!(rect.loc.x + rect.size.w <= output.width as i32);
            assert!(rect.loc.y + rect.size.h <= output.height as i32);
            assert!(overlay_rectangle(OverlayRect::new(10.0, 10.0, 0.4, 0.4), output).is_none());
        }

        #[test]
        fn default_session_path_prefers_xdg_then_home() {
            assert_eq!(
                default_session_path_from_env(
                    Some(OsStr::new("/tmp/xdg")),
                    Some(OsStr::new("/home/alice")),
                    None,
                ),
                PathBuf::from("/tmp/xdg/sky-mirror/session.json")
            );
            assert_eq!(
                default_session_path_from_env(
                    Some(OsStr::new("")),
                    Some(OsStr::new("/home/alice")),
                    None,
                ),
                PathBuf::from("/home/alice/.config/sky-mirror/session.json")
            );
            assert_eq!(
                default_session_path_from_env(None, None, None),
                PathBuf::from(".config/sky-mirror/session.json")
            );
        }

        #[test]
        fn sanitize_session_drops_non_live_windows_and_preserves_layouts() {
            let session = SessionState {
                current_workspace: 1,
                focus: SessionFocus {
                    workspace: 1,
                    slot: 2,
                    window: Some(99),
                },
                workspaces: vec![
                    SessionWorkspace {
                        id: 0,
                        layout: SessionLayoutMode::Split,
                        split_ratio: 0.65,
                        slots: vec![
                            SessionSlot {
                                id: 0,
                                content: SessionSlotContent::Single(10),
                            },
                            SessionSlot {
                                id: 1,
                                content: SessionSlotContent::Stack {
                                    windows: vec![11, 12, 13],
                                    active: 1,
                                },
                            },
                        ],
                    },
                    SessionWorkspace {
                        id: 1,
                        layout: SessionLayoutMode::Grid,
                        split_ratio: 0.4,
                        slots: vec![SessionSlot {
                            id: 2,
                            content: SessionSlotContent::Single(99),
                        }],
                    },
                ],
                next_window_id: 100,
            };

            let sanitized = sanitize_session_for_live_windows(&session, |_| false)
                .expect("non-empty workspaces should sanitize");
            assert_eq!(sanitized.current_workspace, 1);
            assert_eq!(sanitized.focus.window, None);
            assert_eq!(sanitized.kept_windows, 0);
            assert_eq!(sanitized.dropped_windows, 5);
            assert_eq!(sanitized.workspaces.len(), 2);
            assert_eq!(sanitized.workspaces[0].layout, LayoutMode::Split);
            assert!((sanitized.workspaces[0].effective_split_ratio() - 0.65).abs() < 1e-6);
            assert_eq!(sanitized.workspaces[1].layout, LayoutMode::Grid);
            assert!(sanitized.workspaces[0].window_ids().is_empty());
            assert!(sanitized.workspaces[1].window_ids().is_empty());

            // Verify partial live window filtering preserves live stack members cleanly.
            let partial = sanitize_session_for_live_windows(&session, |id| id == 11 || id == 13)
                .expect("partial live windows");
            assert_eq!(partial.kept_windows, 2);
            assert_eq!(partial.dropped_windows, 3);
            assert_eq!(partial.workspaces[0].window_ids(), vec![11, 13]);
        }

        #[test]
        fn config_poll_handles_valid_reload_and_error_dedup() {
            let guard = TempFileGuard::new("config");
            let path = &guard.0;
            let mut watcher = ConfigFileWatcher::load(path);
            let mut last_state = None;

            // Missing initially -> returns None, deduplicates repeated Missing.
            assert!(process_config_poll(path, &mut watcher, &mut last_state).is_none());
            assert_eq!(last_state, Some(ConfigFileState::Missing));
            assert!(process_config_poll(path, &mut watcher, &mut last_state).is_none());

            // Valid write -> returns Reloaded config.
            std::fs::write(path, r#"{"default_split_ratio": 0.62}"#).expect("write valid");
            let reloaded = process_config_poll(path, &mut watcher, &mut last_state)
                .expect("valid write should trigger reload");
            assert!((reloaded.default_split_ratio - 0.62).abs() < 1e-6);
            assert_eq!(last_state, Some(ConfigFileState::Reloaded));

            // Invalid JSON -> keeps old config in watcher, does not return new config.
            std::fs::write(path, "{not-valid-json").expect("write invalid");
            assert!(process_config_poll(path, &mut watcher, &mut last_state).is_none());
            assert!(matches!(last_state, Some(ConfigFileState::Invalid { .. })));
            assert!((watcher.config().default_split_ratio - 0.62).abs() < 1e-6);
        }

        #[test]
        fn sanitize_session_clamps_near_max_next_window_id_for_consecutive_allocations() {
            for near_max in [WindowId::MAX, WindowId::MAX - 1] {
                let session = SessionState {
                    current_workspace: 0,
                    focus: SessionFocus {
                        workspace: 0,
                        slot: 0,
                        window: None,
                    },
                    workspaces: vec![SessionWorkspace {
                        id: 0,
                        layout: SessionLayoutMode::Fullscreen,
                        split_ratio: 0.5,
                        slots: vec![],
                    }],
                    next_window_id: near_max,
                };

                let sanitized = sanitize_session_for_live_windows(&session, |_| false)
                    .expect("valid workspace should sanitize");
                assert!(
                    sanitized.next_window_id <= WindowId::MAX - 2,
                    "restored next_window_id {} must leave room for multiple allocations",
                    sanitized.next_window_id
                );

                let mut state = State::new();
                let resolved_next = sanitized.next_window_id.max(state.registry.next_id());
                state.registry.set_next_id(resolved_next);

                // Two consecutive real allocations (both try_create_mock and create_mock)
                // must succeed without overflow or panic.
                let first = state
                    .registry
                    .try_create_mock()
                    .expect("first allocation after clamp must succeed");
                let second = state.registry.create_mock();
                assert_ne!(first, second);
            }

            // Restoring a smaller next_window_id must not lower existing registry.next_id().
            let smaller_session = SessionState {
                current_workspace: 0,
                focus: SessionFocus {
                    workspace: 0,
                    slot: 0,
                    window: None,
                },
                workspaces: vec![SessionWorkspace {
                    id: 0,
                    layout: SessionLayoutMode::Fullscreen,
                    split_ratio: 0.5,
                    slots: vec![],
                }],
                next_window_id: 2,
            };
            let smaller_sanitized = sanitize_session_for_live_windows(&smaller_session, |_| false)
                .expect("valid workspace should sanitize");
            let mut high_state = State::new();
            high_state.registry.set_next_id(50);
            let preserved_next = smaller_sanitized
                .next_window_id
                .max(high_state.registry.next_id());
            assert_eq!(preserved_next, 50);
        }

        #[test]
        fn configure_decisions_clear_activated_when_leaving_placements_and_avoid_redundant_send() {
            // 1. Old focused window that left placements must get activated=false configure.
            let stale_hidden = decide_window_configure(Some((800, 600)), Some(true), None, false);
            assert_eq!(
                stale_hidden,
                Some(WindowConfigureDecision {
                    size: Some((800, 600)),
                    activated: false,
                })
            );

            // 2. Hidden window already unactivated must not be re-configured.
            assert_eq!(
                decide_window_configure(Some((800, 600)), Some(false), None, false),
                None
            );

            // 3. Focused window with unchanged size and activated=true must not re-configure.
            assert_eq!(
                decide_window_configure(Some((800, 600)), Some(true), Some((800, 600)), true,),
                None
            );

            // 4. Placed window losing focus with unchanged size must unset activated.
            assert_eq!(
                decide_window_configure(Some((800, 600)), Some(true), Some((800, 600)), false,),
                Some(WindowConfigureDecision {
                    size: Some((800, 600)),
                    activated: false,
                })
            );
        }

        #[test]
        fn pending_spawn_clears_on_failure_exit_timeout_and_isolates_unrelated_clients() {
            let now = Instant::now();
            let mut pending: Option<PendingSpawn> = None;

            // Seed a valid pending spawn first.
            apply_spawn_attempt(&mut pending, Some(2), Some((4242, None)), now);
            assert!(pending.is_some());

            // Failed or empty spawn must clear previous pending slot!
            apply_spawn_attempt(&mut pending, Some(1), None, now + Duration::from_millis(10));
            assert!(pending.is_none());

            // Seed again for client PID isolation & timeout tests.
            apply_spawn_attempt(&mut pending, Some(3), Some((5001, None)), now);
            // Different client PID must not consume slot 3.
            assert_eq!(
                resolve_pending_spawn_slot(
                    &mut pending,
                    Some(9999),
                    now + Duration::from_millis(50)
                ),
                None
            );
            assert!(pending.is_some());

            // Missing client PID (None) must NOT consume slot 3 and must preserve pending.
            assert_eq!(
                resolve_pending_spawn_slot(&mut pending, None, now + Duration::from_millis(55)),
                None
            );
            assert!(pending.is_some());

            // Matching client PID consumes slot 3.
            assert_eq!(
                resolve_pending_spawn_slot(
                    &mut pending,
                    Some(5001),
                    now + Duration::from_millis(60)
                ),
                Some(3)
            );
            assert!(pending.is_none());

            // Expired pending spawn must be cleared and not move any window.
            apply_spawn_attempt(&mut pending, Some(1), Some((5002, None)), now);
            assert_eq!(
                resolve_pending_spawn_slot(&mut pending, Some(5002), now + Duration::from_secs(10)),
                None
            );
            assert!(pending.is_none());

            // Spawned child that already exited without opening a toplevel clears pending.
            let mut exited_child = Command::new("true").spawn().expect("spawn true");
            let _ = exited_child.wait();
            let exited_pid = exited_child.id();
            apply_spawn_attempt(
                &mut pending,
                Some(2),
                Some((exited_pid, Some(exited_child))),
                now,
            );
            assert_eq!(
                resolve_pending_spawn_slot(
                    &mut pending,
                    Some(exited_pid),
                    now + Duration::from_millis(20),
                ),
                None
            );
            assert!(pending.is_none());
        }

        #[test]
        fn pending_spawn_cleanup_kills_and_reaps_unmatched_child() {
            let child = Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("sleep child must start");
            let pid = child.id();
            let mut pending = Some(PendingSpawn {
                slot: Some(0),
                pid,
                child: Some(child),
                created_at: Instant::now(),
            });

            cleanup_pending_spawn(&mut pending);

            assert!(pending.is_none());
            let status = Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(std::process::Stdio::null())
                .status()
                .expect("kill -0 must run");
            assert!(!status.success(), "pending child {pid} must be reaped");
        }

        #[test]
        fn sanitize_session_deduplicates_live_window_ids_across_slots_and_updates_focus() {
            let session = SessionState {
                current_workspace: 1,
                focus: SessionFocus {
                    workspace: 1,
                    slot: 1,
                    window: Some(10),
                },
                workspaces: vec![
                    SessionWorkspace {
                        id: 0,
                        layout: SessionLayoutMode::Split,
                        split_ratio: 0.5,
                        slots: vec![
                            SessionSlot {
                                id: 0,
                                content: SessionSlotContent::Single(10),
                            },
                            SessionSlot {
                                id: 1,
                                content: SessionSlotContent::Stack {
                                    windows: vec![10, 11, 10],
                                    active: 0,
                                },
                            },
                        ],
                    },
                    SessionWorkspace {
                        id: 1,
                        layout: SessionLayoutMode::Fullscreen,
                        split_ratio: 0.5,
                        slots: vec![
                            SessionSlot {
                                id: 0,
                                content: SessionSlotContent::Single(11),
                            },
                            SessionSlot {
                                id: 1,
                                content: SessionSlotContent::Single(10),
                            },
                        ],
                    },
                ],
                next_window_id: 20,
            };

            let sanitized = sanitize_session_for_live_windows(&session, |id| id == 10 || id == 11)
                .expect("non-empty workspaces should sanitize");
            assert_eq!(sanitized.kept_windows, 2);
            assert_eq!(sanitized.dropped_windows, 4);
            assert_eq!(sanitized.workspaces[0].window_ids(), vec![10, 11]);
            assert!(sanitized.workspaces[1].window_ids().is_empty());
            assert_eq!(sanitized.focus.window, None);
        }
    }
}

#[cfg(feature = "smithay-linux")]
fn main() {
    if let Err(err) = linux_nested::run() {
        eprintln!("[Sky Mirror] 运行失败: {err}");
        std::process::exit(1);
    }
}
