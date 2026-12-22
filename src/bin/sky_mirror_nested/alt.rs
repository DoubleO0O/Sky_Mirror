//! Alt 快捷键的边沿归属。浏览器收到裸 Alt 按放会进入菜单，导致下一串文本
//! 被菜单消费。只按后续输入区分点按、应用组合和桌面操作，不设定时器。
use super::*;
use smithay::input::keyboard::Keycode;

/// 与物理修饰状态共用一组键码，未决前缀至多包含八个不同的修饰键。
pub(super) fn is_modifier(code: u32) -> bool {
    matches!(
        code,
        XKB_KEY_ALT_L
            | XKB_KEY_ALT_R
            | XKB_KEY_SHIFT_L
            | XKB_KEY_SHIFT_R
            | XKB_KEY_CTRL_L
            | XKB_KEY_CTRL_R
            | XKB_KEY_SUPER_L
            | XKB_KEY_SUPER_R
    )
}

/// 桌面动作可分别用到左右 Alt，中间按下的 Shift 未必参与。按键逐个
/// 记录是否取消单独点按，仍按物理顺序保留后续应用组合所需的全部修饰键。
struct PendingModifier {
    code: Keycode,
    time: u32,
    consumed: bool,
}

/// 物理按下由 ModifierState 持有，已交付状态由 Seat 持有。这里只保存
/// 尚未交付的前缀，以及失焦后即使迟到也不能再投给新目标的释放责任。
#[derive(Default)]
pub(super) struct ShortcutPrefix {
    held: Vec<PendingModifier>,
    retired: HashSet<u32>,
}

impl ShortcutPrefix {
    /// 失焦回调可在键盘锁内运行，只移动本地记录，不调用 Seat。
    pub(super) fn revoke(&mut self) {
        self.retired
            .extend(self.held.drain(..).map(|key| key.code.raw()));
    }

    pub(super) fn retire(&mut self, consumed: &HashSet<u32>) {
        self.retired.extend(consumed.iter().copied());
    }
}

impl NestedCompositor {
    /// 按住同一 Alt 可以继续组成应用快捷键，因此这里只取消单独点按。
    pub(super) fn consume_alt(&mut self) {
        for key in &mut self.alt.held {
            key.consumed = true;
        }
    }

    /// 指针与键盘的焦点可以分开。空白格和别的客户接收的滚动不能让
    /// 当前编辑器单独收到 Alt。属于同一客户的弹窗仍能使用组合操作。
    pub(super) fn forward_pointer_alt(&mut self) {
        if self.alt.held.is_empty() {
            return;
        }
        let pointer = self.seat.get_pointer().and_then(|p| p.current_focus());
        let keyboard = self.seat.get_keyboard().and_then(|k| k.current_focus());
        if pointer
            .zip(keyboard)
            .is_some_and(|(p, k)| p.is_alive() && k.is_alive() && p.id().same_client_as(&k.id()))
        {
            self.forward_alt();
        } else {
            self.consume_alt();
        }
    }

    /// 按原顺序交付再处理应用的键、按钮或滚动。普通文本从不入队。
    pub(super) fn forward_alt(&mut self) {
        self.forward_modifiers(None);
    }

    /// 只有实际应用组合才恢复仍按住的桌面修饰键。单独松开一个未消费的
    /// 修饰键时，保留桌面已用的键，且它们未来生效的时间不得早于本次松键。
    fn forward_modifiers(&mut self, tap_time: Option<u32>) {
        if self.alt.held.is_empty() {
            return;
        }
        let mut held = std::mem::take(&mut self.alt.held);
        held.retain_mut(|key| {
            if let Some(time) = tap_time
                && key.consumed
            {
                key.time = time;
                return true;
            }
            self.dispatch_key(key.code, KeyState::Pressed, key.time);
            false
        });
        self.alt.held = held;
    }

