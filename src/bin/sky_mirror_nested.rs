//! Sky Mirror 交互式 Nested Wayland 合成器入口。
//!
//! 本入口将纯数据 `Core`（X/Y/Z 空间槽位与循环栈）、手机卡片叠动画引擎
//! `CardAnimationEngine`、暗夜玻璃主题配置 `SkyMirrorConfig` 与 Smithay 0.7
//! Winit/EGL/GLES 宿主窗口直接汇合，提供可持续运行的真实 Wayland 桌面体验。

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
}

#[cfg(feature = "smithay-linux")]
#[path = "sky_mirror_nested/host.rs"]
mod host;

#[cfg(feature = "smithay-linux")]
#[path = "sky_mirror_nested"]
mod linux_nested {
    mod popups;
    use std::{
        collections::{HashMap, HashSet},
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
                AbsolutePositionEvent, Axis, ButtonState, Event as _,
                InputEvent as SmithayInputEvent, KeyState, KeyboardKeyEvent, PointerAxisEvent,
                PointerButtonEvent,
            },
            renderer::{
                Color32F, Frame, ImportMemWl, Renderer,
                element::{Id, Kind, texture::TextureRenderElement},
                gles::{GlesRenderer, GlesTexture},
                utils::draw_render_elements,
            },
            winit::{self, WinitEvent},
        },
        input::{
            Seat, SeatHandler, SeatState,
            keyboard::{FilterResult, XkbConfig},
            pointer::{AxisFrame, ButtonEvent, MotionEvent},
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
                decoration::{XdgDecorationHandler, XdgDecorationState},
            },
            shm::{ShmHandler, ShmState},
        },
    };

    use crate::core::{
        action::{Action, StackCycleDirection},
        backend_event::{BackendEvent, BackendEventTranslator},
        card_animation::{
            AnimRect, CardAnimationEngine, CardFlipDirection, CardFlipStyle, compute_stack_dots,
        },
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
    }

    impl ClientData for NestedClientData {
        fn initialized(&self, _client_id: WlClientId) {}
        fn disconnected(&self, _client_id: WlClientId, _reason: DisconnectReason) {}
    }

    /// 单个已接入客户端窗口在合成器侧的运行时资源。
    struct ManagedWindow {
        window_id: WindowId,
        toplevel: ToplevelSurface,
        surface_id: ObjectId,
        pending_buffer: Option<WlBuffer>,
        // 仅表示此前显式提交了空挂载，不能从纹理或待导入缓冲是否为空推断。
        explicitly_unmapped: bool,
        texture: Option<GlesTexture>,
        last_buffer_error: Option<String>,
        pending_callbacks: Vec<WlCallback>,
        last_configured_size: Option<(i32, i32)>,
        last_configured_activated: Option<bool>,
        _client_id: Option<WlClientId>,
    }

    /// Sky Mirror Nested 合成器运行时状态。
    struct NestedCompositor {
        compositor_state: CompositorState,
        shm_state: ShmState,
        xdg_shell_state: XdgShellState,
        _xdg_decoration_state: XdgDecorationState,
        seat_state: SeatState<Self>,
        data_device_state: DataDeviceState,
        popups: popups::Popups,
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

        windows: HashMap<WindowId, ManagedWindow>,
        surface_to_window: HashMap<ObjectId, WindowId>,
        toplevel_to_window: HashMap<ObjectId, WindowId>,

        output_size: OutputSize,
        pointer_location: Point<f64, Logical>,
        modifiers: ModifierState,
        consumed_shortcuts: HashSet<u32>,
        help_visible: bool,
        last_scroll_flip: Option<Instant>,
        socket_name: String,
        needs_redraw: bool,
        should_quit: bool,
        start_time: Instant,
    }

    impl NestedCompositor {
        fn should_quit_after_dispatch(&mut self) -> Result<bool, Box<dyn std::error::Error>> {
            if self.should_quit {
                // 同批输入可能先于关闭排队。退出会跳过常规帧前发送，不等待客户端处理。
                self.flush_client_events()?;
            }
            Ok(self.should_quit)
        }

        fn flush_client_events(&mut self) -> Result<(), Box<dyn std::error::Error>> {
            self.display_handle
                .flush_clients()
                .map_err(|error| format!("发送 Wayland 事件失败: {error}").into())
        }

        fn new(
            display_handle: DisplayHandle,
            config: SkyMirrorConfig,
            socket_name: String,
            initial_size: OutputSize,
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
                "sky-mirror-nested-0".to_owned(),
                PhysicalProperties {
                    size: (0, 0).into(),
                    subpixel: Subpixel::Unknown,
                    make: "Sky Mirror".to_owned(),
                    model: "Nested Winit".to_owned(),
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
                config,
                anim: CardAnimationEngine::new(),
                windows: HashMap::new(),
                surface_to_window: HashMap::new(),
                toplevel_to_window: HashMap::new(),
                output_size: initial_size,
                pointer_location: (0.0, 0.0).into(),
                modifiers: ModifierState::default(),
                consumed_shortcuts: HashSet::new(),
                help_visible: false,
                last_scroll_flip: None,
                socket_name,
                needs_redraw: true,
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
            // 动态输出只有当前宿主尺寸可用，避免新绑定的客户端枚举到拖动途中的旧 mode。
            if let Some(old) = self.output.current_mode() {
                self.output.delete_mode(old);
            }
            let mode = Mode {
                size,
                refresh: 60_000,
            };
            self.output.set_preferred(mode);
            self.output
                .change_current_state(Some(mode), None, None, None);
            self.sync_layout_and_configure();
        }

        /// 计算某槽位扣除间距后的内容矩形。
        fn inset_rect(&self, rect: Rect) -> Rect {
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

        /// 计算当前工作区全部可见槽位布局。
        fn current_placements(&self) -> Vec<(u8, WindowId, Rect)> {
            self.core
                .compositor
                .current_layout(self.output_size)
                .into_iter()
                .map(|p| (p.slot, p.window, self.inset_rect(p.rect)))
                .collect()
        }

        /// 根据最新布局向所有受管窗口同步尺寸与 `Activated` 状态，并更新动画目标矩形。
        fn sync_layout_and_configure(&mut self) {
            if self.anim.is_animating() {
                self.anim
                    .retain_workspace_flips(self.core.compositor.current_workspace());
            }
            let size = self.core.compositor.current_output_size();
            // 只在输出尺寸变化时强制通知所有窗口。隐藏窗口先取输出内容区，
            // 重新可见时再由 placement 给出槽位的精确尺寸。
            let resized_bounds = (size != self.output_size).then(|| {
                let bounds = self.inset_rect(Rect {
                    x: 0,
                    y: 0,
                    width: size.width,
                    height: size.height,
                });
                (bounds.width as i32, bounds.height as i32)
            });
            self.output_size = size;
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
                .layout_with_visible_focus(size, previous);
            let focused_win = self.core.compositor.focus.window;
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
                    set_data_device_focus(&self.display_handle, &self.seat, None);
                }
            }
        }

        fn sync_pointer_focus(&mut self) {
            let location = self.pointer_location;
            let under = self
                .host_focused
                .then(|| self.surface_under(location))
                .flatten();
            if let Some(pointer) = self.seat.get_pointer() {
                let serial = SERIAL_COUNTER.next_serial();
                pointer.motion(
                    self,
                    under,
                    &MotionEvent {
                        location,
                        serial,
                        time: 0,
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
            if self.config.animation.enabled
                && [outcome.from_window, outcome.to_window].iter().all(|id| {
                    self.windows
                        .get(id)
                        .is_some_and(|window| !window.explicitly_unmapped)
                })
            {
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
            self.sync_layout_and_configure();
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

        /// 从磁盘加载历史会话；在恢复前过滤掉不存在对应真实 Wayland surface 的历史 WindowId。
        fn load_session_from_path(
            &mut self,
            path: &Path,
        ) -> Result<(), Box<dyn std::error::Error>> {
            let session = match SessionState::load_from_path(path) {
                Ok(session) => session,
                Err(err) => {
                    // 悬空链接也会读到 NotFound，只有目录项本身缺失才按首次启动处理。
                    if err.kind() == ErrorKind::NotFound
                        && matches!(path.symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound)
                    {
                        println!(
                            "[Session] 未找到历史会话 {}，保留空布局与默认焦点",
                            path.display()
                        );
                        return Ok(());
                    }
                    let message =
                        format!("读取历史会话 {} 失败: {err}，停止保存会话", path.display());
                    eprintln!("[Session] {message}，保留空布局与默认焦点");
                    return Err(message.into());
                }
            };

            let Some(sanitized) =
                sanitize_session_for_live_windows(&session, |id| self.windows.contains_key(&id))
            else {
                let message = format!("历史会话 {} 不包含有效工作区，停止保存会话", path.display());
                eprintln!("[Session] {message}，保留空布局与默认焦点");
                return Err(message.into());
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

        /// 总是回收启动中的子进程，仅在恢复与运行都没有出错时保存。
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
            let mut command = Command::new(bin);
            command
                .args(args)
                .env("WAYLAND_DISPLAY", &self.socket_name)
                .env_remove("WAYLAND_SOCKET");
            let display = Path::new(&self.socket_name);
            if display.is_absolute()
                && let Some(parent) = display.parent()
            {
                command.env("XDG_RUNTIME_DIR", parent);
            }
            match command.spawn() {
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
                    release_buffer(win_id, buf);
                }
                if smoke_evidence_enabled() {
                    println!("SKY_MIRROR_SMOKE_WINDOW_CLEANED window={win_id}");
                }
            }
            self.core.close_window(win_id);
            self.needs_redraw = true;
        }

        /// 丢弃已经收到 destroy callback 的待导入 buffer。
        ///
        /// `wl_buffer` 可能在 commit 与下一次渲染之间被 client 销毁。Wayland
        /// resource 的 destroy callback 是 backend owner 的最后清理入口，不能让
        /// `pending_buffer` 继续把失效 resource 带入 renderer。
        fn discard_destroyed_pending_buffer(&mut self, destroyed: &WlBuffer) {
            let destroyed_id = destroyed.id();
            let mut discarded = false;
            for managed in self.windows.values_mut() {
                let pending_id = managed.pending_buffer.as_ref().map(|pending| pending.id());
                if destroyed_buffer_matches_pending_id(pending_id.as_ref(), &destroyed_id) {
                    managed.pending_buffer = None;
                    discarded = true;
                }
            }
            if discarded {
                self.needs_redraw = true;
            }
        }

        /// 处理合成器级快捷键；若消费了按键返回 `true`，否则继续转发给客户端。
        fn handle_compositor_shortcut(&mut self, keycode: u32, state: KeyState) -> bool {
            let is_modifier = matches!(
                keycode,
                XKB_KEY_ALT_L
                    | XKB_KEY_ALT_R
                    | XKB_KEY_SHIFT_L
                    | XKB_KEY_SHIFT_R
                    | XKB_KEY_CTRL_L
                    | XKB_KEY_CTRL_R
                    | XKB_KEY_SUPER_L
                    | XKB_KEY_SUPER_R
            );
            self.modifiers.update(keycode, state);

            if state == KeyState::Released
                && shortcut_release_is_consumed(&mut self.consumed_shortcuts, keycode)
            {
                return true;
            }
            if keycode == XKB_KEY_SLASH {
                if state == KeyState::Pressed
                    && help_shortcut_allowed(
                        self.modifiers.alt(),
                        self.modifiers.shift(),
                        self.modifiers.ctrl(),
                        self.modifiers.super_key(),
                    )
                {
                    self.help_visible = !self.help_visible;
                    self.needs_redraw = true;
                    self.consumed_shortcuts.insert(keycode);
                    return true;
                }
                return false;
            }
            if is_modifier || state != KeyState::Pressed || !self.modifiers.alt() {
                return false;
            }

            let handled = match keycode {
                XKB_KEY_1 => {
                    if self.modifiers.shift() {
                        self.core.move_focused_window_to_slot(0);
                    } else {
                        self.core.dispatch_action(Action::FocusSlot(0));
                    }
                    self.sync_layout_and_configure();
                    true
                }
                XKB_KEY_2 => {
                    if self.modifiers.shift() {
                        self.core.move_focused_window_to_slot(1);
                    } else {
                        self.core.dispatch_action(Action::FocusSlot(1));
                    }
                    self.sync_layout_and_configure();
                    true
                }
                XKB_KEY_3 => {
                    if self.modifiers.shift() {
                        self.core.move_focused_window_to_slot(2);
                    } else {
                        self.core.dispatch_action(Action::FocusSlot(2));
                    }
                    self.sync_layout_and_configure();
                    true
                }
                XKB_KEY_4 => {
                    if self.modifiers.shift() {
                        self.core.move_focused_window_to_slot(3);
                    } else {
                        self.core.dispatch_action(Action::FocusSlot(3));
                    }
                    self.sync_layout_and_configure();
                    true
                }
                XKB_KEY_SPACE | XKB_KEY_L => {
                    self.core.dispatch_action(Action::CycleLayout);
                    if let Some(ws) = self.core.compositor.current_workspace() {
                        println!("[Sky Mirror] 布局已切换为: {:?}", ws.layout);
                    }
                    self.sync_layout_and_configure();
                    true
                }
                XKB_KEY_F => {
                    self.core.dispatch_action(Action::SetLayoutFullscreen);
                    println!("[Sky Mirror] 布局已切换为: Fullscreen");
                    self.sync_layout_and_configure();
                    true
                }
                XKB_KEY_S => {
                    self.core.dispatch_action(Action::SetLayoutSplit);
                    println!("[Sky Mirror] 布局已切换为: Split");
                    self.sync_layout_and_configure();
                    true
                }
                XKB_KEY_G => {
                    self.core.dispatch_action(Action::SetLayoutGrid);
                    println!("[Sky Mirror] 布局已切换为: Grid");
                    self.sync_layout_and_configure();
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
                _ => false,
            };
            if handled {
                self.consumed_shortcuts.insert(keycode);
            }
            handled
        }

        fn clear_input_state(&mut self) {
            clear_input_state_values(&mut self.modifiers, &mut self.consumed_shortcuts);
            self.dragging_divider = false;
            self.divider_drag_button = None;
        }

        /// 宿主窗口失焦时撤销下游 seat focus，并同步 Activated 与 pointer focus。
        fn clear_host_focus(&mut self) {
            self.clear_input_state();
            self.host_focused = false;
            self.sync_layout_and_configure();
        }

        /// 宿主窗口恢复焦点时恢复 Activated、keyboard focus 和 pointer focus。
        fn restore_host_focus(&mut self) {
            self.host_focused = true;
            self.sync_layout_and_configure();
        }

        /// 将 Winit 输入事件分发到快捷键或聚焦的 Wayland 客户端。
        fn handle_winit_input(&mut self, event: SmithayInputEvent<winit::WinitInput>) {
            match event {
                SmithayInputEvent::Keyboard { event } => {
                    let keycode = event.key_code();
                    let state = event.state();
                    if self.handle_compositor_shortcut(keycode.raw(), state) {
                        return;
                    }
                    if let Some(keyboard) = self.seat.get_keyboard() {
                        let serial = SERIAL_COUNTER.next_serial();
                        let time = event.time_msec();
                        if state == KeyState::Pressed {
                            self.remember_press(serial, keyboard.current_focus());
                        }
                        keyboard.input::<(), _>(self, keycode, state, serial, time, |_, _, _| {
                            FilterResult::Forward
                        });
                    }
                }
                SmithayInputEvent::PointerMotionAbsolute { event } => {
                    let pos = event.position_transformed(
                        (
                            self.output_size.width as i32,
                            self.output_size.height as i32,
                        )
                            .into(),
                    );
                    self.pointer_location = pos;
                    if self.dragging_divider {
                        self.update_divider_drag();
                        return;
                    }
                    let under = self.surface_under(pos);
                    if let Some(pointer) = self.seat.get_pointer() {
                        let serial = SERIAL_COUNTER.next_serial();
                        pointer.motion(
                            self,
                            under,
                            &MotionEvent {
                                location: pos,
                                serial,
                                time: event.time_msec(),
                            },
                        );
                        pointer.frame(self);
                    }
                }
                SmithayInputEvent::PointerButton { event } => {
                    let serial = SERIAL_COUNTER.next_serial();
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
                            self.core.dispatch_action(Action::FocusSlot(slot));
                            self.sync_layout_and_configure();
                        }
                    }
                    if !divider_owned {
                        if let Some(pointer) = self.seat.get_pointer() {
                            if event.state() == ButtonState::Pressed {
                                self.remember_press(serial, pointer.current_focus());
                            }
                            pointer.button(
                                self,
                                &ButtonEvent {
                                    button: event.button_code(),
                                    state: event.state(),
                                    serial,
                                    time: event.time_msec(),
                                },
                            );
                            pointer.frame(self);
                        }
                    }
                }
                SmithayInputEvent::PointerAxis { event } => {
                    let vertical = event
                        .amount_v120(Axis::Vertical)
                        .filter(|delta| *delta != 0.0)
                        .or_else(|| event.amount(Axis::Vertical))
                        .unwrap_or_default();
                    if let Some(dir) = scroll_flip_direction(self.modifiers.alt(), vertical) {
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
                        let mut frame = AxisFrame::new(event.time_msec()).source(event.source());
                        for axis in [Axis::Horizontal, Axis::Vertical] {
                            frame = with_pointer_axis(
                                frame,
                                axis,
                                event.amount(axis),
                                event.amount_v120(axis),
                            );
                        }
                        pointer.axis(self, frame);
                        pointer.frame(self);
                    }
                }
                _ => {}
            }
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
            if !divider_press_allowed(button) || !self.is_split_layout() {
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
            if let Some(hit) = self.popup_under(pos) {
                return Some(hit);
            }
            for (_slot, win_id, rect) in self.current_placements().into_iter().rev() {
                if pointer_point_in_rect(pos, rect) {
                    if let Some(managed) = self.windows.get(&win_id) {
                        return Some((
                            managed.toplevel.wl_surface().clone(),
                            (rect.x as f64, rect.y as f64).into(),
                        ));
                    }
                }
            }
            None
        }

        /// 将所有待导入的 SHM buffer 导入为 GLES texture 并立即释放 `wl_buffer`。
        fn import_pending_buffers(&mut self, renderer: &mut GlesRenderer) {
            for managed in self.windows.values_mut() {
                let Some(buffer) = managed.pending_buffer.take() else {
                    continue;
                };
                let import_result = renderer.import_shm_buffer(&buffer, None, &[]);
                release_buffer(managed.window_id, buffer);
                match import_result {
                    Ok(texture) => {
                        if smoke_evidence_enabled() {
                            println!(
                                "SKY_MIRROR_SMOKE_BUFFER_IMPORTED window={}",
                                managed.window_id
                            );
                        }
                        managed.texture = Some(texture);
                        managed.last_buffer_error = None;
                        self.needs_redraw = true;
                    }
                    Err(err) => {
                        // 单个坏 buffer 只丢弃该帧并保留错误证据，不能终止 compositor。
                        retain_buffer_import_error(
                            &mut managed.last_buffer_error,
                            managed.window_id,
                            err,
                        );
                    }
                }
            }
        }

        /// 发送所有已排队的 frame done 回调，驱动客户端持续刷新。
        fn send_frame_callbacks(&mut self) {
            self.send_popup_frames();
            let elapsed_ms = self.start_time.elapsed().as_millis() as u32;
            for managed in self.windows.values_mut() {
                for cb in managed.pending_callbacks.drain(..) {
                    cb.done(elapsed_ms);
                    if smoke_evidence_enabled() {
                        println!(
                            "SKY_MIRROR_SMOKE_FRAME_CALLBACK_DONE_QUEUED window={}",
                            managed.window_id
                        );
                    }
                }
            }
        }

        /// 渲染一帧：暗夜背景 + 丝滑卡片叠窗口 + 聚焦边框 + 叠层页码圆点。
        fn render_frame(
            &mut self,
            backend: &mut winit::WinitGraphicsBackend<GlesRenderer>,
        ) -> Result<(), Box<dyn std::error::Error>> {
            let output_phys = backend.window_size();
            let output_damage = Rectangle::from_size(output_phys);
            let placements = self.current_placements();
            let summaries = self.core.slot_stack_summaries();

            {
                let (renderer, mut framebuffer) = backend.bind()?;
                self.import_pending_buffers(renderer);
                let menus = self.popup_elements(renderer);

                // 按 z_order 收集需要绘制的卡片纹理元素。
                let mut draw_cards = Vec::new();
                for (slot, active_win, raw_rect) in &placements {
                    let target_rect = if self.config.animation.enabled {
                        self.anim
                            .sample_window_rect(*active_win, rect_to_anim(*raw_rect))
                    } else {
                        rect_to_anim(*raw_rect)
                    };

                    let cards = if self.config.animation.enabled {
                        self.anim.sample_slot_cards(*slot, *active_win, target_rect)
                    } else {
                        vec![crate::core::card_animation::CardLayerTransform {
                            window_id: *active_win,
                            rect: target_rect,
                            offset_x: 0.0,
                            offset_y: 0.0,
                            scale: 1.0,
                            opacity: 1.0,
                            z_order: 1,
                        }]
                    };

                    for card in cards {
                        if let Some(managed) = self.windows.get(&card.window_id) {
                            if let Some(tex) = managed.texture.clone() {
                                let scaled_w = (card.rect.width * card.scale).max(1.0);
                                let scaled_h = (card.rect.height * card.scale).max(1.0);
                                let draw_x = card.rect.x
                                    + (card.rect.width - scaled_w) * 0.5
                                    + card.offset_x;
                                let draw_y = card.rect.y
                                    + (card.rect.height - scaled_h) * 0.5
                                    + card.offset_y;

                                let elem = TextureRenderElement::from_static_texture(
                                    Id::new(),
                                    renderer.context_id(),
                                    (draw_x as f64, draw_y as f64),
                                    tex,
                                    1,
                                    Transform::Normal,
                                    Some(card.opacity.clamp(0.0, 1.0)),
                                    None,
                                    Some(Size::from((
                                        scaled_w.round() as i32,
                                        scaled_h.round() as i32,
                                    ))),
                                    None,
                                    Kind::Unspecified,
                                );
                                draw_cards.push((card.z_order, elem));
                            }
                        }
                    }
                }
                // Smithay 按从前到后的列表计算遮挡，再反序绘制可见元素。
                draw_cards.sort_by(|a, b| b.0.cmp(&a.0));
                let elements: Vec<TextureRenderElement<GlesTexture>> =
                    draw_cards.into_iter().map(|(_, e)| e).collect();

                let bg = rgba_to_color32f(self.config.theme.background);
                let focused_border = rgba_to_color32f(self.config.theme.focused_border);
                let unfocused_border = rgba_to_color32f(self.config.theme.unfocused_border);
                let dot_active = rgba_to_color32f(self.config.theme.dot_active);
                let dot_inactive = rgba_to_color32f(self.config.theme.dot_inactive);
                let glow_color = self.config.theme.focused_border;
                let panel_color = self.config.theme.unfocused_border;
                let bw = self.config.theme.border_width_px.max(1);

                let mut frame =
                    renderer.render(&mut framebuffer, output_phys, Transform::Flipped180)?;
                frame.clear(bg, &[output_damage])?;

                let focused_slot = focused_placement_slot(
                    &placements,
                    self.core.compositor.focus.window,
                    self.core.compositor.focus.slot,
                );
                if placements.is_empty() {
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
                }

                if self.help_visible {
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

                if !menus.is_empty() {
                    draw_render_elements::<GlesRenderer, _, _>(
                        &mut frame,
                        1.0,
                        &menus,
                        &[output_damage],
                    )?;
                }
                let _ = frame.finish()?;
            }

            backend.submit(Some(&[output_damage]))?;
            self.send_frame_callbacks();
            self.needs_redraw = false;
            Ok(())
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
            let sid = surface.id();
            let Some(&win_id) = self.surface_to_window.get(&sid) else {
                self.commit_popup(surface);
                return;
            };
            let Some(managed) = self.windows.get_mut(&win_id) else {
                return;
            };

            with_states(surface, |states| {
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                let current = attrs.current();
                if let Some(assignment) = current.buffer.take() {
                    match assignment {
                        BufferAssignment::NewBuffer(buf) => {
                            managed.explicitly_unmapped = false;
                            if let Some(old) = managed.pending_buffer.replace(buf) {
                                release_buffer(managed.window_id, old);
                            }
                        }
                        BufferAssignment::Removed => {
                            managed.explicitly_unmapped = true;
                            self.anim.cancel_flips_for_window(win_id);
                            if let Some(old) = managed.pending_buffer.take() {
                                release_buffer(managed.window_id, old);
                            }
                            managed.texture = None;
                        }
                    }
                }
                managed
                    .pending_callbacks
                    .extend(current.frame_callbacks.drain(..));
            });

            self.needs_redraw = true;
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
            let Some(win_id) = self.core.registry.try_create_mock() else {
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
            if let Some(ws) = self.core.compositor.current_workspace_mut() {
                ws.assign_window(win_id);
                // 聚焦到新分配窗口所在槽位，便于立刻操作。
                for idx in 0..ws.slots.len() {
                    if ws.slot_window(idx as u8) == Some(win_id) {
                        self.core.compositor.focus.slot = idx as u8;
                        self.core.compositor.focus.window = Some(win_id);
                        break;
                    }
                }
            }
            // 若由 Alt+Shift+Enter 触发，则直接把新窗口叠进原聚焦槽位的卡片栈！
            if let Some(slot) = target_slot {
                if self.core.compositor.focus.slot != slot {
                    self.core.move_focused_window_to_slot(slot);
                }
            }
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
                    pending_buffer: None,
                    explicitly_unmapped: false,
                    texture: None,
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

            self.sync_layout_and_configure();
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
        // set_mode / unset_mode 即使未改变有效模式，也要回复 xdg_surface.configure。
        toplevel.send_configure();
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
            _image: smithay::input::pointer::CursorImageStatus,
        ) {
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
    smithay::delegate_seat!(NestedCompositor);
    smithay::delegate_data_device!(NestedCompositor);
    smithay::delegate_output!(NestedCompositor);

    type SocketResult<T> = Result<T, Box<dyn std::error::Error>>;

    // 逐层检查而不是跟随链接后再检查目标。sticky 父目录还要求下一层属主可信。
    fn runtime_metadata(path: &Path, uid: u32) -> SocketResult<std::fs::Metadata> {
        use std::os::unix::fs::MetadataExt;
        use std::path::Component;
        if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
            return Err(format!("XDG_RUNTIME_DIR 必须是无 .. 的绝对路径: {path:?}").into());
        }
        let mut clean = PathBuf::new();
        let mut parts = path.components().peekable();
        while let Some(part) = parts.next() {
            clean.push(part);
            let meta = clean
                .symlink_metadata()
                .map_err(|e| format!("检查运行目录 {clean:?} 失败: {e}"))?;
            if !meta.is_dir() || (meta.uid() != uid && meta.uid() != 0) {
                return Err(format!(
                    "运行目录 {clean:?} 不是可信属主的真实目录 (uid={})",
                    meta.uid()
                )
                .into());
            }
            if parts.peek().is_none() {
                return Ok(meta);
            }
            if meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0 {
                return Err(format!("运行目录父级可被其他用户替换: {clean:?}").into());
            }
        }
        unreachable!("绝对路径至少包含根目录")
    }

    fn wslg_display(dir: &Path, display: &OsStr) -> bool {
        use std::os::unix::fs::FileTypeExt;
        let path = Path::new(display);
        let Some(name) = path.file_name() else {
            return false;
        };
        let child = dir.join(name);
        (display == name || display == child.as_os_str())
            && child
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_socket())
    }

    enum Runtime {
        Provided(PathBuf, std::fs::Metadata),
        Private(&'static str),
        Wslg,
    }

    impl Runtime {
        fn from_env() -> SocketResult<Self> {
            use std::os::unix::fs::MetadataExt;
            let Some(raw) = std::env::var_os("XDG_RUNTIME_DIR") else {
                return Ok(Self::Private("未设置 XDG_RUNTIME_DIR"));
            };
            if raw.is_empty() {
                return Ok(Self::Private("XDG_RUNTIME_DIR 为空"));
            }
            let path = PathBuf::from(raw);
            let uid = smithay::reexports::rustix::process::geteuid().as_raw();
            let meta = runtime_metadata(&path, uid)?;
            let mode = meta.mode() & 0o7777;
            if meta.uid() == uid && mode == 0o700 {
                return Ok(Self::Provided(path, meta));
            }
            if path.as_os_str() == "/mnt/wslg/runtime-dir"
                && std::env::var_os("WAYLAND_SOCKET").is_none()
                && std::env::var_os("WAYLAND_DISPLAY")
                    .is_some_and(|display| wslg_display(&path, &display))
            {
                return Ok(Self::Wslg);
            }
            Err(format!(
                "XDG_RUNTIME_DIR {path:?} 必须属于 uid {uid} 且权限为 0700，实际 uid={} mode={mode:04o}",
                meta.uid()
            ).into())
        }
    }

    struct RuntimeDir {
        path: PathBuf,
        original: std::fs::Metadata,
        private: bool,
    }

    impl RuntimeDir {
        fn private(root: &Path) -> SocketResult<Self> {
            use std::os::unix::fs::{DirBuilderExt, MetadataExt};
            let parent = root
                .symlink_metadata()
                .map_err(|e| format!("检查临时根 {root:?} 失败: {e}"))?;
            if !parent.is_dir() || parent.uid() != 0 || parent.mode() & 0o1000 == 0 {
                return Err(format!("不可信的临时根 {root:?}").into());
            }
            let uid = smithay::reexports::rustix::process::geteuid().as_raw();
            let pid = std::process::id();
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos();
            for i in 0..16 {
                let path = root.join(format!("sm-{uid}-{pid}-{stamp:x}-{i}"));
                match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                    Ok(()) => {
                        let original = path
                            .symlink_metadata()
                            .map_err(|e| format!("复核新目录 {path:?} 失败: {e}"))?;
                        let dir = Self {
                            path,
                            original,
                            private: true,
                        };
                        dir.check()?;
                        return Ok(dir);
                    }
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(format!("创建私有运行目录 {path:?} 失败: {e}").into()),
                }
            }
            Err(format!("在 {root:?} 创建私有运行目录连续重名").into())
        }

        fn same_directory(&self, meta: &std::fs::Metadata) -> bool {
            use std::os::unix::fs::MetadataExt;
            meta.is_dir()
                && meta.uid() == smithay::reexports::rustix::process::geteuid().as_raw()
                && meta.dev() == self.original.dev()
                && meta.ino() == self.original.ino()
        }

        fn check(&self) -> SocketResult<()> {
            use std::os::unix::fs::MetadataExt;
            let uid = smithay::reexports::rustix::process::geteuid().as_raw();
            let meta = runtime_metadata(&self.path, uid)?;
            if !self.same_directory(&meta) || meta.mode() & 0o7777 != 0o700 {
                return Err(format!("运行目录 {:?} 身份改变或权限不是 0700", self.path).into());
            }
            Ok(())
        }
    }

    impl Drop for RuntimeDir {
        fn drop(&mut self) {
            if !self.private {
                return;
            }
            if !self
                .path
                .symlink_metadata()
                .is_ok_and(|m| self.same_directory(&m))
            {
                eprintln!("私有运行目录身份不明，保留 {:?}", self.path);
            } else if let Err(e) = std::fs::remove_dir(&self.path) {
                eprintln!("保留无法清理的私有目录 {:?}: {e}", self.path);
            }
        }
    }

    // 监听器先释放。目录描述符让库的锁、绑定及 Drop 始终指向同一目录。
    struct BoundSocket {
        listener: ListeningSocket,
        name: String,
        _dir: RuntimeDir,
        _handle: std::fs::File,
    }

    fn occupied(path: &Path) -> SocketResult<bool> {
        match path.symlink_metadata() {
            Ok(meta) => {
                eprintln!("跳过已占用的 Wayland 路径 {path:?} {:?}", meta.file_type());
                Ok(true)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(format!("检查 Wayland 路径 {path:?} 失败: {e}").into()),
        }
    }

    fn bind_wayland_socket(runtime: Runtime, wayland_host: bool) -> SocketResult<BoundSocket> {
        use smithay::reexports::wayland_server::BindError;
        use std::os::{fd::AsRawFd, unix::ffi::OsStrExt};
        let dir = match runtime {
            Runtime::Provided(path, original) => RuntimeDir {
                path,
                original,
                private: false,
            },
            Runtime::Wslg if !wayland_host => return Err("WSLg 上游未通过 Wayland 初始化".into()),
            fallback => {
                let reason = match fallback {
                    Runtime::Private(reason) => reason,
                    _ => "WSLg 运行目录仅可用于宿主",
                };
                eprintln!("[Wayland] {reason}，为本次监听创建私有目录");
                RuntimeDir::private(Path::new("/tmp"))?
            }
        };
        dir.check()?;
        let handle = std::fs::File::open(&dir.path)
            .map_err(|e| format!("打开运行目录 {:?} 失败: {e}", dir.path))?;
        if !dir.same_directory(&handle.metadata()?) {
            return Err("运行目录已被替换".into());
        }
        let pinned = PathBuf::from(format!("/proc/self/fd/{}", handle.as_raw_fd()));
        for i in 1..64 {
            let name = format!("sky-mirror-{i}");
            let path = dir.path.join(&name);
            if path.as_os_str().as_bytes().len() >= 108 {
                return Err(format!("Wayland socket 路径过长 (最多 107 字节): {path:?}").into());
            }
            let local = pinned.join(&name);
            // 库会截断锁并尝试清理旧 socket，已有条目（包括悬空链接）一律跳过。
            if occupied(&local)? || occupied(&local.with_extension("lock"))? {
                continue;
            }
            dir.check()?;
            let listener = match ListeningSocket::bind_absolute(local) {
                Ok(listener) => listener,
                Err(BindError::AlreadyInUse) => continue,
                Err(e) => return Err(format!("绑定 Wayland socket {path:?} 失败: {e}").into()),
            };
            dir.check()?;
            let name = if dir.private {
                eprintln!("[Wayland] 子客户端 XDG_RUNTIME_DIR={}", dir.path.display());
                path.into_os_string()
                    .into_string()
                    .map_err(|_| "私有路径无法发布")?
            } else {
                name
            };
            return Ok(BoundSocket {
                listener,
                name,
                _handle: handle,
                _dir: dir,
            });
        }
        Err(format!("运行目录 {:?} 中的 Wayland 名称 1..63 已耗尽", dir.path).into())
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

    pub fn run() -> Result<(), Box<dyn std::error::Error>> {
        let config_path = SkyMirrorConfig::default_config_path();
        let mut config_watcher = ConfigFileWatcher::load(&config_path);
        let config = config_watcher.config().clone();
        let session_path = default_session_path();

        use smithay::reexports::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let runtime = Runtime::from_env()?;
        let (mut backend, winit_loop) = winit::init::<GlesRenderer>().map_err(|e| {
            format!(
                "初始化 Winit 宿主失败 (XDG_RUNTIME_DIR={:?}): {e}",
                std::env::var_os("XDG_RUNTIME_DIR")
            )
        })?;
        let wayland_host = matches!(runtime, Runtime::Wslg)
            && matches!(
                backend.window().window_handle()?.as_raw(),
                RawWindowHandle::Wayland(_)
            );
        backend.window().set_title("Sky Mirror — X/Y/Z Card Stack");

        let phys = backend.window_size();
        let initial_size = OutputSize {
            width: phys.w.max(1) as u32,
            height: phys.h.max(1) as u32,
        };

        let display: Display<NestedCompositor> = Display::new()?;
        let display_handle = display.handle();

        // 目录与 fd 留在本作用域，活到 calloop 释放监听器之后。
        let bound = bind_wayland_socket(runtime, wayland_host)?;
        let socket_name = bound.name;
        let mut state =
            NestedCompositor::new(display_handle, config, socket_name.clone(), initial_size)?;
        // 恢复失败仍可继续使用默认布局，但退出时不能覆盖原文件。
        let restored = state.load_session_from_path(&session_path);

        // 把 Winit 和客户端的可读事件交给同一个 poll，不再让新输入等下一次固定休眠。
        let mut events = EventLoop::<NestedCompositor>::try_new()?;
        let handle = events.handle();
        handle
            .insert_source(
                crate::host::HostEvents::new(winit_loop),
                |event, _, state| match event {
                    WinitEvent::Resized { size, .. } => state.resize_host(size),
                    WinitEvent::Input(input) => state.handle_winit_input(input),
                    WinitEvent::Redraw => state.needs_redraw = true,
                    WinitEvent::CloseRequested => state.should_quit = true,
                    WinitEvent::Focus(false) => state.clear_host_focus(),
                    WinitEvent::Focus(true) => state.restore_host_focus(),
                },
            )
            .map_err(|error| error.error)?;
        handle
            .insert_source(
                Generic::new(bound.listener, Interest::READ, PollMode::Level),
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
                    unsafe { display.get_mut() }.dispatch_clients(state)?;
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

        // 只有动画需要定时驱动。键盘、连接和协议回调各自唤醒，不随帧间隔休眠。
        const FRAME_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 60);
        let mut last_frame: Option<Instant> = None;
        let mut last_config_poll = Instant::now();
        let mut last_config_state = None;
        let outcome: Result<(), Box<dyn std::error::Error>> = loop {
            let mut timeout = CONFIG_POLL_INTERVAL.saturating_sub(last_config_poll.elapsed());
            if let Some(spawn) = &state.pending_spawn {
                timeout = timeout.min(PENDING_SPAWN_TTL.saturating_sub(spawn.created_at.elapsed()));
            }
            if let Some(frame) = last_frame {
                timeout = timeout.min(FRAME_INTERVAL.saturating_sub(frame.elapsed()));
            } else if state.needs_redraw {
                timeout = Duration::ZERO;
            }
            if let Err(error) = events.dispatch(timeout, &mut state) {
                break Err(format!("分发宿主或 Wayland 事件失败: {error}").into());
            }
            match state.should_quit_after_dispatch() {
                Ok(true) => break Ok(()),
                Ok(false) => {}
                Err(error) => break Err(error),
            }
            state.prune_disconnected_windows();
            let now = Instant::now();
            if now.saturating_duration_since(last_config_poll) >= CONFIG_POLL_INTERVAL {
                last_config_poll = now;
                if let Some(new_config) =
                    process_config_poll(&config_path, &mut config_watcher, &mut last_config_state)
                {
                    state.apply_config(new_config);
                }
            }
            // 先把输入与 configure 发给客户端，避免它们等软件渲染或交换缓冲区。
            if let Err(error) = state.flush_client_events() {
                break Err(error);
            }
            if state.anim.is_animating() {
                if let Some(previous) = last_frame {
                    let elapsed = now.saturating_duration_since(previous);
                    if elapsed < FRAME_INTERVAL {
                        continue;
                    }
                    state.anim.tick(elapsed.as_secs_f32());
                }
                // 首帧不计入之前的空闲时间，结束时仍绘制收敛后的末帧。
                state.needs_redraw = true;
            }
            last_frame = state.anim.is_animating().then_some(now);
            if state.needs_redraw {
                if let Err(error) = state.render_frame(&mut backend) {
                    break Err(format!("帧渲染失败: {error}").into());
                }
                if let Err(error) = state.display_handle.flush_clients() {
                    break Err(format!("发送帧回调失败: {error}").into());
                }
            }
        };

        // 先解除 poll 注册并停止接受连接，再清理子进程并按结果决定是否保存。
        drop(handle);
        drop(events);
        state.finish_session(&session_path, outcome.and(restored))?;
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
                wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
                wl_data_source, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_surface,
            },
        };
        use wayland_protocols::xdg::{
            decoration::zv1::client::{zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1},
            shell::client::{xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base},
        };

        const MIME: &str = "text/plain;charset=utf-8";
        const TEXT: &[u8] = "Sky Mirror 剪贴板".as_bytes();

        // 像素夹具只需提交缓冲，不消费格式或释放通知。
        struct TestPixel;
        impl<I: wayland_client::Proxy> Dispatch<I, TestPixel> for ClientEvents {
            fn event(
                _: &mut Self,
                _: &I,
                _: I::Event,
                _: &TestPixel,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        }

        #[derive(Default)]
        struct ClientEvents {
            shm: Option<wayland_client::protocol::wl_shm::WlShm>,
            compositor: Option<wl_compositor::WlCompositor>,
            shell: Option<xdg_wm_base::XdgWmBase>,
            seat: Option<wl_seat::WlSeat>,
            manager: Option<wl_data_device_manager::WlDataDeviceManager>,
            selection: Option<wl_data_offer::WlDataOffer>,
            enter_serial: Option<u32>,
            pressed: Vec<u32>,
            key_edges: Vec<(u32, wl_keyboard::KeyState)>,
            pointer_presses: usize,
            activated: bool,
            sizes: Vec<(i32, i32)>,
            closes: usize,
            decorations: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,
            decoration_modes: Vec<wayland_client::WEnum<zxdg_toplevel_decoration_v1::Mode>>,
            popup_geometry: Vec<(i32, i32, i32, i32)>,
            popup_done: usize,
            repositioned: Vec<u32>,
            configures: usize,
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
                if let wl_pointer::Event::Button {
                    state: wayland_client::WEnum::Value(wl_pointer::ButtonState::Pressed),
                    ..
                } = event
                {
                    state.pointer_presses += 1;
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
                    match interface.as_str() {
                        "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, TestPixel)),
                        "wl_compositor" => state.compositor = Some(registry.bind(name, 1, qh, ())),
                        "xdg_wm_base" => {
                            state.shell = Some(registry.bind(name, version.min(3), qh, ()))
                        }
                        "zxdg_decoration_manager_v1" => {
                            state.decorations = Some(registry.bind(name, 1, qh, ()))
                        }
                        "wl_seat" => state.seat = Some(registry.bind(name, 1, qh, ())),
                        "wl_data_device_manager" => {
                            state.manager = Some(registry.bind(name, 1, qh, ()))
                        }
                        _ => {}
                    }
                }
            }
        }

        wayland_client::delegate_noop!(ClientEvents: ignore wl_compositor::WlCompositor);
        wayland_client::delegate_noop!(ClientEvents: ignore wl_surface::WlSurface);
        wayland_client::delegate_noop!(ClientEvents: ignore xdg_wm_base::XdgWmBase);
        wayland_client::delegate_noop!(ClientEvents: ignore wl_seat::WlSeat);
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
                    wl_keyboard::Event::Key {
                        key,
                        state: wayland_client::WEnum::Value(edge),
                        ..
                    } => {
                        state.key_edges.push((key, edge));
                        if edge == wl_keyboard::KeyState::Pressed {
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
                display.dispatch_clients(state).unwrap();
                // 逐客户端 flush 才能保留底层 socket 的写入错误。
                display
                    .backend()
                    .flush(Some(self.server_id.clone()))
                    .unwrap();
                self.receive_pending();
            }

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

            fn open_window(&self) -> xdg_toplevel::XdgToplevel {
                let (surface, xdg) = self.xdg_surface();
                let window = xdg.get_toplevel(&self.queue.handle(), ());
                surface.commit();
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
            surface.commit();
            client.pump(&mut display, &mut state);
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
            first.open_window();
            first.pump(&mut display, &mut state);
            let mut client = TestClient::connect(&mut display, &mut state);
            let qh = client.queue.handle();
            let (root, parent) = client.xdg_surface();
            let _role = parent.get_toplevel(&qh, ());
            root.commit();
            client.pump(&mut display, &mut state);
            let keyboard = state.seat.get_keyboard().unwrap();
            let pointer = state.seat.get_pointer().unwrap();
            let root_focus = keyboard.current_focus().unwrap();
            assert_eq!(root_focus.client().unwrap().id(), client.server_id);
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
        fn popup_initial_configure_and_reposition_reach_client() {
            let (mut display, mut state) = server();
            let mut client = TestClient::connect(&mut display, &mut state);
            let qh = client.queue.handle();
            let (parent_surface, parent) = client.xdg_surface();
            let _window = parent.get_toplevel(&qh, ());
            parent_surface.commit();
            client.pump(&mut display, &mut state);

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

        #[test]
        fn spawned_terminal_reaches_its_wayland_server() {
            use std::env;
            const TEST: &str =
                "linux_nested::protocol_tests::spawned_terminal_reaches_its_wayland_server";
            const CASE: &str = "SM_TEST_TERMINAL_ROUTE";

            // 同一测试程序扮演隔离驱动和终端。终端只能从生产代码传入的环境选路。
            if env::args_os().next().as_deref() == Some(OsStr::new("/proc/self/exe")) {
                let fallback = env::var(CASE).unwrap() == "fallback";
                assert!(env::var_os("WAYLAND_SOCKET").is_none());
                let name = PathBuf::from(env::var_os("WAYLAND_DISPLAY").unwrap());
                let dir = PathBuf::from(env::var_os("XDG_RUNTIME_DIR").unwrap());
                assert_eq!(name.is_absolute(), fallback);
                if fallback {
                    assert!(name.parent() == Some(dir.as_path()));
                }
                Connection::connect_to_env().unwrap().roundtrip().unwrap();
                return;
            }

            if env::var_os(CASE).is_none() {
                let root = RuntimeDir::private(Path::new("/tmp")).unwrap();
                let host_path = root.path.join("host");
                let host = ListeningSocket::bind_absolute(host_path.clone()).unwrap();
                for case in ["relative", "fallback"] {
                    let mut driver = Command::new("timeout");
                    driver
                        .env_clear()
                        .arg("15s")
                        .arg(env::current_exe().unwrap())
                        .args(["--exact", TEST])
                        .env(CASE, case)
                        .env("WAYLAND_DISPLAY", &host_path)
                        .env("WAYLAND_SOCKET", "stale");
                    if case == "relative" {
                        driver.env("XDG_RUNTIME_DIR", &root.path);
                    }
                    let output = driver.output().unwrap();
                    assert!(
                        host.accept().unwrap().is_none(),
                        "{case}: connected to host"
                    );
                    assert!(
                        output.status.success()
                            && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                        "{case}: driver failed or did not run"
                    );
                }
                return;
            }

            // 只允许上面的合成驱动进入绑定路径，不借用测试运行者的桌面。
            assert!(env::var_os("WAYLAND_SOCKET").as_deref() == Some(OsStr::new("stale")));
            let host = PathBuf::from(env::var_os("WAYLAND_DISPLAY").unwrap());
            let root = host.parent().unwrap();
            assert!(root.parent() == Some(Path::new("/tmp")) && host.ends_with("host"));
            let xdg = env::var_os("XDG_RUNTIME_DIR");
            match env::var(CASE).unwrap().as_str() {
                "relative" => assert!(xdg.as_deref() == Some(root.as_os_str())),
                "fallback" => assert!(xdg.is_none()),
                _ => panic!("unexpected terminal test case"),
            }

            struct Reap(std::process::Child);
            impl Drop for Reap {
                fn drop(&mut self) {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }

            let bind = || bind_wayland_socket(Runtime::from_env().unwrap(), false).unwrap();
            let (a, b) = (bind(), bind());
            for (target, other) in [(&a, &b), (&b, &a)] {
                let (mut display, mut state) = server();
                state.socket_name = target.name.clone();
                state.config.terminal_command = format!("/proc/self/exe --exact {TEST}");
                let (pid, child) = state.spawn_terminal().unwrap();
                let mut child = Reap(child);
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut connected = false;
                loop {
                    assert!(Instant::now() < deadline, "terminal roundtrip timed out");
                    if let Some(stream) = target.listener.accept().unwrap() {
                        let mut handle = display.handle();
                        let client = handle
                            .insert_client(stream, Arc::new(NestedClientData::default()))
                            .unwrap();
                        assert_eq!(client.get_credentials(&handle).unwrap().pid as u32, pid);
                        assert!(!connected, "unexpected second connection");
                        connected = true;
                    }
                    display.dispatch_clients(&mut state).unwrap();
                    display.flush_clients().unwrap();
                    if let Some(status) = child.0.try_wait().unwrap() {
                        assert!(status.success() && connected);
                        break;
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                assert!(other.listener.accept().unwrap().is_none());
            }
        }

        #[test]
        fn runtime_directory_permissions() {
            use std::fs;
            use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};

            const CASE: &str = "SM_TEST_RUNTIME_MODE";
            if let Some(mode) = std::env::var_os(CASE) {
                if mode == "missing" || mode == "empty" {
                    let value = std::env::var_os("XDG_RUNTIME_DIR");
                    let bound = bind_wayland_socket(Runtime::from_env().unwrap(), false).unwrap();
                    assert_eq!(value, std::env::var_os("XDG_RUNTIME_DIR"));
                    assert!(Path::new(&bound.name).is_absolute());
                    let _client = UnixStream::connect(&bound.name).unwrap();
                    assert!(bound.listener.accept().unwrap().is_some());
                    return;
                }
                let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
                assert!(dir.starts_with(std::env::temp_dir()));
                let socket = dir.join("sky-mirror-1");
                let result =
                    Runtime::from_env().and_then(|runtime| bind_wayland_socket(runtime, false));
                if let Ok(bound) = result {
                    assert!(socket.symlink_metadata().unwrap().file_type().is_socket());
                    assert_eq!(bound.name, "sky-mirror-1");
                    let _client = UnixStream::connect(&socket).unwrap();
                    assert!(bound.listener.accept().unwrap().is_some());
                    eprintln!("listener created in {mode:?}");
                    drop(bound);
                    assert_eq!(mode, "0700", "accepted non-private XDG_RUNTIME_DIR");
                } else {
                    let error = result.err().unwrap().to_string();
                    assert_eq!(mode, "0755", "{error}");
                    assert!(error.contains("0700"), "{error}");
                }
                return;
            }

            let root = std::env::temp_dir().join(format!("sm-mode-{}", std::process::id()));
            fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
            assert_eq!(root.symlink_metadata().unwrap().mode() & 0o7777, 0o700);
            let run = |mode: &str, path: Option<&Path>| {
                let mut command = Command::new("timeout");
                command
                    .arg("10s")
                    .arg(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "linux_nested::protocol_tests::runtime_directory_permissions",
                        "--nocapture",
                    ])
                    .env(CASE, mode)
                    .env_remove("XDG_RUNTIME_DIR");
                if let Some(path) = path {
                    command.env("XDG_RUNTIME_DIR", path);
                }
                let output = command.output().unwrap();
                eprintln!("{mode}: {output:?}");
                assert!(output.status.success());
                assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            };
            for mode in ["0700", "0755"] {
                let dir = root.join(mode);
                fs::create_dir(&dir).unwrap();
                let bits = u32::from_str_radix(mode, 8).unwrap();
                fs::set_permissions(&dir, fs::Permissions::from_mode(bits)).unwrap();
                let before = dir.symlink_metadata().unwrap();
                assert_eq!(
                    before.uid(),
                    smithay::reexports::rustix::process::geteuid().as_raw()
                );
                assert_eq!(before.mode() & 0o7777, bits);
                run(mode, Some(&dir));
                let after = dir.symlink_metadata().unwrap();
                assert_eq!(
                    (before.ino(), before.uid(), before.mode()),
                    (after.ino(), after.uid(), after.mode())
                );
                assert!(dir.read_dir().unwrap().next().is_none());
                fs::remove_dir(&dir).unwrap();
            }
            fs::remove_dir(root).unwrap();
            run("missing", None);
            run("empty", Some(Path::new("")));
        }

        #[test]
        fn runtime_directory_private_instances_and_conflicts() {
            use std::os::unix::fs::{MetadataExt, symlink};
            let first = bind_wayland_socket(Runtime::Private("test"), false).unwrap();
            let second = bind_wayland_socket(Runtime::Private("test"), false).unwrap();
            let dir = Path::new(&first.name).parent().unwrap().to_owned();
            assert!(dir.is_absolute());
            assert_ne!(Some(dir.as_path()), Path::new(&second.name).parent());
            assert_eq!(dir.metadata().unwrap().mode() & 0o7777, 0o700);
            assert!(wslg_display(&dir, OsStr::new("sky-mirror-1")));
            assert!(!wslg_display(&dir, OsStr::new("../sky-mirror-1")));
            let lock = dir.join("sky-mirror-2.lock");
            let link = dir.join("sky-mirror-3");
            std::fs::write(&lock, b"keep").unwrap();
            symlink(&first.name, &link).unwrap();
            assert!(!wslg_display(&dir, link.as_os_str()));
            let other = bind_wayland_socket(
                Runtime::Provided(dir.clone(), dir.metadata().unwrap()),
                false,
            )
            .unwrap();
            assert_eq!(other.name, "sky-mirror-4");
            let _client = UnixStream::connect(dir.join(&other.name)).unwrap();
            assert!(other.listener.accept().unwrap().is_some());
            drop(other);
            assert_eq!(std::fs::read(&lock).unwrap(), b"keep");
            assert_eq!(std::fs::read_link(&link).unwrap(), Path::new(&first.name));
            std::fs::remove_file(link).unwrap();
            std::fs::remove_file(lock).unwrap();
            drop(second);
            let _client = UnixStream::connect(&first.name).unwrap();
            assert!(first.listener.accept().unwrap().is_some());
            drop(first);
            assert!(!dir.try_exists().unwrap());
        }

        #[test]
        fn runtime_directory_rejects_links_and_replacement() {
            use std::os::unix::fs::{DirBuilderExt, symlink};
            let uid = smithay::reexports::rustix::process::geteuid().as_raw();
            let private = RuntimeDir::private(Path::new("/tmp")).unwrap();
            let dir = &private.path;
            let link = dir.join("link");
            symlink(dir, &link).unwrap();
            for path in [
                PathBuf::from("relative"),
                dir.join(".."),
                link.join(""),
                link.join("link"),
                dir.join("missing"),
            ] {
                assert!(runtime_metadata(&path, uid).is_err(), "{path:?}");
            }
            std::fs::remove_file(link).unwrap();

            let original = dir.join("original");
            let replaced = dir.join("replaced");
            let create = || {
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&original)
                    .unwrap()
            };
            create();
            let bound = bind_wayland_socket(
                Runtime::Provided(original.clone(), original.metadata().unwrap()),
                false,
            )
            .unwrap();
            std::fs::rename(&original, &replaced).unwrap();
            create();
            let sentinel = original.join(&bound.name);
            std::fs::write(&sentinel, b"keep").unwrap();
            drop(bound);
            assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep");
            std::fs::remove_file(sentinel).unwrap();
            std::fs::remove_dir(original).unwrap();
            std::fs::remove_dir(replaced).unwrap();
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
            let (_display, mut state) = server();
            let file = tests::TempFileGuard::new("runtime");
            state.core.dispatch_action(Action::SetLayoutGrid);
            state.save_session_to_path(&file.0).unwrap();
            let before = std::fs::read(&file.0).unwrap();
            state.core.dispatch_action(Action::SetLayoutSplit);

            let error = state
                .finish_session(&file.0, Err("帧渲染失败".into()))
                .unwrap_err();
            assert_eq!(error.to_string(), "帧渲染失败");
            let after = std::fs::read(&file.0).unwrap();
            assert!(after == before, "运行失败时覆盖了已保存的布局");
        }

        #[test]
        fn failed_restore_preserves_history_and_reaps_pending_child() {
            let (_display, mut state) = server();
            let file = tests::TempFileGuard::new("restore");
            state.save_session_to_path(&file.0).unwrap();
            let mut invalid = SessionState::load_from_path(&file.0).unwrap();
            invalid.workspaces.clear();
            for bytes in [
                b"{".to_vec(),
                vec![0xff],
                serde_json::to_vec(&invalid).unwrap(),
            ] {
                std::fs::write(&file.0, &bytes).unwrap();
                let restored = state.load_session_from_path(&file.0);
                assert!(restored.is_err());
                let child = Command::new("sleep").arg("30").spawn().unwrap();
                let pid = child.id();
                state.pending_spawn = Some(PendingSpawn {
                    slot: Some(0),
                    pid,
                    child: Some(child),
                    created_at: Instant::now(),
                });
                let error = state.finish_session(&file.0, restored).unwrap_err();
                assert!(state.pending_spawn.is_none());
                assert!(!Path::new(&format!("/proc/{pid}")).try_exists().unwrap());
                assert!(error.to_string().contains("停止保存会话"));
                assert_eq!(std::fs::read(&file.0).unwrap(), bytes);
            }
        }

        #[test]
        fn dangling_session_link_is_not_a_first_start() {
            let (_display, mut state) = server();
            let file = tests::TempFileGuard::new("link");
            let target = file.0.with_extension("missing");
            std::os::unix::fs::symlink(&target, &file.0).unwrap();
            let restored = state.load_session_from_path(&file.0);
            assert!(state.finish_session(&file.0, restored).is_err());
            assert_eq!(std::fs::read_link(&file.0).unwrap(), target);
            assert!(!target.try_exists().unwrap());
        }

        #[test]
        fn first_start_and_successful_restore_save_the_new_layout() {
            let (_display, mut state) = server();
            let file = tests::TempFileGuard::new("normal");
            state.load_session_from_path(&file.0).unwrap();
            state.core.dispatch_action(Action::SetLayoutGrid);
            state.finish_session(&file.0, Ok(())).unwrap();

            let (_display, mut restored) = server();
            restored.load_session_from_path(&file.0).unwrap();
            assert_eq!(
                restored.core.compositor.current_workspace().unwrap().layout,
                LayoutMode::Grid
            );
            restored.core.dispatch_action(Action::SetLayoutSplit);
            restored.finish_session(&file.0, Ok(())).unwrap();
            let saved = SessionState::load_from_path(&file.0).unwrap();
            assert_eq!(
                workspace_from_session(&saved.workspaces[0]).layout,
                LayoutMode::Split
            );
        }

        #[test]
        fn shutdown_preserves_dispatch_error_and_rejects_failed_save() {
            // 可执行文件是普通文件，不可能在其下创建会话目录，无需修改真实用户配置。
            let (_display, mut state) = server();
            let invalid = std::env::current_exe().unwrap().join("session.json");
            let saved = state.finish_session(&invalid, Ok(())).unwrap_err();
            assert!(saved.to_string().contains("保存会话"));

            // 运行失败时不尝试保存，即使目标不可写也要保留原始错误。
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

        #[test]
        fn unmapped_flip_endpoint_stays_out_until_new_buffer() {
            use smithay::reexports::rustix::fs::{MemfdFlags, memfd_create};
            use wayland_client::protocol::wl_shm::Format;

            let (mut display, mut state) = server();
            state.config.animation.enabled = true;
            alt(&mut state, XKB_KEY_G);
            let mut client = TestClient::connect(&mut display, &mut state);
            let qh = client.queue.handle();
            let (surface, xdg) = client.xdg_surface();
            let _first = xdg.get_toplevel(&qh, ());
            surface.commit();
            client.pump(&mut display, &mut state);
            assert!(client.events.configures > 0);
            let first = state.core.compositor.focus.window.unwrap();
            let fd = memfd_create(c"sky-mirror-pixel", MemfdFlags::CLOEXEC).unwrap();
            let file = std::fs::File::from(fd);
            file.set_len(4).unwrap();
            let shm = client.events.shm.as_ref().unwrap();
            let pool = shm.create_pool(file.as_fd(), 4, &qh, TestPixel);
            let pixel = pool.create_buffer(0, 1, 1, 4, Format::Xrgb8888, &qh, TestPixel);
            pool.destroy();
            surface.attach(Some(&pixel), 0, 0);
            surface.commit();
            client.pump(&mut display, &mut state);
            assert!(state.windows[&first].pending_buffer.is_some());

            let _second = client.open_window();
            client.pump(&mut display, &mut state);
            let second = state.core.compositor.focus.window.unwrap();
            assert_ne!(first, second);
            assert!(state.core.move_focused_window_to_slot(0));
            state.sync_layout_and_configure();
            let check = |s: &NestedCompositor, active, count| {
                assert_eq!(s.core.compositor.focus.window, Some(active));
                let cards = s.anim.sample_slot_cards(0, active, AnimRect::default());
                assert_eq!(cards.len(), count);
                assert!(cards.iter().any(|card| card.window_id == active));
            };
            alt(&mut state, XKB_KEY_J);
            check(&state, first, 2);
            surface.attach(None, 0, 0);
            surface.commit();
            client.pump(&mut display, &mut state);
            assert!(state.windows[&first].pending_buffer.is_none());
            check(&state, first, 1);

            // 空提交不代表重挂。翻出、翻回都应正常选卡，但不生成失效过渡。
            surface.commit();
            client.pump(&mut display, &mut state);
            alt(&mut state, XKB_KEY_K);
            check(&state, second, 1);
            alt(&mut state, XKB_KEY_J);
            check(&state, first, 1);
            client.pump(&mut display, &mut state);
            surface.attach(Some(&pixel), 0, 0);
            surface.commit();
            client.pump(&mut display, &mut state);
            assert!(state.windows[&first].pending_buffer.is_some());
            check(&state, first, 1);
            alt(&mut state, XKB_KEY_J);
            check(&state, second, 2);
        }

        #[test]
        fn nested_close_flushes_the_last_key_release() {
            let (mut display, mut state) = server();
            let mut clients = Vec::new();
            let mut windows = Vec::new();
            for _ in 0..2 {
                let mut client = TestClient::connect(&mut display, &mut state);
                let qh = client.queue.handle();
                client.events.seat.as_ref().unwrap().get_keyboard(&qh, ());
                windows.push(client.open_window());
                client.pump(&mut display, &mut state);
                clients.push(client);
            }
            alt(&mut state, XKB_KEY_1);
            send_test_x_edge(&mut state, KeyState::Pressed);
            for client in &mut clients {
                client.pump(&mut display, &mut state);
            }
            let press = (45, wl_keyboard::KeyState::Pressed);
            assert_eq!(clients[0].events.key_edges, [press]);
            assert!(clients[1].events.key_edges.is_empty());

            let mut events = EventLoop::<NestedCompositor>::try_new().unwrap();
            state.needs_redraw = true;
            events.handle().insert_idle(|state| {
                send_test_x_edge(state, KeyState::Released);
                state.should_quit = true;
            });
            events.dispatch(Duration::ZERO, &mut state).unwrap();
            assert!(state.should_quit_after_dispatch().unwrap());

            // pump 会替服务端发送。这里只读客户端，再读一次检查没有重复边沿。
            for _ in 0..2 {
                for client in &mut clients {
                    client.receive_pending();
                }
                assert_eq!(
                    clients[0].events.key_edges,
                    [press, (45, wl_keyboard::KeyState::Released)]
                );
                assert!(clients[1].events.key_edges.is_empty());
            }
        }

        /// 逐条独立连接收取真实 wl_keyboard、xdg_toplevel 事件。按键从 Seat 送入，
        /// 只证明协议分发，宿主的物理输入和实际高亮另做图形验收。
        fn assert_key_target(
            display: &mut Display<NestedCompositor>,
            state: &mut NestedCompositor,
            clients: &mut [TestClient],
            expected: Option<usize>,
        ) {
            send_test_x_edge(state, KeyState::Pressed);
            send_test_x_edge(state, KeyState::Released);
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
                windows.push(client.open_window());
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
                client.open_window();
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
                client.open_window();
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
            first.open_window();
            first.pump(&mut display, &mut state);
            let mut second = TestClient::connect(&mut display, &mut state);
            let window = second.open_window();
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
            first.open_window();
            first.pump(&mut display, &mut state);
            let mut second = TestClient::connect(&mut display, &mut state);
            second.open_window();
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
            first.open_window();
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
            second.open_window();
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

        pub(super) struct TempFileGuard(pub(super) PathBuf);

        impl TempFileGuard {
            pub(super) fn new(label: &str) -> Self {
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
