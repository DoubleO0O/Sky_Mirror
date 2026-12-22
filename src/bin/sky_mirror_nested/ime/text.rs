//! text-input-v3 和 input-method-v2 的双缓冲边界。先按同一提交的内容类型
//! 决定是否允许输入法，再传上下文。旧预编辑不能跨编辑器、密码框或 VT。
use super::*;

mod choice;
pub(super) use choice::Choice;

/// 一项编辑器资源有独立的 commit 计数；离焦只清空上下文，不能归零这个计数。
pub(super) struct Editor {
    pub(super) object: Text,
    serial: u32,
    /// 只在本轮 enable 后、第一次实质编辑前允许合并 v3 的默认预编辑。
    initial: bool,
    /// 该编辑器最近一次已交付的 v3 批次带有非空预编辑。
    composing: bool,
    pending: Change,
    current: Change,
}

/// 没有更新时沿用已提交的上下文。非法更新在 commit 时撤销旧上下文，
/// 不能把先前的光标位置当作当前字段仍无选区的依据。
#[derive(Clone, Default)]
enum Surrounding {
    #[default]
    Unset,
    Invalid,
    Known(String, u32, u32),
}

type Purpose = (ti::ContentHint, ti::ContentPurpose);

#[derive(Default)]
struct Change {
    enabled: Option<bool>,
    content: Option<Purpose>,
    invalid_content: bool,
    surrounding: Surrounding,
    cause: Option<ti::ChangeCause>,
    cursor: Option<(i32, i32, i32, i32)>,
}

impl Editor {
    pub(super) fn reset(&mut self) {
        self.initial = false;
        self.composing = false;
        self.pending = Change::default();
        self.current = Change::default();
    }

    /// v3 的初始预编辑是空串和两个零偏移。显式发送会让一些客户端建立空的
    /// 组合输入，甚至替换选区。上下文未知、有其它编辑或已开始组合时必须原样转发。
    fn initial_preedit(&self, edits: &Edits) -> bool {
        self.initial && edits.is_clear()
    }
}

impl Change {
    fn sensitive(&self) -> bool {
        self.invalid_content
            || self.content.is_some_and(|(hint, purpose)| {
                hint.intersects(ti::ContentHint::HiddenText | ti::ContentHint::SensitiveData)
                    || matches!(
                        purpose,
                        ti::ContentPurpose::Password | ti::ContentPurpose::Pin
                    )
            })
    }
}

/// 输入法的三种编辑请求属于同一事务，在 commit 前不发给任何应用。
#[derive(Default)]
pub(super) struct Edits {
    pub(super) preedit: Option<(String, i32, i32)>,
    pub(super) commit: Option<String>,
    pub(super) replaced_commit: bool,
    pub(super) delete: Option<(u32, u32)>,
}

impl InputMethod {
    pub(super) fn cursor_rect(&self) -> (i32, i32, i32, i32) {
        self.active
            .as_ref()
            .and_then(|id| self.texts.get(id))
            .and_then(|editor| editor.current.cursor)
            .unwrap_or_default()
    }

    fn done(&mut self) {
        if let Some(method) = &self.method {
            self.serial = self.serial.wrapping_add(1);
            method.done();
        }
    }

    /// 只接受本激活代的服务响应。初始预编辑即使等于 v3 默认值也须结束该批，
    /// 并让显式 preedit 策略知道服务已回应。没有预编辑的空事务仍不算响应。
    pub(super) fn commit_edits(&mut self, serial: u32) -> bool {
        let mut edits = std::mem::take(&mut self.edits);
        let Some(first) = self.activation else {
            return false;
        };
        // 同一激活期内可能已有光标更新在途，按 v2 继续交付。跨入下一代或
        // 超前的 serial 不属于当前编辑器，绝不能写入；差值也适用于 u32 回绕。
        if serial.wrapping_sub(first) > self.serial.wrapping_sub(first) {
            return false;
        }
        let Some(editor) = self.active.as_ref().and_then(|id| self.texts.get_mut(id)) else {
            return false;
        };
        if let Some(choice) = self.choice.take()
            && choice.finish(editor, serial == self.serial && edits.is_clear())
        {
            return true;
        }
        self.choice = editor.take_choice(&mut edits, serial == self.serial);
        editor.composing = matches!(&edits.preedit, Some((value, _, _)) if !value.is_empty());
        if self.choice.is_some() {
            return false;
        }
        let preedit = edits.preedit.is_some();
        let reuse_initial = editor.initial_preedit(&edits);
        if !reuse_initial && (preedit || edits.delete.is_some() || edits.commit.is_some()) {
            editor.initial = false;
        }
        let target = &editor.object;
        if let Some((before, after)) = edits.delete {
            target.delete_surrounding_text(before, after);
        }
        if let Some(value) = edits.commit {
            target.commit_string(Some(value));
        }
        if !reuse_initial && let Some((value, start, end)) = edits.preedit {
            target.preedit_string(Some(value), start, end);
        }
        target.done(editor.serial);
        preedit
    }
}

