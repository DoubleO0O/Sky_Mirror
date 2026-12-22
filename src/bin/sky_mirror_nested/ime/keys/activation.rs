//! 启用文本后，服务仍需异步申请键盘，部分服务还要初始化引擎。
//! 只对显式配置的启动约定暂存普通文本。不会轮询或阻塞绘制、设备读取和失焦处理。
use super::*;

// 最长保护期只用于无响应服务，收到协议响应就完成交接。原始按放时刻不变，
// 新键不得续期。首批容量满时同样结束协商，后续输入立即走已有路由。
const RESPONSE_LIMIT: Duration = Duration::from_millis(250);
const MAX_EDGES: usize = 64;

/// 只有输入法已就绪时才允许尝试抓取。主动换焦与原窗内回退的区别在于
/// 新焦点不能通过 enter 继承尚未分发的按下。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Delivery {
    TryGrab,
    OriginalFocus,
    BeforeFocusChange,
}

struct Edge {
    code: Keycode,
    state: KeyState,
    time: u32,
    mods: ModifiersState,
}

/// 与 Routing::pending 不同，这些边沿从未发给任何客户，不能授权虚拟键盘回送。
pub(super) struct Activation {
    deadline: Instant,
    needs_preedit: bool,
    edges: Vec<Edge>,
}

impl Routing {
    pub(in super::super) fn begin_activation(&mut self, policy: StartPolicy) {
        let needs_preedit = match policy {
            StartPolicy::Direct => return,
            StartPolicy::Grab if self.grab.as_ref().is_some_and(Resource::is_alive) => return,
            StartPolicy::Grab => false,
            StartPolicy::Preedit => true,
        };
        if needs_preedit {
            self.unconfirmed_grab = self.grab.as_ref().map(Resource::id);
        }
        self.activation = Some(Activation {
            deadline: Instant::now() + RESPONSE_LIMIT,
            needs_preedit,
            edges: Vec::new(),
        });
    }

    /// 换焦回调可能持有 Seat 锁，不能再取得键盘或向新表面补投。
    /// 已进入 XKB 的按下若仍未释放，需要沿用撤权账本吸收后续物理释放。
    pub(super) fn cancel_activation(&mut self) {
        if let Some(wait) = self.activation.take() {
            for e in wait.edges {
                let key = e.code.raw() - 8;
                match e.state {
                    KeyState::Pressed => self.revoked.insert(key),
                    KeyState::Released => self.revoked.remove(&key),
                };
            }
        }
    }
}

impl InputMethod {
    pub(in crate::linux_nested) fn awaiting_keyboard(&self) -> bool {
        self.keys.activation.is_some()
    }

    pub(in crate::linux_nested) fn has_held_keys(&self) -> bool {
        self.keys
            .activation
            .as_ref()
            .is_some_and(|w| !w.edges.is_empty())
    }

    pub(in crate::linux_nested) fn limit_activation_wait(&self, timeout: Duration) -> Duration {
        if let Some(wait) = &self.keys.activation
            && !wait.edges.is_empty()
        {
            timeout.min(wait.deadline.saturating_duration_since(Instant::now()))
        } else {
            timeout
        }
    }

    /// 快捷键、修饰变化和继承的释放不能进入新抓取。只缓冲当前未修改的文本键，
    /// 不解析输入法内容，不预先向服务授予回送权。
    pub(in crate::linux_nested) fn hold_first_key(
        &mut self,
        code: Keycode,
        state: KeyState,
        time: u32,
        mods: ModifiersState,
        sym: xkb::Keysym,
    ) -> bool {
        if code.raw() < 8
            || !self.live()
            || mods.ctrl
            || mods.shift
            || mods.alt
            || mods.logo
            || mods.caps_lock
            || mods.iso_level3_shift
            || mods.iso_level5_shift
        {
            return false;
        }
        let Some(wait) = &mut self.keys.activation else {
            return false;
        };
        if wait.edges.len() >= MAX_EDGES || Instant::now() >= wait.deadline {
            return false;
        }
        let held = wait
            .edges
            .iter()
            .rev()
            .find(|e| e.code == code)
            .is_some_and(|e| e.state == KeyState::Pressed);
        match state {
            KeyState::Pressed
                if held
                    || !char::from_u32(xkb::keysym_to_utf32(sym))
                        .is_some_and(|c| !c.is_control()) =>
            {
                return false;
            }
            KeyState::Released if !held => return false,
            _ => {}
        }
        if state == KeyState::Pressed {
            // 本次按下已接管这个键码。取消交接时再按真实的未释放集合记账，
            // 否则原应用实收回退的 down 后，其 up 会被上一代撤权记录吞掉。
            self.keys.revoked.remove(&(code.raw() - 8));
        }
        wait.edges.push(Edge {
            code,
            state,
            time,
            mods,
        });
        true
    }
}

