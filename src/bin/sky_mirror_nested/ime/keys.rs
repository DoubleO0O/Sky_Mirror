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

/// 输入法可能只消费、不回送。对仍需配对的释放优先保留一条历史。
const RETURN_HISTORY_LIMIT: usize = 4096;

mod activation;

/// 这条通路只接收当前代次由专线退回的物理按键。窗口切换时丢弃待退回的
/// 旧边沿。IME 已消费字符时也可能只退回释放，不能发给应用孤立的 key-up。
#[derive(Default)]
pub(super) struct Routing {
    activation: Option<activation::Activation>,
    grab: Option<Grab>,
    // preedit 模式中，旧对象的存活不能证明服务已切到新编辑器。
    // 等待上限只限制暂存键，不能在到期时顺带把旧对象升级成新抓取。
    unconfirmed_grab: Option<ObjectId>,
    pressed: HashSet<u32>,
    revoked: HashSet<u32>,
    pending: VecDeque<(u32, u32, u32)>,
    // 同一输入法可以创建多个设备。按实际回送按下的资源记账，不能用客户端
    // 或可被复用的协议数字 ID 代替 ObjectId，否则销毁时会误放另一个设备的键。
    delivered: HashMap<u32, ObjectId>,
    modifier_owner: Option<ObjectId>,
    modifiers: Option<SerializedMods>,
    pending_modifiers: VecDeque<SerializedMods>,
}

impl Routing {
    pub(super) fn revoke(&mut self) {
        self.cancel_activation();
        self.clear_grab_state();
    }

    /// 只结清抓取本身持有的物理按下和回送凭据。另一代尚未交付的输入
    /// 由激活事务持有，旧对象的延迟销毁不得一并撤销该事务。
    fn clear_grab_state(&mut self) {
        self.unconfirmed_grab = None;
        self.revoked.extend(self.pressed.drain());
        self.pending.clear();
        self.pending_modifiers.clear();
        self.modifiers = None;
        self.modifier_owner = None;
    }