impl NestedCompositor {
    /// 先撤下可见候选和本代键盘通路，随后才允许激活下一编辑器。
    pub(super) fn deactivate_method(&mut self) {
        self.ime.finish_choice();
        if let Some(id) = &self.ime.active
            && let Some(editor) = self.ime.texts.get_mut(id)
        {
            editor.composing = false;
        }
        self.ime.edits = Edits::default();
        self.balance_ime_keys();
        self.ime.keys.revoke();
        if let Some(candidate) = &mut self.ime.popup
            && candidate.hide()
        {
            self.needs_redraw = true;
            self.sync_pointer_focus();
        }
        if self.ime.activation.take().is_some() {
            // 同一表面也会禁用、切换字段或变为敏感输入，未必发生键盘 leave。
            // 服务断连时 method 可能已经消失，仍须收回未送达的修饰前缀。
            self.alt.revoke();
            if let Some(method) = &self.ime.method {
                method.deactivate();
                self.ime.done();
            }
        }
    }

    pub(super) fn end_editing(&mut self) {
        self.deactivate_method();
        if let Some(id) = self.ime.active.take()
            && let Some(editor) = self.ime.texts.get_mut(&id)
        {
            editor.reset();
        }
    }

    pub(super) fn update_method(&mut self, force: bool) {
        let Some(id) = &self.ime.active else { return };
        let Some(editor) = self.ime.texts.get_mut(id) else {
            return;
        };
        let Some(method) = &self.ime.method else {
            return;
        };
        if editor.current.sensitive() {
            // 敏感属性即使在同一提交的 surrounding 之后到达，也不能泄露文本。
            editor.current.surrounding = Surrounding::Unset;
            self.deactivate_method();
            return;
        }
        let activate = self.ime.activation.is_none();
        if activate {
            // 新获授权的编辑器不能继承启用之前的键，普通光标和上下文更新不换代。
            self.alt.revoke();
            method.activate();
            self.ime.activation = Some(self.ime.serial.wrapping_add(1));
        }
        let changes = if force || activate {
            &editor.current
        } else {
            &editor.pending
        };
        if let Surrounding::Known(text, cursor, anchor) = &changes.surrounding {
            method.surrounding_text(text.clone(), *cursor, *anchor);
        }
        if let Some(cause) = changes.cause {
            method.text_change_cause(cause);
        }
        if let Some((hint, purpose)) = changes.content {
            method.content_type(hint, purpose);
        }
        self.ime.done();
        if activate {
            self.ime.keys.begin_activation(self.ime.start_policy);
            self.sync_ime_modifiers();
        }
        self.position_candidate();
    }