impl NestedCompositor {
    pub(in crate::linux_nested) fn expire_activation(&mut self, now: Instant) {
        if self
            .ime
            .keys
            .activation
            .as_ref()
            .is_some_and(|wait| now >= wait.deadline)
        {
            self.finish_activation();
        }
    }

    pub(in super::super) fn preedit_committed(&mut self) {
        // 先按到达时仍有效的权限结算逾期键，迟到的应答只能作用于后续输入。
        self.expire_activation(Instant::now());
        if self.ime.keys.unconfirmed_grab.take().is_some() {
            // 保留的抓取到这一代预编辑应答后才重新有权收键。
            self.alt.revoke();
            self.sync_ime_modifiers();
        }
        if let Some(wait) = &mut self.ime.keys.activation {
            wait.needs_preedit = false;
            self.deliver_activation();
        }
    }

    pub(super) fn deliver_activation(&mut self) {
        if self
            .ime
            .keys
            .activation
            .as_ref()
            .is_some_and(|w| !w.needs_preedit)
            && self.ime.keys.active_grab().is_some()
        {
            self.finish_activation();
        }
    }

    pub(in crate::linux_nested) fn forward_unclaimed_keys(&mut self) {
        self.settle_activation(Delivery::OriginalFocus);
    }

    /// 用户主动换焦时，在原编辑器仍有权收键的时点结算完整按放。
    pub(in crate::linux_nested) fn finish_keys_before_focus_change(&mut self) {
        if self.ime.has_held_keys() {
            self.settle_activation(Delivery::BeforeFocusChange);
        }
    }

    /// 输入法交接结束。优先尝试当前有效抓取，未被接收的键交给原焦点。
    pub(in crate::linux_nested) fn finish_activation(&mut self) {
        self.settle_activation(Delivery::TryGrab);
    }

    /// 只在原焦点结算一次。抓取丢失时仅回退未交付的按下，已由服务取走的
    /// 按下不能在应用产生孤立释放。按交付顺序分配 serial，保留实际输入时间。
    fn settle_activation(&mut self, delivery: Delivery) {
        if !self.ime.has_held_keys() {
            self.ime.keys.activation = None;
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            self.ime.keys.cancel_activation();
            return;
        };
        let focus = keyboard.current_focus();
        if !self.host_focused
            || self.help_visible
            || keyboard.is_grabbed()
            || focus != self.ime.focus
            || !focus.as_ref().is_some_and(Resource::is_alive)
        {
            self.ime.keys.cancel_activation();
            return;
        }
        let Some(wait) = self.ime.keys.activation.take() else {
            return;
        };
        let mut edges = wait.edges.into_iter();
        while let Some(e) = edges.next() {
            // 权限检查必须先看完整序列。若先摘走末尾的同键按下，再取消较早
            // 的一对，旧释放会抹掉尚欠的新释放。暂存内同码按放交替且至多 MAX_EDGES。
            if delivery == Delivery::BeforeFocusChange
                && e.state == KeyState::Pressed
                && !edges.as_slice().iter().any(|later| later.code == e.code)
            {
                self.ime.keys.revoked.insert(e.code.raw() - 8);
                continue;
            }
            let serial = SERIAL_COUNTER.next_serial();
            if delivery == Delivery::TryGrab
                && self.ime.route_key(e.code, e.state, e.time, serial, &e.mods)
            {
                continue;
            }
            if e.state == KeyState::Released && self.ime.keys.pressed.remove(&(e.code.raw() - 8)) {
                continue;
            }
            if e.state == KeyState::Pressed {
                self.remember_press(serial, focus.clone());
            }
            // 只有未引起修饰变化的事件能进入此队列，物理状态已经由 Seat 更新。
            keyboard.input_forward(self, e.code, e.state, serial, e.time, false);
        }
    }
}
