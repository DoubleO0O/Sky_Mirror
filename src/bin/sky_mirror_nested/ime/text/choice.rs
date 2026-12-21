//! 一次服务分发中，部分输入法先独立上屏，紧接着提交空预编辑。
//! 若在两者之间结束 v3 批次，编辑器会把空状态当作新一轮组合。
//! 只暂存一笔已通过授权和序号检查的完整上屏，绝不等待下一次分发。
use super::*;

/// 直接绑定接收资源及其原序号。即使失焦或有新编辑器，也不能重新查找目标。
pub(in super::super) struct Choice {
    target: Text,
    serial: u32,
    value: String,
}

impl Choice {
    fn deliver(self, clear: bool) {
        if !self.target.is_alive() {
            return;
        }
        self.target.commit_string(Some(self.value));
        if clear {
            self.target.preedit_string(Some(String::new()), 0, 0);
        }
        self.target.done(self.serial);
    }
}

impl InputMethod {
    /// 当前唯一合法的后继是一次显式清空及其同序号 commit。
    /// 任何其它请求都先结束旧事务，重复 setter 仍由原双缓冲逻辑处理。
    pub(in super::super) fn before_edit(&mut self, request: &im::Request, authorized: bool) {
        if self.choice.is_none() {
            return;
        }
        let adjacent = match request {
            im::Request::SetPreeditString {
                text,
                cursor_begin: 0,
                cursor_end: 0,
            } => text.is_empty() && self.edits.preedit.is_none(),
            im::Request::Commit { serial } => *serial == self.serial && self.edits.is_clear(),
            _ => false,
        };
        if !authorized || !adjacent {
            self.finish_choice();
        }
    }

    /// 未配对、撤销或分发出错时仍按接收顺序交付先前已接受的上屏。
    pub(in crate::linux_nested) fn finish_choice(&mut self) {
        if let Some(choice) = self.choice.take() {
            choice.deliver(false);
        }
    }
}

impl Editor {
    /// 同一激活代内，应用可以在预编辑期间更新光标。上屏和清空两笔必须
    /// 都使用最新服务序号，且应用明确给出无选区的上下文。
    pub(super) fn take_choice(&self, edits: &mut Edits, current: bool) -> Option<Choice> {
        if !self.composing
            || !current
            || edits.preedit.is_some()
            || edits.delete.is_some()
            || edits.replaced_commit
            || !matches!(&self.current.surrounding, Surrounding::Known(_, c, a) if c == a)
            || !matches!(&self.pending.surrounding, Surrounding::Unset)
            || self.pending.enabled.is_some()
            || self.pending.content.is_some()
            || self.pending.invalid_content
            || edits.commit.as_ref().is_none_or(String::is_empty)
        {
            return None;
        }
        Some(Choice {
            target: self.object.clone(),
            serial: self.serial,
            value: edits.commit.take()?,
        })
    }
}

impl Edits {
    pub(super) fn is_clear(&self) -> bool {
        self.delete.is_none()
            && self.commit.is_none()
            && matches!(&self.preedit, Some((text, 0, 0)) if text.is_empty())
    }
}

impl Choice {
    /// 调用方保证没有跨越激活、方法、文本或焦点边界。再次核对实际接收对象，
    /// 保留显式清空以及原来的第二个 done，两个确认都使用收到上屏时的编辑器序号。
    pub(super) fn finish(self, editor: &Editor, clear: bool) -> bool {
        let paired = clear && self.target == editor.object && self.serial == editor.serial;
        self.deliver(paired);
        if paired {
            editor.object.done(editor.serial);
        }
        paired
    }
}