    /// Winit 与 libinput 均已提供 XKB 键码。新一轮同码按下取代可能永远
    /// 不会到达的旧释放，不能让失焦时的快捷键影响下一次正常输入。
    pub(super) fn handle_key_edge(&mut self, code: Keycode, state: KeyState, time: u32) {
        let raw = code.raw();
        if !self.alt.retired.is_empty()
            && self.alt.retired.remove(&raw)
            && state == KeyState::Released
        {
            self.modifiers.update(raw, state);
            return;
        }
        // 新席位可能只见到前一代的释放。也不要让重复按下重放已经交付的 Alt。
        let alt_down = match raw {
            XKB_KEY_ALT_L => Some(self.modifiers.alt_left),
            XKB_KEY_ALT_R => Some(self.modifiers.alt_right),
            _ => None,
        };
        if alt_down == Some(state == KeyState::Pressed) {
            return;
        }
        // 应用已经拿到的按下不能因后来按住 Alt 并重复原键而改归桌面。
        // 只在 Alt 组合的按下路径查询 Seat，普通文本不复制已按键集合。
        if state == KeyState::Pressed
            && self.modifiers.alt()
            && self
                .seat
                .get_keyboard()
                .is_some_and(|keyboard| keyboard.pressed_keys().contains(&code))
        {
            return;
        }
        if self.handle_compositor_shortcut(raw, state) {
            if state == KeyState::Pressed {
                self.consume_alt();
            }
            return;
        }

        if state == KeyState::Pressed {
            // 先松 Alt 后触发键还可能重复按下。其释放已归桌面，不能只送下半对。
            if !self.consumed_shortcuts.is_empty() && self.consumed_shortcuts.contains(&raw) {
                return;
            }
            if (matches!(raw, XKB_KEY_ALT_L | XKB_KEY_ALT_R)
                || (self.modifiers.alt() && !self.alt.held.is_empty() && is_modifier(raw)))
                && self.forwarded_buttons.is_empty()
            {
                if !self.alt.held.iter().any(|key| key.code == code) {
                    // 顶栏或帮助面板仍持有按钮时，新按的 Alt 不应单独唤起底窗菜单。
                    // 入队时就标记，避免先松 Shift 把它提前交付。真实应用组合仍会补发。
                    #[cfg(feature = "smithay-session")]
                    let consumed = alt_down.is_some()
                        && self.desktop.as_ref().is_some_and(|d| !d.pointer_idle());
                    #[cfg(not(feature = "smithay-session"))]
                    let consumed = false;
                    self.alt.held.push(PendingModifier {
                        code,
                        time,
                        consumed,
                    });
                }
                return;
            }
            self.forward_alt();
        } else if !self.alt.held.is_empty() {
            if let Some(i) = self.alt.held.iter().position(|key| key.code == code) {
                if self.alt.held[i].consumed {
                    self.alt.held.remove(i);
                    return;
                }
                self.forward_modifiers(Some(time));
            } else {
                // 更早按下的应用键现在松开，立即送出它的释放。尚未确定归属的
                // 修饰键若随后归应用，逻辑生效时间不早于这条已交付的边沿。
                for key in &mut self.alt.held {
                    key.time = time;
                }
            }
        }
        self.dispatch_key(code, state, time);
    }

    /// 撤销键盘焦点之后再配平 Seat。宿主失焦和 VT 暂停都可能丢掉物理释放。
    /// 走底层 Seat 收尾，不再把这些边沿发给应用或输入法。
    pub(super) fn release_unfocused_keys(&mut self) {
        let time = self.start_time.elapsed().as_millis() as u32;
        if let Some(keyboard) = self.seat.get_keyboard() {
            for code in keyboard.pressed_keys() {
                self.alt.retired.insert(code.raw());
                keyboard.input::<(), _>(
                    self,
                    code,
                    KeyState::Released,
                    SERIAL_COUNTER.next_serial(),
                    time,
                    |_, _, _| FilterResult::Forward,
                );
            }
        }
    }
}
