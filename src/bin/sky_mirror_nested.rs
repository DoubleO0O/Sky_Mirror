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
    mod content;
    use content::FrameBatch;
    mod popups;
    mod runtime_socket;
    mod session_lifecycle;
    mod terminal_spawn;
    use runtime_socket::{Runtime, bind_wayland_socket};
    use std::{
        collections::{HashMap, HashSet},
        io::ErrorKind,
        path::{Path, PathBuf},
        sync::Arc,
        time::{Duration, Instant},
    };
    use terminal_spawn::{
        PendingSpawn, apply_spawn_attempt, cleanup_pending_spawn, prune_pending_spawn,
        resolve_pending_spawn_slot,
    };

    use smithay::{
        backend::{
            input::{
                AbsolutePositionEvent, Axis, ButtonState, Event as _,
                InputEvent as SmithayInputEvent, KeyState, KeyboardKeyEvent, Keycode,
                PointerAxisEvent, PointerButtonEvent,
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
            pointer::{
                AxisFrame, ButtonEvent, ClickGrab, Focus, GrabStartData, MotionEvent, PointerHandle,
            },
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
                    wl_seat::WlSeat, wl_surface::WlSurface,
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

    use crate::core::{
        action::{Action, StackCycleDirection},
        backend_event::{BackendEvent, BackendEventTranslator},
        card_animation::{
            AnimRect, CardAnimationEngine, CardFlipDirection, CardFlipStyle, CardLayerTransform,
            compute_stack_dots,
        },
        config::{ConfigFileState, ConfigFileWatcher, RgbaColor, SkyMirrorConfig, ThemeConfig},
        layout::{OutputSize, Rect},
        pointer_geometry::{hit_divider, ratio_from_drag_x},
        state::State,
        theme_presets::ThemePreset,
        visual_overlay::{
            OverlayRect, clip_to_output, empty_desktop_panel, focus_glow_layers_rect,
            help_panel_geometry, outer_frame_edges,
        },
        workspace::{LayoutMode, WindowId},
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

    /// 每个 Wayland 客户端的私有数据，持有 Smithay compositor 所需状态。
    #[derive(Default)]
    struct NestedClientData {
        compositor_state: CompositorClientState,
    }

    impl ClientData for NestedClientData {
        fn initialized(&self, _client_id: WlClientId) {}
        fn disconnected(&self, _client_id: WlClientId, _reason: DisconnectReason) {}
    }

    // 四槽各两层可内联保存；更多接收者仍可扩容，不截断过渡。
    type FrameRecipients = SmallVec<[WindowId; 8]>;

    /// 单个已接入客户端窗口在合成器侧的运行时资源。
    struct ManagedWindow {
        window_id: WindowId,
        toplevel: ToplevelSurface,
        surface_id: ObjectId,
        pending_buffer: Option<content::Lease>,
        content: content::Root,
        // 仅表示此前显式提交了空挂载，不能从纹理或待导入缓冲是否为空推断。
        explicitly_unmapped: bool,
        // A buffer commit arms one handshake for the next unmap cycle.
        remap_armed: bool,
        texture: Option<GlesTexture>,
        last_buffer_error: Option<String>,
        pending_callbacks: Vec<WlCallback>,
        last_configured_size: Option<(i32, i32)>,
        last_configured_activated: Option<bool>,
        _client_id: Option<WlClientId>,
    }

    // 仅在 cancel_pointer_buttons 的同步调用栈中隔离 Seat 配平事件。
    // Focus::Clear 先送 leave。公开 unset_grab 会恢复旧 pending_focus，故在
    // 最后一次 frame 内用内部句柄退出，不转发按钮、空帧或中间焦点。
    mod cancel_grab {
        use super::NestedCompositor as State;
        use smithay::input::pointer::*;
        use smithay::utils::Serial;

        pub(super) struct Cancel(pub GrabStartData<State>, pub Serial, pub u32);

        macro_rules! ignore {
            ($($name:ident($($arg:ty),*)),*) => {
                $(fn $name(&mut self, _: &mut State, _: &mut PointerInnerHandle<'_, State>, $(_: $arg),*) {})*
            };
        }

        impl PointerGrab<State> for Cancel {
            fn start_data(&self) -> &GrabStartData<State> {
                &self.0
            }

            fn frame(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>) {
                let (serial, time) = (self.1, self.2);
                handle.unset_grab(self, data, serial, time, false);
            }

            fn unset(&mut self, _: &mut State) {}

            ignore!(
                button(&ButtonEvent),
                motion(Option<super::PointerTarget>, &MotionEvent),
                relative_motion(Option<super::PointerTarget>, &RelativeMotionEvent),
                axis(AxisFrame),
                gesture_swipe_begin(&GestureSwipeBeginEvent),
                gesture_swipe_update(&GestureSwipeUpdateEvent),
                gesture_swipe_end(&GestureSwipeEndEvent),
                gesture_pinch_begin(&GesturePinchBeginEvent),
                gesture_pinch_update(&GesturePinchUpdateEvent),
                gesture_pinch_end(&GesturePinchEndEvent),
                gesture_hold_begin(&GestureHoldBeginEvent),
                gesture_hold_end(&GestureHoldEndEvent)
            );
        }
    }

    type PointerTarget = (WlSurface, Point<f64, Logical>);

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
                buffers: content::Buffers::default(),
                content_serial: 0,
                subsurface_roles: 0,
                retarget_after_dispatch: false,
                refresh_after_submit: false,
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
            self.sync_layout_after_change(None);
        }

        fn sync_layout_after_change(&mut self, pressed_on: Option<PointerTarget>) {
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
            self.revoke_stale_click(Some(&placed_sizes));
            self.revoke_hidden_content(&placed_sizes);
            if self.click_map.is_none() || self.click_start().is_none() {
                self.retarget_pointer(pressed_on);
            }
            self.needs_redraw = true;
        }

        /// Core 在解映期间保留选中窗口，但 Seat 只能聚焦仍有输入资格的目标。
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
                        .and_then(|id| self.pointer_window(id))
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
            self.revoke_stale_click(None);
            if !self.retarget_after_dispatch {
                self.retarget_pointer(None);
            }
        }

        fn retarget_pointer(&mut self, pressed_on: Option<PointerTarget>) {
            let under = self
                .host_focused
                .then(|| self.surface_under(self.pointer_location))
                .flatten();
            // 仅点击切换键盘焦点且目标和原点未变时，避免多余的 motion 和 frame。
            if pressed_on.is_none() || pressed_on != under {
                self.send_pointer_motion(under, 0);
            }
        }

        fn send_pointer_motion(
            &mut self,
            under: Option<(WlSurface, Point<f64, Logical>)>,
            time: u32,
        ) {
            let mut location = self.pointer_location;
            if let Some(start) = self.click_start() {
                if let Some(map) = self.click_map {
                    location = start.location + map.displacement(location - start.location);
                }
            } else {
                self.last_under = under.clone();
            }
            if let Some(pointer) = self.seat.get_pointer() {
                let serial = SERIAL_COUNTER.next_serial();
                if self.pointer_drag.is_some() {
                    let target = under
                        .as_ref()
                        .map(|(s, _)| (s.clone(), self.click_owner(s)));
                    if let Some(drag) = self.pointer_drag.as_mut() {
                        drag.target = target;
                    }
                }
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
            self.prune_disconnected_windows();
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

        fn remove_managed_window(&mut self, win_id: WindowId) {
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

        /// 将 Winit 输入事件分发到快捷键或聚焦的 Wayland 客户端。
        fn handle_winit_input(&mut self, event: SmithayInputEvent<winit::WinitInput>) {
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
                        self.retarget_pointer(None);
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

        /// Winit 已将宿主坐标变换到输出坐标。拖动分隔条时由布局同步处理指针。
        fn handle_pointer_motion(&mut self, pos: Point<f64, Logical>, time: u32) {
            self.pointer_location = pos;
            self.revoke_stale_click(None);
            if !self.host_focused {
                return;
            }
            if self.dragging_divider {
                self.update_divider_drag();
                return;
            }
            self.send_pointer_motion(self.surface_under(pos), time);
        }
        /// 只复制 Smithay 的隐式抓取快照，空起点也要保留到末放。锁内不可重入。
        fn click_start(&self) -> Option<GrabStartData<Self>> {
            self.seat.get_pointer()?.with_grab(|_, grab| {
                grab.is::<ClickGrab<Self>>()
                    .then(|| grab.start_data().clone())
            })?
        }

        /// 只由失效的 ClickGrab、无主的残键或核准序号的菜单和拖放收尾调用。
        fn cancel_pointer_buttons(&mut self, pointer: &PointerHandle<Self>) {
            let serial = SERIAL_COUNTER.next_serial();
            let time = self.start_time.elapsed().as_millis() as u32;
            let start = GrabStartData {
                focus: None,
                button: self.seat_buttons.first().copied().unwrap_or_default(),
                location: self.pointer_location,
            };
            self.forget_press();
            self.click_map = None;
            self.last_under = None;
            pointer.set_grab(
                self,
                cancel_grab::Cancel(start, serial, time),
                serial,
                Focus::Clear,
            );
            // 必须经外层 button 才会更新 Smithay 的 pressed_buttons。
            for button in std::mem::take(&mut self.seat_buttons) {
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

        /// 失焦时立即撤销。表面仍活不代表顶层角色、弹窗或可见布局仍有效。
        fn revoke_stale_click(&mut self, placed: Option<&[(WindowId, (i32, i32))]>) -> bool {
            if self.seat_buttons.is_empty() {
                return false;
            }
            let Some(pointer) = self.seat.get_pointer() else {
                return false;
            };
            if let Some(start) = self.click_start() {
                if self.host_focused
                    && pointer.current_focus().as_ref() == start.focus.as_ref().map(|v| &v.0)
                    && start.focus.is_none_or(|(surface, _)| {
                        self.click_owner(&surface).is_some_and(|id| {
                            // 可见性变化在布局同步时处理。高频物理输入只核对表面身份。
                            placed.is_none_or(|sizes| sizes.iter().any(|(win, _)| *win == id))
                        })
                    })
                {
                    return false;
                }
            } else if pointer.is_grabbed() {
                // 菜单和拖放有各自的交接协议，不能仅凭当前焦点为空判失效。
                return false;
            }
            // Smithay 也可能已因起点死亡撤抓，但仍有旧按键留在 Seat。
            self.cancel_pointer_buttons(&pointer);
            true
        }

        fn handle_pointer_button(&mut self, button: u32, state: ButtonState, time: u32) {
            if self.revoke_stale_click(None) {
                self.retarget_pointer(None);
            }
            let Some(pointer) = self.seat.get_pointer() else {
                return;
            };
            let click = self.click_start();
            if state == ButtonState::Pressed {
                if !self.host_focused
                    || self.seat_buttons.contains(&button)
                    || self.divider_drag_button == Some(button)
                {
                    return;
                }
                // 隐式抓取（含空起点）与拖放都不能让追加键启动桌面交互。
                if (!pointer.is_grabbed() || self.owns_popup_pointer(&pointer))
                    && self.popup_under(self.pointer_location).is_none()
                {
                    if self.popup_owner().is_none() && self.begin_divider_drag(button) {
                        return;
                    }
                    if let Some((slot, target)) = self.toplevel_under(self.pointer_location)
                        && self.core.compositor.focus.slot != slot
                    {
                        let pressed_on = (!pointer.is_grabbed()
                            && pointer.current_focus().as_ref() == Some(&target.0))
                        .then_some(target);
                        self.core.dispatch_action(Action::FocusSlot(slot));
                        self.sync_layout_after_change(pressed_on);
                    }
                }
                // 先由旧菜单配平，再登记新目标。分隔条消费的按下不进入此表。
                self.seat_buttons.push(button);
            } else if divider_release_owned(self.divider_drag_button, button) {
                self.dragging_divider = false;
                self.divider_drag_button = None;
                return;
            } else if let Some(index) = self.seat_buttons.iter().position(|&code| code == button) {
                self.seat_buttons.remove(index);
            } else {
                // 无主迟放既不投递，也不能结束新抓取或制造空帧。
                return;
            }

            let serial = SERIAL_COUNTER.next_serial();
            if state == ButtonState::Pressed {
                if click.is_none() {
                    self.click_map = pointer.current_focus().and_then(|s| self.press_map(&s));
                }
                self.remember_press(serial, pointer.current_focus());
            }
            pointer.button(
                self,
                &ButtonEvent {
                    button,
                    state,
                    serial,
                    time,
                },
            );
            pointer.frame(self);

            // 正常末放先投原目标，再更新静止命中。同一点不额外发送 motion。
            if state == ButtonState::Released
                && let Some(start) = click
                && !pointer.is_grabbed()
            {
                let under = self.surface_under(self.pointer_location);
                let mut old = start.focus;
                if let Some(map) = self.click_map.take()
                    && let Some((_, origin)) = old.as_mut()
                {
                    let delta = self.pointer_location - start.location;
                    *origin += delta - map.displacement(delta);
                }
                self.last_under = old.clone();
                if under != old {
                    self.send_pointer_motion(under, time);
                }
            }
        }

        fn pointer_window(&self, id: WindowId) -> Option<&ManagedWindow> {
            self.windows.get(&id).filter(|w| {
                !w.explicitly_unmapped && w.toplevel.alive() && w.toplevel.wl_surface().is_alive()
            })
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

        fn surface_under(&self, pos: Point<f64, Logical>) -> Option<PointerTarget> {
            // 只在本次查询中共享逻辑布局。弹窗未中时仍按原槽位逆序查顶层。
            let placements = self.current_placements();
            self.popup_under_in(pos, Some(&placements)).or_else(|| {
                self.toplevel_under_in(pos, &placements)
                    .map(|(_, target)| target)
            })
        }

        fn toplevel_under(&self, pos: Point<f64, Logical>) -> Option<(u8, PointerTarget)> {
            self.toplevel_under_in(pos, &self.current_placements())
        }

        fn toplevel_under_in(
            &self,
            pos: Point<f64, Logical>,
            placements: &[(u8, WindowId, Rect)],
        ) -> Option<(u8, PointerTarget)> {
            for &(slot, win_id, rect) in placements.iter().rev() {
                if pointer_point_in_rect(pos, rect)
                    && let Some(managed) = self.pointer_window(win_id)
                {
                    let origin = (rect.x as f64, rect.y as f64).into();
                    if let Some(target) = self.content_under(managed, pos, origin) {
                        return Some((slot, target));
                    }
                }
            }
            None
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
                if !recipients.contains(&id) {
                    recipients.push(id);
                }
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
            for id in batch.roots {
                let Some(managed) = self.windows.get_mut(&id) else {
                    continue;
                };
                if managed.explicitly_unmapped
                    || !managed.toplevel.alive()
                    || !managed.toplevel.wl_surface().is_alive()
                {
                    continue;
                }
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
            let placements = self.current_placements();
            let summaries = self.core.slot_stack_summaries();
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
            for summary in &summaries {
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
            let configure_remap = with_states(surface, |states| {
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                let current = attrs.current();
                let assignment = current.buffer.take();
                let configure = assignment.is_none()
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
                configure
            });

            // Smithay re-enters surface state when resetting and sending configure.
            if configure_remap && managed.toplevel.alive() && surface.is_alive() {
                managed.toplevel.reset_initial_configure_sent();
                managed.toplevel.send_configure();
            }

            // 退出 with_states 再访问 Seat。解映时旧角色仍存活，重挂时可能没有新运动。
            let now_unmapped = managed.explicitly_unmapped;
            let changed_input =
                managed.pending_buffer.is_none() && (old_input || managed.content.custom_input());
            if now_unmapped && !was_unmapped {
                self.before_drag_destroy(surface.id());
            }
            self.apply_content(surface, false);
            if changed_input && was_unmapped == now_unmapped {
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
                        self.send_pointer_motion(under, 0);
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
                    content: content::Root::default(),
                    explicitly_unmapped: false,
                    remap_armed: false,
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
                self.send_pointer_motion(None, 0);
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
            pub(super) fn revoke_hidden_content(&mut self, placed: &[(WindowId, (i32, i32))]) {
                let Some(drag) = self.pointer_drag.as_ref() else {
                    return;
                };
                let hidden = |id: &WindowId| !placed.iter().any(|(w, _)| w == id);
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
                self.send_pointer_motion(None, 0);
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
                        self.send_pointer_motion(under, 0);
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
                    state.flush_content_pointer();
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
        mod content_tests;
        use super::*;
        use crate::core::session::{SessionState, workspace_from_session};
        use std::io::{Read, Write};
        use std::os::{fd::AsFd, unix::net::UnixStream};
        use std::{process::Command, thread};
        use wayland_client::{
            Connection, Dispatch, EventQueue, QueueHandle,
            backend::WaylandError,
            protocol::{
                wl_callback, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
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
            keyboards: HashMap<wl_keyboard::WlKeyboard, keyboard_balance::Keys>,
            enter_serial: Option<u32>,
            pressed: Vec<u32>,
            key_edges: Vec<(u32, wl_keyboard::KeyState)>,
            accept_copy: bool,
            drag_events: Vec<&'static str>,
            pointer_presses: usize,
            observe_frames: bool,
            pointer_events: Vec<wl_pointer::Event>,
            activated: bool,
            sizes: Vec<(i32, i32)>,
            closes: usize,
            decorations: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,
            decoration_modes: Vec<wayland_client::WEnum<zxdg_toplevel_decoration_v1::Mode>>,
            popup_geometry: Vec<(i32, i32, i32, i32)>,
            popup_done: usize,
            repositioned: Vec<u32>,
            configures: usize,
            last_configure: Option<u32>,
            frame_done: Vec<u32>,
            barrier: u32,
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
                if state.observe_frames {
                    state.pointer_events.push(event);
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
                        "wl_seat" if state.observe_frames => {
                            state.seat = Some(registry.bind(name, version.min(5), qh, ()))
                        }
                        "wl_seat" => state.seat = Some(registry.bind(name, 1, qh, ())),
                        "wl_data_device_manager" if state.observe_frames => {
                            state.manager = Some(registry.bind(name, version.min(3), qh, ()))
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
                    state.last_configure = Some(serial);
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
                keyboard: &wl_keyboard::WlKeyboard,
                event: wl_keyboard::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let Some(log) = state.keyboards.get_mut(keyboard) {
                    log.observe(&event);
                }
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
                if state.accept_copy {
                    use wl_data_device::Event;
                    use wl_data_device_manager::DndAction;
                    match &event {
                        Event::Enter {
                            serial,
                            id: Some(offer),
                            ..
                        } => {
                            state.drag_events.push("enter");
                            offer.accept(*serial, Some(MIME.into()));
                            offer.set_actions(DndAction::Copy, DndAction::Copy);
                        }
                        Event::Drop => state.drag_events.push("drop"),
                        Event::Leave => state.drag_events.push("leave"),
                        _ => {}
                    }
                }
                if let wl_data_device::Event::Selection { id } = event {
                    state.selection = id;
                }
            }
        }

        impl Dispatch<wl_data_source::WlDataSource, ()> for ClientEvents {
            fn event(
                state: &mut Self,
                _: &wl_data_source::WlDataSource,
                event: wl_data_source::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                use wl_data_source::Event;
                match &event {
                    Event::Action {
                        dnd_action: wayland_client::WEnum::Value(action),
                    } if *action == wl_data_device_manager::DndAction::Copy => {
                        state.drag_events.push("copy")
                    }
                    Event::DndDropPerformed => state.drag_events.push("performed"),
                    Event::Cancelled => state.drag_events.push("cancelled"),
                    _ => {}
                }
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
                Self::connect_with_frames(display, state, false)
            }

            fn connect_with_frames(
                display: &mut Display<NestedCompositor>,
                state: &mut NestedCompositor,
                observe_frames: bool,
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
                    events: ClientEvents {
                        observe_frames,
                        ..ClientEvents::default()
                    },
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
                state.flush_content_pointer();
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
            use std::{env, ffi::OsStr};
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
                runtime_socket::with_private_test_dir(|root| {
                    let host_path = root.join("host");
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
                            driver.env("XDG_RUNTIME_DIR", root);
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
                });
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
                    state.flush_content_pointer();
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
                apply_spawn_attempt(
                    &mut state.pending_spawn,
                    Some(0),
                    Some((pid, Some(child))),
                    Instant::now(),
                );
                assert!(state.pending_spawn.is_some());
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

        enum CallbackTag {
            Frame(u32),
            Barrier(u32),
        }

        impl Dispatch<wl_callback::WlCallback, CallbackTag> for ClientEvents {
            fn event(
                state: &mut Self,
                _: &wl_callback::WlCallback,
                event: wl_callback::Event,
                tag: &CallbackTag,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let wl_callback::Event::Done { .. } = event {
                    match *tag {
                        CallbackTag::Frame(id) => state.frame_done.push(id),
                        CallbackTag::Barrier(id) => state.barrier = id,
                    }
                }
            }
        }

        impl TestClient {
            // 逐连接确认屏障，空读不能证明没有收到回调。
            fn sync_frames(
                &mut self,
                display: &mut Display<NestedCompositor>,
                state: &mut NestedCompositor,
            ) -> Vec<u32> {
                let next = self.events.barrier + 1;
                self.conn
                    .display()
                    .sync(&self.queue.handle(), CallbackTag::Barrier(next));
                for _ in 0..16 {
                    self.pump(display, state);
                    if self.events.barrier == next {
                        return std::mem::take(&mut self.events.frame_done);
                    }
                }
                panic!("missing display.sync {next}");
            }

            fn frame_window(
                &mut self,
                display: &mut Display<NestedCompositor>,
                state: &mut NestedCompositor,
            ) -> (
                wl_surface::WlSurface,
                xdg_surface::XdgSurface,
                xdg_toplevel::XdgToplevel,
            ) {
                let before = self.events.configures;
                let (surface, xdg) = self.xdg_surface();
                let top = xdg.get_toplevel(&self.queue.handle(), ());
                surface.commit();
                assert!(self.sync_frames(display, state).is_empty());
                assert!(self.events.configures > before);
                assert!(self.sync_frames(display, state).is_empty());
                (surface, xdg, top)
            }

            fn request_frames(&self, surface: &wl_surface::WlSurface, ids: &[u32]) {
                for &id in ids {
                    surface.frame(&self.queue.handle(), CallbackTag::Frame(id));
                }
                surface.commit();
            }

            fn test_pixel(&self) -> wayland_client::protocol::wl_buffer::WlBuffer {
                self.shm_buffer(1, 1)
            }

            fn shm_buffer(&self, w: i32, h: i32) -> wayland_client::protocol::wl_buffer::WlBuffer {
                use smithay::reexports::rustix::fs::{MemfdFlags, memfd_create};
                use wayland_client::protocol::wl_shm::Format;

                assert!(w > 0 && h > 0);
                let qh = self.queue.handle();
                let fd = memfd_create(c"sky-mirror-pixel", MemfdFlags::CLOEXEC).unwrap();
                let file = std::fs::File::from(fd);
                let size = 4 * w * h;
                file.set_len(size as u64).unwrap();
                let shm = self.events.shm.as_ref().unwrap();
                let pool = shm.create_pool(file.as_fd(), size, &qh, TestPixel);
                let pixel = pool.create_buffer(0, w, h, 4 * w, Format::Xrgb8888, &qh, TestPixel);
                pool.destroy();
                pixel
            }
        }

        // 只模拟宿主提交结果，沿用生产采样；客户端观察真实协议事件。
        fn submitted_frame(state: &mut NestedCompositor) -> Vec<(WindowId, f32)> {
            let mut layers = Vec::new();
            let ids = state.visit_frame_cards(&state.current_placements(), |card| {
                layers.push((card.window_id, card.opacity));
            });
            state.complete_frame(ids, Ok(())).unwrap();
            layers
        }

        #[test]
        fn popup_frames_wait_for_root_remap() {
            use smithay::backend::{
                SwapBuffersError::AlreadySwapped, renderer::test::DummyRenderer,
            };

            let (mut d, mut s) = server();
            let mut c = TestClient::connect_with_frames(&mut d, &mut s, true);
            let (root, parent, _top) = c.frame_window(&mut d, &mut s);
            let (w, h) = *c.events.sizes.last().unwrap();
            root.attach(Some(&c.shm_buffer(w, h)), 0, 0);
            root.commit();
            c.sync_frames(&mut d, &mut s);
            let q = c.queue.handle();
            let pos = c.events.shell.as_ref().unwrap().create_positioner(&q, ());
            pos.set_size(1, 1);
            pos.set_anchor_rect(0, 0, 1, 1);
            let (menu, shell) = c.xdg_surface();
            let popup = shell.get_popup(Some(&parent), &pos, &q, ());
            menu.commit();
            c.sync_frames(&mut d, &mut s);
            assert_eq!(c.events.popup_geometry.last(), Some(&(0, 0, 1, 1)));
            menu.attach(Some(&c.test_pixel()), 0, 0);
            c.request_frames(&menu, &[1]);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());

            // 真实客户端和绘制候选，只有渲染器和宿主提交结果为替身。
            let prepare = |s: &mut NestedCompositor| {
                let placements = s.current_placements();
                s.popup_elements(&mut DummyRenderer, &placements).len()
            };
            assert_eq!(prepare(&mut s), 1);
            s.complete_frame(FrameRecipients::new(), Ok(())).unwrap();
            assert_eq!(c.sync_frames(&mut d, &mut s), [1]);

            // 失败帧留下旧请求。根解映后即使菜单仍有缓冲，新旧请求都不能提前完成。
            c.request_frames(&menu, &[2]);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert_eq!(prepare(&mut s), 1);
            assert!(
                s.complete_frame(FrameRecipients::new(), Err(AlreadySwapped))
                    .is_err()
            );
            root.attach(None, 0, 0);
            root.commit();
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            c.request_frames(&menu, &[3]);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert_eq!(prepare(&mut s), 0);
            s.complete_frame(FrameRecipients::new(), Ok(())).unwrap();
            assert!(c.sync_frames(&mut d, &mut s).is_empty());

            // 空提交和 ACK 后仍不绘制。重新挂缓冲并成功提交才一次收齐。
            let before = c.events.configures;
            root.commit();
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert!(c.events.configures > before);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert_eq!(prepare(&mut s), 0);
            s.complete_frame(FrameRecipients::new(), Ok(())).unwrap();
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            root.attach(Some(&c.shm_buffer(w, h)), 0, 0);
            root.commit();
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            for expected in [&[2, 3][..], &[]] {
                assert_eq!(prepare(&mut s), 1);
                s.complete_frame(FrameRecipients::new(), Ok(())).unwrap();
                assert_eq!(c.sync_frames(&mut d, &mut s), expected);
            }
            assert_eq!(c.events.popup_done, 0);
            popup.destroy();
        }

        #[test]
        fn frame_callbacks_wait_for_visible_slot_without_new_commit() {
            let (mut d, mut s) = server();
            s.config.animation.enabled = false;
            alt(&mut s, XKB_KEY_G);
            let mut a = TestClient::connect(&mut d, &mut s);
            let mut b = TestClient::connect(&mut d, &mut s);
            let first = a.frame_window(&mut d, &mut s);
            let id = s.core.compositor.focus.window.unwrap();
            let second = b.frame_window(&mut d, &mut s);
            let other = s.core.compositor.focus.window.unwrap();
            assert!(s.core.move_focused_window_to_slot(0));
            s.sync_layout_and_configure();
            a.request_frames(&first.0, &[101, 102]);
            b.request_frames(&second.0, &[201]);
            assert!(a.sync_frames(&mut d, &mut s).is_empty());
            assert!(b.sync_frames(&mut d, &mut s).is_empty());
            assert_eq!(submitted_frame(&mut s), [(other, 1.0)]);
            assert_eq!(b.sync_frames(&mut d, &mut s), [201]);
            for _ in 0..2 {
                submitted_frame(&mut s);
                assert!(a.sync_frames(&mut d, &mut s).is_empty());
                assert!(b.sync_frames(&mut d, &mut s).is_empty());
                assert_eq!(s.windows[&id].pending_callbacks.len(), 2);
            }
            assert!(!s.needs_redraw);
            alt(&mut s, XKB_KEY_J);
            assert!(s.needs_redraw);
            assert_eq!(submitted_frame(&mut s), [(id, 1.0)]);
            assert_eq!(a.sync_frames(&mut d, &mut s), [101, 102]);
            submitted_frame(&mut s);
            assert!(a.sync_frames(&mut d, &mut s).is_empty());
            assert!(b.sync_frames(&mut d, &mut s).is_empty());
        }

        #[test]
        fn frame_callbacks_survive_failed_submit_before_first_buffer() {
            use smithay::backend::SwapBuffersError::AlreadySwapped;
            let (mut d, mut s) = server();
            let mut c = TestClient::connect(&mut d, &mut s);
            let w = c.frame_window(&mut d, &mut s);
            let id = s.core.compositor.focus.window.unwrap();
            w.0.frame(&c.queue.handle(), CallbackTag::Frame(1));
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert!(s.windows[&id].pending_callbacks.is_empty());
            c.request_frames(&w.0, &[2]);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert!(s.windows[&id].texture.is_none() && s.windows[&id].pending_buffer.is_none());
            let ids = s.visit_frame_cards(&s.current_placements(), |_| {});
            assert!(matches!(
                s.complete_frame(ids, Err(AlreadySwapped)),
                Err(AlreadySwapped)
            ));
            assert!(s.needs_redraw);
            assert_eq!(s.windows[&id].pending_callbacks.len(), 2);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            submitted_frame(&mut s);
            assert_eq!(c.sync_frames(&mut d, &mut s), [1, 2]);
            let pixel = c.test_pixel();
            w.0.attach(Some(&pixel), 0, 0);
            w.0.commit();
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert!(s.windows[&id].pending_buffer.is_some());
            c.request_frames(&w.0, &[3]);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            submitted_frame(&mut s);
            assert_eq!(c.sync_frames(&mut d, &mut s), [3]);
        }

        #[test]
        fn frame_callbacks_follow_sampled_cards_not_client_or_focus() {
            let (mut d, mut s) = server();
            s.config.animation.enabled = true;
            s.config.animation.card_flip_duration_ms = 240;
            s.flip_style = CardFlipStyle::CrossFade;
            alt(&mut s, XKB_KEY_S);
            let mut c = TestClient::connect(&mut d, &mut s);
            let a = c.frame_window(&mut d, &mut s);
            let first = s.core.compositor.focus.window.unwrap();
            let b = c.frame_window(&mut d, &mut s);
            let second = s.core.compositor.focus.window.unwrap();
            let mut check = |s: &mut NestedCompositor, seq: u32, expected: &[u32]| {
                c.request_frames(&a.0, &[100 + seq]);
                c.request_frames(&b.0, &[200 + seq]);
                assert!(c.sync_frames(&mut d, s).is_empty());
                let layers = submitted_frame(s);
                let mut got = c.sync_frames(&mut d, s);
                got.sort_unstable(); // 不约束两个根面之间的顺序。
                assert_eq!(got, expected);
                layers
            };
            assert_eq!(check(&mut s, 1, &[101, 201]).len(), 2);
            assert!(s.core.move_focused_window_to_slot(0));
            s.sync_layout_and_configure();
            check(&mut s, 2, &[202]);
            alt(&mut s, XKB_KEY_J);
            // 入场透明也要放行活动卡，立即反向后同一透明卡已成为离场端。
            assert_eq!(
                check(&mut s, 3, &[102, 103, 203]),
                [(second, 1.0), (first, 0.0)]
            );
            alt(&mut s, XKB_KEY_K);
            assert_eq!(check(&mut s, 4, &[204]), [(first, 0.0), (second, 1.0)]);
            s.anim.tick(0.08);
            check(&mut s, 5, &[205]);
            for _ in 0..3 {
                s.anim.tick(0.1);
            }
            check(&mut s, 6, &[206]);
            alt(&mut s, XKB_KEY_J);
            s.anim.tick(0.08);
            let layers = check(&mut s, 7, &[104, 105, 106, 107, 207]);
            assert_eq!(layers.len(), 2);
            assert!(layers.iter().all(|(_, alpha)| *alpha > 0.0));
        }

        #[test]
        fn disabled_animation_rebases_layout_and_stops_active_resize() {
            let (mut d, mut s) = server();
            let mut on = s.config.clone();
            on.animation.enabled = true;
            s.apply_config(on.clone());
            let mut c = TestClient::connect(&mut d, &mut s);
            let _window = c.frame_window(&mut d, &mut s);
            let (_, id, original) = s.current_placements()[0];
            assert!(!s.anim.is_animating());

            // 即使切换前没有插值，禁用期间的尺寸变化也会让旧的稳定矩形过期。
            let mut off = on.clone();
            off.animation.enabled = false;
            s.apply_config(off.clone());
            s.resize_host((1024, 768).into());
            let target = s.current_placements()[0].2;
            assert_ne!(target, original);
            s.apply_config(on);
            assert_eq!(
                s.anim.sample_window_rect(id, NO_LAYOUT),
                rect_to_anim(target)
            );
            assert!(!s.anim.is_animating());

            // 新变化仍能启动动画，中途禁用应立即停止调度，保留最终布局重绘。
            s.resize_host((1152, 800).into());
            s.anim.tick(0.05);
            assert!(s.anim.is_animating());
            submitted_frame(&mut s);
            assert!(!s.needs_redraw);
            s.apply_config(off);
            assert!(s.needs_redraw);
            assert!(!s.anim.is_animating());
        }

        #[test]
        fn disabled_animation_does_not_resume_flip_or_release_hidden_callbacks() {
            let (mut d, mut s) = server();
            let mut on = s.config.clone();
            on.animation.enabled = true;
            on.animation.flip_style = CardFlipStyle::CrossFade;
            on.animation.card_flip_duration_ms = 800;
            s.apply_config(on.clone());
            alt(&mut s, XKB_KEY_S);
            let mut c = TestClient::connect(&mut d, &mut s);
            let a = c.frame_window(&mut d, &mut s);
            let first = s.core.compositor.focus.window.unwrap();
            let b = c.frame_window(&mut d, &mut s);
            assert!(s.core.move_focused_window_to_slot(0));
            s.sync_layout_and_configure();
            for _ in 0..3 {
                s.anim.tick(0.1);
            }
            alt(&mut s, XKB_KEY_J);
            s.anim.tick(0.05);
            assert_eq!(submitted_frame(&mut s).len(), 2);

            // 离场卡的请求跨过关闭和重开，只能在再次翻到它时完成一次。
            c.request_frames(&b.0, &[2]);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            let mut off = on.clone();
            off.animation.enabled = false;
            s.apply_config(off);
            assert!(!s.anim.is_animating());
            assert_eq!(submitted_frame(&mut s), [(first, 1.0)]);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            s.apply_config(on);
            c.request_frames(&a.0, &[1]);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert_eq!(submitted_frame(&mut s), [(first, 1.0)]);
            assert_eq!(c.sync_frames(&mut d, &mut s), [1]);
            alt(&mut s, XKB_KEY_K);
            assert_eq!(submitted_frame(&mut s).len(), 2);
            assert_eq!(c.sync_frames(&mut d, &mut s), [2]);
            submitted_frame(&mut s);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
        }

        // 与所有测试布局均不同。已移除 ID 的采样只能使用调用者提供的回退矩形。
        const NO_LAYOUT: AnimRect = AnimRect {
            x: 1.0,
            y: 2.0,
            width: 3.0,
            height: 4.0,
        };

        #[test]
        fn removed_window_layout_is_not_retained_across_repeated_destroy() {
            let (mut d, mut s) = server();
            s.config.animation.enabled = true;
            let mut c = TestClient::connect(&mut d, &mut s);
            // 同一连接反复建立和销毁角色，协议对象编号可以复用，窗口身份不能串用。
            let mut removed = Vec::new();
            for _ in 0..128 {
                let (surface, xdg, top) = c.frame_window(&mut d, &mut s);
                let id = s.core.compositor.focus.window.unwrap();
                let before = s.anim.sample_window_rect(id, NO_LAYOUT);
                assert_ne!(before, NO_LAYOUT);
                assert!(!s.anim.is_animating());
                top.destroy();
                xdg.destroy();
                surface.destroy();
                assert!(c.sync_frames(&mut d, &mut s).is_empty());
                assert!(s.windows.is_empty() && !s.core.registry.is_alive(id));
                assert!(s.surface_to_window.is_empty() && s.toplevel_to_window.is_empty());
                assert_eq!(s.anim.sample_window_rect(id, NO_LAYOUT), NO_LAYOUT, "{id}");
                removed.push(id);
            }
            let _replacement = c.frame_window(&mut d, &mut s);
            for id in removed {
                assert_eq!(s.anim.sample_window_rect(id, NO_LAYOUT), NO_LAYOUT, "{id}");
            }
        }

        #[test]
        fn removed_window_layout_stops_on_disconnect_during_resize() {
            let (mut d, mut s) = server();
            s.config.animation.enabled = true;
            let mut c = TestClient::connect(&mut d, &mut s);
            let w = c.frame_window(&mut d, &mut s);
            let id = s.core.compositor.focus.window.unwrap();
            s.resize_host((1024, 768).into());
            s.anim.tick(0.05);
            assert!(s.anim.is_animating());
            assert_ne!(s.anim.sample_window_rect(id, NO_LAYOUT), NO_LAYOUT);
            // 关闭动画后断连仍须回收已经开始的插值，不能在下一次 tick 写回旧目标。
            s.config.animation.enabled = false;
            drop((w, c));
            for _ in 0..8 {
                d.dispatch_clients(&mut s).unwrap();
                s.flush_content_pointer();
                s.prune_disconnected_windows();
                if s.windows.is_empty() {
                    break;
                }
            }
            assert!(s.windows.is_empty() && !s.core.registry.is_alive(id));
            let running = s.anim.is_animating();
            let immediate = s.anim.sample_window_rect(id, NO_LAYOUT);
            for _ in 0..3 {
                s.anim.tick(0.1);
            }
            let settled = s.anim.sample_window_rect(id, NO_LAYOUT);
            assert_eq!(
                (running, immediate, settled),
                (false, NO_LAYOUT, NO_LAYOUT),
                "{id}"
            );
        }

        #[test]
        fn removed_window_layout_preserves_hidden_unmapped_survivor() {
            let (mut d, mut s) = server();
            s.config.animation.enabled = true;
            alt(&mut s, XKB_KEY_G);
            let mut c = TestClient::connect(&mut d, &mut s);
            let a = c.frame_window(&mut d, &mut s);
            let keep = s.core.compositor.focus.window.unwrap();
            let pixel = c.test_pixel();
            a.0.attach(Some(&pixel), 0, 0);
            a.0.commit();
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            let (surface, xdg, top) = c.frame_window(&mut d, &mut s);
            let gone = s.core.compositor.focus.window.unwrap();
            s.resize_host((1024, 768).into());
            s.anim.tick(0.05);
            let before = s.anim.sample_window_rect(keep, NO_LAYOUT);
            assert_ne!(before, NO_LAYOUT);
            assert!(s.core.move_focused_window_to_slot(0));
            s.sync_layout_and_configure();
            assert!(s.current_placements().iter().all(|p| p.1 != keep));
            a.0.attach(None, 0, 0);
            a.0.commit();
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert!(s.windows[&keep].explicitly_unmapped);
            assert_eq!(s.anim.sample_window_rect(keep, NO_LAYOUT), before);

            // 不让布局同步重建记录，以便发现整表清空或误删存活窗口的回归。
            s.config.animation.enabled = false;
            top.destroy();
            xdg.destroy();
            surface.destroy();
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert!(s.windows.contains_key(&keep) && !s.windows.contains_key(&gone));
            assert_eq!(s.anim.sample_window_rect(keep, NO_LAYOUT), before);
            s.anim.tick(0.05);
            assert!(s.anim.sample_window_rect(keep, NO_LAYOUT).width > before.width);
            assert_eq!(s.anim.sample_window_rect(gone, NO_LAYOUT), NO_LAYOUT);
        }

        #[test]
        fn remap_configures_once_after_empty_commit_without_layout_change() {
            let (mut d, mut s) = server();
            s.config.animation.enabled = false;
            let mut c = TestClient::connect(&mut d, &mut s);
            let (surface, _xdg, _top) = c.frame_window(&mut d, &mut s);
            let focus = s.core.compositor.focus;
            let id = focus.window.unwrap();
            let roots = s.surface_to_window.clone();
            let roles = s.toplevel_to_window.clone();
            let size = *c.events.sizes.last().unwrap();
            let active = c.events.activated;
            let initial = c.events.configures;
            let mut serial = c.events.last_configure.unwrap();
            let pixel = c.test_pixel();
            surface.attach(Some(&pixel), 0, 0);
            surface.commit();
            assert!(c.sync_frames(&mut d, &mut s).is_empty());

            for round in 0..2 {
                let before = initial + round;
                assert!(s.windows[&id].pending_buffer.is_some());
                for _ in 0..3 {
                    surface.commit();
                }
                assert!(c.sync_frames(&mut d, &mut s).is_empty());
                assert_eq!(c.events.configures, before);
                // 首轮仅解映一次，第二轮在等待重映期间重复提交 null。
                for _ in 0..=round {
                    surface.attach(None, 0, 0);
                    surface.commit();
                    assert!(c.sync_frames(&mut d, &mut s).is_empty());
                    assert_eq!(c.events.configures, before);
                    assert!(s.windows[&id].explicitly_unmapped);
                    assert!(s.windows[&id].pending_buffer.is_none());
                }

                if round == 0 {
                    surface.commit();
                } else {
                    c.request_frames(&surface, &[20]);
                }
                assert!(c.sync_frames(&mut d, &mut s).is_empty());
                assert_eq!(
                    c.events.configures,
                    before + 1,
                    "missing or duplicate remap configure"
                );
                let next = c.events.last_configure.unwrap();
                assert_ne!(next, serial);
                serial = next;
                assert_eq!(c.events.sizes.len(), before + 1);
                assert_eq!(c.events.sizes.last(), Some(&size));
                assert_eq!(c.events.activated, active);
                // 分派 configure 时已排队 ACK，下一屏障确认服务端已处理。
                for _ in 0..8 {
                    assert!(c.sync_frames(&mut d, &mut s).is_empty());
                }
                if round == 1 {
                    surface.attach(None, 0, 0);
                    surface.commit();
                }
                surface.commit();
                c.request_frames(&surface, &[21, 22]);
                assert!(c.sync_frames(&mut d, &mut s).is_empty());
                s.sync_layout_and_configure();
                submitted_frame(&mut s);
                assert!(c.sync_frames(&mut d, &mut s).is_empty());
                assert!(s.windows[&id].explicitly_unmapped);
                assert_eq!(c.events.configures, before + 1);

                let next_pixel = c.test_pixel();
                surface.attach(Some(&next_pixel), 0, 0);
                surface.commit();
                assert!(c.sync_frames(&mut d, &mut s).is_empty());
                assert!(!s.windows[&id].explicitly_unmapped);
                assert!(s.windows[&id].pending_buffer.is_some());
                submitted_frame(&mut s);
                let expected: &[u32] = if round == 0 { &[21, 22] } else { &[20, 21, 22] };
                assert_eq!(c.sync_frames(&mut d, &mut s), expected);
                submitted_frame(&mut s);
                assert!(c.sync_frames(&mut d, &mut s).is_empty());
                assert_eq!(c.events.configures, before + 1);
                assert_eq!(s.core.compositor.focus, focus);
                assert_eq!(s.surface_to_window, roots);
                assert_eq!(s.toplevel_to_window, roles);
                assert_eq!(
                    s.core
                        .compositor
                        .current_workspace()
                        .unwrap()
                        .slot_window(focus.slot),
                    Some(id)
                );
            }
        }

        #[test]
        fn remap_disconnect_drops_pending_handshake_and_callbacks() {
            let (mut d, mut s) = server();
            let mut c = TestClient::connect(&mut d, &mut s);
            let w = c.frame_window(&mut d, &mut s);
            let id = s.core.compositor.focus.window.unwrap();
            let pixel = c.test_pixel();
            w.0.attach(Some(&pixel), 0, 0);
            w.0.commit();
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert!(s.windows[&id].pending_buffer.is_some());
            w.0.attach(None, 0, 0);
            c.request_frames(&w.0, &[1]);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert_eq!(s.windows[&id].pending_callbacks.len(), 1);
            drop((pixel, w, c));
            for _ in 0..8 {
                d.dispatch_clients(&mut s).unwrap();
                s.flush_content_pointer();
                s.prune_disconnected_windows();
                if !s.windows.contains_key(&id) {
                    break;
                }
            }
            assert!(!s.windows.contains_key(&id) && !s.core.registry.is_alive(id));
            assert!(!s.surface_to_window.values().any(|v| *v == id));
            assert!(!s.toplevel_to_window.values().any(|v| *v == id));
            let mut other = TestClient::connect(&mut d, &mut s);
            let replacement = other.frame_window(&mut d, &mut s);
            assert_ne!(s.core.compositor.focus.window, Some(id));
            other.request_frames(&replacement.0, &[2]);
            assert!(other.sync_frames(&mut d, &mut s).is_empty());
            assert_eq!(other.events.configures, 1);
            submitted_frame(&mut s);
            assert_eq!(other.sync_frames(&mut d, &mut s), [2]);
        }

        #[test]
        fn frame_callbacks_wait_for_reattach_and_do_not_transfer_on_destroy() {
            let (mut d, mut s) = server();
            s.config.animation.enabled = false;
            alt(&mut s, XKB_KEY_G);
            let mut c = TestClient::connect(&mut d, &mut s);
            let a = c.frame_window(&mut d, &mut s);
            let id = s.core.compositor.focus.window.unwrap();
            let pixel = c.test_pixel();
            a.0.attach(Some(&pixel), 0, 0);
            a.0.commit();
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert!(s.windows[&id].pending_buffer.is_some());
            a.0.attach(None, 0, 0);
            c.request_frames(&a.0, &[101]);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert!(s.windows[&id].explicitly_unmapped && s.windows[&id].pending_buffer.is_none());
            c.request_frames(&a.0, &[102]);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            submitted_frame(&mut s);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert_eq!(s.windows[&id].pending_callbacks.len(), 2);
            // 由实际尺寸改变触发新的 configure，确认 ack 后再重挂。
            let serial = c.events.last_configure.unwrap();
            s.resize_host((1000, 700).into());
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert_ne!(c.events.last_configure.unwrap(), serial);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            a.0.attach(Some(&pixel), 0, 0);
            a.0.commit();
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert!(s.windows[&id].pending_buffer.is_some());
            submitted_frame(&mut s);
            assert_eq!(c.sync_frames(&mut d, &mut s), [101, 102]);

            let b = c.frame_window(&mut d, &mut s);
            assert!(s.core.move_focused_window_to_slot(0));
            s.sync_layout_and_configure();
            c.request_frames(&a.0, &[103]);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            submitted_frame(&mut s);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert_eq!(s.windows[&id].pending_callbacks.len(), 1);
            a.2.destroy();
            a.1.destroy();
            a.0.destroy();
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert!(!s.windows.contains_key(&id) && !s.core.registry.is_alive(id));
            assert!(!s.surface_to_window.values().any(|v| *v == id));
            assert!(!s.toplevel_to_window.values().any(|v| *v == id));
            c.request_frames(&b.0, &[201]);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            submitted_frame(&mut s);
            assert_eq!(c.sync_frames(&mut d, &mut s), [201]);
            let replacement = c.frame_window(&mut d, &mut s);
            assert!(s.core.move_focused_window_to_slot(0));
            s.sync_layout_and_configure();
            c.request_frames(&replacement.0, &[301]);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            submitted_frame(&mut s);
            assert_eq!(c.sync_frames(&mut d, &mut s), [301]);
            submitted_frame(&mut s);
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
        }

        #[test]
        fn frame_sampling_uses_active_layout_only_for_missing_rects() {
            let (_display, mut s) = server();
            s.config.animation.enabled = true;
            let raw = Rect {
                x: 128,
                y: 0,
                width: 300,
                height: 200,
            };
            let goal = rect_to_anim(raw);
            for (outgoing, expected_x) in [(None, 112.0), (Some(16.0), 16.0), (Some(80.0), 72.0)] {
                s.anim = CardAnimationEngine::new();
                s.anim.set_layout_target(2, AnimRect { x: 0.0, ..goal });
                s.anim.set_layout_target(2, goal);
                if let Some(x) = outgoing {
                    s.anim.set_layout_target(1, AnimRect { x: 16.0, ..goal });
                    s.anim.set_layout_target(1, AnimRect { x, ..goal });
                }
                s.anim
                    .trigger_card_flip(0, 1, 2, CardFlipDirection::Next, goal);
                s.anim.tick(0.1);

                // 帧内缺失的离场矩形跟随活动窗插值，公开接口仍按调用方指定的原始矩形回退。
                let mut layers = Vec::new();
                let ids =
                    s.visit_frame_cards(&[(0, 2, raw)], |c| layers.push((c.window_id, c.rect.x)));
                assert_eq!(ids.as_slice(), &[2, 1]);
                assert_eq!(layers, [(1, expected_x), (2, 112.0)]);
                let public = s.anim.sample_slot_cards(0, 2, goal);
                assert_eq!(public[0].rect.x, outgoing.map_or(128.0, |_| expected_x));
                assert_eq!(public[1].rect.x, 112.0);
            }
        }

        #[test]
        fn frame_callbacks_keep_four_flips_inline_without_truncating_extra_layers() {
            let (_display, mut state) = server();
            state.config.animation.enabled = true;
            let rect = Rect {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            };
            // 第五槽只作为采样输入，验证内联容量不是接收上限。
            let placements = [0_u8, 1, 2, 3, 4].map(|slot| {
                let active = u64::from(slot) * 2 + 2;
                state.anim.trigger_card_flip(
                    slot,
                    active - 1,
                    active,
                    CardFlipDirection::Next,
                    rect_to_anim(rect),
                );
                (slot, active, rect)
            });
            state.anim.tick(0.05);
            for count in [4, 5] {
                let mut ids = state.visit_frame_cards(&placements[..count], |_| {});
                if count == 4 {
                    assert!(!ids.spilled());
                }
                ids.sort_unstable();
                assert!(ids.into_iter().eq(1..=2 * count as u64));
            }
        }

        #[test]
        fn unmapped_flip_endpoint_stays_out_until_new_buffer() {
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
            let pixel = client.test_pixel();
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

        // 受控协议回归：仅宿主边沿与时钟为合成输入，焦点和按键取自独立客户端。
        mod keyboard_balance {
            use super::*;
            use KeyState::{Pressed as D, Released as U};
            use wl_keyboard::KeyState::{Pressed as Down, Released as Up};

            const X: u32 = 53;

            // 每个连接的每份键盘资源单独记账。enter 同步按住集合，不等于重新按下。
            #[derive(Default)]
            pub(super) struct Keys {
                target: Option<wl_surface::WlSurface>,
                held: HashSet<u32>,
                pending_mods: bool,
                mods: [u32; 4],
                serial: u32,
            }

            impl Keys {
                pub(super) fn observe(&mut self, event: &wl_keyboard::Event) {
                    use wl_keyboard::Event::*;
                    if self.pending_mods {
                        assert!(matches!(event, Modifiers { .. }));
                    }
                    match event {
                        Enter { surface, keys, .. } => {
                            assert!(self.target.replace(surface.clone()).is_none());
                            assert_eq!(keys.len() % 4, 0);
                            self.held = keys
                                .chunks_exact(4)
                                .map(|b| u32::from_ne_bytes(b.try_into().unwrap()))
                                .collect();
                            assert_eq!(self.held.len(), keys.len() / 4);
                            self.pending_mods = true;
                        }
                        Leave { surface, .. } => {
                            assert_eq!(self.target.take().as_ref(), Some(surface));
                            self.held.clear();
                        }
                        Modifiers {
                            mods_depressed,
                            mods_latched,
                            mods_locked,
                            group,
                            ..
                        } => {
                            self.pending_mods = false;
                            self.mods = [*mods_depressed, *mods_latched, *mods_locked, *group];
                        }
                        Key {
                            key, state, serial, ..
                        } => {
                            assert!(self.target.is_some());
                            match state {
                                wayland_client::WEnum::Value(Down) => {
                                    assert!(self.held.insert(*key), "重复按下 {key}");
                                    self.serial = *serial;
                                }
                                wayland_client::WEnum::Value(Up) => {
                                    assert!(self.held.remove(key), "孤立释放 {key}");
                                }
                                _ => panic!("unexpected key state"),
                            }
                        }
                        _ => {}
                    }
                }
            }

            fn bind(c: &mut TestClient) -> wl_keyboard::WlKeyboard {
                let k = c
                    .events
                    .seat
                    .as_ref()
                    .unwrap()
                    .get_keyboard(&c.queue.handle(), ());
                c.events.keyboards.insert(k.clone(), Keys::default());
                k
            }

            fn keys<'a>(c: &'a TestClient, k: &wl_keyboard::WlKeyboard) -> &'a Keys {
                let log = &c.events.keyboards[k];
                assert!(!log.pending_mods);
                log
            }

            fn input(s: &mut NestedCompositor, edges: &[(u32, KeyState)]) {
                for &(code, state) in edges {
                    s.handle_keyboard_edge(code.into(), state, || 42);
                }
            }

            fn attach_configured(c: &TestClient, surface: &wl_surface::WlSurface) {
                let &(w, h) = c.events.sizes.last().unwrap();
                surface.attach(Some(&c.shm_buffer(w, h)), 0, 0);
                surface.commit();
            }

            #[test]
            fn unmap_withdraws_focus_until_buffer_and_preserves_held_keys() {
                let (mut d, mut s) = server();
                let mut a = TestClient::connect(&mut d, &mut s);
                let k = bind(&mut a);
                let root = a.frame_window(&mut d, &mut s);
                assert_eq!(keys(&a, &k).target.as_ref(), Some(&root.0));
                attach_configured(&a, &root.0);
                a.sync_frames(&mut d, &mut s);
                let focus = s.core.compositor.focus;
                let kb = s.seat.get_keyboard().unwrap();
                input(&mut s, &[(X, D)]);
                root.0.attach(None, 0, 0);
                root.0.commit();
                a.sync_frames(&mut d, &mut s);
                assert!(kb.current_focus().is_none() && keys(&a, &k).target.is_none());
                assert!(kb.pressed_keys().contains(&X.into()));
                assert_eq!(s.core.compositor.focus, focus);

                // 无焦时放完旧键，新按住的键只通过重映后的 enter 同步。
                input(&mut s, &[(X, U), (X, D), (X, D)]);
                root.0.commit();
                a.sync_frames(&mut d, &mut s);
                a.sync_frames(&mut d, &mut s);
                s.sync_layout_and_configure();
                a.sync_frames(&mut d, &mut s);
                assert!(kb.current_focus().is_none() && keys(&a, &k).target.is_none());
                assert_eq!(a.events.key_edges, [(45, Down)]);
                attach_configured(&a, &root.0);
                a.sync_frames(&mut d, &mut s);
                assert_eq!(keys(&a, &k).target.as_ref(), Some(&root.0));
                assert_eq!(keys(&a, &k).held, HashSet::from([45]));
                input(&mut s, &[(X, U)]);
                a.sync_frames(&mut d, &mut s);
                assert_eq!(a.events.key_edges, [(45, Down), (45, Up)]);
            }

            #[test]
            fn unmap_does_not_select_another_client_or_steal_focus_on_remap() {
                let (mut d, mut s) = server();
                alt(&mut s, XKB_KEY_S);
                let mut b = TestClient::connect(&mut d, &mut s);
                let mut a = TestClient::connect(&mut d, &mut s);
                let kb = bind(&mut b);
                let ka = bind(&mut a);
                let other = b.frame_window(&mut d, &mut s);
                let root = a.frame_window(&mut d, &mut s);
                b.sync_frames(&mut d, &mut s);
                attach_configured(&b, &other.0);
                b.sync_frames(&mut d, &mut s);
                attach_configured(&a, &root.0);
                a.sync_frames(&mut d, &mut s);
                assert_eq!(keys(&a, &ka).target.as_ref(), Some(&root.0));
                input(&mut s, &[(X, D)]);
                root.0.attach(None, 0, 0);
                root.0.commit();
                a.sync_frames(&mut d, &mut s);
                b.sync_frames(&mut d, &mut s);
                assert!(keys(&a, &ka).target.is_none() && keys(&b, &kb).target.is_none());

                // 左槽 B 只在主动切换时继承 X 与左 Alt，数字由合成器消费。
                input(&mut s, &[(XKB_KEY_ALT_L, D), (XKB_KEY_1, D)]);
                b.sync_frames(&mut d, &mut s);
                assert_eq!(keys(&b, &kb).target.as_ref(), Some(&other.0));
                assert_eq!(keys(&b, &kb).held, HashSet::from([45, 56]));
                let entered = b.events.enter_serial.unwrap();
                root.0.commit();
                a.sync_frames(&mut d, &mut s);
                a.sync_frames(&mut d, &mut s);
                attach_configured(&a, &root.0);
                a.sync_frames(&mut d, &mut s);
                input(&mut s, &[(XKB_KEY_1, U), (X, U), (XKB_KEY_ALT_L, U)]);
                b.sync_frames(&mut d, &mut s);
                a.sync_frames(&mut d, &mut s);
                assert_eq!(b.events.enter_serial, Some(entered));
                assert_eq!(b.events.key_edges, [(45, Up), (56, Up)]);
                assert!(keys(&a, &ka).target.is_none());
                assert_eq!(a.events.key_edges, [(45, Down)]);
            }

            #[test]
            fn unmap_clears_data_device_focus_until_reentry() {
                use smithay::wayland::selection::data_device::set_data_device_selection;
                let (mut d, mut s) = server();
                alt(&mut s, XKB_KEY_S);
                let mut b = TestClient::connect(&mut d, &mut s);
                let _other_device = b.bind_data_device();
                let other = b.frame_window(&mut d, &mut s);
                attach_configured(&b, &other.0);
                b.sync_frames(&mut d, &mut s);
                let mut a = TestClient::connect(&mut d, &mut s);
                let _device = a.bind_data_device();
                let root = a.frame_window(&mut d, &mut s);
                attach_configured(&a, &root.0);
                a.sync_frames(&mut d, &mut s);
                set_data_device_selection(&s.display_handle, &s.seat, vec![MIME.into()], ());
                a.sync_frames(&mut d, &mut s);
                b.sync_frames(&mut d, &mut s);
                assert!(b.events.selection.is_none());
                a.events.selection.take().unwrap().destroy();
                root.0.attach(None, 0, 0);
                root.0.commit();
                a.sync_frames(&mut d, &mut s);
                // leave 不保证发 selection(nil)，用新 offer 检查旧目标是否仍在收件。
                set_data_device_selection(
                    &s.display_handle,
                    &s.seat,
                    vec!["text/plain".into()],
                    (),
                );
                root.0.commit();
                a.sync_frames(&mut d, &mut s);
                a.sync_frames(&mut d, &mut s);
                b.sync_frames(&mut d, &mut s);
                assert!(a.events.selection.is_none() && b.events.selection.is_none());
                attach_configured(&a, &root.0);
                a.sync_frames(&mut d, &mut s);
                b.sync_frames(&mut d, &mut s);
                assert!(a.events.selection.is_some() && b.events.selection.is_none());
            }

            #[test]
            fn unmap_with_popup_withdraws_both_grabs_before_host_blur() {
                for grab in [true, false] {
                    let (mut d, mut s) = server();
                    let mut a = TestClient::connect(&mut d, &mut s);
                    let k = bind(&mut a);
                    let root = a.frame_window(&mut d, &mut s);
                    attach_configured(&a, &root.0);
                    a.sync_frames(&mut d, &mut s);
                    input(&mut s, &[(X, D)]);
                    a.sync_frames(&mut d, &mut s);
                    let q = a.queue.handle();
                    let pos = a.events.shell.as_ref().unwrap().create_positioner(&q, ());
                    pos.set_size(1, 1);
                    pos.set_anchor_rect(0, 0, 1, 1);
                    let (w, shell) = a.xdg_surface();
                    let popup = shell.get_popup(Some(&root.1), &pos, &q, ());
                    if grab {
                        popup.grab(a.events.seat.as_ref().unwrap(), keys(&a, &k).serial);
                    }
                    w.commit();
                    a.sync_frames(&mut d, &mut s);
                    w.attach(Some(&a.test_pixel()), 0, 0);
                    w.commit();
                    a.sync_frames(&mut d, &mut s);
                    let kb = s.seat.get_keyboard().unwrap();
                    let ptr = s.seat.get_pointer().unwrap();
                    assert_eq!(kb.is_grabbed(), grab);
                    assert_eq!(ptr.is_grabbed(), grab);
                    assert_eq!(
                        keys(&a, &k).target.as_ref(),
                        Some(if grab { &w } else { &root.0 })
                    );
                    root.0.attach(None, 0, 0);
                    root.0.commit();
                    a.sync_frames(&mut d, &mut s);
                    assert!(s.popup_owner().is_none() && !kb.is_grabbed() && !ptr.is_grabbed());
                    assert!(kb.current_focus().is_none() && keys(&a, &k).target.is_none());
                    assert!(kb.pressed_keys().contains(&X.into()));
                    s.clear_host_focus();
                    s.restore_host_focus();
                    input(&mut s, &[(X, U), (X, D), (X, U)]);
                    a.sync_frames(&mut d, &mut s);
                    assert!(keys(&a, &k).target.is_none() && kb.pressed_keys().is_empty());
                    assert_eq!(a.events.key_edges, [(45, Down)]);
                    popup.destroy();
                }
            }

            #[test]
            fn consumed_or_external_press_cannot_release_after_blur() {
                for alt in [XKB_KEY_ALT_L, XKB_KEY_ALT_R] {
                    let (mut d, mut s) = server();
                    let mut c = TestClient::connect(&mut d, &mut s);
                    let k = bind(&mut c);
                    let root = c.frame_window(&mut d, &mut s);
                    input(&mut s, &[(alt, D), (XKB_KEY_SLASH, D), (alt, U)]);
                    c.sync_frames(&mut d, &mut s);
                    assert!(s.help_visible && s.consumed_shortcuts.contains(&XKB_KEY_SLASH));
                    s.clear_host_focus();
                    c.sync_frames(&mut d, &mut s);
                    assert!(keys(&c, &k).target.is_none());
                    s.restore_host_focus();
                    c.sync_frames(&mut d, &mut s);
                    assert_eq!(keys(&c, &k).target.as_ref(), Some(&root.0));
                    assert!(keys(&c, &k).held.is_empty());
                    input(
                        &mut s,
                        &[
                            (XKB_KEY_SLASH, U),
                            (X, U),
                            (XKB_KEY_SLASH, D),
                            (XKB_KEY_SLASH, U),
                        ],
                    );
                    c.sync_frames(&mut d, &mut s);
                    assert_eq!(
                        c.events.key_edges,
                        [(alt - 8, Down), (alt - 8, Up), (53, Down), (53, Up)]
                    );
                }
            }

            #[test]
            fn missing_release_clears_seat_without_replaying_keys_or_resetting_locks() {
                let (mut d, mut s) = server();
                let mut c = TestClient::connect(&mut d, &mut s);
                let k = bind(&mut c);
                let root = c.frame_window(&mut d, &mut s);
                let kb = s.seat.get_keyboard().unwrap();
                // CapsLock 完成一次切换，后续失焦仅配平仍按住的普通键与修饰键。
                input(&mut s, &[(66, D), (66, U)]);
                c.sync_frames(&mut d, &mut s);
                let locked = keys(&c, &k).mods;
                assert_ne!(locked[2], 0);
                for modifier in [
                    XKB_KEY_ALT_L,
                    XKB_KEY_ALT_R,
                    XKB_KEY_CTRL_L,
                    XKB_KEY_CTRL_R,
                    XKB_KEY_SHIFT_L,
                    XKB_KEY_SHIFT_R,
                    XKB_KEY_SUPER_L,
                    XKB_KEY_SUPER_R,
                ] {
                    input(&mut s, &[(modifier, D), (X, D)]);
                    c.sync_frames(&mut d, &mut s);
                    assert_eq!(keys(&c, &k).held, HashSet::from([modifier - 8, 45]));
                    let count = c.events.key_edges.len();
                    s.clear_host_focus();
                    assert!(kb.current_focus().is_none() && !kb.is_grabbed());
                    assert!(kb.pressed_keys().is_empty());
                    s.clear_host_focus();
                    s.restore_host_focus();
                    c.sync_frames(&mut d, &mut s);
                    let log = keys(&c, &k);
                    assert_eq!(log.target.as_ref(), Some(&root.0));
                    assert!(log.held.is_empty());
                    assert_eq!(log.mods, locked);
                    assert_eq!(c.events.key_edges.len(), count);
                    input(&mut s, &[(modifier, U), (X, D)]);
                    s.restore_host_focus();
                    input(&mut s, &[(X, U), (X, U)]);
                    c.sync_frames(&mut d, &mut s);
                    assert_eq!(&c.events.key_edges[count..], &[(45, Down), (45, Up)]);
                }
            }

            #[test]
            fn unfocused_edges_do_not_rearm_shortcuts_or_seat() {
                let (_d, mut s) = server();
                s.clear_host_focus();
                input(&mut s, &[(XKB_KEY_ALT_L, D), (XKB_KEY_SLASH, D), (X, D)]);
                assert!(!s.help_visible && !s.modifiers.alt() && s.consumed_shortcuts.is_empty());
                let kb = s.seat.get_keyboard().unwrap();
                assert!(kb.pressed_keys().is_empty());
                s.restore_host_focus();
                // 宿主已聚焦但无客户时，仍须接纳并配平按键。
                input(&mut s, &[(X, D)]);
                assert!(kb.pressed_keys().contains(&X.into()));
                input(&mut s, &[(X, U)]);
                assert!(kb.pressed_keys().is_empty());
            }

            #[test]
            fn repeat_cannot_turn_a_forwarded_key_into_a_shortcut() {
                let (mut d, mut s) = server();
                let mut c = TestClient::connect(&mut d, &mut s);
                let k = bind(&mut c);
                let _root = c.frame_window(&mut d, &mut s);
                let slash = XKB_KEY_SLASH;
                input(
                    &mut s,
                    &[(slash, D), (XKB_KEY_ALT_L, D), (slash, D), (slash, U)],
                );
                assert!(!s.help_visible);
                input(
                    &mut s,
                    &[(slash, D), (slash, D), (slash, U), (XKB_KEY_ALT_L, U)],
                );
                c.sync_frames(&mut d, &mut s);
                assert!(s.help_visible && keys(&c, &k).held.is_empty());
                assert_eq!(
                    c.events.key_edges,
                    [(53, Down), (56, Down), (53, Up), (56, Up)]
                );
            }

            #[test]
            fn shortcut_switch_and_late_bind_inherit_only_forwarded_keys() {
                let (mut d, mut s) = server();
                alt(&mut s, XKB_KEY_G);
                let mut a = TestClient::connect(&mut d, &mut s);
                let mut b = TestClient::connect(&mut d, &mut s);
                let ka = bind(&mut a);
                let kb = bind(&mut b);
                let wa = a.frame_window(&mut d, &mut s);
                let wb = b.frame_window(&mut d, &mut s);
                // B 按住 X 和 Alt，Alt+1 改焦。A 未收到按下，但应接收两次释放。
                input(&mut s, &[(X, D), (XKB_KEY_ALT_L, D), (XKB_KEY_1, D)]);
                a.sync_frames(&mut d, &mut s);
                b.sync_frames(&mut d, &mut s);
                assert!(keys(&b, &kb).target.is_none());
                assert_eq!(b.events.key_edges, [(45, Down), (56, Down)]);
                let late = bind(&mut a);
                a.sync_frames(&mut d, &mut s);
                for k in [&ka, &late] {
                    assert_eq!(keys(&a, k).target.as_ref(), Some(&wa.0));
                    assert_eq!(keys(&a, k).held, HashSet::from([45, 56]));
                }
                input(&mut s, &[(XKB_KEY_1, U), (X, U), (XKB_KEY_ALT_L, U)]);
                a.sync_frames(&mut d, &mut s);
                assert_eq!(a.events.key_edges, [(45, Up), (45, Up), (56, Up), (56, Up)]);
                input(&mut s, &[(XKB_KEY_ALT_L, D), (XKB_KEY_2, D)]);
                b.sync_frames(&mut d, &mut s);
                assert_eq!(keys(&b, &kb).target.as_ref(), Some(&wb.0));
                assert_eq!(keys(&b, &kb).held, HashSet::from([56]));
                s.clear_host_focus();
                s.restore_host_focus();
                input(&mut s, &[(XKB_KEY_2, U), (XKB_KEY_ALT_L, U)]);
                b.sync_frames(&mut d, &mut s);
                assert!(keys(&b, &kb).held.is_empty());
                assert_eq!(b.events.key_edges, [(45, Down), (56, Down)]);
            }

            #[test]
            fn popup_releases_grabs_before_seat_cleanup() {
                let (mut d, mut s) = server();
                let mut c = TestClient::connect(&mut d, &mut s);
                let k = bind(&mut c);
                let root = c.frame_window(&mut d, &mut s);
                input(&mut s, &[(X, D)]);
                c.sync_frames(&mut d, &mut s);
                let q = c.queue.handle();
                let pos = c.events.shell.as_ref().unwrap().create_positioner(&q, ());
                pos.set_size(64, 24);
                pos.set_anchor_rect(4, 4, 20, 12);
                let (surface, shell) = c.xdg_surface();
                let popup = shell.get_popup(Some(&root.1), &pos, &q, ());
                popup.grab(c.events.seat.as_ref().unwrap(), keys(&c, &k).serial);
                surface.commit();
                c.sync_frames(&mut d, &mut s);
                let kb = s.seat.get_keyboard().unwrap();
                let pointer = s.seat.get_pointer().unwrap();
                assert!(kb.is_grabbed() && pointer.is_grabbed());
                assert_eq!(keys(&c, &k).target.as_ref(), Some(&surface));
                assert_eq!(keys(&c, &k).held, HashSet::from([45]));
                s.clear_host_focus();
                assert!(!kb.is_grabbed() && kb.current_focus().is_none());
                assert!(!pointer.is_grabbed() && pointer.current_focus().is_none());
                s.restore_host_focus();
                c.sync_frames(&mut d, &mut s);
                assert_eq!(keys(&c, &k).target.as_ref(), Some(&root.0));
                assert!(keys(&c, &k).held.is_empty());
                assert_eq!(c.events.key_edges, [(45, Down)]);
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

        // 两条独立连接。只给这组测试绑定 v5，逐连接检查真实的 wl_pointer.frame。
        type PointerWindow = (
            wl_surface::WlSurface,
            xdg_surface::XdgSurface,
            xdg_toplevel::XdgToplevel,
        );
        fn split_pointer_pair() -> (
            Display<NestedCompositor>,
            NestedCompositor,
            [TestClient; 2],
            PointerWindow,
        ) {
            let (d, s, clients, [first, _]) = split_pointer_windows();
            (d, s, clients, first)
        }
        fn split_pointer_windows() -> (
            Display<NestedCompositor>,
            NestedCompositor,
            [TestClient; 2],
            [PointerWindow; 2],
        ) {
            let (mut d, mut s) = server();
            s.config.animation.enabled = false;
            alt(&mut s, XKB_KEY_G);
            let [(a, first), (b, second)] = std::array::from_fn(|_| {
                let mut c = TestClient::connect_with_frames(&mut d, &mut s, true);
                let seat = c.events.seat.as_ref().unwrap();
                seat.get_pointer(&c.queue.handle(), ());
                seat.get_keyboard(&c.queue.handle(), ());
                let (surface, shell, top) = c.frame_window(&mut d, &mut s);
                surface.attach(Some(&c.test_pixel()), 0, 0);
                surface.commit();
                c.sync_frames(&mut d, &mut s);
                (c, (surface, shell, top))
            });
            let mut clients = [a, b];
            alt(&mut s, XKB_KEY_S);
            alt(&mut s, XKB_KEY_1);
            s.handle_pointer_motion((100., 120.).into(), 1);
            for c in &mut clients {
                c.sync_frames(&mut d, &mut s);
                c.events.pointer_events.clear();
            }
            (d, s, clients, [first, second])
        }
        // 受控协议回归。用独立 socketpair 真实投递请求，宿主只合成输入。
        // B 的 Copy 已经被接受后，任何中断都不得因 unset 把它当作用户末放。
        mod pointer_drag {
            use super::*;
            use wl_data_device_manager::DndAction;

            struct Trial {
                d: Display<NestedCompositor>,
                s: NestedCompositor,
                a: TestClient,
                b: TestClient,
                origin: PointerWindow,
                dest: PointerWindow,
                device: wl_data_device::WlDataDevice,
                source: wl_data_source::WlDataSource,
                serial: u32,
            }

            fn copy_source(c: &TestClient) -> wl_data_source::WlDataSource {
                let source = c
                    .events
                    .manager
                    .as_ref()
                    .unwrap()
                    .create_data_source(&c.queue.handle(), ());
                source.offer(MIME.into());
                source.set_actions(DndAction::Copy);
                source
            }

            fn menu(
                a: &mut TestClient,
                parent: &xdg_surface::XdgSurface,
                d: &mut Display<NestedCompositor>,
                s: &mut NestedCompositor,
            ) -> (wl_surface::WlSurface, Point<f64, Logical>) {
                let qh = a.queue.handle();
                let pos = a.events.shell.as_ref().unwrap().create_positioner(&qh, ());
                pos.set_size(1, 1);
                pos.set_anchor_rect(12, 13, 1, 1);
                pos.set_anchor(xdg_positioner::Anchor::TopLeft);
                pos.set_gravity(xdg_positioner::Gravity::BottomRight);
                let (popup, shell) = a.xdg_surface();
                let _role = shell.get_popup(Some(parent), &pos, &qh, ());
                popup.commit();
                a.sync_frames(d, s);
                popup.attach(Some(&a.test_pixel()), 0, 0);
                popup.commit();
                a.sync_frames(d, s);
                let at = (20.5, 21.5).into();
                assert!(s.popup_under(at).is_some());
                (popup, at)
            }
            impl Trial {
                fn start() -> Self {
                    Self::from_press(false)
                }
                fn from_press(on_popup: bool) -> Self {
                    let (mut d, mut s, [mut a, mut b], [origin, dest]) = split_pointer_windows();
                    b.events.accept_copy = true;
                    b.bind_data_device();
                    b.sync_frames(&mut d, &mut s);
                    let device = a.bind_data_device();
                    let source = copy_source(&a);
                    let from = if on_popup {
                        let (popup, at) = menu(&mut a, &origin.1, &mut d, &mut s);
                        s.handle_pointer_motion(at, 1);
                        a.sync_frames(&mut d, &mut s);
                        a.events.pointer_events.clear();
                        popup
                    } else {
                        origin.0.clone()
                    };
                    s.handle_pointer_button(BTN_LEFT, ButtonState::Pressed, 2);
                    a.sync_frames(&mut d, &mut s);
                    let [
                        wl_pointer::Event::Button { serial, .. },
                        wl_pointer::Event::Frame,
                    ] = a.events.pointer_events[..]
                    else {
                        panic!("missing drag press")
                    };
                    device.start_drag(Some(&source), &from, None, serial);
                    a.sync_frames(&mut d, &mut s);
                    assert!(s.pointer_drag.is_some());
                    Self {
                        d,
                        s,
                        a,
                        b,
                        origin,
                        dest,
                        device,
                        source,
                        serial,
                    }
                }

                fn sync(&mut self) {
                    // 先处理 A 的请求，再让 B 收 Enter 并发回接受动作，最后读 A 的协商结果。
                    for client in [&mut self.a, &mut self.b] {
                        client.sync_frames(&mut self.d, &mut self.s);
                    }
                    self.b.sync_frames(&mut self.d, &mut self.s);
                    self.a.sync_frames(&mut self.d, &mut self.s);
                }

                fn accepted() -> Self {
                    let mut t = Self::start();
                    t.s.handle_pointer_motion((600., 120.).into(), 3);
                    t.sync();
                    assert_eq!(t.b.events.drag_events, ["enter"]);
                    assert_eq!(t.a.events.drag_events, ["copy"]);
                    t
                }

                fn release(&mut self) {
                    self.s
                        .handle_pointer_button(BTN_LEFT, ButtonState::Released, 5);
                    self.sync();
                    assert!(self.s.pointer_drag.is_none() && self.s.seat_buttons.is_empty());
                    assert!(!self.s.seat.get_pointer().unwrap().is_grabbed());
                }
            }

            #[test]
            fn rejected_same_serial_keeps_original_offer_and_source() {
                let mut t = Trial::accepted();
                // 独立连接持有已有顶层角色的 icon。协议错误仅应断开该连接。
                let mut other = TestClient::connect_with_frames(&mut t.d, &mut t.s, true);
                let device = other.bind_data_device();
                let (icon, xdg) = other.xdg_surface();
                let _role = xdg.get_toplevel(&other.queue.handle(), ());
                let source = copy_source(&other);
                other.sync_frames(&mut t.d, &mut t.s);
                let target = t.s.pointer_drag.as_ref().unwrap().target.clone();
                assert!(target.is_some());
                device.start_drag(Some(&source), &icon, Some(&icon), t.serial);
                other.conn.flush().unwrap();
                t.d.dispatch_clients(&mut t.s).unwrap();
                t.s.flush_content_pointer();
                let _ = other.conn.prepare_read().unwrap().read();
                let err = other.conn.protocol_error().expect("role error");
                assert_eq!(err.code, wl_data_device::Error::Role as u32);
                assert_eq!(err.object_interface, "wl_data_device");
                t.sync();
                assert_eq!(
                    t.s.pointer_drag.as_ref().expect("original drag").target,
                    target
                );
                assert_eq!(t.a.events.drag_events, ["copy"]);
                t.dest.0.attach(None, 0, 0);
                t.dest.0.commit();
                t.sync();
                assert!(t.s.pointer_drag.as_ref().unwrap().target.is_none());
                t.source.destroy();
                t.sync();
                assert!(t.s.pointer_drag.is_none());
                t.release();
                assert!(!t.b.events.drag_events.contains(&"drop"));
            }

            #[test]
            fn accepted_replacement_does_not_complete_the_old_copy() {
                let mut t = Trial::accepted();
                let new = copy_source(&t.a);
                let origin =
                    t.a.events
                        .compositor
                        .as_ref()
                        .unwrap()
                        .create_surface(&t.a.queue.handle(), ());
                t.device.start_drag(Some(&new), &origin, None, t.serial);
                t.sync();
                assert_eq!(t.a.events.drag_events, ["copy", "cancelled"]);
                assert_eq!(t.b.events.drag_events, ["enter", "leave"]);
                t.source.destroy();
                t.sync();
                assert!(t.s.pointer_drag.is_some());
                t.s.handle_pointer_motion((600., 120.).into(), 4);
                t.sync();
                origin.destroy();
                t.sync();
                assert!(t.s.pointer_drag.is_none());
                t.release();
                assert_eq!(
                    t.a.events.drag_events,
                    ["copy", "cancelled", "copy", "cancelled"]
                );
                assert_eq!(t.b.events.drag_events, ["enter", "leave", "enter", "leave"]);
            }

            #[test]
            fn destroying_target_with_a_live_role_revokes_only_the_offer() {
                let mut t = Trial::accepted();
                t.dest.0.destroy();
                t.sync();
                assert!(t.s.pointer_drag.as_ref().unwrap().target.is_none());
                t.release();
                assert_eq!(t.a.events.drag_events, ["copy", "cancelled"]);
                assert_eq!(t.b.events.drag_events, ["enter", "leave"]);
            }

            // 模拟本帧导入失效和 submit 同时失败。输入撤权不能等下一次边沿。
            #[test]
            fn failed_submission_still_withdraws_invalid_offer() {
                let mut t = Trial::accepted();
                let target =
                    t.s.pointer_drag
                        .as_ref()
                        .unwrap()
                        .target
                        .as_ref()
                        .unwrap()
                        .0
                        .clone();
                let mut batch = FrameBatch::from(FrameRecipients::new());
                batch.changes.refresh = true;
                batch.changes.invalid.push(target);
                assert!(
                    t.s.complete_frame(
                        batch,
                        Err(smithay::backend::SwapBuffersError::AlreadySwapped)
                    )
                    .is_err()
                );
                t.sync();
                assert!(t.s.pointer_drag.as_ref().unwrap().target.is_none());
                assert_eq!(t.b.events.drag_events, ["enter", "leave"]);
                t.release();
                assert_eq!(t.a.events.drag_events, ["copy", "cancelled"]);
                assert_eq!(t.b.events.drag_events, ["enter", "leave"]);
            }

            #[test]
            fn unmapping_root_cancels_drag_from_popup_before_release() {
                let mut t = Trial::from_press(true);
                t.s.handle_pointer_motion((600., 120.).into(), 3);
                t.sync();
                assert_eq!(t.a.events.drag_events, ["copy"]);
                assert_eq!(t.b.events.drag_events, ["enter"]);
                t.origin.0.attach(None, 0, 0);
                t.origin.0.commit();
                t.sync();
                assert!(t.s.pointer_drag.is_none() && t.s.seat_buttons.is_empty());
                assert!(!t.s.seat.get_pointer().unwrap().is_grabbed());
                t.release();
                assert_eq!(t.a.events.drag_events, ["copy", "cancelled"]);
                assert_eq!(t.b.events.drag_events, ["enter", "leave"]);
            }
            #[test]
            fn destroyed_origin_never_refocuses_its_popup() {
                let mut t = Trial::start();
                let (_menu, at) = menu(&mut t.a, &t.origin.1, &mut t.d, &mut t.s);
                t.s.handle_pointer_motion(at, 3);
                t.origin.0.destroy();
                t.sync();
                assert!(t.s.seat.get_pointer().unwrap().current_focus().is_none());
                t.release();
                assert_eq!(t.a.events.drag_events, ["cancelled"]);
            }

            #[test]
            fn unmap_before_first_motion_has_no_offer() {
                let mut t = Trial::start();
                t.dest.0.attach(None, 0, 0);
                t.dest.0.commit();
                t.sync();
                assert!(t.s.pointer_drag.as_ref().unwrap().target.is_none());
                t.release();
                assert!(t.b.events.drag_events.is_empty());
                assert_eq!(t.a.events.drag_events, ["cancelled"]);
            }

            #[test]
            fn cancelled_before_frame_when_origin_or_data_source_dies() {
                for source_first in [false, true] {
                    let mut t = Trial::accepted();
                    if source_first {
                        t.source.destroy();
                    } else {
                        t.origin.0.destroy();
                    }
                    t.sync();
                    assert!(t.s.pointer_drag.is_none() && t.s.seat_buttons.is_empty());
                    t.s.seat.get_pointer().unwrap().frame(&mut t.s);
                    t.release();
                    assert_eq!(t.b.events.drag_events, ["enter", "leave"]);
                    if !source_first {
                        assert_eq!(t.a.events.drag_events, ["copy", "cancelled"]);
                    }
                }
            }

            #[test]
            fn disconnect_cancels_before_physical_release() {
                let Trial {
                    mut s,
                    mut d,
                    mut b,
                    ..
                } = Trial::accepted();
                b.sync_frames(&mut d, &mut s);
                assert!(s.pointer_drag.is_none() && s.seat_buttons.is_empty());
                s.handle_pointer_button(BTN_LEFT, ButtonState::Released, 5);
                b.sync_frames(&mut d, &mut s);
                assert_eq!(b.events.drag_events, ["enter", "leave"]);
            }

            #[test]
            fn keyboard_balance_blur_revokes_copy_before_resetting_keys() {
                let mut t = Trial::accepted();
                let kb = t.s.seat.get_keyboard().unwrap();
                t.s.handle_keyboard_edge(53u32.into(), KeyState::Pressed, || 4);
                t.sync();
                let before = t.a.events.key_edges.clone();
                assert!(
                    !before.is_empty()
                        && before
                            .iter()
                            .all(|e| *e == (45, wl_keyboard::KeyState::Pressed))
                );
                t.s.clear_host_focus();
                t.sync();
                assert_eq!(t.a.events.drag_events, ["copy", "cancelled"]);
                assert_eq!(t.b.events.drag_events, ["enter", "leave"]);
                let p = t.s.seat.get_pointer().unwrap();
                assert!(!p.is_grabbed() && p.current_focus().is_none());
                assert!(!kb.is_grabbed() && kb.current_focus().is_none());
                assert!(kb.pressed_keys().is_empty());
                t.s.restore_host_focus();
                t.s.handle_keyboard_edge(53u32.into(), KeyState::Released, || 5);
                t.release();
                assert_eq!(t.a.events.key_edges, before);
                assert!(t.b.events.key_edges.is_empty());
                assert_eq!(t.b.events.drag_events, ["enter", "leave"]);
            }

            #[test]
            fn valid_copy_waits_for_last_release() {
                let mut t = Trial::accepted();
                t.s.handle_pointer_button(273, ButtonState::Pressed, 3);
                t.s.handle_pointer_button(273, ButtonState::Released, 4);
                t.sync();
                assert_eq!(t.b.events.drag_events, ["enter"]);
                t.release();
                assert_eq!(t.a.events.drag_events, ["copy", "performed"]);
                assert_eq!(t.b.events.drag_events, ["enter", "drop", "leave"]);
            }
        }

        #[test]
        fn pointer_cancel_loss_drains_all_buttons_before_refocus() {
            use ButtonState::{Pressed, Released};
            use wl_pointer::Event::{Button, Enter, Frame, Leave};
            let (mut d, mut s, [mut a, mut b], _) = split_pointer_pair();
            let p = s.seat.get_pointer().unwrap();
            s.handle_pointer_button(BTN_LEFT, Pressed, 2);
            s.handle_pointer_button(273, Pressed, 3);
            s.handle_pointer_motion((600., 120.).into(), 4);
            a.sync_frames(&mut d, &mut s);
            a.events.pointer_events.clear();
            s.clear_host_focus();
            assert!(!p.is_grabbed() && p.current_focus().is_none());
            s.handle_pointer_motion((600., 120.).into(), 5);
            s.handle_pointer_button(274, Pressed, 6);
            assert!(!p.is_grabbed() && s.core.compositor.focus.slot == 0);
            a.sync_frames(&mut d, &mut s);
            b.sync_frames(&mut d, &mut s);
            assert!(matches!(
                a.events.pointer_events.as_slice(),
                [Leave { .. }, Frame]
            ));
            assert!(b.events.pointer_events.is_empty());
            s.restore_host_focus();
            b.sync_frames(&mut d, &mut s);
            assert!(matches!(
                b.events.pointer_events.as_slice(),
                [Enter { .. }, Frame]
            ));
            s.handle_pointer_button(274, Pressed, 7);
            b.sync_frames(&mut d, &mut s);
            assert!(matches!(
                b.events.pointer_events.as_slice(),
                [
                    Enter { .. },
                    Frame,
                    Button {
                        button: 274,
                        time: 7,
                        ..
                    },
                    Frame
                ]
            ));
            b.events.pointer_events.clear();
            s.handle_pointer_button(274, Pressed, 8);
            s.handle_pointer_button(BTN_LEFT, Released, 9);
            assert!(p.is_grabbed());
            // 旧右键永不回来，中键依然必须独立结束抓取。
            s.handle_pointer_button(274, Released, 10);
            assert!(!p.is_grabbed());
            b.sync_frames(&mut d, &mut s);
            assert!(matches!(
                b.events.pointer_events.as_slice(),
                [
                    Button {
                        button: 274,
                        time: 10,
                        ..
                    },
                    Frame
                ]
            ));
        }

        #[test]
        fn pointer_cancel_unmap_or_role_loss_precedes_the_next_input() {
            use ButtonState::{Pressed, Released};
            use wl_pointer::Event::{Enter, Frame, Leave};
            for unmap in [true, false] {
                let (mut d, mut s, [mut a, mut b], (root, _, top)) = split_pointer_pair();
                let p = s.seat.get_pointer().unwrap();
                let id = s.core.compositor.focus.window.unwrap();
                s.handle_pointer_button(BTN_LEFT, Pressed, 2);
                if !unmap {
                    s.handle_pointer_motion((600., 120.).into(), 3);
                }
                a.sync_frames(&mut d, &mut s);
                a.events.pointer_events.clear();
                if unmap {
                    root.attach(None, 0, 0);
                    root.commit();
                } else {
                    top.destroy();
                }
                a.sync_frames(&mut d, &mut s);
                b.sync_frames(&mut d, &mut s);
                assert!(!p.is_grabbed());
                assert!(matches!(
                    a.events.pointer_events.as_slice(),
                    [Leave { .. }, Frame]
                ));
                if unmap {
                    assert!(s.windows[&id].explicitly_unmapped);
                    assert!(
                        p.current_focus().is_none()
                            && s.surface_under(s.pointer_location).is_none()
                    );
                    root.commit();
                    a.sync_frames(&mut d, &mut s);
                    root.attach(Some(&a.test_pixel()), 0, 0);
                    root.commit();
                    a.sync_frames(&mut d, &mut s);
                    assert_eq!(
                        p.current_focus().as_ref(),
                        Some(s.windows[&id].toplevel.wl_surface())
                    );
                    a.events.pointer_events.clear();
                } else {
                    assert!(!s.windows.contains_key(&id));
                    assert!(matches!(
                        b.events.pointer_events.as_slice(),
                        [Enter { .. }, Frame]
                    ));
                    b.events.pointer_events.clear();
                }
                s.handle_pointer_button(BTN_LEFT, Released, 4);
                a.sync_frames(&mut d, &mut s);
                b.sync_frames(&mut d, &mut s);
                assert!(b.events.pointer_events.is_empty());
                assert!(
                    !a.events
                        .pointer_events
                        .iter()
                        .any(|e| matches!(e, wl_pointer::Event::Button { .. }))
                );
            }
        }

        #[test]
        fn pointer_cancel_hidden_or_disconnected_owner_needs_no_late_release() {
            use ButtonState::{Pressed, Released};
            use wl_pointer::Event::{Button, Frame};
            for disconnect in [true, false] {
                let (mut d, mut s, [a, mut b], window) = split_pointer_pair();
                let p = s.seat.get_pointer().unwrap();
                s.handle_pointer_button(BTN_LEFT, Pressed, 2);
                s.handle_pointer_motion((600., 120.).into(), 3);
                if disconnect {
                    drop((window, a));
                    b.sync_frames(&mut d, &mut s);
                    s.prune_disconnected_windows();
                    assert_eq!(s.windows.len(), 1);
                } else {
                    alt(&mut s, XKB_KEY_2);
                    assert!(p.is_grabbed());
                    alt(&mut s, XKB_KEY_F);
                    assert_eq!(s.windows.len(), 2);
                }
                assert!(!p.is_grabbed());
                assert_eq!(
                    p.current_focus().unwrap().client().unwrap().id(),
                    b.server_id
                );
                b.sync_frames(&mut d, &mut s);
                b.events.pointer_events.clear();
                s.handle_pointer_button(273, Pressed, 4);
                s.handle_pointer_button(273, Released, 5);
                assert!(!p.is_grabbed());
                s.handle_pointer_button(BTN_LEFT, Released, 6);
                b.sync_frames(&mut d, &mut s);
                assert!(matches!(
                    b.events.pointer_events.as_slice(),
                    [
                        Button {
                            button: 273,
                            time: 4,
                            ..
                        },
                        Frame,
                        Button {
                            button: 273,
                            time: 5,
                            ..
                        },
                        Frame
                    ]
                ));
            }
        }

        #[test]
        fn pointer_cancel_empty_start_and_divider_never_lend_releases() {
            use ButtonState::{Pressed, Released};
            use wl_pointer::Event::{Enter, Frame};
            let (mut d, mut s, [_a, mut b], _) = split_pointer_pair();
            s.handle_pointer_motion((1., 120.).into(), 2);
            s.handle_pointer_button(273, Pressed, 3);
            s.handle_pointer_motion((600., 120.).into(), 4);
            s.handle_pointer_button(BTN_LEFT, Pressed, 5);
            s.handle_pointer_button(273, Released, 6);
            s.handle_pointer_button(BTN_LEFT, Released, 7);
            assert_eq!(s.core.compositor.focus.slot, 0);
            b.sync_frames(&mut d, &mut s);
            assert!(matches!(
                b.events.pointer_events.as_slice(),
                [Enter { .. }, Frame]
            ));
            s.handle_pointer_motion((400., 120.).into(), 8);
            s.handle_pointer_button(BTN_LEFT, Pressed, 9);
            assert!(s.dragging_divider);
            s.clear_host_focus();
            s.restore_host_focus();
            s.handle_pointer_motion((600., 120.).into(), 10);
            b.sync_frames(&mut d, &mut s);
            b.events.pointer_events.clear();
            s.handle_pointer_button(BTN_LEFT, Released, 11);
            b.sync_frames(&mut d, &mut s);
            assert!(b.events.pointer_events.is_empty());
        }

        #[test]
        fn pointer_cancel_menu_switch_balances_only_the_previous_owner() {
            use ButtonState::{Pressed, Released};
            use wl_pointer::Event::{Button, Enter, Frame};
            let (mut d, mut s, [mut a, mut b], (_, parent, _)) = split_pointer_pair();
            let p = s.seat.get_pointer().unwrap();
            s.handle_pointer_button(273, Pressed, 2);
            a.sync_frames(&mut d, &mut s);
            let [
                Button {
                    serial,
                    button: 273,
                    ..
                },
                Frame,
            ] = a.events.pointer_events[..]
            else {
                panic!("missing press")
            };
            let q = a.queue.handle();
            let pos = a.events.shell.as_ref().unwrap().create_positioner(&q, ());
            pos.set_size(64, 24);
            pos.set_anchor_rect(4, 4, 20, 12);
            let (surface, shell) = a.xdg_surface();
            let popup = shell.get_popup(Some(&parent), &pos, &q, ());
            popup.grab(a.events.seat.as_ref().unwrap(), serial);
            surface.commit();
            a.sync_frames(&mut d, &mut s);
            assert!(s.popup_owner().is_some() && p.has_grab(serial.into()));
            s.handle_pointer_motion((600., 120.).into(), 3);
            s.handle_pointer_button(BTN_LEFT, Pressed, 4);
            s.handle_pointer_button(BTN_LEFT, Released, 5);
            assert!(!p.is_grabbed() && s.popup_owner().is_none());
            s.handle_pointer_button(273, Released, 6);
            a.sync_frames(&mut d, &mut s);
            b.sync_frames(&mut d, &mut s);
            assert_eq!(a.events.popup_done, 1);
            assert_eq!(s.core.compositor.focus.slot, 1);
            let events = &b.events.pointer_events;
            assert!(
                matches!(
                    events.as_slice(),
                    [
                        Enter { .. },
                        Frame,
                        Button {
                            button: BTN_LEFT,
                            time: 4,
                            ..
                        },
                        Frame,
                        Button {
                            button: BTN_LEFT,
                            time: 5,
                            ..
                        },
                        Frame
                    ]
                ),
                "{events:?}"
            );
        }

        #[test]
        fn pointer_cancel_does_not_take_over_an_active_drag() {
            use wl_pointer::Event::{Button, Frame};
            let (mut d, mut s, [mut a, _b], (root, _, _)) = split_pointer_pair();
            let p = s.seat.get_pointer().unwrap();
            let device = a.bind_data_device();
            s.handle_pointer_button(BTN_LEFT, ButtonState::Pressed, 2);
            a.sync_frames(&mut d, &mut s);
            let [Button { serial, .. }, Frame] = a.events.pointer_events[..] else {
                panic!("missing press")
            };
            device.start_drag(None, &root, None, serial);
            a.sync_frames(&mut d, &mut s);
            s.handle_pointer_motion((600., 120.).into(), 3);
            s.handle_pointer_button(273, ButtonState::Released, 4);
            assert_eq!(
                p.with_grab(|id, g| id == serial.into() && g.is::<DnDGrab<NestedCompositor>>()),
                Some(true)
            );
            s.handle_pointer_button(BTN_LEFT, ButtonState::Released, 5);
            assert!(!p.is_grabbed());
            s.handle_pointer_motion((100., 120.).into(), 6);
            a.sync_frames(&mut d, &mut s);
            a.events.pointer_events.clear();
            s.handle_pointer_button(BTN_LEFT, ButtonState::Pressed, 7);
            a.sync_frames(&mut d, &mut s);
            let [Button { serial, .. }, Frame] = a.events.pointer_events[..] else {
                panic!("missing second press")
            };
            device.start_drag(None, &root, None, serial);
            a.sync_frames(&mut d, &mut s);
            assert_eq!(
                p.with_grab(|_, g| g.is::<DnDGrab<NestedCompositor>>()),
                Some(true)
            );
            s.clear_host_focus();
            assert!(!p.is_grabbed() && p.current_focus().is_none());
        }

        #[test]
        fn click_grab_keeps_chord_and_retargets_only_after_last_release() {
            use ButtonState::{Pressed, Released};
            use wl_pointer::Event::{Button, Enter, Frame, Leave};
            const RIGHT: u32 = 273;
            // 普通单键、跨分隔条追加左键、跨窗追加右键的两种释放顺序。
            for (first, extra, last) in [
                (BTN_LEFT, None, BTN_LEFT),
                (RIGHT, Some(BTN_LEFT), RIGHT),
                (BTN_LEFT, Some(RIGHT), BTN_LEFT),
                (BTN_LEFT, Some(RIGHT), RIGHT),
            ] {
                let (mut d, mut s, mut clients, _) = split_pointer_pair();
                let pointer = s.seat.get_pointer().unwrap();
                s.handle_pointer_button(first, Pressed, 2);
                assert!(s.click_start().is_some());
                let x = if first == RIGHT { 400. } else { 600. };
                s.handle_pointer_motion((x, 120.).into(), 3);
                let mut expected = vec![(first, true, 2)];
                if let Some(second) = extra {
                    s.handle_pointer_button(second, Pressed, 4);
                    assert!(!s.dragging_divider && s.divider_drag_button.is_none());
                    s.handle_pointer_motion((600., 120.).into(), 5);
                    assert_key_target(&mut d, &mut s, &mut clients, Some(0));
                    let up = if last == first { second } else { first };
                    s.handle_pointer_button(up, Released, 6);
                    expected.extend([(second, true, 4), (up, false, 6)]);
                }
                assert!(pointer.is_grabbed());
                assert_eq!(s.current_split_ratio(), 0.5);
                assert_key_target(&mut d, &mut s, &mut clients, Some(0));
                assert!(clients[1].events.pointer_events.is_empty());
                s.handle_pointer_button(last, Released, 7);
                expected.push((last, false, 7));
                for c in &mut clients {
                    c.sync_frames(&mut d, &mut s);
                }
                assert!(!pointer.is_grabbed());
                assert_eq!(s.core.compositor.focus.slot, 0);
                let a = &clients[0].events.pointer_events;
                let b = &clients[1].events.pointer_events;
                let edges: Vec<_> = a
                    .iter()
                    .filter_map(|e| match e {
                        Button {
                            button,
                            state: wayland_client::WEnum::Value(edge),
                            time,
                            ..
                        } => Some((*button, *edge == wl_pointer::ButtonState::Pressed, *time)),
                        _ => None,
                    })
                    .collect();
                assert_eq!(edges, expected);
                assert!(
                    matches!(
                        a.as_slice(),
                        [.., Button { time: 7, .. }, Frame, Leave { .. }, Frame]
                    ),
                    "{a:?}"
                );
                assert!(matches!(b.as_slice(), [Enter { .. }, Frame]), "{b:?}");
                assert_key_target(&mut d, &mut s, &mut clients, Some(0));

                // 末放后不再移动或同步布局，直接续击 B 才转移键盘焦点。
                s.handle_pointer_button(BTN_LEFT, Pressed, 8);
                s.handle_pointer_button(BTN_LEFT, Released, 9);
                assert_key_target(&mut d, &mut s, &mut clients, Some(1));
                let b = &clients[1].events.pointer_events;
                assert!(
                    matches!(
                        b.as_slice(),
                        [
                            ..,
                            Button { time: 8, .. },
                            Frame,
                            Button { time: 9, .. },
                            Frame
                        ]
                    ),
                    "{b:?}"
                );
            }
        }

        #[test]
        fn click_grab_refreshes_local_coordinates_only_when_origin_changes() {
            use wl_pointer::Event::{Button, Frame, Motion};
            let (mut d, mut s, [mut a, mut b], _) = split_pointer_pair();
            s.handle_pointer_button(BTN_LEFT, ButtonState::Pressed, 2);
            s.handle_pointer_button(BTN_LEFT, ButtonState::Released, 3);
            a.sync_frames(&mut d, &mut s);
            let events = &a.events.pointer_events;
            assert!(
                matches!(
                    events.as_slice(),
                    [Button { time: 2, .. }, Frame, Button { time: 3, .. }, Frame]
                ),
                "{events:?}"
            );
            // B 仍在指针下，右格原点从 x=408 移到 x=458。末放应刷新一次局部坐标。
            s.handle_pointer_motion((600., 120.).into(), 4);
            s.handle_pointer_button(BTN_LEFT, ButtonState::Pressed, 5);
            s.resize_host((900, 600).into());
            b.sync_frames(&mut d, &mut s);
            b.events.pointer_events.clear();
            s.handle_pointer_button(BTN_LEFT, ButtonState::Released, 6);
            b.sync_frames(&mut d, &mut s);
            let events = &b.events.pointer_events;
            assert!(
                matches!(
                    events.as_slice(),
                    [
                        Button { time: 6, .. },
                        Frame,
                        Motion {
                            time: 6,
                            surface_x: 142.,
                            ..
                        },
                        Frame
                    ]
                ),
                "{events:?}"
            );
        }

        #[test]
        fn popup_miss_keeps_slot_order_when_overlapping_menus_change_focus() {
            let (mut d, mut s, [mut a, mut b], [left, right]) = split_pointer_windows();
            // 两个根窗口的菜单覆盖右格同一像素。改变键盘焦点后，菜单顺序必须跟随。
            let mut menu = |c: &mut TestClient, parent: &xdg_surface::XdgSurface, x| {
                let q = c.queue.handle();
                let pos = c.events.shell.as_ref().unwrap().create_positioner(&q, ());
                pos.set_size(1, 1);
                pos.set_anchor_rect(x, 13, 1, 1);
                pos.set_anchor(xdg_positioner::Anchor::TopLeft);
                pos.set_gravity(xdg_positioner::Gravity::BottomRight);
                let (surface, shell) = c.xdg_surface();
                let role = shell.get_popup(Some(parent), &pos, &q, ());
                surface.commit();
                c.sync_frames(&mut d, &mut s);
                surface.attach(Some(&c.test_pixel()), 0, 0);
                surface.commit();
                c.sync_frames(&mut d, &mut s);
                (surface, shell, role)
            };
            let left_menu = menu(&mut a, &left.1, 412);
            let right_menu = menu(&mut b, &right.1, 12);
            let point = (420.5, 21.5).into();
            let pointer = s.seat.get_pointer().unwrap();
            s.handle_pointer_motion(point, 1);
            assert_eq!(
                pointer.current_focus().unwrap().client().unwrap().id(),
                a.server_id
            );
            alt(&mut s, XKB_KEY_2);
            let (front, origin) = s.surface_under(point).unwrap();
            assert_eq!(front.client().unwrap().id(), b.server_id);
            assert_eq!(origin, (420., 21.).into());
            assert_eq!(pointer.current_focus(), Some(front));

            // 菜单外是各自的逻辑槽位，间隙仍为空。静止销毁后按同一点重新命中。
            for (x, client, origin_x) in [(100., &a, 8.), (421., &b, 408.)] {
                let (hit, origin) = s.surface_under((x, 21.5).into()).unwrap();
                assert_eq!(hit.client().unwrap().id(), client.server_id);
                assert_eq!(origin, (origin_x, 8.).into());
            }
            assert!(s.surface_under((400., 21.5).into()).is_none());
            let (aid, bid) = (a.server_id.clone(), b.server_id.clone());
            for ((surface, shell, role), client, expected) in
                [(right_menu, &mut b, aid), (left_menu, &mut a, bid)]
            {
                role.destroy();
                shell.destroy();
                surface.destroy();
                client.sync_frames(&mut d, &mut s);
                assert_eq!(
                    pointer.current_focus().unwrap().client().unwrap().id(),
                    expected
                );
            }
        }

        #[test]
        fn click_grab_tracks_popup_identity_when_covered_and_moved() {
            use ButtonState::{Pressed, Released};
            let (mut d, mut s) = server();
            s.config.animation.enabled = false;
            alt(&mut s, XKB_KEY_S);
            let mut a = TestClient::connect(&mut d, &mut s);
            let _first = a.frame_window(&mut d, &mut s);
            let mut b = TestClient::connect_with_frames(&mut d, &mut s, true);
            let qh = b.queue.handle();
            b.events.seat.as_ref().unwrap().get_pointer(&qh, ());
            let (root, parent, _top) = b.frame_window(&mut d, &mut s);
            root.attach(Some(&b.test_pixel()), 0, 0);
            root.commit();
            b.sync_frames(&mut d, &mut s);
            let mut popup = |s: &mut NestedCompositor, parent: &xdg_surface::XdgSurface, x, y| {
                let pos = b.events.shell.as_ref().unwrap().create_positioner(&qh, ());
                pos.set_size(1, 1);
                pos.set_anchor_rect(x, y, 1, 1);
                pos.set_anchor(xdg_positioner::Anchor::TopLeft);
                pos.set_gravity(xdg_positioner::Gravity::BottomRight);
                let (surface, shell) = b.xdg_surface();
                let role = shell.get_popup(Some(parent), &pos, &qh, ());
                surface.commit();
                b.sync_frames(&mut d, s);
                surface.attach(Some(&b.test_pixel()), 0, 0);
                surface.commit();
                b.sync_frames(&mut d, s);
                (shell, surface, role)
            };
            // 未显式 grab 的弹窗。子菜单随后完全盖住按下点，两者还会一起随右格移位。
            let menu = popup(&mut s, &parent, 12, 13);
            let point = (420.5, 21.5).into();
            let original = s.popup_under(point).unwrap().0;
            s.handle_pointer_motion(point, 1);
            s.handle_pointer_button(273, Pressed, 2);
            let _child = popup(&mut s, &menu.0, 0, 0);
            let child = s.popup_under(point).unwrap().0;
            assert_ne!(original, child);
            for (x, time) in [(400., 3), (450., 6)] {
                if x == 450. {
                    s.resize_host((900, 600).into());
                    assert!(s.popup_under(point).is_none());
                }
                s.handle_pointer_motion((x, 120.).into(), time);
                s.handle_pointer_button(BTN_LEFT, Pressed, time + 1);
                assert!(!s.dragging_divider);
                assert_eq!(s.click_start().unwrap().focus.unwrap().0, original);
                s.handle_pointer_button(BTN_LEFT, Released, time + 2);
            }
            s.handle_pointer_motion((470.5, 21.5).into(), 9);
            s.handle_pointer_button(273, Released, 10);
            assert_eq!(s.seat.get_pointer().unwrap().current_focus(), Some(child));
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
fn main() {
    if let Err(err) = linux_nested::run() {
        eprintln!("[Sky Mirror] 运行失败: {err}");
        std::process::exit(1);
    }
}
