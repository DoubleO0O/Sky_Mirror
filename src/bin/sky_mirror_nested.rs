//! Sky Mirror 交互式 Nested Wayland 合成器入口。
//!
//! 本入口将纯数据 `Core`（X/Y/Z 空间槽位与循环栈）、手机卡片叠动画引擎
//! `CardAnimationEngine`、暗夜玻璃主题配置 `SkyMirrorConfig` 与 Smithay 0.7
//! Winit/EGL/GLES 宿主窗口直接汇合，提供可持续运行的真实 Wayland 桌面体验。

#[path = "../core/mod.rs"]
#[allow(dead_code)]
mod core;
#[path = "../smithay_backend/mod.rs"]
#[allow(dead_code)]
mod smithay_backend;

// 在读取配置或连接宿主前区分启动方式。只有无参调用能进入原有的 Nested 路径。
fn main() {
    const USAGE: &str = "用法: sky_mirror_nested [--help | -h]";
    let mut args = std::env::args_os().skip(1);
    let error = match (args.next(), args.next()) {
        (None, None) => return run_nested(),
        (Some(flag), None) if flag == "--help" || flag == "-h" => {
            println!("{USAGE}\n无参数启动 Nested 宿主窗口，需要 Linux 和 smithay-linux 功能。");
            return;
        }
        (Some(flag), None) if flag == "--session" => "sky_mirror_nested 当前不支持独立会话。",
        _ => USAGE,
    };
    eprintln!("{error}");
    std::process::exit(1);
}

