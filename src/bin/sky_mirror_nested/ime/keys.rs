//! 键盘路由不替换 Smithay 的菜单抓取。合成器快捷键先处理，再按当前编辑器
//! 决定是否拦截。按下归属一直保留到释放，已撤权的旧边沿不会落到新窗口。
use super::*;
use smithay::{
    input::keyboard::{Keycode, KeymapFile, ModifiersState, SerializedMods, xkb},
    reexports::{
        wayland_protocols_misc::{
            zwp_input_method_v2::server::zwp_input_method_keyboard_grab_v2 as grab,
            zwp_virtual_keyboard_v1::server::{
                zwp_virtual_keyboard_manager_v1::{
                    self as manager, ZwpVirtualKeyboardManagerV1 as KeyboardManager,
                },
                zwp_virtual_keyboard_v1::{self as vk, ZwpVirtualKeyboardV1 as VirtualKeyboard},
            },
        },
        wayland_server::protocol::wl_keyboard::KeymapFormat,
    },
};

/// 这条通路只接收当前代次由专线退回的物理按键。窗口切换时丢弃待退回的
/// 旧边沿。IME 已消费字符时也可能只退回释放，不能发给应用孤立的 key-up。
#[derive(Default)]
pub(super) struct Routing {
    grab: Option<Grab>,
    pressed: HashSet<u32>,
    revoked: HashSet<u32>,
    pending: VecDeque<(u32, u32, u32)>,
    delivered: HashSet<u32>,
    modifiers: Option<SerializedMods>,
    pending_modifiers: VecDeque<SerializedMods>,
}

impl Routing {
    pub(super) fn revoke(&mut self) {
        self.revoked.extend(self.pressed.drain());
        self.pending.clear();
        self.pending_modifiers.clear();
        self.modifiers = None;
    }

    /// 键盘目标已通过 leave 释放全部按键，不可再向旧目标补发 release。
    pub(super) fn leave(&mut self) {
        self.delivered.clear();
        self.pending_modifiers.clear();
    }

    /// 服务断连后也须记住尚未收到物理释放的键。新一代按下仍会清掉同键旧记录。
    pub(super) fn retain_releases(&mut self, other: &mut Self) {
        self.revoked = std::mem::take(&mut other.revoked);
    }

    pub(super) fn detach(&mut self) {
        self.revoke();
        self.grab = None;
    }

    fn modifiers(&mut self, mods: SerializedMods, serial: Serial) {
        if self.modifiers == Some(mods) {
            return;
        }
        if let Some(grab) = &self.grab {
            grab.modifiers(
                serial.into(),
                mods.depressed,
                mods.latched,
                mods.locked,
                mods.layout_effective,
            );
            self.modifiers = Some(mods);
            if self.pending_modifiers.len() == 4096 {
                self.pending_modifiers.pop_front();
            }
            self.pending_modifiers.push_back(mods);
        }
    }

    fn accept_return(&mut self, time: u32, key: u32, state: u32) -> bool {
        let Some(index) = self
            .pending
            .iter()
            .position(|item| *item == (time, key, state))
        else {
            return false;
        };
        // 后一个边沿返回代表其前面的事件已被输入法消费。按序退休，
        // 避免只退回释放的拼音输入长期积攒可被重复使用的按下。
        self.pending.drain(..=index);
        match state {
            1 => self.delivered.insert(key),
            0 => self.delivered.remove(&key),
            _ => false,
        }
    }
}

impl InputMethod {
    /// 在 Seat 过滤器里只发协议事件，不再次访问键盘锁。普通应用从不经过虚拟
    /// 键盘，未激活的服务也没有全局热键监听权。
    pub(in super::super) fn route_key(
        &mut self,
        code: Keycode,
        edge: KeyState,
        time: u32,
        serial: Serial,
        mods: &ModifiersState,
    ) -> bool {
        let Some(key) = code.raw().checked_sub(8) else {
            return false;
        };
        if edge == KeyState::Pressed {
            self.keys.revoked.remove(&key);
        }
        if !self.live() {
            return false;
        }
        let Some(grab) = self.keys.grab.as_ref().filter(|g| g.is_alive()) else {
            return false;
        };
        match edge {
            KeyState::Pressed => {
                self.keys.pressed.insert(key);
            }
            KeyState::Released if !self.keys.pressed.remove(&key) => {
                // 例如按住 Shift 后才开始编辑。释放仍属原应用，但抓取也必须
                // 在下一个字符到来前知道修饰状态已复位。
                self.keys.modifiers(mods.serialized, serial);
                return false;
            }
            KeyState::Released => {}
        }
        // 消费掉的字符没有按下回包，限制历史长度避免长期输入导致常驻内存增长。
        // 历史只用于拒绝不相干的虚拟输入，不推迟本次物理按键。
        if self.keys.pending.len() == 4096 {
            self.keys.pending.pop_front();
        }
        self.keys
            .pending
            .push_back((time, key, u32::from(edge == KeyState::Pressed)));
        grab.key(serial.into(), time, key, edge.into());
        self.keys.modifiers(mods.serialized, serial);
        true
    }
}

