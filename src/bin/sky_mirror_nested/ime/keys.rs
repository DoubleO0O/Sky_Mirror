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

/// 只给确实改变了修饰状态的物理释放记账。时间戳可重复，抓取序号由服务端
/// 分配，不能由虚拟键盘自行指定。它只在本代两份有限历史中用于相互核对。
#[derive(Clone, Copy)]
struct ModifierRelease {
    serial: Serial,
    time: u32,
    key: u32,
}

/// 一份真实的抓取掩码。若较早的松键仍归另一设备，原地记住已核对的确认，
/// 等待该设备回送，不能另开无界队列，也不能让后来的确认跨过它。
struct ModifierChange {
    mods: SerializedMods,
    // 只用来关联同一抓取中的按键。毫秒时间戳可能相同，不比较序号大小。
    serial: Serial,
    release: Option<ModifierRelease>,
    confirmed_by: Option<ObjectId>,
}

/// 一次实际发给当前抓取的按键。不同虚拟键盘的回包可交错，已核对的回包
/// 就地等候较早的释放，不另建一条会脱离原始边沿和代次的队列。
struct CapturedKey {
    time: u32,
    key: u32,
    state: u32,
    serial: Serial,
    confirmed_by: Option<ObjectId>,
}

/// 一步最多退休到一个回包。孤立释放也能解除其他确认的等待，必须和
/// 没有任何回包可推进的状态区别开来。
enum ReturnStep {
    Deliver(u32, u32, KeyState),
    Consumed,
}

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
    pending: VecDeque<CapturedKey>,
    // 同一输入法可以创建多个设备。按实际回送按下的资源记账，不能用客户端
    // 或可被复用的协议数字 ID 代替 ObjectId，否则销毁时会误放另一个设备的键。
    delivered: HashMap<u32, ObjectId>,
    modifier_owner: Option<ObjectId>,
    modifiers: Option<SerializedMods>,
    pending_modifiers: VecDeque<ModifierChange>,
    // 仅是避免普通键扫描整份历史的提示。确认写入时置位，只有完整查找未命中
    // 才复位。销毁、失焦或清空队列留下的旧 true 最多多查一次，不赋予交付权。
    may_have_modifier_ack: bool,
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
        self.pending.clear();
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
        self.send_modifiers(mods, serial, None);
    }

    fn send_modifiers(
        &mut self,
        mods: SerializedMods,
        serial: Serial,
        release: Option<ModifierRelease>,
    ) {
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
                // 和键历史相同，每个已交付的按下最多保护一次真实释放。不能只
                // 保留按键本身，却逐出能够确认它的唯一掩码。已收到的确认也不能丢。
                let mut protected = HashSet::new();
                let Some(index) = self.pending_modifiers.iter().position(|change| {
                    change.confirmed_by.is_none()
                        && change.release.is_none_or(|r| {
                            !self.delivered.contains_key(&r.key) || !protected.insert(r.key)
                        })
                }) else {
                    return;
                };
                self.pending_modifiers.remove(index);
            }
            self.pending_modifiers.push_back(ModifierChange {
                mods,
                serial,
                release,
                confirmed_by: None,
            });
        }
    }

    /// 设备销毁或失去有效键图时撤销它还未交付的确认。保留真实抓取产生的记录。
    fn revoke_confirmations(&mut self, owner: &ObjectId) {
        for event in &mut self.pending {
            if event.confirmed_by.as_ref() == Some(owner) {
                event.confirmed_by = None;
            }
        }
        for change in &mut self.pending_modifiers {
            if change.confirmed_by.as_ref() == Some(owner) {
                change.confirmed_by = None;
            }
        }
    }

    fn remember_edge(&mut self, time: u32, key: u32, state: u32, serial: Serial) -> bool {
        if self.pending.len() == RETURN_HISTORY_LIMIT {
            // 若按下已交付，逐出其首个真实释放会让应用一直认为该键仍被按住。
            // 仅在历史满时检查队首。每个键最多保护一次，重复敲击不能挤满历史。
            let mut protected = HashSet::new();
            let Some(index) = self.pending.iter().position(|edge| {
                let owed = edge.state == 0
                    && self.delivered.contains_key(&edge.key)
                    && protected.insert(edge.key);
                !owed && edge.confirmed_by.is_none()
            }) else {
                // 达到上限的不同按键全部已有待交付释放。宁可不授权新的回送，
                // 也不让输入法借此增加历史上限或挤掉配对所需的边沿。
                return false;
            };
            self.pending.remove(index);
        }
        self.pending.push_back(CapturedKey {
            time,
            key,
            state,
            serial,
            confirmed_by: None,
        });
        true
    }

    /// 找到与这次真实松键配对的按下者。较早的其他设备可能挡住交付，
    /// 此时应用尚未看到按下，但回送设备已确定。重复按下不转移持有权。
    fn release_owner(&self, release: ModifierRelease) -> Option<&ObjectId> {
        let mut down = self.delivered.get(&release.key);
        for edge in self.pending.iter().filter(|e| e.key == release.key) {
            if edge.state == 0 {
                if (edge.serial, edge.time) == (release.serial, release.time) {
                    return down;
                }
                down = None;
            } else {
                down = down.or(edge.confirmed_by.as_ref());
            }
        }
        None
    }

    /// 旧的修饰回包可能已经由显式按键结清。只有与真实释放完全吻合的在途边沿，
    /// 才能作为本次配平的截止点。先核完整前缀的归属，不允许另一设备抢走凭据。
    fn return_modifier_releases(
        &mut self,
        owner: &ObjectId,
        release: ModifierRelease,
        mut send: impl FnMut(u32, u32),
    ) -> bool {
        if self
            .delivered
            .get(&release.key)
            .is_some_and(|id| id != owner)
        {
            return false;
        }
        let Some(last) = self.pending.iter().position(|e| {
            e.state == 0 && (e.serial, e.time, e.key) == (release.serial, release.time, release.key)
        }) else {
            return true;
        };
        let mut owed = false;
        for event in self.pending.iter().take(last + 1) {
            // 已获确认的更早回包必须先交付，不能被稍晚的掩码越过或吞掉。
            if event.confirmed_by.is_some() {
                return false;
            }
            if event.state == 0
                && let Some(device) = self.delivered.get(&event.key)
            {
                // 最后回送组合掩码的设备，未必也是其中每个修饰键的按下者。
                if device != owner {
                    return false;
                }
                owed = true;
            }
        }
        if !owed {
            return true;
        }

        // 左右修饰键可以共用一个掩码位，只有后一次松开才让它消退。
        // 按原物理顺序仅配平应用实收过的按下，未回送的普通键仍保留整对凭据。
        let mut remaining = last + 1;
        let delivered = &mut self.delivered;
        self.pending.retain(|event| {
            let (time, key, edge) = (event.time, event.key, event.state);
            if remaining == 0 {
                return true;
            }
            remaining -= 1;
            // 首个真实释放之前的同码重复按下不能在配平后复活。首个释放会
            // 移除 delivered，同一前缀内下一轮独立按放仍保留原有回送权。
            if edge == 1 && delivered.get(&key) == Some(owner) {
                return false;
            }
            if edge == 0 && delivered.remove(&key).is_some() {
                send(time, key);
                return false;
            }
            true
        });
        true
    }

    /// 只接受抓取中已有的边沿。错误设备不能占住原设备唯一可回送的释放。
    fn confirm_key(&mut self, owner: ObjectId, time: u32, key: u32, state: u32) {
        if let Some(index) = self.return_index(&owner, time, key, state) {
            self.pending[index].confirmed_by = Some(owner);
        }
    }

    /// 同毫秒内可能已有另一设备的同码松键。只有本设备明确回送过后一轮按下，
    /// 才能跳过冲突的松键认领该轮释放。重复按下不改变本轮已经确定的归属。
    fn return_index(&self, owner: &ObjectId, time: u32, key: u32, state: u32) -> Option<usize> {
        let mut down = self.delivered.get(&key);
        let mut conflict = false;
        for (index, e) in self
            .pending
            .iter()
            .enumerate()
            .filter(|(_, e)| e.key == key)
        {
            if (e.time, e.state) == (time, state) {
                if e.confirmed_by.as_ref() == Some(owner) {
                    return None;
                }
                if state == 1 {
                    return e.confirmed_by.is_none().then_some(index);
                }
                if e.confirmed_by.is_none()
                    && (down == Some(owner) || (!conflict && down.is_none()))
                {
                    return Some(index);
                }
                conflict = true;
            }
            down = if e.state == 0 {
                None
            } else {
                down.or(e.confirmed_by.as_ref())
            };
        }
        None
    }

    /// 每次只退休到最早的有效回送。应用没有收到按下的孤立松键会退休，
    /// 但仍继续检查后面的合法回送。另一设备尚未结清的释放保留在原位。
    fn take_return(&mut self) -> Option<ReturnStep> {
        use std::collections::hash_map::Entry;
        let index = self.pending.iter().position(|e| e.confirmed_by.is_some())?;
        // 输入法可以省略显式释放。若一个较早的松键挡住了别的设备，
        // 原设备自己的后续真实回包也能确认该松键，但不能抢先交付后续键。
        if let Some((at, prior)) = self
            .pending
            .range(..index)
            .enumerate()
            .find(|(_, e)| e.state == 0 && self.delivered.contains_key(&e.key))
        {
            let owner = self.delivered.get(&prior.key)?;
            if !self
                .pending
                .range(index..)
                .any(|e| e.confirmed_by.as_ref() == Some(owner))
            {
                return None;
            }
            let edge = ReturnStep::Deliver(prior.time, prior.key, KeyState::Released);
            self.delivered.remove(&prior.key);
            self.pending.drain(..=at);
            // 每个边沿后都重新核对掩码，避免下个普通字符沿用旧的 Super。
            return Some(edge);
        }
        self.pending.drain(..index);
        let CapturedKey {
            time,
            key,
            state,
            confirmed_by,
            ..
        } = self.pending.pop_front()?;
        let owner = confirmed_by?;
        Some(match (state, self.delivered.entry(key)) {
            (1, Entry::Vacant(slot)) => {
                slot.insert(owner);
                ReturnStep::Deliver(time, key, KeyState::Pressed)
            }
            (0, Entry::Occupied(slot)) if slot.get() == &owner => {
                slot.remove();
                ReturnStep::Deliver(time, key, KeyState::Released)
            }
            _ => ReturnStep::Consumed,
        })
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
        let retained =
            self.keys
                .remember_edge(time, key, u32::from(edge == KeyState::Pressed), serial);
        // 初始同步、旧代释放以及纯锁定状态变化都不是本次抓取的松键凭据。
        let release = (retained
            && edge == KeyState::Released
            && self
                .keys
                .modifiers
                .is_some_and(|old| old.depressed & !mods.serialized.depressed != 0))
        .then_some(ModifierRelease { serial, time, key });
        self.keys.send_modifiers(mods.serialized, serial, release);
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
        if let Some(id) = device {
            keys.revoke_confirmations(id);
        }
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
        // 单一设备退出可能刚好解除了另一台设备已确认的释放。必须在清空
        // 旧掩码前按序结清。整次撤权则不再接受来自旧设备的任何确认。
        if device.is_some() {
            self.flush_confirmed_returns(&keyboard, &client);
        }
        let keys = &mut self.ime.keys;
        // 若另一台设备已经交付新的掩码，旧 owner 不能继续代它同步。
        if owns_modifiers
            && keys.modifier_owner.is_none()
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

    /// 显式按键和掩码可能相互解开较早的释放。每次继续必须退休至少一条
    /// 历史，不能靠定时器、下一次按键或要求设备重发才结清。
    fn flush_confirmed_returns(
        &mut self,
        keyboard: &smithay::input::keyboard::KeyboardHandle<Self>,
        target: &Client,
    ) {
        loop {
            if self.flush_one_modifier(keyboard, target) {
                continue;
            }
            let (time, key, edge) = match self.ime.keys.take_return() {
                Some(ReturnStep::Deliver(time, key, edge)) => (time, key, edge),
                Some(ReturnStep::Consumed) => continue,
                None => break,
            };
            // 菜单必须使用客户端收到的同一按下序号，不能沿用早先的抓取序号。
            let serial = SERIAL_COUNTER.next_serial();
            if edge == KeyState::Pressed {
                self.remember_press(serial, self.ime.focus.clone());
            }
            for kbd in keyboard.client_keyboards(target) {
                kbd.key(serial.into(), time, key, edge.into());
            }
        }
    }

    /// 最早的已确认掩码在其物理释放之后生效。若依赖另一设备，交还按键
    /// 路径推进一次，再重新判断，不会先发出排在归零之后的普通按键。
    fn flush_one_modifier(
        &mut self,
        keyboard: &smithay::input::keyboard::KeyboardHandle<Self>,
        target: &Client,
    ) -> bool {
        let keys = &mut self.ime.keys;
        if !keys.may_have_modifier_ack {
            return false;
        }
        let Some((index, owner)) = keys
            .pending_modifiers
            .iter()
            .enumerate()
            .find_map(|(i, change)| change.confirmed_by.clone().map(|id| (i, id)))
        else {
            keys.may_have_modifier_ack = false;
            return false;
        };
        // 按下的掩码也不能越过已确认但在等另一台设备的按键。若服务只回送
        // 掩码、不回送物理按下，则不存在这个依赖，不能无限等待一个未发的回包。
        let serial = keys.pending_modifiers[index].serial;
        if keys
            .pending
            .iter()
            .position(|e| e.serial == serial)
            .is_some_and(|end| keys.pending.range(..=end).any(|e| e.confirmed_by.is_some()))
        {
            return false;
        }
        let release = keys
            .pending_modifiers
            .range(..=index)
            .rev()
            .find_map(|change| change.release);
        if let Some(release) = release
            && !keys.return_modifier_releases(&owner, release, |at, code| {
                let serial = SERIAL_COUNTER.next_serial().into();
                for kbd in keyboard.client_keyboards(target) {
                    kbd.key(serial, at, code, KeyState::Released.into());
                }
            })
        {
            return false;
        }
        let mods = keys.pending_modifiers[index].mods;
        keys.pending_modifiers.drain(..=index);
        keys.modifier_owner = Some(owner);
        let serial = SERIAL_COUNTER.next_serial().into();
        for kbd in keyboard.client_keyboards(target) {
            kbd.modifiers(
                serial,
                mods.depressed,
                mods.latched,
                mods.locked,
                mods.layout_effective,
            );
        }
        true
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
                state.ime.keys.revoke_confirmations(&resource.id());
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
                state.ime.keys.confirm_key(resource.id(), time, key, edge);
            }
            vk::Request::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
            } => {
                let keys = &mut state.ime.keys;
                let owner = resource.id();
                // 同一设备的回包有序。它已确认按下的掩码后，后续归零不能再
                // 匹配抓取初始化的零值。另一台设备仍可补回较早的真实释放。
                let first = keys
                    .pending_modifiers
                    .iter()
                    .rposition(|m| m.confirmed_by.as_ref() == Some(&owner))
                    .map_or(0, |i| i + 1);
                let Some(offset) = keys.pending_modifiers.range(first..).position(|change| {
                    let m = change.mods;
                    (m.depressed, m.latched, m.locked, m.layout_effective)
                        == (mods_depressed, mods_latched, mods_locked, group)
                }) else {
                    return;
                };
                let index = first + offset;
                // 先按真实边沿确定归属，按下已显式结清时才回看上一份掩码。
                // 其他设备不能占用尚未确认的释放。
                let release = keys
                    .pending_modifiers
                    .range(..=index)
                    .rev()
                    .find_map(|change| change.release);
                if keys.pending_modifiers[index].confirmed_by.is_some()
                    || release.is_some_and(|r| {
                        keys.release_owner(r)
                            .or(keys.modifier_owner.as_ref())
                            .is_some_and(|id| id != &owner)
                    })
                {
                    return;
                }
                keys.pending_modifiers[index].confirmed_by = Some(owner);
                keys.may_have_modifier_ack = true;
            }
            _ => return,
        }
        state.flush_confirmed_returns(&keyboard, &target);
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