#[cfg(not(feature = "smithay-linux"))]
fn run_nested() {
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
    mod content;
    use content::FrameBatch;
    mod pointer_routing;
    mod popups;
    mod runtime_socket;
    #[cfg(test)]
    mod session;
    mod session_lifecycle;
    mod shutdown;
    use shutdown::{Sources, finish_nested};
    mod terminal_spawn;
    #[cfg(test)]
    use pointer_routing::{divider_press_allowed, divider_release_owned, pointer_point_in_rect};
    use runtime_socket::{Runtime, bind_wayland_socket};
    use std::{
        collections::{HashMap, HashSet},
        io::{self, ErrorKind, Write},
        path::{Path, PathBuf},
        rc::Rc,
        sync::Arc,
        time::{Duration, Instant},
    };
    use terminal_spawn::{
        PendingSpawn, apply_spawn_attempt, cleanup_pending_spawn, prune_pending_spawn,
        resolve_pending_spawn_slot,
    };

    #[cfg(test)]
    use smithay::{backend::input::ButtonState, input::pointer::ButtonEvent};
    use smithay::{
        backend::{
            input::{
                AbsolutePositionEvent, Axis, Event as _, InputEvent as SmithayInputEvent, KeyState,
                KeyboardKeyEvent, Keycode, PointerAxisEvent, PointerButtonEvent,
            },
            renderer::{
                Color32F, Frame, ImportMemWl, Renderer,
                element::{Id, Kind, texture::TextureRenderElement},
                gles::{GlesRenderer, GlesTarget, GlesTexture},
                utils::draw_render_elements,
            },
            winit::{self, WinitEvent},
        },
        input::{
            Seat, SeatHandler, SeatState,
            keyboard::{FilterResult, XkbConfig},
            pointer::{AxisFrame, PointerHandle},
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
                backend::{
                    ClientData, ClientId as WlClientId, DisconnectReason, ObjectId,
                    smallvec::SmallVec,
                },
                protocol::{
                    wl_buffer::WlBuffer, wl_callback::WlCallback, wl_data_source::WlDataSource,
                    wl_output::WlOutput, wl_seat::WlSeat, wl_surface::WlSurface,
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
                    ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, DnDGrab,
                    ServerDndGrabHandler, set_data_device_focus,
                },
            },
            shell::xdg::{
                PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
                decoration::{XdgDecorationHandler, XdgDecorationState},
            },
            shm::{ShmHandler, ShmState},
        },
    };

    use crate::core::workspace::LayoutMode;
    use crate::core::{
        action::{Action, StackCycleDirection},
        backend_event::{BackendEvent, BackendEventTranslator},
        card_animation::{
            AnimRect, CardAnimationEngine, CardFlipDirection, CardFlipStyle, CardLayerTransform,
            compute_stack_dots,
        },
        command::CommandResult,
        config::{ConfigFileState, ConfigFileWatcher, RgbaColor, SkyMirrorConfig, ThemeConfig},
        layout::{OutputSize, Rect, WindowPlacement},
        state::State,
        theme_presets::ThemePreset,
        visual_overlay::{
            OverlayRect, clip_to_output, empty_desktop_panel, focus_glow_layers_rect,
            help_panel_geometry, outer_frame_edges,
        },
        workspace::{WindowId, Workspace},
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

    /// 配置文件热重载轮询间隔，避免主循环每帧读取磁盘与重复分配。
    const CONFIG_POLL_INTERVAL: Duration = Duration::from_millis(250);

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
    fn release_buffer(window_id: WindowId, buffer: content::Lease) {
        if buffer.release() && smoke_evidence_enabled() {
            println!("SKY_MIRROR_SMOKE_BUFFER_RELEASE_QUEUED window={window_id}");
        }
    }

    const BTN_LEFT: u32 = 272;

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

    /// 每个 Wayland 客户端的私有数据，持有 Smithay compositor 所需状态。
    #[cfg_attr(test, derive(Default))]
    struct NestedClientData {
        compositor_state: CompositorClientState,
        departures: shutdown::Departures,
    }

    impl ClientData for NestedClientData {
        fn initialized(&self, _client_id: WlClientId) {}
        fn disconnected(&self, client_id: WlClientId, _reason: DisconnectReason) {
            self.departures.record(client_id);
        }
    }

    struct RootRecipient {
        window: WindowId,
        // 采样到的卡片可能没有可用根。零请求的有效根仍保留本次资格。
        prefix: Option<(std::rc::Weak<()>, usize)>,
    }

    // 四槽各两层可内联保存；更多接收者仍可扩容，不截断过渡。
    type FrameRecipients = SmallVec<[RootRecipient; 8]>;

    /// 单个已接入客户端窗口在合成器侧的运行时资源。
    struct ManagedWindow {
        window_id: WindowId,
        toplevel: ToplevelSurface,
        surface_id: ObjectId,
        pending_buffer: Option<content::Lease>,
        content: content::Root,
        // 建角即接入，但首轮布局只暂存。首次无挂载变更的根提交才发出这份配置。
        initial: Option<WindowConfigureDecision>,
        // 仅表示此前显式提交了空挂载，不能从纹理或待导入缓冲是否为空推断。
        explicitly_unmapped: bool,
        // A buffer commit arms one handshake for the next unmap cycle.
        remap_armed: bool,
        texture: Option<GlesTexture>,
        last_buffer_error: Option<String>,
        // 由当前角色独持。显式解映撤销旧帧资格，普通换图不换代。
        frame_generation: Rc<()>,
        pending_callbacks: Vec<WlCallback>,
        last_configured_size: Option<(i32, i32)>,
        last_configured_activated: Option<bool>,
        _client_id: Option<WlClientId>,
        local_role_verified: bool,
        placement_stamp: Option<PlacementStamp>,
        // 只比较同一次映射内相邻两次生效的偏移。命中仍读取当前表面树。
        last_window_offset: Option<Point<i32, Logical>>,
        // 凭据随父根释放。普通窗口空表不分配，移除根时无需扫描全体弹窗。
        direct_popups: HashMap<ObjectId, popups::DirectPopup>,
    }

    impl ManagedWindow {
        fn publishable(&self, display: &DisplayHandle) -> bool {
            let sid = &self.surface_id;
            let tid = self.toplevel.xdg_toplevel().id();
            self.local_role_verified
                && !sid.is_null()
                && !tid.is_null()
                && sid.same_client_as(&tid)
                && *sid == self.toplevel.wl_surface().id()
                && self.toplevel.alive()
                && self.toplevel.wl_surface().is_alive()
                && self._client_id.as_ref().is_some_and(|client| {
                    let h = display.backend_handle();
                    h.get_client_data(client.clone()).is_ok()
                        && h.get_client(sid.clone()).ok().as_ref() == Some(client)
                        && h.get_client(tid).ok().as_ref() == Some(client)
                })
        }
    }

    type PointerTarget = (WlSurface, Point<f64, Logical>);

    // 客户及两种 ID 均来自同一 Display 的原登记。重试不沿用数字窗号作授权。
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct PeerCut {
        window: WindowId,
        client: WlClientId,
        sid: ObjectId,
        tid: ObjectId,
        kind: CutKind,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum CutKind {
        Live,
        Separate,
        Ordinary,
        WithMenu(ObjectId, Serial),
    }

    /// 完整同步后的几何依据。关闭窗口会重算焦点，必须在关闭前拦截未同步的漂移。
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct LayoutStamp {
        focus: crate::core::focus::FocusState,
        layout: LayoutMode,
        output: OutputSize,
        gap: u32,
        split_ratio: Option<u32>,
        slots: [crate::core::workspace::SlotStackSummary; 4],
    }

    /// 可见单窗必须匹配原矩形。遮挡窗保留实际旧配置，揭示时尺寸允许合法变化。
    #[derive(Clone, Copy)]
    enum PlacementStamp {
        Visible(WindowPlacement),
        Hidden {
            size: (i32, i32),
            // 目标槽、遮挡槽及遮挡根。仅全屏允许跨槽遮挡。
            cover: Option<(u8, u8, WindowId)>,
        },
    }

    /// 提前发布机会和同代尾窗集合独立。只有最后一根通过身份复核后才允许结算。
    enum EarlyFocus {
        // 仅认可完整同步时可见、且经首删身份核验属于本批的遮挡根。
        Pending { covers: [Option<WindowId>; 4] },
        Deferred,
        Published(ObjectId),
    }

    struct RemovalTail {
        owner: WlClientId,
        remaining: HashMap<WindowId, (ObjectId, ObjectId)>,
        kind: CutKind,
        early: EarlyFocus,
    }

    #[derive(Debug, Copy, Clone, PartialEq, Eq)]
    enum CutError {
        Identity,
        Changed,
        Overlap,
        StillBusy,
        PostWriteFault,
        Incomplete,
        Pointer(smithay::input::pointer::FocusRefusal),
    }

    #[derive(Debug, Clone)]
    enum CutGate {
        Retry(Vec<PeerCut>),
        Failed(WindowId, CutError),
    }

    #[derive(Debug)]
    enum CutResult {
        NotApplicable,
        Cleared,
        Refused(CutError),
        PostWriteFault,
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
        buffers: content::Buffers,
        content_serial: u64,
        subsurface_roles: usize,
        retarget_after_dispatch: bool,
        refresh_after_submit: bool,
        _output_manager_state: OutputManagerState,
        seat: Seat<Self>,
        output: Output,
        display_handle: DisplayHandle,
        departures: shutdown::Departures,
        #[cfg(test)]
        exit_trace: shutdown::Trace,

        core: State,
        config: SkyMirrorConfig,
        anim: CardAnimationEngine,
        flip_style: CardFlipStyle,
        theme_preset: ThemePreset,
        host_focused: bool,
        dragging_divider: bool,
        divider_drag_button: Option<u32>,
        // 仅记录交给此 Seat、尚待配平的按键。焦点及抓取仍以 Smithay 为准。
        seat_buttons: SmallVec<[u32; 4]>,
        pointer_drag: Option<drag_lifetime::Drag>,
        last_under: Option<PointerTarget>,
        click_map: Option<content::Mapping>,
        // 仅在当前 StartDrag 委托期间有效。外层 None 表示未回调，Some(None) 是合法无源拖放。
        started_source: Option<Option<ObjectId>>,
        pending_spawn: Option<PendingSpawn>,

        windows: HashMap<WindowId, ManagedWindow>,
        surface_to_window: HashMap<ObjectId, WindowId>,
        toplevel_to_window: HashMap<ObjectId, WindowId>,
        cut_gate: Option<CutGate>,
        tail: Option<RemovalTail>,
        layout_stamp: Option<LayoutStamp>,

        output_size: OutputSize,
        pointer_location: Point<f64, Logical>,
        retarget_time: crate::host::RetargetTime,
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
            if let Some(blocked) = self.cut_gate.as_ref() {
                return Err(format!("unresolved removal: {blocked:?}").into());
            }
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
                buffers: content::Buffers::default(),
                content_serial: 0,
                subsurface_roles: 0,
                retarget_after_dispatch: false,
                refresh_after_submit: false,
                _output_manager_state: output_manager_state,
                seat,
                output,
                display_handle,
                departures: shutdown::Departures::default(),
                #[cfg(test)]
                exit_trace: shutdown::Trace::default(),
                core,
                flip_style: config.animation.flip_style,
                theme_preset: preset_for_theme(config.theme.clone()),
                host_focused: true,
                dragging_divider: false,
                divider_drag_button: None,
                seat_buttons: SmallVec::new(),
                pointer_drag: None,
                last_under: None,
                click_map: None,
                started_source: None,
                pending_spawn: None,
                config,
                anim: CardAnimationEngine::new(),
                windows: HashMap::new(),
                surface_to_window: HashMap::new(),
                toplevel_to_window: HashMap::new(),
                cut_gate: None,
                tail: None,
                layout_stamp: None,
                output_size: initial_size,
                pointer_location: (0.0, 0.0).into(),
                retarget_time: crate::host::RetargetTime::default(),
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
            self.inset_placements(self.core.compositor.current_layout(self.output_size))
        }

        fn inset_placements(&self, layout: Vec<WindowPlacement>) -> Vec<(u8, WindowId, Rect)> {
            layout
                .into_iter()
                .map(|p| (p.slot, p.window, self.inset_rect(p.rect)))
                .collect()
        }

        /// 根据最新布局向所有受管窗口同步尺寸与 `Activated` 状态，并更新动画目标矩形。
        fn sync_layout_and_configure(&mut self) {
            self.sync_layout_after_change(None);
        }

        fn sync_layout_after_change(&mut self, pressed_on: Option<PointerTarget>) {
            if self.cut_gate.is_some() {
                return;
            }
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
            let mut placements = self
                .core
                .compositor
                .layout_with_visible_focus(size, previous);
            let focused_win = self.core.compositor.focus.window;

            for placement in &mut placements {
                let win_id = placement.window;
                let rect = self.inset_rect(placement.rect);
                placement.rect = rect;
                if self.config.animation.enabled {
                    self.anim.set_layout_target(win_id, rect_to_anim(rect));
                }
            }

            self.layout_stamp = self.capture_layout();
            for (&win_id, managed) in &mut self.windows {
                managed.placement_stamp = None;
                if managed.window_id != win_id
                    || self.surface_to_window.get(&managed.surface_id) != Some(&win_id)
                    || self
                        .toplevel_to_window
                        .get(&managed.toplevel.xdg_toplevel().id())
                        != Some(&win_id)
                    || !managed.publishable(&self.display_handle)
                {
                    continue;
                }
                let placement = placements.iter().find(|p| p.window == win_id);
                let placement_size = placement.map(|p| Self::placement_size(p.rect));

                let is_focused = self.host_focused && focused_win == Some(win_id);

                if let Some(initial) = &mut managed.initial {
                    // 等待首交期间隐藏也保留最近尺寸（包括输出变化），不提前写实发缓存和位置证据。
                    initial.size = placement_size.or(resized_bounds).or(initial.size);
                    initial.activated = placement_size.is_some() && is_focused;
                    continue;
                }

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
                    Self::publish_configuration(managed, decision);
                }
                if self.layout_stamp.is_none() {
                    continue;
                }
                // 只有通过本轮角色与双向登记校验的窗可以留证。输出变化也会配置隐藏窗，
                // 因此必须在配置之后记录旧尺寸，不能拿揭示目标的尺寸作历史凭据。
                managed.placement_stamp = Self::placement_evidence(
                    self.core.compositor.current_workspace(),
                    managed,
                    placement.copied(),
                );
            }
            if self.layout_stamp.is_some() {
                self.remember_covered(&placements, None);
            }
            self.reconcile_popups();
            // 即使尺寸和焦点不变，槽位平移也会改变弹窗相对输出的边界。
            for placement in &placements {
                self.reconstrain_popups(placement.window, Some(placement.rect));
            }
            self.sync_keyboard_focus();
            // 布局会在静止指针下移动或隐藏窗口，下一次点击不会自带 motion。
            self.revoke_stale_click(Some(&placements));
            self.revoke_hidden_content(&placements);
            if self.click_map.is_none() || self.click_start().is_none() {
                let popup = self.deferred_popup();
                if self.tail.is_some() || popup {
                    // 从本次布局到这里，弹窗同步和撤权均不改变几何。只复用内缩后的
                    // 矩形和顺序，命中仍按最新弹窗、子面与按压状态重新查询。
                    let placed: SmallVec<[(u8, WindowId, Rect); 4]> = placements
                        .iter()
                        .map(|p| (p.slot, p.window, p.rect))
                        .collect();
                    // 仅在本轮必做完整命中时领取之前的请求。沿用尾刷的失效撤权，
                    // 下面的撤权或指针派发若再次置位，仍由原 flush 出口处理。
                    if popup
                        && self.host_focused
                        && pressed_on.is_none()
                        && self.seat_buttons.is_empty()
                        && std::mem::take(&mut self.retarget_after_dispatch)
                    {
                        self.revoke_invalid_content(&[]);
                    }
                    self.retarget_pointer_in(pressed_on, Some(&placed), None);
                } else {
                    self.retarget_pointer(pressed_on);
                }
            }
            self.needs_redraw = true;
        }

        fn publish_configuration(managed: &mut ManagedWindow, decision: WindowConfigureDecision) {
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

        // 在根提交回调退出 with_states 后才能发送。建角和初交之间可能已有多轮布局。
        fn publish_initial(&mut self, id: WindowId, sid: &ObjectId) {
            let Some(w) = self.windows.get_mut(&id) else {
                return;
            };
            if w.window_id != id
                || w.surface_id != *sid
                || self.surface_to_window.get(sid) != Some(&id)
                || self.toplevel_to_window.get(&w.toplevel.xdg_toplevel().id()) != Some(&id)
                || !w.publishable(&self.display_handle)
            {
                return;
            }
            let Some(decision) = w.initial.take() else {
                return;
            };
            Self::publish_configuration(w, decision);

            // 只为本次实发的窗口补记交接凭据。沿用最近完整同步的摘要，不推进删除批次或重派焦点。
            if self.cut_gate.is_some()
                || self.tail.is_some()
                || self.layout_stamp.is_none()
                || self.layout_stamp != self.capture_layout()
            {
                return;
            }
            let placements = self.core.compositor.current_layout(self.output_size);
            let placement = placements
                .iter()
                .find(|p| p.window == id)
                .copied()
                .map(|mut p| {
                    p.rect = self.inset_rect(p.rect);
                    p
                });
            let Some(w) = self.windows.get_mut(&id) else {
                return;
            };
            if let Some(p) = placement {
                if decision.size == Some(Self::placement_size(p.rect)) {
                    w.placement_stamp = Self::placement_evidence(
                        self.core.compositor.current_workspace(),
                        w,
                        Some(p),
                    );
                }
            } else {
                // 由当前槽的实际成员和遮挡根共同证明，不能只凭不在可见列表中就建立遮挡关系。
                self.remember_covered(&placements, Some(id));
            }
        }

        fn placement_evidence(
            workspace: Option<&Workspace>,
            w: &ManagedWindow,
            placement: Option<WindowPlacement>,
        ) -> Option<PlacementStamp> {
            use crate::core::workspace::SlotContent;
            if let Some(p) = placement {
                let slot = workspace?.slots.get(p.slot as usize)?;
                (slot.id == p.slot
                    && matches!(slot.content, SlotContent::Single(id) if id == w.window_id))
                .then_some(PlacementStamp::Visible(p))
            } else if w.last_configured_activated == Some(false) {
                Some(PlacementStamp::Hidden {
                    size: w.last_configured_size?,
                    cover: None,
                })
            } else {
                None
            }
        }

        fn capture_layout(&self) -> Option<LayoutStamp> {
            let core = &self.core.compositor;
            let ws = core.current_workspace()?;
            if core.focus.workspace != ws.id || self.output_size != core.current_output_size() {
                return None;
            }
            // 摘要按数组顺序生成，遮挡根按槽号复核。两者错位时不能提前交接。
            if ws
                .slots
                .iter()
                .enumerate()
                .any(|(i, slot)| slot.id as usize != i)
            {
                return None;
            }
            Some(LayoutStamp {
                focus: core.focus,
                layout: ws.layout,
                output: self.output_size,
                gap: self.config.theme.slot_gap_px,
                split_ratio: (ws.layout == LayoutMode::Split)
                    .then(|| ws.effective_split_ratio().to_bits()),
                slots: ws.fixed_slot_stack_summaries(None),
            })
        }

        // 全屏只认实际占屏根，其他布局只认同槽的可见栈顶。
        // 按槽遍历成员一次，避免为每扇隐藏窗反复搜索深栈。
        fn remember_covered(&mut self, placements: &[WindowPlacement], only: Option<WindowId>) {
            use crate::core::workspace::SlotContent;
            let Some(ws) = self.core.compositor.current_workspace() else {
                return;
            };
            for slot in &ws.slots {
                let cover = if ws.layout == LayoutMode::Fullscreen {
                    placements.first()
                } else {
                    placements.iter().find(|p| p.slot == slot.id)
                };
                let Some(cover) = cover else { continue };
                let members = match &slot.content {
                    SlotContent::Empty => continue,
                    SlotContent::Single(id) => std::slice::from_ref(id),
                    SlotContent::Stack(stack) => stack.windows.as_slice(),
                };
                for &id in members {
                    if id == cover.window || only.is_some_and(|target| target != id) {
                        continue;
                    }
                    let Some(w) = self.windows.get_mut(&id) else {
                        continue;
                    };
                    if only.is_some() {
                        w.placement_stamp = Self::placement_evidence(Some(ws), w, None);
                    }
                    if let Some(PlacementStamp::Hidden { cover: witness, .. }) =
                        &mut w.placement_stamp
                    {
                        *witness = Some((slot.id, cover.slot, cover.window));
                    }
                }
            }
        }

        // 这里的可见目标已由 Core 在本次关闭后解析，不能再跳过无资格的槽顶去找下一窗。
        fn early_successor(
            &self,
            mut placed: WindowPlacement,
            covers: &[Option<WindowId>; 4],
        ) -> Option<(i32, i32)> {
            let id = placed.window;
            let layout = self.layout_stamp.as_ref()?.layout;
            let keyboard = self.seat.get_keyboard()?;
            if !self.host_focused
                || self.popup_owner().is_some()
                || keyboard.is_grabbed()
                || keyboard.current_focus().is_some()
                || self.layout_stamp != self.capture_layout()
            {
                return None;
            }
            let w = self.pointer_window(id)?;
            placed.rect = self.inset_rect(placed.rect);
            let size = Self::placement_size(placed.rect);
            let old_size = match w.placement_stamp? {
                PlacementStamp::Visible(old) if old == placed => size,
                PlacementStamp::Hidden {
                    size,
                    cover: Some((target_slot, cover_slot, by)),
                } if target_slot == placed.slot
                    && covers.get(cover_slot as usize) == Some(&Some(by))
                    && (layout == LayoutMode::Fullscreen || target_slot == cover_slot)
                    && !self.core.registry.is_alive(by)
                    && !self.windows.contains_key(&by) =>
                {
                    size
                }
                _ => return None,
            };
            if w.last_configured_size != Some(old_size)
                || w.last_configured_activated != Some(false)
                || !w.remap_armed
                || w.last_buffer_error.is_some()
                || !(w.pending_buffer.as_ref().is_some_and(|b| b.is_alive()) || w.texture.is_some())
                || !self.core.registry.is_alive(id)
                || w.window_id != id
                || self.surface_to_window.get(&w.surface_id) != Some(&id)
                || self.toplevel_to_window.get(&w.toplevel.xdg_toplevel().id()) != Some(&id)
            {
                return None;
            }
            Some(size)
        }

        fn publish_successor(&mut self) {
            let Some(tail) = &self.tail else { return };
            let EarlyFocus::Pending { covers } = &tail.early else {
                return;
            };
            if tail.remaining.is_empty() {
                return;
            }
            // 原始焦点可能指向 Split 隐藏槽。只有解析出的可见根仍待删才保留重选机会。
            let target = self.core.compositor.visible_successor();
            if target.is_some_and(|p| tail.remaining.contains_key(&p.window)) {
                return;
            }
            let eligible = target.and_then(|p| {
                self.early_successor(p, covers)
                    .map(|size| (p.slot, p.window, size))
            });
            let Some(tail) = self.tail.as_mut() else {
                return;
            };
            tail.early = EarlyFocus::Deferred;
            let Some((slot, id, size)) = eligible else {
                return;
            };
            // 先经 Core 命令校正并复核目标，成功后才允许配置、键焦和数据焦点对外生效。
            if self.core.compositor.focus.window != Some(id)
                || self.core.compositor.focus.slot != slot
            {
                self.request_action(Action::FocusSlot(slot));
                if self.core.compositor.focus.window != Some(id)
                    || self.core.compositor.focus.slot != slot
                {
                    return;
                }
            }
            let (Some(tail), Some(w)) = (self.tail.as_mut(), self.windows.get_mut(&id)) else {
                return;
            };
            tail.early = EarlyFocus::Published(w.toplevel.wl_surface().id());
            let decision = WindowConfigureDecision {
                size: Some(size),
                activated: true,
            };
            Self::publish_configuration(w, decision);
            self.sync_keyboard_focus();
        }

        // 删除提交只负责释放该根并经 Core 关闭。统一在每次提交后的结算点
        // 校准可见后继，首删出口即保持一致。只允许最后一根执行完整同步。
        fn settle_removal(&mut self) {
            self.publish_successor();
            if self
                .tail
                .as_ref()
                .is_some_and(|tail| !tail.remaining.is_empty())
            {
                return;
            }
            self.sync_layout_and_configure();
            self.tail = None;
        }

        fn placement_size(rect: Rect) -> (i32, i32) {
            (rect.width.max(1) as i32, rect.height.max(1) as i32)
        }

        /// Core 在解映期间保留选中窗口，但 Seat 只能聚焦仍有输入资格的目标。
        fn sync_keyboard_focus(&mut self) {
            if self.cut_gate.is_some() {
                return;
            }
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
                        .and_then(|id| self.pointer_window(id))
                        .map(|w| w.toplevel.wl_surface().clone())
                })
                .flatten();

            if let Some(keyboard) = self.seat.get_keyboard() {
                // 只抑制本次尾同步中已发布、仍精确命中的键焦。抓取和失焦照常派发。
                if let Some(tail) = &self.tail
                    && tail.remaining.is_empty()
                    && let EarlyFocus::Published(root) = &tail.early
                    && target_surface.as_ref().is_some_and(|s| s.id() == *root)
                    && !keyboard.is_grabbed()
                    && keyboard.current_focus() == target_surface
                {
                    return;
                }
                let serial = SERIAL_COUNTER.next_serial();
                keyboard.set_focus(self, target_surface, serial);
                // Smithay 0.7 的 leave 分支没有 focus_changed(None) 回调。
                if keyboard.current_focus().is_none() {
                    set_data_device_focus(&self.display_handle, &self.seat, None);
                }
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
                if let Some(placement) = self
                    .core
                    .compositor
                    .visible_slot_placement(outcome.slot, self.output_size)
                {
                    let rect = self.inset_rect(placement.rect);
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
            if self.config.animation.enabled && !new_config.animation.enabled {
                // 禁用期间布局仍会变化。连同过渡一起清掉旧矩形，重开时以当前布局为起点。
                self.anim = CardAnimationEngine::new();
            }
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
            let windows = &self.windows;
            if session_lifecycle::restore(path, &mut self.core, |id| windows.contains_key(&id))? {
                self.sync_layout_and_configure();
            }
            Ok(())
        }

        /// 将当前纯数据工作区、布局与焦点状态保存到会话文件。
        fn save_session_to_path(&mut self, path: &Path) -> std::io::Result<()> {
            #[cfg(test)]
            {
                self.exit_trace.saves += 1;
            }
            if let Some(blocked) = self.cut_gate.as_ref() {
                return Err(std::io::Error::other(format!(
                    "unsaved removal: {blocked:?}"
                )));
            }
            // 两处都先拒绝 Retry 和 Failed，确保保存不会消费重试或覆盖首错。
            // 清退前先检查回调是否齐全，不能靠清退补删来掩盖缺尾。
            self.finish_removals()?;
            self.prune_disconnected_windows();
            if let Some(blocked) = self.cut_gate.as_ref() {
                return Err(std::io::Error::other(format!(
                    "save prune refused: {blocked:?}"
                )));
            }
            // 清退也可能留下未完成的同代批次，写入快照前再次检查。
            self.finish_removals()?;
            session_lifecycle::save(path, &self.core)
        }

        /// 总是回收启动中的子进程，仅在恢复与运行都没有出错时保存。
        fn finish_session(
            &mut self,
            path: &Path,
            outcome: Result<(), Box<dyn std::error::Error>>,
        ) -> Result<(), Box<dyn std::error::Error>> {
            cleanup_pending_spawn(&mut self.pending_spawn);
            session_lifecycle::finish(path, outcome, |path| self.save_session_to_path(path))
        }

        /// 一键启动配置中的终端程序并连接到当前 Sky Mirror Wayland socket。
        fn spawn_terminal(&self) -> Option<(u32, std::process::Child)> {
            terminal_spawn::spawn_terminal(&self.config.terminal_command, &self.socket_name)
        }

        /// 清理已断开连接客户端残留的窗口，并回收过期或已退出的待分配终端进程。
        fn prune_disconnected_windows(&mut self) {
            if self.cut_gate.is_some() {
                return;
            }
            prune_pending_spawn(&mut self.pending_spawn, Instant::now());
            self.cleanup_popups();
            let mut dead_windows: Vec<WindowId> = self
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
            // 主动清理没有协议顺序，按登记窗口号排序，同一连接代连续处理。
            dead_windows.sort_unstable();
            let mut groups = Vec::<Vec<WindowId>>::new();
            let mut indices = HashMap::new();
            for id in dead_windows {
                let owner = self.windows[&id]._client_id.clone();
                let index = *indices.entry(owner).or_insert_with(|| {
                    groups.push(Vec::new());
                    groups.len() - 1
                });
                groups[index].push(id);
            }
            for id in groups.into_iter().flatten() {
                if self.remove_managed_window(id, None) {
                    self.settle_removal();
                }
                if matches!(self.cut_gate, Some(CutGate::Failed(..))) {
                    return;
                }
            }
        }

        /// 登记时以同一 Display 查回资源并核 Arc 身份。协议号、槽号和代号本身都不能跨 Display。
        fn local_role(&self, root: &WlSurface, role: &impl Resource, owner: &WlClientId) -> bool {
            let sid = root.id();
            let tid = role.id();
            let h = self.display_handle.backend_handle();
            !sid.is_null()
                && !tid.is_null()
                && sid.same_client_as(&tid)
                && h.get_client(sid.clone()).ok().as_ref() == Some(owner)
                && h.get_client(tid).ok().as_ref() == Some(owner)
                && WlSurface::from_id(&self.display_handle, sid)
                    .ok()
                    .is_some_and(|local| {
                        local
                            .object_data()
                            .zip(root.object_data())
                            .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
                    })
        }

        // 角色回调直接传回原句柄。prune 仅用入表凭据，不伪造 destroyed 的 ClientId 参数。
        fn peer_cut(
            &self,
            window: WindowId,
            role: Option<&ToplevelSurface>,
        ) -> Result<PeerCut, CutError> {
            let w = self.windows.get(&window).ok_or(CutError::Identity)?;
            let sid = &w.surface_id;
            let tid = w.toplevel.xdg_toplevel().id();
            if w.window_id != window
                || sid.is_null()
                || tid.is_null()
                || !sid.same_client_as(&tid)
                || w.toplevel.wl_surface().id() != *sid
                || self.surface_to_window.get(sid) != Some(&window)
                || self.toplevel_to_window.get(&tid) != Some(&window)
                || !self.core.registry.is_alive(window)
            {
                return Err(CutError::Identity);
            }
            if let Some(surface) = role {
                let same_resource = |a: &WlSurface, b: &WlSurface| {
                    a.object_data()
                        .zip(b.object_data())
                        .is_some_and(|(x, y)| Arc::ptr_eq(x, y))
                };
                if surface.wl_surface().id() != *sid
                    || surface.xdg_toplevel().id() != tid
                    || !same_resource(surface.wl_surface(), w.toplevel.wl_surface())
                {
                    return Err(CutError::Identity);
                }
            }
            let client = w._client_id.as_ref().ok_or(CutError::Identity)?;
            if !w.local_role_verified {
                return Err(CutError::Identity);
            }
            let h = self.display_handle.backend_handle();
            let kind = if h.get_client_data(client.clone()).is_ok() {
                if role.is_none() && w.toplevel.alive() && w.toplevel.wl_surface().is_alive() {
                    return Err(CutError::Changed);
                }
                CutKind::Live
            } else if self.pointer_drag.is_some() || !self.seat_buttons.is_empty() {
                CutKind::Separate
            } else if let Some(menu) = self.popup_focus() {
                if menu.id().is_null() {
                    return Err(CutError::Identity);
                }
                if menu.id().same_client_as(sid) {
                    CutKind::Separate
                } else {
                    let keyboard = self.seat.get_keyboard().ok_or(CutError::Changed)?;
                    let serial = self.popup_active_serial().ok_or(CutError::Changed)?;
                    if keyboard.current_focus().map(|f| f.id()) != Some(menu.id())
                        || h.get_client(menu.id()).is_err()
                        || keyboard.with_grab(|s, g| {
                            s == serial && g.is::<smithay::desktop::PopupKeyboardGrab<Self>>()
                        }) != Some(true)
                    {
                        return Err(CutError::Changed);
                    }
                    CutKind::WithMenu(menu.id(), serial)
                }
            } else if self.popup_owner().is_some()
                || self.click_map.is_some()
                || self.seat.get_keyboard().is_some_and(|k| k.is_grabbed())
            {
                CutKind::Separate
            } else {
                CutKind::Ordinary
            };
            Ok(PeerCut {
                window,
                client: client.clone(),
                sid: sid.clone(),
                tid,
                kind,
            })
        }

        // 前置拒绝不写焦点。操作后不变量破坏必须单独终止，禁止当作 Busy 重试。
        fn revoke_departed(
            &mut self,
            client: &WlClientId,
            anchor: &ObjectId,
            grab: Option<Serial>,
        ) -> CutResult {
            use CutResult::*;
            if anchor.is_null() {
                return Refused(CutError::Identity);
            }
            if self
                .display_handle
                .backend_handle()
                .get_client_data(client.clone())
                .is_ok()
            {
                return NotApplicable;
            }
            let Some(keyboard) = self.seat.get_keyboard() else {
                return Refused(CutError::Changed);
            };
            let clear_key = match keyboard.current_focus() {
                Some(f) if f.id().is_null() => return Refused(CutError::Identity),
                Some(f) => f.id().same_client_as(anchor),
                None => false,
            };
            if clear_key && keyboard.is_grabbed() {
                return Refused(CutError::Changed);
            }
            let cache = match &self.last_under {
                Some((s, _)) if s.id().is_null() => return Refused(CutError::Identity),
                Some((s, _)) => s.id().same_client_as(anchor),
                None => false,
            };
            let Some(p) = self.seat.get_pointer() else {
                return Refused(CutError::Changed);
            };
            if let Some(serial) = grab {
                match p.try_matches_grab::<smithay::desktop::PopupPointerGrab<Self>>(serial) {
                    Ok(true) => (),
                    Ok(false) => return Refused(CutError::Changed),
                    Err(e) => return Refused(CutError::Pointer(e)),
                }
            }
            if let Err(e) = p.invalidate_disconnected_focus(anchor) {
                return Refused(CutError::Pointer(e));
            }
            if cache {
                self.last_under = None;
            }
            if clear_key {
                let serial = SERIAL_COUNTER.next_serial();
                keyboard.set_focus(self, None, serial);
                if keyboard.current_focus().is_some() {
                    return PostWriteFault;
                }
                set_data_device_focus(&self.display_handle, &self.seat, None);
            }
            Cleared
        }

        // 首次撤权覆盖已离表的完整连接代。只有该代连续且身份匹配的销毁回调
        // 才可共用末次布局，活连接的显式销毁始终独立结算。
        fn commit_cut(&mut self, cut: &PeerCut) -> Result<(), CutError> {
            let continuation = self.tail.as_ref().is_some_and(|tail| {
                tail.kind == cut.kind
                    && tail.owner == cut.client
                    && tail
                        .remaining
                        .get(&cut.window)
                        .is_some_and(|(s, t)| *s == cut.sid && *t == cut.tid)
            });
            if self.tail.is_some() && !continuation {
                return Err(CutError::Changed);
            }
            if !continuation {
                let mut next = None;
                if matches!(cut.kind, CutKind::Ordinary | CutKind::WithMenu(..)) {
                    if !self.valid_press_ids() {
                        return Err(CutError::Identity);
                    }
                    let mut remaining = HashMap::new();
                    for (&id, w) in &self.windows {
                        if id == cut.window || w._client_id.as_ref() != Some(&cut.client) {
                            continue;
                        }
                        let peer = self.peer_cut(id, None)?;
                        if peer.client != cut.client
                            || peer.kind != cut.kind
                            || !peer.sid.same_client_as(&cut.sid)
                        {
                            return Err(CutError::Identity);
                        }
                        remaining.insert(id, (peer.sid, peer.tid));
                    }
                    if !remaining.is_empty() {
                        let lost_key = self
                            .seat
                            .get_keyboard()
                            .and_then(|k| k.current_focus())
                            .is_some_and(|s| !s.id().is_null() && s.id().same_client_as(&cut.sid));
                        next = Some(RemovalTail {
                            owner: cut.client.clone(),
                            kind: cut.kind.clone(),
                            early: if lost_key && let Some(stamp) = self.layout_stamp {
                                let covers = stamp.slots.map(|s| {
                                    s.active_window.filter(|id| {
                                        *id == cut.window || remaining.contains_key(id)
                                    })
                                });
                                EarlyFocus::Pending { covers }
                            } else {
                                EarlyFocus::Deferred
                            },
                            remaining,
                        });
                    }
                }
                let result = match &cut.kind {
                    CutKind::Live | CutKind::Separate => CutResult::NotApplicable,
                    CutKind::Ordinary => self.revoke_departed(&cut.client, &cut.sid, None),
                    CutKind::WithMenu(_, serial) => {
                        self.revoke_departed(&cut.client, &cut.sid, Some(*serial))
                    }
                };
                match result {
                    CutResult::Refused(reason) => return Err(reason),
                    CutResult::PostWriteFault => return Err(CutError::PostWriteFault),
                    CutResult::NotApplicable
                        if !matches!(cut.kind, CutKind::Live | CutKind::Separate) =>
                    {
                        return Err(CutError::Changed);
                    }
                    CutResult::Cleared => {
                        self.revoke_generation_press(&cut.sid);
                    }
                    _ => (),
                }
                self.tail = next;
            } else if let Some(tail) = &mut self.tail {
                tail.remaining.remove(&cut.window);
            }
            self.commit_removal(cut.window);
            Ok(())
        }

        // 保留首次拒绝原因。活连接的显式销毁也需完整登记凭据，不能只凭窗口号删除。
        fn remove_managed_window(&mut self, id: WindowId, role: Option<&ToplevelSurface>) -> bool {
            if matches!(self.cut_gate, Some(CutGate::Failed(..))) {
                return false;
            }
            let cut = match self.peer_cut(id, role) {
                Ok(v) => v,
                Err(reason) => {
                    self.cut_gate = Some(CutGate::Failed(id, reason));
                    return false;
                }
            };
            if self.deferred_popup() {
                self.stop_interleaving();
                return false;
            }
            if let Some(CutGate::Retry(queue)) = &mut self.cut_gate {
                if let Some(old) = queue.iter().find(|old| old.window == id) {
                    if old != &cut {
                        self.cut_gate = Some(CutGate::Failed(id, CutError::Changed));
                    }
                } else if cut.kind == CutKind::Separate {
                    self.stop_interleaving();
                } else {
                    queue.push(cut);
                }
                return false;
            }
            match self.commit_cut(&cut) {
                Ok(()) => true,
                Err(reason) => {
                    use smithay::input::pointer::FocusRefusal::Busy;
                    self.cut_gate = Some(match reason {
                        CutError::Pointer(Busy) => {
                            self.remember_menu_retry(&cut);
                            CutGate::Retry(vec![cut])
                        }
                        _ => CutGate::Failed(id, reason),
                    });
                    false
                }
            }
        }

        fn drain_cuts(&mut self, queue: Vec<PeerCut>) -> Result<(), (WindowId, CutError)> {
            // 先整批核对，逐项再验，以防中途布局改变了弹窗抓取。
            for cut in &queue {
                if self.peer_cut(cut.window, None).as_ref() != Ok(cut) {
                    return Err((cut.window, CutError::Changed));
                }
            }
            self.check_popup_retry(&queue)?;
            self.cut_gate = None;
            // 入队前只有队首实际遇到一次未写入的 WouldBlock。后继每个完整连接代
            // 各有一次重验，队首不得再领取预算。只重验当前见证，绝不回放已提交的代。
            let mut retried = HashSet::new();
            if let Some(first) = queue.first() {
                retried.insert(first.client.clone());
            }
            for cut in queue {
                use smithay::input::pointer::FocusRefusal::Busy;
                let checked = |state: &mut Self| {
                    if state.peer_cut(cut.window, None).as_ref() != Ok(&cut) {
                        return Err(CutError::Changed);
                    }
                    state.commit_cut(&cut)
                };
                let mut result = checked(self);
                if result == Err(CutError::Pointer(Busy)) && retried.insert(cut.client.clone()) {
                    result = checked(self);
                }
                if let Err(reason) = result {
                    let failure = match reason {
                        CutError::Pointer(Busy) => CutError::StillBusy,
                        e => e,
                    };
                    return Err((cut.window, failure));
                }
                self.settle_popup_retry().map_err(|e| (cut.window, e))?;
            }
            Ok(())
        }

        // 只在 dispatch / prune 出口重验，不泵新事件，不等待锁。
        fn finish_removals(&mut self) -> std::io::Result<()> {
            let result = match self.cut_gate.clone() {
                Some(CutGate::Failed(id, reason)) => Err((id, reason)),
                Some(CutGate::Retry(queue)) => self.drain_cuts(queue),
                None => Ok(()),
            };
            result
                .and_then(
                    |()| match self.tail.as_ref().and_then(|t| t.remaining.keys().min()) {
                        Some(&id) => Err((id, CutError::Incomplete)),
                        None => Ok(()),
                    },
                )
                .map_err(|(id, reason)| {
                    self.drop_menu_retry();
                    self.cut_gate = Some(CutGate::Failed(id, reason));
                    let message = match reason {
                        CutError::Incomplete => format!("window {id} missing removal callback"),
                        // 写后故障可能发生在首删前的键焦复核，也可能发生在首删后的弹窗结算。
                        CutError::PostWriteFault => {
                            format!("window {id} removal failed after state change: {reason:?}")
                        }
                        _ => format!("window {id} first removal refused: {reason:?}"),
                    };
                    std::io::Error::other(message)
                })
        }

        fn stop_interleaving(&mut self) {
            if let Some(CutGate::Retry(queue)) = &self.cut_gate {
                if let Some(v) = queue.first() {
                    self.cut_gate = Some(CutGate::Failed(v.window, CutError::Overlap));
                }
            }
        }

        fn commit_removal(&mut self, win_id: WindowId) {
            if let Some(w) = self.windows.get(&win_id) {
                self.before_drag_destroy(w.surface_id.clone());
            }

            if let Some(managed) = self.windows.remove(&win_id) {
                self.anim.forget_window_layout(win_id);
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
            // 只允许本批经身份核验的 close 推进快照。外部漂移只取消早授，不消费余根。
            let pending = self
                .tail
                .as_ref()
                .is_some_and(|t| matches!(t.early, EarlyFocus::Pending { .. }));
            let unchanged = pending
                && self.layout_stamp.is_some()
                && self.layout_stamp == self.capture_layout();
            let event = BackendEvent::WindowClosed { window: win_id };
            self.core
                .handle_command(BackendEventTranslator::translate(event));
            if pending {
                self.layout_stamp = if unchanged {
                    self.capture_layout()
                } else {
                    None
                };
            }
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

        /// 选槽和布局共用命令入口，调用方在原位置同步布局并保留按下时的命中信息。
        fn request_action(&mut self, action: Action) {
            let event = BackendEvent::ActionRequested(action);
            self.core
                .handle_command(BackendEventTranslator::translate(event));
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
                        let event =
                            BackendEvent::ActionRequested(Action::MoveFocusedWindowToSlot(0));
                        self.core
                            .handle_command(BackendEventTranslator::translate(event));
                    } else {
                        self.request_action(Action::FocusSlot(0));
                    }
                    self.sync_layout_and_configure();
                    true
                }
                XKB_KEY_2 => {
                    if self.modifiers.shift() {
                        let event =
                            BackendEvent::ActionRequested(Action::MoveFocusedWindowToSlot(1));
                        self.core
                            .handle_command(BackendEventTranslator::translate(event));
                    } else {
                        self.request_action(Action::FocusSlot(1));
                    }
                    self.sync_layout_and_configure();
                    true
                }
                XKB_KEY_3 => {
                    if self.modifiers.shift() {
                        let event =
                            BackendEvent::ActionRequested(Action::MoveFocusedWindowToSlot(2));
                        self.core
                            .handle_command(BackendEventTranslator::translate(event));
                    } else {
                        self.request_action(Action::FocusSlot(2));
                    }
                    self.sync_layout_and_configure();
                    true
                }
                XKB_KEY_4 => {
                    if self.modifiers.shift() {
                        let event =
                            BackendEvent::ActionRequested(Action::MoveFocusedWindowToSlot(3));
                        self.core
                            .handle_command(BackendEventTranslator::translate(event));
                    } else {
                        self.request_action(Action::FocusSlot(3));
                    }
                    self.sync_layout_and_configure();
                    true
                }
                XKB_KEY_SPACE | XKB_KEY_L => {
                    self.request_action(Action::CycleLayout);
                    if let Some(ws) = self.core.compositor.current_workspace() {
                        println!("[Sky Mirror] 布局已切换为: {:?}", ws.layout);
                    }
                    self.sync_layout_and_configure();
                    true
                }
                XKB_KEY_F => {
                    self.request_action(Action::SetLayoutFullscreen);
                    println!("[Sky Mirror] 布局已切换为: Fullscreen");
                    self.sync_layout_and_configure();
                    true
                }
                XKB_KEY_S => {
                    self.request_action(Action::SetLayoutSplit);
                    println!("[Sky Mirror] 布局已切换为: Split");
                    self.sync_layout_and_configure();
                    true
                }
                XKB_KEY_G => {
                    self.request_action(Action::SetLayoutGrid);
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
                XKB_KEY_LEFT_BRACE | XKB_KEY_MINUS | XKB_KEY_RIGHT_BRACE | XKB_KEY_EQUAL => {
                    let delta = if matches!(keycode, XKB_KEY_LEFT_BRACE | XKB_KEY_MINUS) {
                        -0.05
                    } else {
                        0.05
                    };
                    let next = self.core.adjust_split_ratio_by(delta);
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
            let drag = self.seat.get_pointer().and_then(|p| {
                let serial = p.with_grab(|s, g| g.is::<DnDGrab<Self>>().then_some(s))??;
                Some((p, serial))
            });
            // DnDGrab::unset 会按当前 offer 决定是否投放。必须先通过失焦同步
            // 给原拖放发送 motion(None)，使目标 leave 并撤销已协商的 offer。
            self.sync_layout_and_configure();
            if let Some((p, serial)) = drag
                && p.with_grab(|s, g| s == serial && g.is::<DnDGrab<Self>>()) == Some(true)
            {
                self.cancel_pointer_buttons(&p);
            }
            self.release_unfocused_keys();
        }

        /// 宿主可能不回送松键。菜单与拖放撤销后才配平 Seat，避免给客户端补发释放。
        fn release_unfocused_keys(&mut self) {
            let Some(keyboard) = self.seat.get_keyboard() else {
                return;
            };
            if keyboard.current_focus().is_some() || keyboard.is_grabbed() {
                eprintln!("[Sky Mirror] 失焦后键盘仍有目标或抓取，跳过内部松键");
                return;
            }
            // 快照不持有 Seat 锁。沿正常路径同时更新 XKB 和换焦时的按住集合。
            let time = self.start_time.elapsed().as_millis() as u32;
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

        /// 宿主窗口恢复焦点时恢复 Activated、keyboard focus 和 pointer focus。
        fn restore_host_focus(&mut self) {
            self.host_focused = true;
            self.sync_layout_and_configure();
        }

        fn handle_keyboard_edge(
            &mut self,
            keycode: Keycode,
            state: KeyState,
            clock: impl FnOnce() -> u32,
        ) {
            if !self.host_focused {
                return;
            }
            let Some(keyboard) = self.seat.get_keyboard() else {
                return;
            };
            // 快捷键在 Seat 外消费，其余按键全部 Forward。重复按下不能重新选择归属。
            let held = keyboard.pressed_keys().contains(&keycode);
            if state == KeyState::Pressed
                && (held || self.consumed_shortcuts.contains(&keycode.raw()))
            {
                return;
            }
            if self.handle_compositor_shortcut(keycode.raw(), state) {
                return;
            }
            // 普通切窗会用 enter.keys 同步持键。仅过滤 Seat 未接纳或已配平的释放。
            if state == KeyState::Released && !held {
                return;
            }
            let serial = SERIAL_COUNTER.next_serial();
            let time = clock();
            if state == KeyState::Pressed {
                self.remember_press(serial, keyboard.current_focus());
            }
            keyboard.input::<(), _>(self, keycode, state, serial, time, |_, _, _| {
                FilterResult::Forward
            });
        }

        /// 宿主队列按到达顺序派发，关闭通知位于最后一批命令之后。
        fn handle_host_event(&mut self, event: WinitEvent) {
            match event {
                _ if self.cut_gate.is_some() => (),
                WinitEvent::Resized { size, .. } => self.resize_host(size),
                WinitEvent::Input(input) => self.handle_winit_input(input),
                WinitEvent::Redraw => self.needs_redraw = true,
                WinitEvent::CloseRequested => self.should_quit = true,
                WinitEvent::Focus(false) => self.clear_host_focus(),
                WinitEvent::Focus(true) => self.restore_host_focus(),
            }
        }

        /// 将 Winit 输入事件分发到快捷键或聚焦的 Wayland 客户端。
        fn handle_winit_input(&mut self, event: SmithayInputEvent<winit::WinitInput>) {
            if self.cut_gate.is_some() {
                return;
            }
            match event {
                SmithayInputEvent::Keyboard { event } => {
                    let keycode = event.key_code();
                    let state = event.state();
                    self.handle_keyboard_edge(keycode, state, || event.time_msec());
                }
                SmithayInputEvent::PointerMotionAbsolute { event } => {
                    let pos = event.position_transformed(
                        (
                            self.output_size.width as i32,
                            self.output_size.height as i32,
                        )
                            .into(),
                    );
                    self.handle_pointer_motion(pos, event.time_msec());
                }
                SmithayInputEvent::PointerButton { event } => {
                    self.handle_pointer_button(
                        event.button_code(),
                        event.state(),
                        event.time_msec(),
                    );
                }
                SmithayInputEvent::PointerAxis { event } => {
                    if self.revoke_stale_click(None) {
                        self.retarget_pointer_in(None, None, Some(event.time_msec()));
                    }
                    if !self.host_focused {
                        return;
                    }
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

        /// 将所有待导入的 SHM buffer 导入为 GLES texture 并立即释放 `wl_buffer`。
        fn import_pending_buffers(
            &mut self,
            renderer: &mut GlesRenderer,
            changes: &mut content::InputChanges,
        ) {
            for managed in self.windows.values_mut() {
                let Some(buffer) = managed.pending_buffer.take() else {
                    continue;
                };
                let root = managed.toplevel.wl_surface();
                let children = self.subsurface_roles > 0
                    && !smithay::wayland::compositor::get_children(root).is_empty();
                changes.refresh |= children || managed.content.custom_input();
                let solid = smithay::backend::renderer::buffer_has_alpha(&buffer) == Some(false);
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
                        managed.content.uploaded(solid);
                        managed.texture = Some(texture);
                        managed.last_buffer_error = None;
                        self.needs_redraw = true;
                    }
                    Err(err) => {
                        // 单个坏 buffer 只丢弃该帧并保留错误证据，不能终止 compositor。
                        if children {
                            changes.invalid.push(root.clone());
                        }
                        retain_buffer_import_error(
                            &mut managed.last_buffer_error,
                            managed.window_id,
                            err,
                        );
                    }
                }
            }
        }

        /// 绘制与回调使用同一批采样。首帧可能还没有纹理，活动卡也可能从全透明开始。
        fn visit_frame_cards(
            &self,
            placements: &[(u8, WindowId, Rect)],
            mut visit: impl FnMut(CardLayerTransform),
        ) -> FrameRecipients {
            let mut recipients = FrameRecipients::new();
            let mut include = |id| {
                if recipients.iter().any(|r| r.window == id) {
                    return;
                }
                let prefix = self
                    .windows
                    .get(&id)
                    .filter(|w| !w.explicitly_unmapped)
                    .map(|w| {
                        let count = w.pending_callbacks.len();
                        (Rc::downgrade(&w.frame_generation), count)
                    });
                recipients.push(RootRecipient { window: id, prefix });
            };
            for (slot, active_win, raw_rect) in placements {
                include(*active_win);
                let rect = rect_to_anim(*raw_rect);
                if !self.config.animation.enabled {
                    visit(CardLayerTransform {
                        window_id: *active_win,
                        rect,
                        offset_x: 0.0,
                        offset_y: 0.0,
                        scale: 1.0,
                        opacity: 1.0,
                        z_order: 1,
                    });
                    continue;
                }
                for card in self.anim.sample_frame_slot(*slot, *active_win, rect) {
                    if card.opacity > 0.0 {
                        include(card.window_id);
                    }
                    visit(card);
                }
            }
            recipients
        }

        fn complete_frame(
            &mut self,
            recipients: impl Into<FrameBatch>,
            submitted: Result<(), smithay::backend::SwapBuffersError>,
        ) -> Result<(), smithay::backend::SwapBuffersError> {
            let batch = recipients.into();
            // 导入失败已经使旧图失效。即便宿主拒收该帧，也要撤销旧授权。
            // 新焦点和 frame.done 只在成功后发，受控重试可能不再有新导入。
            self.refresh_after_submit |= batch.changes.refresh;
            if !batch.changes.invalid.is_empty() {
                self.revoke_invalid_content(&batch.changes.invalid);
            }
            submitted?;
            self.send_popup_frames();
            let elapsed_ms = self.start_time.elapsed().as_millis() as u32;
            if std::mem::take(&mut self.refresh_after_submit) {
                self.content_changed(&[]);
            }
            batch.complete_children(elapsed_ms);
            // 同一时刻只允许一批在途，采样后同根的队列只会追加。
            for root in batch.roots {
                let Some((generation, count)) = root.prefix else {
                    continue;
                };
                let Some(managed) = self.windows.get_mut(&root.window) else {
                    continue;
                };
                if !generation.ptr_eq(&Rc::downgrade(&managed.frame_generation))
                    || count > managed.pending_callbacks.len()
                    || managed.explicitly_unmapped
                    || !managed.toplevel.alive()
                    || !managed.toplevel.wl_surface().is_alive()
                {
                    continue;
                }
                for cb in managed.pending_callbacks.drain(..count) {
                    cb.done(elapsed_ms);
                    if smoke_evidence_enabled() {
                        println!(
                            "SKY_MIRROR_SMOKE_FRAME_CALLBACK_DONE_QUEUED window={}",
                            managed.window_id
                        );
                    }
                }
            }
            self.needs_redraw = false;
            Ok(())
        }

        /// 渲染一帧：暗夜背景 + 丝滑卡片叠窗口 + 聚焦边框 + 叠层页码圆点。
        fn render_frame(
            &mut self,
            backend: &mut winit::WinitGraphicsBackend<GlesRenderer>,
        ) -> Result<(), Box<dyn std::error::Error>> {
            let output_phys = backend.window_size();
            let output_damage = Rectangle::from_size(output_phys);
            let recipients = {
                let (renderer, mut framebuffer) = backend.bind()?;
                self.paint_scene(renderer, &mut framebuffer, output_phys)?
            };
            self.complete_frame(recipients, backend.submit(Some(&[output_damage])))?;
            Ok(())
        }

        /// 生产与离屏共用到 finish 为止。只有宿主可在实际提交成功后兑现该批资格。
        fn paint_scene(
            &mut self,
            renderer: &mut GlesRenderer,
            target: &mut GlesTarget<'_>,
            output_phys: Size<i32, Physical>,
        ) -> Result<FrameBatch, Box<dyn std::error::Error>> {
            let output_damage = Rectangle::from_size(output_phys);
            let (layout, summaries) = self.core.layout_and_stack_summaries(self.output_size);
            let placements = self.inset_placements(layout);
            let mut scene = content::Scene::default();
            self.import_pending_buffers(renderer, &mut scene.changes);
            let menus = self.popup_elements(renderer, &placements);

            // 按 z_order 收集需要绘制的卡片纹理元素。
            let track = self.subsurface_roles > 0;
            let recipients = self.visit_frame_cards(&placements, |card| {
                if let Some(managed) = self.windows.get(&card.window_id) {
                    if let Some(tex) = managed.texture.clone() {
                        let scaled_w = (card.rect.width * card.scale).max(1.0);
                        let scaled_h = (card.rect.height * card.scale).max(1.0);
                        let draw_x =
                            card.rect.x + (card.rect.width - scaled_w) * 0.5 + card.offset_x;
                        let draw_y =
                            card.rect.y + (card.rect.height - scaled_h) * 0.5 + card.offset_y;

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
                        scene.append(renderer, managed, card.z_order, elem, track);
                    }
                }
            });
            // Smithay 按从前到后的列表计算遮挡，再反序绘制可见元素。
            scene.cards.sort_by(|a, b| b.0.cmp(&a.0));
            let elements: Vec<TextureRenderElement<GlesTexture>> = std::mem::take(&mut scene.cards)
                .into_iter()
                .map(|(_, e)| e)
                .collect();

            let bg = rgba_to_color32f(self.config.theme.background);
            let focused_border = rgba_to_color32f(self.config.theme.focused_border);
            let unfocused_border = rgba_to_color32f(self.config.theme.unfocused_border);
            let dot_active = rgba_to_color32f(self.config.theme.dot_active);
            let dot_inactive = rgba_to_color32f(self.config.theme.dot_inactive);
            let glow_color = self.config.theme.focused_border;
            let panel_color = self.config.theme.unfocused_border;
            let bw = self.config.theme.border_width_px.max(1);

            let mut frame = renderer.render(target, output_phys, Transform::Flipped180)?;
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
                            frame.draw_solid(edge, &[Rectangle::from_size(edge.size)], color)?;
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
                    frame.draw_solid(rect, &[output_damage], overlay_color(panel_color, 0.96))?;
                }
                if let Some(rect) = overlay_rectangle(help.title_bar, self.output_size) {
                    frame.draw_solid(rect, &[output_damage], overlay_color(glow_color, 0.90))?;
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
            for summary in summaries.iter().flatten() {
                if summary.total_windows <= 1 {
                    continue;
                }
                if let Some((_, _, rect)) = placements.iter().find(|(s, _, _)| *s == summary.slot) {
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
                        let box_rect = Rectangle::new((x, y).into(), (d, d).into());
                        if track && color.is_opaque() {
                            scene.cover.push(box_rect);
                        }
                        frame.draw_solid(box_rect, &[output_damage], color)?;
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
            Ok(scene.finish(recipients, &elements, &menus, output_damage))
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

        fn new_subsurface(&mut self, surface: &WlSurface, _: &WlSurface) {
            self.subsurface_roles += 1;
            self.adopt_content(surface);
        }

        fn commit(&mut self, surface: &WlSurface) {
            if self.cut_gate.is_some() {
                self.stop_interleaving();
                return;
            }
            let sid = surface.id();
            let Some(&win_id) = self.surface_to_window.get(&sid) else {
                if self.content_root(surface).is_some() {
                    with_states(surface, |st| {
                        st.cached_state
                            .get::<SurfaceAttributes>()
                            .current()
                            .damage
                            .clear()
                    });
                    if !smithay::wayland::compositor::is_sync_subsurface(surface) {
                        self.apply_content(surface, false);
                    }
                } else {
                    self.commit_popup(surface);
                }
                return;
            };
            let Some(managed) = self.windows.get_mut(&win_id) else {
                return;
            };

            let was_unmapped = managed.explicitly_unmapped;
            let old_input = managed.content.custom_input();
            let (configure_initial, configure_remap, moved) = with_states(surface, |states| {
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                let current = attrs.current();
                let assignment = current.buffer.take();
                let initial = assignment.is_none() && managed.initial.is_some();
                let remap = assignment.is_none()
                    && !initial
                    && managed.explicitly_unmapped
                    && std::mem::take(&mut managed.remap_armed);
                if let Some(assignment) = assignment {
                    match assignment {
                        BufferAssignment::NewBuffer(buf) => {
                            managed.remap_armed = true;
                            managed.explicitly_unmapped = false;
                            if let Some(old) =
                                managed.pending_buffer.replace(self.buffers.acquire(buf))
                            {
                                release_buffer(managed.window_id, old);
                            }
                        }
                        BufferAssignment::Removed => {
                            if !was_unmapped {
                                managed.frame_generation = Rc::new(());
                            }
                            managed.explicitly_unmapped = true;
                            self.anim.cancel_flips_for_window(win_id);
                            if let Some(old) = managed.pending_buffer.take() {
                                release_buffer(managed.window_id, old);
                            }
                            managed.texture = None;
                        }
                    }
                }
                current.damage.clear();
                managed
                    .content
                    .update(current, managed.pending_buffer.is_some());
                managed
                    .pending_callbacks
                    .append(&mut current.frame_callbacks);
                drop(attrs);
                // 解映清掉旧值，首挂和重挂只建基准。没有弹窗或正在抓取时也要跟进。
                let offset = (managed.remap_armed && !managed.explicitly_unmapped)
                    .then(|| popups::window_offset(states));
                let moved = managed
                    .last_window_offset
                    .zip(offset)
                    .is_some_and(|(old, new)| old != new);
                managed.last_window_offset = offset;
                (initial, remap, moved)
            });

            // Smithay re-enters surface state when resetting and sending configure.
            if configure_remap && managed.publishable(&self.display_handle) {
                managed.toplevel.reset_initial_configure_sent();
                managed.toplevel.send_configure();
            }

            // 退出 with_states 再访问 Seat。解映时旧角色仍存活，重挂时可能没有新运动。
            let now_unmapped = managed.explicitly_unmapped;
            let changed_input =
                managed.pending_buffer.is_none() && (old_input || managed.content.custom_input());
            if configure_initial {
                self.publish_initial(win_id, &sid);
            }
            if now_unmapped && !was_unmapped {
                self.before_drag_destroy(surface.id());
            }
            self.apply_content(surface, false);
            // 仅提交 window_geometry 也会移动弹窗原点。此处已释放父面的状态锁。
            let mapped_popup = self.reconstrain_popups(win_id, None);
            // 只补普通悬停。无按键时不会撤销点击，延迟刷新仍由原出口领取。
            let refresh_popup = moved
                && mapped_popup
                && self.seat_buttons.is_empty()
                && self.pointer_drag.is_none()
                && self.popup_owner().is_none()
                && self.seat.get_pointer().is_some_and(|p| !p.is_grabbed());
            if (changed_input && was_unmapped == now_unmapped) || refresh_popup {
                self.content_changed(&[]);
            }
            if now_unmapped != was_unmapped {
                let menu = self.popup_owner();
                self.reconcile_popups();
                // 解映和重挂都可能只改变当前窗口的输入资格，不触发布局或菜单变更。
                if menu != self.popup_owner() || self.core.compositor.focus.window == Some(win_id) {
                    self.sync_keyboard_focus();
                }
                self.revoke_stale_click(None);
                if self.host_focused
                    && let Some(p) = self.seat.get_pointer()
                    && self.click_start().is_none()
                {
                    if p.with_grab(|_, g| g.is::<DnDGrab<Self>>()) == Some(true) {
                        // 已在窗口失效边界撤回原 offer。无关窗口不得推进新协商。
                        self.needs_redraw = true;
                        return;
                    }
                    let under = self.surface_under(self.pointer_location);
                    if p.is_grabbed() || p.current_focus().as_ref() != under.as_ref().map(|v| &v.0)
                    {
                        self.send_pointer_motion(under, self.retarget_time.millis());
                    }
                }
            }

            self.needs_redraw = true;
        }
    }

    impl BufferHandler for NestedCompositor {
        fn buffer_destroyed(&mut self, buffer: &WlBuffer) {
            self.buffers.forget(buffer);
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
            if self.cut_gate.is_some() {
                self.stop_interleaving();
                return;
            }
            let result = self.core.handle_command_with_toplevel_resolver(
                BackendEventTranslator::translate(BackendEvent::ToplevelAdmissionRequested),
                || {
                    let client_pid = surface
                        .wl_surface()
                        .client()
                        .and_then(|client| client.get_credentials(&self.display_handle).ok())
                        .and_then(|creds| u32::try_from(creds.pid).ok());
                    resolve_pending_spawn_slot(&mut self.pending_spawn, client_pid, Instant::now())
                },
            );
            let win_id = match result {
                CommandResult::ToplevelAdmitted { window, .. } => window,
                CommandResult::ToplevelIdExhausted => {
                    eprintln!("[Sky Mirror] 窗口 ID 空间已耗尽，拒绝接管新 toplevel");
                    return;
                }
                _ => unreachable!("顶层接入命令及现场解析器已提供"),
            };
            let surface_id = surface.wl_surface().id();
            let toplevel_id = surface.xdg_toplevel().id();
            let client_id = surface.wl_surface().client().map(|c| c.id());
            let local_role_verified = client_id.as_ref().is_some_and(|owner| {
                self.local_role(surface.wl_surface(), surface.xdg_toplevel(), owner)
            });

            self.surface_to_window.insert(surface_id.clone(), win_id);
            self.toplevel_to_window.insert(toplevel_id, win_id);
            self.windows.insert(
                win_id,
                ManagedWindow {
                    window_id: win_id,
                    toplevel: surface,
                    surface_id,
                    pending_buffer: None,
                    content: content::Root::default(),
                    initial: Some(WindowConfigureDecision {
                        size: None,
                        activated: false,
                    }),
                    explicitly_unmapped: false,
                    remap_armed: false,
                    texture: None,
                    last_buffer_error: None,
                    frame_generation: Rc::new(()),
                    pending_callbacks: Vec::new(),
                    last_configured_size: None,
                    last_configured_activated: None,
                    _client_id: client_id,
                    local_role_verified,
                    placement_stamp: None,
                    last_window_offset: None,
                    direct_popups: HashMap::new(),
                },
            );

            if smoke_evidence_enabled() {
                println!("SKY_MIRROR_SMOKE_TOPLEVEL_ADMITTED window={win_id}");
            }

            self.sync_layout_and_configure();
        }

        // 保留默认策略：确认请求而不改变窗口模式。首交前由初配统一回复。
        fn maximize_request(&mut self, surface: ToplevelSurface) {
            configure_toplevel_request(self, surface, false);
        }

        fn unmaximize_request(&mut self, surface: ToplevelSurface) {
            configure_toplevel_request(self, surface, false);
        }

        fn fullscreen_request(&mut self, surface: ToplevelSurface, _output: Option<WlOutput>) {
            configure_toplevel_request(self, surface, false);
        }

        fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
            configure_toplevel_request(self, surface, false);
        }

        fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
            if self.cut_gate.is_some() {
                self.stop_interleaving();
                return;
            }
            self.track_popup(surface, positioner);
        }

        fn grab(&mut self, surface: PopupSurface, seat: WlSeat, serial: Serial) {
            self.grab_popup(surface, seat, serial);
        }

        fn popup_destroyed(&mut self, surface: PopupSurface) {
            self.end_popup(&surface);
        }

        fn reposition_request(
            &mut self,
            surface: PopupSurface,
            positioner: PositionerState,
            token: u32,
        ) {
            if self.cut_gate.is_some() {
                self.stop_interleaving();
                return;
            }
            self.position_popup(&surface, positioner);
            // Smithay 将原 token 和新几何放进同一轮 xdg_surface.configure。
            surface.send_repositioned(token);
        }

        fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
            let tid = surface.xdg_toplevel().id();
            if let Some(win_id) = self.toplevel_to_window.get(&tid).copied() {
                if self.remove_managed_window(win_id, Some(&surface)) {
                    self.settle_removal();
                }
            }
        }
    }

    fn configure_toplevel_request(
        state: &mut NestedCompositor,
        toplevel: ToplevelSurface,
        decoration: bool,
    ) {
        if state.cut_gate.is_some() {
            state.stop_interleaving();
            return;
        }
        let tid = toplevel.xdg_toplevel().id();
        let Some(id) = state.toplevel_to_window.get(&tid) else {
            return;
        };
        let Some(w) = state.windows.get(id) else {
            return;
        };
        if w.window_id != *id
            || w.surface_id != toplevel.wl_surface().id()
            || w.toplevel.xdg_toplevel().id() != tid
            || state.surface_to_window.get(&w.surface_id) != Some(id)
            || !w.publishable(&state.display_handle)
        {
            return;
        }
        if decoration {
            toplevel.with_pending_state(|pending| {
                pending.decoration_mode = Some(DecorationMode::ServerSide)
            });
        }
        // 初配后即使还没有缓冲或有效模式未变，也要回复独立请求。
        if w.initial.is_none() {
            toplevel.send_configure();
        }
    }

    impl XdgDecorationHandler for NestedCompositor {
        fn new_decoration(&mut self, toplevel: ToplevelSurface) {
            configure_toplevel_request(self, toplevel, true);
        }

        fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: DecorationMode) {
            configure_toplevel_request(self, toplevel, true);
        }

        fn unset_mode(&mut self, toplevel: ToplevelSurface) {
            configure_toplevel_request(self, toplevel, true);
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

    impl ClientDndGrabHandler for NestedCompositor {
        fn started(
            &mut self,
            source: Option<WlDataSource>,
            _icon: Option<WlSurface>,
            _seat: Seat<Self>,
        ) {
            // Nested 仅注册指针和键盘。Smithay 0.7 校验角色后、set_grab 加锁前才到这里。
            // 替换时先撤掉已接受的旧 offer，否则 set_grab 会把旧拖放当作末放投递。
            self.started_source = Some(source.as_ref().map(Resource::id));
            // started 返回后 Smithay 还要读取原抓取的起点，不能让 motion 隐式撤抓。
            if let Some(drag) = &self.pointer_drag
                && let Some(pointer) = self.seat.get_pointer()
                && drag.can_clear_offer(&pointer)
            {
                self.send_pointer_motion(None, self.retarget_time.millis());
            }
        }

        // 此回调仍持有 pointer 锁和 SeatData 可变借用，严禁重入 PointerHandle 或操作选择区。
        // 替换时旧回调在新请求返回前执行，只清当前登记，不能清 started_source。
        fn dropped(&mut self, _target: Option<WlSurface>, _valid: bool, _seat: Seat<Self>) {
            self.pointer_drag = None;
        }
    }
    impl ServerDndGrabHandler for NestedCompositor {}

    impl DataDeviceHandler for NestedCompositor {
        fn data_device_state(&self) -> &DataDeviceState {
            &self.data_device_state
        }
    }

    impl OutputHandler for NestedCompositor {}

    // Smithay 在自己的 destroyed 中先置死 tracker，常规 destroyed 回调已经太迟。
    // 同时观察普通子面实际提交及角色撤销。所有请求仍向原实现委派一次。
    mod drag_lifetime {
        use super::*;
        use smithay::{
            reexports::wayland_server::{
                DataInit, Dispatch, delegate_dispatch, delegate_global_dispatch,
                protocol::{
                    wl_compositor::WlCompositor,
                    wl_data_device::{self, WlDataDevice},
                    wl_data_device_manager::WlDataDeviceManager,
                    wl_region::WlRegion,
                    wl_subcompositor::WlSubcompositor,
                    wl_subsurface::{self, WlSubsurface},
                    wl_surface,
                },
            },
            utils::IsAlive,
            wayland::{
                compositor::{RegionUserData, SubsurfaceUserData, SurfaceUserData},
                selection::data_device::{DataDeviceUserData, DataSourceUserData},
            },
        };

        pub(super) struct Drag {
            serial: Serial,
            origin: WlSurface,
            source: Option<ObjectId>,
            // 只有真正送出 motion 才有目标。表面销毁看完整身份，顶层解映还需覆盖子弹窗。
            pub(super) target: Option<(WlSurface, Option<WindowId>)>,
        }

        impl Drag {
            // 只借读当前抓取，退出锁后才发送 motion。与 Smithay 的存活判定一致，
            // 起点未绑定表面时仍可撤 offer，已绑定的表面则必须存活。
            pub(super) fn can_clear_offer(
                &self,
                pointer: &PointerHandle<NestedCompositor>,
            ) -> bool {
                pointer.with_grab(|serial, grab| {
                    serial == self.serial
                        && grab.is::<DnDGrab<NestedCompositor>>()
                        && grab
                            .start_data()
                            .focus
                            .as_ref()
                            .is_none_or(|(surface, _)| surface.alive())
                }) == Some(true)
            }
        }

        delegate_global_dispatch!(NestedCompositor: [WlCompositor: ()] => CompositorState);
        delegate_global_dispatch!(NestedCompositor: [WlSubcompositor: ()] => CompositorState);
        delegate_dispatch!(NestedCompositor: [WlCompositor: ()] => CompositorState);
        delegate_dispatch!(NestedCompositor: [WlSubcompositor: ()] => CompositorState);
        impl Dispatch<WlSubsurface, SubsurfaceUserData> for NestedCompositor {
            fn request(
                state: &mut Self,
                client: &Client,
                role: &WlSubsurface,
                request: wl_subsurface::Request,
                data: &SubsurfaceUserData,
                handle: &DisplayHandle,
                init: &mut DataInit<'_, Self>,
            ) {
                let desync = match request {
                    wl_subsurface::Request::SetDesync => Some(true),
                    wl_subsurface::Request::SetSync => Some(false),
                    _ => None,
                };
                let unlock = desync == Some(true)
                    && smithay::wayland::compositor::is_sync_subsurface(data.surface());
                <CompositorState as Dispatch<_, _, Self>>::request(
                    state, client, role, request, data, handle, init,
                );
                let s = data.surface();
                if let Some(mode) = desync
                    && s.is_alive()
                {
                    state.content_mode(s, mode);
                }
                if unlock
                    && s.is_alive()
                    && state.content_root(s).is_some()
                    && !smithay::wayland::compositor::is_sync_subsurface(s)
                {
                    state.apply_content(s, true);
                }
            }
            fn destroyed(
                state: &mut Self,
                client: WlClientId,
                role: &WlSubsurface,
                data: &SubsurfaceUserData,
            ) {
                let s = data.surface();
                state.subsurface_roles = state.subsurface_roles.saturating_sub(1);
                if s.is_alive() {
                    state.detached_content(s);
                }
                <CompositorState as Dispatch<_, _, Self>>::destroyed(state, client, role, data);
            }
        }
        delegate_dispatch!(NestedCompositor: [WlCallback: ()] => CompositorState);
        delegate_dispatch!(NestedCompositor: [WlRegion: RegionUserData] => CompositorState);
        delegate_global_dispatch!(NestedCompositor: [WlDataDeviceManager: ()] => DataDeviceState);
        delegate_dispatch!(NestedCompositor: [WlDataDeviceManager: ()] => DataDeviceState);

        impl Dispatch<WlDataDevice, DataDeviceUserData> for NestedCompositor {
            fn request(
                state: &mut Self,
                client: &Client,
                resource: &WlDataDevice,
                request: wl_data_device::Request,
                data: &DataDeviceUserData,
                handle: &DisplayHandle,
                init: &mut DataInit<'_, Self>,
            ) {
                // started 未提供请求 origin。保留完整对象身份，待实际安装成功后才登记。
                let candidate = match &request {
                    wl_data_device::Request::StartDrag {
                        origin,
                        source,
                        serial,
                        ..
                    } => Some(Drag {
                        serial: (*serial).into(),
                        origin: origin.clone(),
                        source: source.as_ref().map(Resource::id),
                        target: None,
                    }),
                    _ => None,
                };
                state.started_source = None;
                <DataDeviceState as Dispatch<WlDataDevice, DataDeviceUserData, Self>>::request(
                    state, client, resource, request, data, handle, init,
                );
                // 同一 serial 的旧抓取可能仍在。被拒请求没有 started，不能覆盖旧来源或目标。
                let started = state.started_source.take();
                if let Some(drag) = candidate
                    && started.as_ref() == Some(&drag.source)
                    && let Some(p) = state.seat.get_pointer()
                    && p.with_grab(|s, g| s == drag.serial && g.is::<DnDGrab<Self>>()) == Some(true)
                {
                    state.pointer_drag = Some(drag);
                }
            }

            fn destroyed(
                state: &mut Self,
                client: WlClientId,
                resource: &WlDataDevice,
                data: &DataDeviceUserData,
            ) {
                <DataDeviceState as Dispatch<WlDataDevice, DataDeviceUserData, Self>>::destroyed(
                    state, client, resource, data,
                );
            }
        }

        impl NestedCompositor {
            pub(super) fn revoke_hidden_content(&mut self, placed: &[WindowPlacement]) {
                let Some(drag) = self.pointer_drag.as_ref() else {
                    return;
                };
                let hidden = |id: &WindowId| !placed.iter().any(|p| p.window == *id);
                let origin = self.drag_owner(&drag.origin);
                let start = self
                    .seat
                    .get_pointer()
                    .and_then(|p| p.grab_start_data())
                    .and_then(|start| start.focus)
                    .and_then(|(s, _)| self.drag_owner(&s));
                let target = drag.target.as_ref().and_then(|v| v.1);
                if let Some(id) = [origin, start, target].into_iter().flatten().find(hidden)
                    && let Some(w) = self.windows.get(&id)
                {
                    self.before_drag_destroy(w.surface_id.clone());
                }
            }
            pub(super) fn before_drag_destroy(&mut self, id: ObjectId) {
                if self.cut_gate.is_some() {
                    return;
                }
                let Some(drag) = self.pointer_drag.as_ref() else {
                    return;
                };
                let Some(p) = self.seat.get_pointer() else {
                    return;
                };
                let serial = drag.serial;
                let Some(start) = p
                    .with_grab(|s, g| {
                        (s == serial && g.is::<DnDGrab<Self>>())
                            .then(|| g.start_data().focus.clone())
                    })
                    .flatten()
                else {
                    return;
                };
                let root = self.surface_to_window.get(&id).copied();
                let in_destroyed_tree = |state: &Self, s: &WlSurface| {
                    content::descends_from(s, &id)
                        || root.is_some_and(|owner| state.drag_owner(s) == Some(owner))
                };
                let cancel = in_destroyed_tree(self, &drag.origin)
                    || drag.source.as_ref() == Some(&id)
                    || start
                        .as_ref()
                        .is_some_and(|(s, _)| in_destroyed_tree(self, s));
                if !cancel
                    && !drag.target.as_ref().is_some_and(|(target, owner)| {
                        content::descends_from(target, &id) || (root.is_some() && root == *owner)
                    })
                {
                    return;
                }
                // 起点的 Smithay tracker 必须仍有效，不能在置死后调用 motion 冒充取消。
                if start.as_ref().is_some_and(|(surface, _)| !surface.alive()) {
                    eprintln!("[Sky Mirror] 拖放起点已失效，无法提前撤销");
                    return;
                }
                self.send_pointer_motion(None, self.retarget_time.millis());
                // 单独销毁目的面只撤旧 offer。源和按键仍有效，可继续拖到新目的面。
                if !cancel {
                    return;
                }
                if p.with_grab(|s, g| s == serial && g.is::<DnDGrab<Self>>()) == Some(true) {
                    self.cancel_pointer_buttons(&p);
                    if self.host_focused && !self.retarget_after_dispatch {
                        let under = self
                            .surface_under(self.pointer_location)
                            .filter(|(s, _)| !in_destroyed_tree(self, s));
                        self.send_pointer_motion(under, self.retarget_time.millis());
                    }
                }
            }
        }

        macro_rules! dispatch_before_destroy {
            ($resource:ty, $data:ty, $state:ty) => {
                impl Dispatch<$resource, $data> for NestedCompositor {
                    fn request(
                        state: &mut Self,
                        client: &Client,
                        resource: &$resource,
                        request: <$resource as Resource>::Request,
                        data: &$data,
                        handle: &DisplayHandle,
                        init: &mut DataInit<'_, Self>,
                    ) {
                        <$state as Dispatch<$resource, $data, Self>>::request(
                            state, client, resource, request, data, handle, init,
                        );
                    }
                    fn destroyed(
                        state: &mut Self,
                        client: WlClientId,
                        resource: &$resource,
                        data: &$data,
                    ) {
                        state.before_drag_destroy(resource.id());
                        <$state as Dispatch<$resource, $data, Self>>::destroyed(
                            state, client, resource, data,
                        );
                    }
                }
            };
        }
        impl Dispatch<WlSurface, SurfaceUserData> for NestedCompositor {
            fn request(
                state: &mut Self,
                client: &Client,
                s: &WlSurface,
                request: wl_surface::Request,
                data: &SurfaceUserData,
                handle: &DisplayHandle,
                init: &mut DataInit<'_, Self>,
            ) {
                if matches!(request, wl_surface::Request::Commit) {
                    state.content_commit(s);
                }
                let pending = content::pending_request(&request);
                <CompositorState as Dispatch<_, _, Self>>::request(
                    state, client, s, request, data, handle, init,
                );
                if pending {
                    state.content_pending(s);
                }
            }
            fn destroyed(
                state: &mut Self,
                client: WlClientId,
                s: &WlSurface,
                data: &SurfaceUserData,
            ) {
                if smithay::wayland::compositor::get_parent(s).is_some()
                    && state.drag_owner(s).is_some()
                {
                    state.detached_content(s);
                } else {
                    state.before_drag_destroy(s.id());
                    state.revoke_content_press(&s.id());
                }
                content::forget_surface(s);
                <CompositorState as Dispatch<_, _, Self>>::destroyed(state, client, s, data);
                if state.surface_to_window.contains_key(&s.id()) {
                    state.revoke_stale_click(None);
                    state.retarget_after_dispatch = true;
                }
            }
        }
        dispatch_before_destroy!(WlDataSource, DataSourceUserData, DataDeviceState);
    }

    smithay::delegate_shm!(NestedCompositor);
    // Smithay 0.7 直到具体赋角时才检查冲突。子面角色随 wl_surface 存续，
    // 即使父关系已解除，也必须在请求 XDG 包装时向原 wm_base 报错。
    mod xdg_roles {
        use super::*;
        use smithay::{
            reexports::{
                wayland_protocols::xdg::shell::server::{
                    xdg_popup::XdgPopup,
                    xdg_positioner::XdgPositioner,
                    xdg_surface::XdgSurface,
                    xdg_toplevel::XdgToplevel,
                    xdg_wm_base::{self, XdgWmBase},
                },
                wayland_server::{DataInit, Dispatch, delegate_dispatch, delegate_global_dispatch},
            },
            wayland::{
                compositor::{SUBSURFACE_ROLE, get_role},
                shell::xdg::{
                    XdgPositionerUserData, XdgShellSurfaceUserData, XdgSurfaceUserData,
                    XdgWmBaseUserData,
                },
            },
        };

        delegate_global_dispatch!(NestedCompositor: [XdgWmBase: ()] => XdgShellState);
        delegate_dispatch!(NestedCompositor: [XdgPositioner: XdgPositionerUserData] => XdgShellState);
        delegate_dispatch!(NestedCompositor: [XdgSurface: XdgSurfaceUserData] => XdgShellState);
        delegate_dispatch!(NestedCompositor: [XdgPopup: XdgShellSurfaceUserData] => XdgShellState);
        delegate_dispatch!(NestedCompositor: [XdgToplevel: XdgShellSurfaceUserData] => XdgShellState);

        impl Dispatch<XdgWmBase, XdgWmBaseUserData> for NestedCompositor {
            fn request(
                state: &mut Self,
                client: &Client,
                wm: &XdgWmBase,
                request: xdg_wm_base::Request,
                data: &XdgWmBaseUserData,
                handle: &DisplayHandle,
                init: &mut DataInit<'_, Self>,
            ) {
                let conflict = matches!(&request, xdg_wm_base::Request::GetXdgSurface { surface, .. }
                    if get_role(surface) == Some(SUBSURFACE_ROLE));
                // New 必须初始化一次。此版本仅登记弱引用，不会创窗或发送 configure。
                <XdgShellState as Dispatch<_, _, Self>>::request(
                    state, client, wm, request, data, handle, init,
                );
                if conflict {
                    wm.post_error(
                        xdg_wm_base::Error::Role,
                        "surface already has a subsurface role",
                    );
                }
            }
            fn destroyed(
                state: &mut Self,
                client: WlClientId,
                wm: &XdgWmBase,
                data: &XdgWmBaseUserData,
            ) {
                <XdgShellState as Dispatch<_, _, Self>>::destroyed(state, client, wm, data);
            }
        }
    }
    smithay::delegate_xdg_decoration!(NestedCompositor);
    smithay::delegate_seat!(NestedCompositor);
    smithay::delegate_output!(NestedCompositor);

    /// 已注册的 Display 仅在可读回调内借用。两个入口共用同一轮协议结算。
    fn dispatch_wayland(
        display: &mut smithay::reexports::calloop::generic::NoIoDrop<Display<NestedCompositor>>,
        state: &mut NestedCompositor,
    ) -> io::Result<PostAction> {
        if state.cut_gate.is_some() {
            return Err(std::io::Error::other("unresolved peer removal"));
        }
        // SAFETY: 仅分发协议请求，不移动、替换或释放已向 calloop 注册的 Display。
        let result = unsafe { display.get_mut() }.dispatch_clients(state);
        state.departures.after_dispatch(&state.display_handle);
        result?;
        state.finish_removals()?;
        state.flush_content_pointer();
        Ok(PostAction::Continue)
    }

    /// 直接使用非阻塞监听器接入客户端。单个客户端注册失败只拒绝该连接；
    /// 监听器本身失效时返回错误，防止循环空转却不再接受客户端。
    fn accept_clients(
        listener: &ListeningSocket,
        state: &mut NestedCompositor,
    ) -> std::io::Result<()> {
        loop {
            let stream = match listener.accept() {
                Ok(Some(stream)) => stream,
                Ok(None) => return Ok(()),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            let data = NestedClientData {
                compositor_state: CompositorClientState::default(),
                departures: state.departures.clone(),
            };
            match state.display_handle.insert_client(stream, Arc::new(data)) {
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

    fn default_session_path() -> PathBuf {
        session_lifecycle::default_session_path_from_env(
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
            std::env::var_os("USERPROFILE").as_deref(),
        )
    }

    /// 仅在配置文件状态发生变化时打印诊断并决定是否应应用新配置。
    fn process_config_poll(
        config_path: &Path,
        watcher: &mut ConfigFileWatcher,
        last_state: &mut Option<ConfigFileState>,
    ) -> Option<SkyMirrorConfig> {
        process_config_poll_with_diagnostics(
            config_path,
            watcher,
            last_state,
            io::stdout(),
            io::stderr(),
        )
    }

    /// 诊断写失败不能阻止交付已加载的配置，也不能打断文件状态的去重和恢复。
    fn process_config_poll_with_diagnostics(
        config_path: &Path,
        watcher: &mut ConfigFileWatcher,
        last_state: &mut Option<ConfigFileState>,
        mut stdout: impl Write,
        mut stderr: impl Write,
    ) -> Option<SkyMirrorConfig> {
        let reload = watcher.poll();
        match &reload.state {
            ConfigFileState::Reloaded => {
                let _ = writeln!(stdout, "[Config] 已热重载配置: {}", config_path.display());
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
                    let _ = writeln!(
                        stdout,
                        "[Config] 配置文件已恢复有效内容: {}",
                        config_path.display()
                    );
                }
                *last_state = Some(ConfigFileState::Unchanged);
                None
            }
            ConfigFileState::Invalid { error } => {
                if last_state.as_ref() != Some(&reload.state) {
                    let _ = writeln!(
                        stderr,
                        "[Config] 配置文件无效 ({}): {error}；保留旧配置",
                        config_path.display()
                    );
                    *last_state = Some(reload.state);
                }
                None
            }
            ConfigFileState::Missing => {
                if last_state.as_ref() != Some(&reload.state) {
                    let _ = writeln!(
                        stderr,
                        "[Config] 配置文件不存在 ({})；保留当前配置",
                        config_path.display()
                    );
                    *last_state = Some(reload.state);
                }
                None
            }
            ConfigFileState::ReadError { error } => {
                if last_state.as_ref() != Some(&reload.state) {
                    let _ = writeln!(
                        stderr,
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
        // 断连后还需比较完整连接代。必须在打开宿主和处理任何资源之前拒绝不支持的后端。
        if !smithay::input::pointer::supports_disconnected_focus() {
            return Err("断连焦点清理要求 Rust Wayland 服务端，当前后端不受支持".into());
        }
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
        let events = EventLoop::<NestedCompositor>::try_new()?;
        events
            .handle()
            .insert_source(
                crate::host::HostEvents::new(winit_loop, &state.retarget_time),
                |event, _, state| state.handle_host_event(event),
            )
            .map_err(|error| error.error)?;
        let (mut events, sources) = Sources::register(
            events,
            bound.listener,
            display,
            |state| state,
            dispatch_wayland,
        )?;
        let handle = events.handle();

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
                timeout = timeout.min(spawn.remaining());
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
            if let Err(err) = state.finish_removals() {
                break Err(err.into());
            }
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

        finish_nested(
            handle,
            events,
            sources,
            &mut state,
            &session_path,
            outcome,
            restored,
        )?;
        println!("[Sky Mirror] 已优雅退出。");
        Ok(())
    }

    #[cfg(test)]
    mod protocol_tests;

    #[cfg(test)]
    mod tests {
        use super::*;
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

        /// 使用真实断管，记录写入失败次数，避免跳过诊断也能通过测试。
        struct BrokenDiagnostic {
            pipe: io::PipeWriter,
            failures: usize,
        }

        impl BrokenDiagnostic {
            fn new() -> Self {
                let (reader, pipe) = io::pipe().unwrap();
                drop(reader);
                Self { pipe, failures: 0 }
            }
        }

        impl Write for BrokenDiagnostic {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let error = self.pipe.write(bytes).unwrap_err();
                assert_eq!(error.kind(), ErrorKind::BrokenPipe);
                self.failures += 1;
                Err(error)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.pipe.flush()
            }
        }

        fn check_config_diagnostics(broken: bool) {
            use ConfigFileState::{Invalid, Missing, ReadError, Reloaded, Unchanged};
            use std::fs;

            let guard = TempFileGuard::new("poll");
            let path = &guard.0;
            let name = path.display();
            fs::write(path, r#"{"default_width":701}"#).unwrap();
            let mut watcher = ConfigFileWatcher::load(path);
            assert_eq!(watcher.config().default_width, 701);
            let mut last = None;
            let valid = r#"{"default_width":923}"#;
            let updated = SkyMirrorConfig::load_from_str(valid).unwrap();

            // 每次检查两个流。无论诊断是否成功，返回值、配置及去重状态都应一致。
            let mut poll = |state: ConfigFileState, out: &str, err: &str| {
                let result = if broken {
                    let mut stdout = BrokenDiagnostic::new();
                    let mut stderr = BrokenDiagnostic::new();
                    let result = process_config_poll_with_diagnostics(
                        path,
                        &mut watcher,
                        &mut last,
                        &mut stdout,
                        &mut stderr,
                    );
                    assert_eq!(stdout.failures, usize::from(!out.is_empty()));
                    assert_eq!(stderr.failures, usize::from(!err.is_empty()));
                    result
                } else {
                    let mut stdout = Vec::new();
                    let mut stderr = Vec::new();
                    let result = process_config_poll_with_diagnostics(
                        path,
                        &mut watcher,
                        &mut last,
                        &mut stdout,
                        &mut stderr,
                    );
                    assert_eq!(stdout, out.as_bytes());
                    assert_eq!(stderr, err.as_bytes());
                    result
                };
                assert_eq!(result.as_ref(), (state == Reloaded).then_some(&updated));
                assert_eq!(watcher.config(), &updated);
                assert_eq!(last.as_ref(), Some(&state));
            };

            fs::write(path, valid).unwrap();
            poll(Reloaded, &format!("[Config] 已热重载配置: {name}\n"), "");
            poll(Unchanged, "", "");
            poll(Unchanged, "", "");

            // 连续同错只报一次。恢复原字节只清错误，再次出错仍应报告。
            let restored = format!("[Config] 配置文件已恢复有效内容: {name}\n");
            for _ in 0..2 {
                fs::remove_file(path).unwrap();
                poll(
                    Missing,
                    "",
                    &format!("[Config] 配置文件不存在 ({name})；保留当前配置\n"),
                );
                poll(Missing, "", "");
                fs::write(path, valid).unwrap();
                poll(Unchanged, &restored, "");
                poll(Unchanged, "", "");

                fs::write(path, "{").unwrap();
                let error = SkyMirrorConfig::load_from_str("{").unwrap_err().to_string();
                let message = format!("[Config] 配置文件无效 ({name}): {error}；保留旧配置\n");
                let invalid = Invalid { error };
                poll(invalid.clone(), "", &message);
                poll(invalid, "", "");
                fs::write(path, valid).unwrap();
                poll(Unchanged, &restored, "");

                fs::write(path, [0xff]).unwrap();
                let error = fs::read_to_string(path).unwrap_err().to_string();
                let message = format!("[Config] 读取配置文件失败 ({name}): {error}；保留旧配置\n");
                let unreadable = ReadError { error };
                poll(unreadable.clone(), "", &message);
                poll(unreadable, "", "");
                fs::write(path, valid).unwrap();
                poll(Unchanged, &restored, "");
            }
        }

        #[test]
        fn config_poll_reports_each_transition_once() {
            check_config_diagnostics(false);
        }

        #[test]
        fn config_poll_preserves_transitions_on_broken_pipes() {
            check_config_diagnostics(true);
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
    }
}

#[cfg(feature = "smithay-linux")]
fn run_nested() {
    if let Err(err) = linux_nested::run() {
        eprintln!("[Sky Mirror] 运行失败: {err}");
        std::process::exit(1);
    }
}