impl NestedCompositor {
    /// 同一编辑器已实收按下，服务可能在退回释放前停用或断连。补发一次释放，
    /// 后续物理 up 仍由旧抓取吸收。真正的焦点离开另走 wl_keyboard.leave，
    /// 不能把补发交给新窗口。这里不重新输入物理键，也不重入 Seat 的键盘锁。
    pub(super) fn balance_ime_keys(&mut self) {
        let pending = std::mem::take(&mut self.ime.keys.delivered);
        let Some(client) = self.ime.focus.as_ref().and_then(Resource::client) else {
            return;
        };
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let time = self.start_time.elapsed().as_millis() as u32;
        for key in pending {
            let serial: u32 = SERIAL_COUNTER.next_serial().into();
            for target in keyboard.client_keyboards(&client) {
                target.key(serial, time, key, KeyState::Released.into());
            }
        }
        // 当实际释放已经在途中时，应用的最后一份修饰状态仍可能是非零。
        if !self.ime.keys.pending_modifiers.is_empty()
            && let Some(mods) = self.ime.keys.modifiers
        {
            let serial = SERIAL_COUNTER.next_serial().into();
            for target in keyboard.client_keyboards(&client) {
                target.modifiers(
                    serial,
                    mods.depressed,
                    mods.latched,
                    mods.locked,
                    mods.layout_effective,
                );
            }
        }
    }

    /// 已被旧抓取消费的按下不应在新目标产生孤立释放。实际修饰状态仍须
    /// 同步给当前目标，例如按 Alt 切槽后，新窗口从 enter 继承了 Alt 掩码。
    pub(in super::super) fn finish_revoked_key(
        &mut self,
        code: Keycode,
        state: KeyState,
        serial: Serial,
        mods: &ModifiersState,
    ) -> bool {
        if state != KeyState::Released
            || self.ime.keys.revoked.is_empty()
            || !self.ime.keys.revoked.remove(&code.raw().saturating_sub(8))
        {
            return false;
        }
        if let Some(keyboard) = self.seat.get_keyboard()
            && let Some(focus) = keyboard.current_focus()
        {
            use smithay::input::keyboard::KeyboardTarget;
            focus.modifiers(&self.seat.clone(), self, *mods, serial);
        }
        if self.ime.live() {
            self.ime.keys.modifiers(mods.serialized, serial);
        }
        true
    }

    /// 输入法可以先建立抓取再等编辑器激活，也可以在 activate 之后申请。
    /// 两种顺序都要在首键之前同步 Seat 的物理修饰状态。
    pub(super) fn sync_ime_modifiers(&mut self) {
        if self.ime.live()
            && self.ime.keys.grab.as_ref().is_some_and(Resource::is_alive)
            && let Some(keyboard) = self.seat.get_keyboard()
        {
            self.ime.keys.modifiers(
                keyboard.modifier_state().serialized,
                SERIAL_COUNTER.next_serial(),
            );
        }
    }

    pub(super) fn grab_ime_keyboard(&mut self, grab: Grab) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        if self.ime.keys.grab.as_ref().is_some_and(Resource::is_alive) {
            grab.post_error(0u32, "input method already has a keyboard grab");
            return;
        }
        let file = keyboard.with_xkb_state(self, |context| {
            let xkb = context.xkb().lock().unwrap();
            // SAFETY: 在持锁期间只序列化当前键图，绝不将 XKB 引用带出闭包。
            KeymapFile::new(unsafe { xkb.keymap() })
        });
        grab.repeat_info(25, 200);
        if file
            .with_fd(true, |fd, size| {
                grab.keymap(KeymapFormat::XkbV1, fd, size as u32)
            })
            .is_err()
        {
            grab.post_error(0u32, "cannot supply keymap");
            return;
        }
        self.ime.keys.grab = Some(grab);
        self.sync_ime_modifiers();
    }
}

impl Dispatch<Grab, ()> for NestedCompositor {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &Grab,
        _: grab::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }

    fn destroyed(state: &mut Self, _: WlClientId, object: &Grab, _: &()) {
        if state.ime.keys.grab.as_ref() == Some(object) {
            state.balance_ime_keys();
            state.ime.keys.detach();
        }
    }
}