    fn commit_text(&mut self, id: ObjectId) {
        if self.ime.active.as_ref().is_some_and(|active| active != &id) {
            // 同一席位同时只允许一个活跃文本对象，非拥有者的 disable 也不得抢占。
            self.ime.texts.get_mut(&id).unwrap().pending = Change::default();
            return;
        }
        let enable = self.ime.texts[&id].pending.enabled;
        // 同一焦点主动结束旧一轮编辑，普通输入还属于原应用。
        // 失焦、隐藏及席位撤销不走这个入口，绝不能转投别的窗口。
        // 同一表面也可能已经切到密码框。先检查整批属性，不能把上个字段
        // 的未交付文本转投新字段。随后 deactivate 会吸收尚未配对的释放。
        if enable.is_some()
            && self.ime.active.as_ref() == Some(&id)
            && !self.ime.texts[&id].pending.sensitive()
        {
            self.forward_unclaimed_keys();
        }
        if enable == Some(false) {
            self.end_editing();
            self.ime.texts.get_mut(&id).unwrap().reset();
            return;
        }
        if enable == Some(true) {
            self.deactivate_method();
            self.ime.active = Some(id.clone());
        } else if self.ime.active.is_none() {
            self.ime.texts.get_mut(&id).unwrap().pending = Change::default();
            return;
        }
        let editor = self.ime.texts.get_mut(&id).unwrap();
        if enable == Some(true) {
            editor.current = Change::default();
            editor.initial = true;
        }
        let pending = &editor.pending;
        let current = &mut editor.current;
        if pending.content.is_some() || pending.invalid_content {
            current.content = pending.content;
            current.invalid_content = pending.invalid_content;
        }
        if !matches!(pending.surrounding, Surrounding::Unset) {
            current.surrounding.clone_from(&pending.surrounding);
        }
        if pending.cursor.is_some() {
            current.cursor = pending.cursor;
        }
        current.cause = pending.cause;
        if editor.current.sensitive() {
            editor.current.surrounding = Surrounding::Unset;
        }
        // 预编辑的初值不依赖正文是否为空。浏览器重新聚焦时即使还有选中内容，
        // 也可能只报告选区起点。此时多发空预编辑会替换那段文字。
        // 一旦应用明确报告选区、上下文失效或发生实质编辑，本轮不再复用初值。
        editor.initial &= matches!(&editor.current.surrounding, Surrounding::Known(_, cursor, anchor) if cursor == anchor);
        self.update_method(false);
        self.ime.texts.get_mut(&id).unwrap().pending = Change::default();
    }
}

impl GlobalDispatch<TextManager, ()> for NestedCompositor {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<TextManager>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(resource, ());
    }
}

impl Dispatch<TextManager, ()> for NestedCompositor {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &TextManager,
        request: text_manager::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let text_manager::Request::GetTextInput { id, seat } = request {
            state.ime.finish_choice();
            let object = init.init(id, ());
            if !state.seat.owns(&seat) || state.ime.channel.is_none() {
                return;
            }
            if let Some(focus) = &state.ime.focus
                && object.id().same_client_as(&focus.id())
                && focus.is_alive()
            {
                object.enter(focus);
            }
            state.ime.texts.insert(
                object.id(),
                Editor {
                    object,
                    serial: 0,
                    initial: false,
                    composing: false,
                    pending: Change::default(),
                    current: Change::default(),
                },
            );
        }
    }
}

impl Dispatch<Text, ()> for NestedCompositor {
    fn request(
        state: &mut Self,
        _: &Client,
        object: &Text,
        request: ti::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        state.ime.finish_choice();
        let Some(editor) = state.ime.texts.get_mut(&object.id()) else {
            return;
        };
        if matches!(request, ti::Request::Commit) {
            editor.serial = editor.serial.wrapping_add(1);
        }
        if !state
            .ime
            .focus
            .as_ref()
            .is_some_and(|s| s.is_alive() && object.id().same_client_as(&s.id()))
        {
            return;
        }
        let pending = &mut editor.pending;
        match request {
            ti::Request::Enable | ti::Request::Disable => {
                *pending = Change {
                    enabled: Some(matches!(request, ti::Request::Enable)),
                    ..Default::default()
                };
            }
            ti::Request::SetContentType { hint, purpose } => {
                pending.content = match (hint, purpose) {
                    (WEnum::Value(hint), WEnum::Value(purpose)) => Some((hint, purpose)),
                    _ => None,
                };
                pending.invalid_content = pending.content.is_none();
            }
            ti::Request::SetTextChangeCause {
                cause: WEnum::Value(cause),
            } => pending.cause = Some(cause),
            ti::Request::SetCursorRectangle {
                x,
                y,
                width,
                height,
            } => pending.cursor = Some((x, y, width, height)),
            ti::Request::SetSurroundingText {
                text,
                cursor,
                anchor,
            } => {
                // v3 用 UTF-8 字节偏移。越界或位于码点中段的下标不能强转后透传。
                pending.surrounding = if text.len() <= 4000
                    && text.is_char_boundary(cursor as usize)
                    && text.is_char_boundary(anchor as usize)
                {
                    Surrounding::Known(text, cursor as u32, anchor as u32)
                } else {
                    Surrounding::Invalid
                };
            }
            ti::Request::Commit => state.commit_text(object.id()),
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: WlClientId, object: &Text, _: &()) {
        state.ime.finish_choice();
        if state.ime.active.as_ref() == Some(&object.id()) {
            // 文本对象可能比 wl_keyboard 更早退出。只允许回退给仍存活的原焦点。
            state.forward_unclaimed_keys();
            state.end_editing();
        }
        state.ime.texts.remove(&object.id());
    }
}