    /// 键盘目标已通过 leave 释放全部按键，不可再向旧目标补发 release。
    pub(super) fn leave(&mut self) {
        self.delivered.clear();
        self.modifier_owner = None;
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

    fn active_grab(&self) -> Option<&Grab> {
        self.grab
            .as_ref()
            .filter(|g| g.is_alive() && self.unconfirmed_grab.is_none())
    }

    fn modifiers(&mut self, mods: SerializedMods, serial: Serial) {
        if self.modifiers == Some(mods) {
            return;
        }
        if let Some(grab) = self.active_grab() {
            grab.modifiers(
                serial.into(),
                mods.depressed,
                mods.latched,
                mods.locked,
                mods.layout_effective,
            );
            self.modifiers = Some(mods);
            if self.pending_modifiers.len() == RETURN_HISTORY_LIMIT {
                self.pending_modifiers.pop_front();
            }
            self.pending_modifiers.push_back(mods);
        }
    }

    fn remember_edge(&mut self, edge: (u32, u32, u32)) {
        if self.pending.len() == RETURN_HISTORY_LIMIT {
            // 若按下已交付，逐出其首个真实释放会让应用一直认为该键仍被按住。
            // 仅在历史满时检查队首。每个键最多保护一次，重复敲击不能挤满历史。
            let mut protected = HashSet::new();
            let Some(index) = self.pending.iter().position(|&(_, key, state)| {
                state != 0 || !self.delivered.contains_key(&key) || !protected.insert(key)
            }) else {
                // 达到上限的不同按键全部已有待交付释放。宁可不授权新的回送，
                // 也不让输入法借此增加历史上限或挤掉配对所需的边沿。
                return;
            };
            self.pending.remove(index);
        }
        self.pending.push_back(edge);
    }

    fn accept_return(
        &mut self,
        owner: ObjectId,
        time: u32,
        key: u32,
        state: u32,
        mut release: impl FnMut(u32, u32),
    ) -> bool {
        use std::collections::hash_map::Entry;

        let Some(index) = self
            .pending
            .iter()
            .position(|item| *item == (time, key, state))
        else {
            return false;
        };
        // 输入法可以消费前缀，但不能让已交付的按下悬空。在下一个回包前
        // 按物理顺序补齐释放，迟到的旧包因历史退休而无法再次交付。
        for (at, code, edge) in self.pending.drain(..index) {
            if edge == 0 && self.delivered.remove(&code).is_some() {
                release(at, code);
            }
        }
        self.pending.pop_front();
        match (state, self.delivered.entry(key)) {
            (1, Entry::Vacant(slot)) => {
                slot.insert(owner);
                true
            }
            (0, Entry::Occupied(slot)) => {
                slot.remove();
                true
            }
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
        let Some(grab) = self
            .keys
            .grab
            .as_ref()
            .filter(|g| g.is_alive() && self.keys.unconfirmed_grab.is_none())
        else {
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
        grab.key(serial.into(), time, key, edge.into());
        self.keys
            .remember_edge((time, key, u32::from(edge == KeyState::Pressed)));
        self.keys.modifiers(mods.serialized, serial);
        true
    }
}

impl NestedCompositor {
    /// 同一编辑器已实收按下，服务可能在退回释放前停用或断连。补发一次释放，
    /// 后续物理 up 仍由旧抓取吸收。真正的焦点离开另走 wl_keyboard.leave，
    /// 不能把补发交给新窗口。这里不重新输入物理键，也不重入 Seat 的键盘锁。
    pub(super) fn balance_ime_keys(&mut self) {
        self.balance_returned_keys(None);
    }

    /// 抓取结束时清算全部按下。单独销毁某台虚拟键盘时仅清算其回送的键，
    /// 并且只在它持有应用最后收到的修饰掩码时，才替它同步在途的修饰变化。
    fn balance_returned_keys(&mut self, device: Option<&ObjectId>) {
        let keys = &mut self.ime.keys;
        let pending: Vec<_> = keys
            .delivered
            .extract_if(|_, owner| device.is_none_or(|id| id == &*owner))
            .map(|(key, _)| key)
            .collect();
        let owns_modifiers = device.is_none() || device == keys.modifier_owner.as_ref();
        if owns_modifiers {
            keys.modifier_owner = None;
        } else if pending.is_empty() {
            return;
        }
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
        if owns_modifiers
            && !keys.pending_modifiers.is_empty()
            && let Some(mods) = keys.modifiers
        {
            // 最新的真实状态已经交付，其他设备不能再回送更旧的掩码。
            keys.pending_modifiers.clear();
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
            && self.ime.keys.active_grab().is_some()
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
        self.expire_activation(Instant::now());
        if self.ime.live() {
            // 只有当前编辑器成功建立抓取时才形成新的收键边界。
            self.alt.revoke();
        }
        self.ime.keys.unconfirmed_grab = None;
        self.ime.keys.grab = Some(grab);
        self.sync_ime_modifiers();
        self.deliver_activation();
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
        state.ime.finish_choice();
        if state.ime.keys.grab.as_ref() == Some(object) {
            if state.ime.keys.unconfirmed_grab.as_ref() == Some(&object.id()) {
                // 上一代的 release 会和新一代 activate 交错。保留新队列原截止时间，
                // 等新对象或同代响应，不能提前回退到应用。
                state.ime.keys.clear_grab_state();
                state.ime.keys.grab = None;
                return;
            }
            if state.ime.live() {
                // 旧代尚未确认的对象已经在上面处理，不能影响本代的输入。
                state.alt.revoke();
            }
            state.forward_unclaimed_keys();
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
            state.ime.finish_choice();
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
    /// 已验证的虚拟键盘换掉当前键图或退出时，只有仍在为当前编辑器
    /// 服务的通道可以结束未交付的组合键。未激活设备不影响普通输入。
    fn retire_virtual_prefix(&mut self, client: &WlClientId) {
        if self.ime.live()
            && self.ime.channel.as_ref().is_some_and(|c| &c.id == client)
            && self.ime.keys.active_grab().is_some()
        {
            self.alt.revoke();
        }
    }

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
        state.ime.finish_choice();
        if !data.valid_seat || !state.ime.trusted(client) {
            return;
        }
        if let vk::Request::Keymap { format, fd, size } = request {
            let valid = format == KeymapFormat::XkbV1 as u32 && state.matches_seat_keymap(fd, size);
            if data.same_map.swap(valid, Ordering::Relaxed) && !valid {
                state.retire_virtual_prefix(&client.id());
            }
            return;
        }
        if matches!(request, vk::Request::Destroy)
            || !state.ime.live()
            || state.ime.keys.active_grab().is_none()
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
                if !state
                    .ime
                    .keys
                    .accept_return(resource.id(), time, key, edge, |at, code| {
                        let serial = SERIAL_COUNTER.next_serial().into();
                        for kbd in keyboard.client_keyboards(&target) {
                            kbd.key(serial, at, code, KeyState::Released.into());
                        }
                    })
                {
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
                state.ime.keys.modifier_owner = Some(resource.id());
                let serial = SERIAL_COUNTER.next_serial().into();
                for kbd in keyboard.client_keyboards(&target) {
                    kbd.modifiers(serial, mods_depressed, mods_latched, mods_locked, group);
                }
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, client: WlClientId, resource: &VirtualKeyboard, data: &Device) {
        state.ime.finish_choice();
        // 只有仍有回送权的设备退出才构成边界。过期连接、错误席位和未验证
        // 键图不能借销毁资源干预当前输入。已交付的按下仍由原设备单独结清。
        if data.valid_seat && data.same_map.load(Ordering::Relaxed) {
            state.retire_virtual_prefix(&client);
        }
        state.balance_returned_keys(Some(&resource.id()));
    }
}