/// 专线只可回送物理按键，不能为整席替换键图，也不重新进入快捷键或输入法。
pub(super) fn virtual_keyboard_global(display: &DisplayHandle, id: WlClientId) -> GlobalId {
    display.create_global::<NestedCompositor, KeyboardManager, _>(1, id)
}

impl GlobalDispatch<KeyboardManager, WlClientId> for NestedCompositor {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<KeyboardManager>,
        _: &WlClientId,
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(resource, ());
    }

    fn can_view(client: Client, owner: &WlClientId) -> bool {
        client.id() == *owner
    }
}

impl Dispatch<KeyboardManager, ()> for NestedCompositor {
    fn request(
        state: &mut Self,
        client: &Client,
        _: &KeyboardManager,
        request: manager::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let manager::Request::CreateVirtualKeyboard { seat, id } = request {
            let valid_seat = state.ime.trusted(client) && state.seat.owns(&seat);
            init.init(
                id,
                Device {
                    valid_seat,
                    same_map: AtomicBool::new(false),
                },
            );
        }
    }
}

/// 每个虚拟设备各自确认一次键图。资源销毁时这份确认也一并失效。
struct Device {
    valid_seat: bool,
    same_map: AtomicBool,
}

impl NestedCompositor {
    fn matches_seat_keymap(&mut self, fd: std::os::fd::OwnedFd, size: u32) -> bool {
        use std::os::unix::fs::FileExt;
        let Some(keyboard) = self.seat.get_keyboard() else {
            return false;
        };
        let expected = keyboard.with_xkb_state(self, |context| {
            let state = context.xkb().lock().unwrap();
            // SAFETY: 持有 Seat 键图锁时仅做只读序列化，不把 XKB 指针交出去。
            unsafe { state.keymap() }.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
        });
        // 只按本地键图的长度分配。允许有无结尾 NUL，不解析外部提供的新键图。
        let size = size as usize;
        if size != expected.len() && size != expected.len() + 1 {
            return false;
        }
        let mut buf = vec![0; size];
        std::fs::File::from(fd).read_exact_at(&mut buf, 0).is_ok()
            && buf.strip_suffix(&[0]).unwrap_or(&buf) == expected.as_bytes()
    }
}

impl Dispatch<VirtualKeyboard, Device> for NestedCompositor {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &VirtualKeyboard,
        request: vk::Request,
        data: &Device,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if !data.valid_seat || !state.ime.trusted(client) {
            return;
        }
        if let vk::Request::Keymap { format, fd, size } = request {
            data.same_map.store(
                format == KeymapFormat::XkbV1 as u32 && state.matches_seat_keymap(fd, size),
                Ordering::Relaxed,
            );
            return;
        }
        if matches!(request, vk::Request::Destroy)
            || !state.ime.live()
            || !state.ime.keys.grab.as_ref().is_some_and(Resource::is_alive)
        {
            return;
        }
        if !data.same_map.load(Ordering::Relaxed) {
            resource.post_error(vk::Error::NoKeymap, "expected the active seat keymap");
            return;
        }
        let Some(keyboard) = state.seat.get_keyboard() else {
            return;
        };
        let Some(focus) = keyboard
            .current_focus()
            .filter(|s| state.ime.focus.as_ref() == Some(s))
        else {
            return;
        };
        let Some(target) = focus.client() else { return };
        match request {
            vk::Request::Key {
                time,
                key,
                state: edge,
            } => {
                if !state.ime.keys.accept_return(time, key, edge) {
                    return;
                }
                // 应用用实收的按下序号申请菜单。登记和投递必须共用同一个序号，
                // 既不能复用服务端抓取序号，也不能让底层分配一个不可追踪的新序号。
                let serial = SERIAL_COUNTER.next_serial();
                let edge = if edge == 1 {
                    state.remember_press(serial, Some(focus));
                    KeyState::Pressed
                } else {
                    KeyState::Released
                };
                for kbd in keyboard.client_keyboards(&target) {
                    kbd.key(serial.into(), time, key, edge.into());
                }
            }
            vk::Request::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
            } => {
                let history = &mut state.ime.keys.pending_modifiers;
                let Some(index) = history.iter().position(|m| {
                    (m.depressed, m.latched, m.locked, m.layout_effective)
                        == (mods_depressed, mods_latched, mods_locked, group)
                }) else {
                    return;
                };
                history.drain(..=index);
                let serial = SERIAL_COUNTER.next_serial().into();
                for kbd in keyboard.client_keyboards(&target) {
                    kbd.modifiers(serial, mods_depressed, mods_latched, mods_locked, group);
                }
            }
            _ => {}
        }
    }
}
