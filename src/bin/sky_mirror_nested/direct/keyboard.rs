//! 仅压缩独立会话纯键盘的 evdev 队列。只省去按放附带的扫描码。
//! 在已核对的 libinput 1.32 键盘路径中不需要 MSC_SCAN。按放和同步包仍交由 libinput 处理。

use std::{
    collections::HashSet,
    os::fd::{AsRawFd, BorrowedFd, RawFd},
};

use libc::c_ulong as Word;

const EV_SYN: u32 = 0;
const EV_KEY: u32 = 1;
const EV_MSC: u32 = 4;
const EV_LED: u32 = 17;
const EV_REP: u32 = 20;
const MSC_SCAN: Word = 1 << 4;
const BITS: usize = Word::BITS as usize;
type Keys = [Word; libc::KEY_CNT.div_ceil(BITS)];

/// 只接受键盘常用的 SYN / KEY / MSC 事件族，可选 LED、REP。
/// 同一节点上的组合设备、扩展键、媒体键专用设备或未知扫描元数据均保持原样。
fn plain_keyboard(events: Word, misc: Word, keys: &Keys) -> bool {
    const REQUIRED: Word = (1 << EV_SYN) | (1 << EV_KEY) | (1 << EV_MSC);
    const ALLOWED: Word = REQUIRED | (1 << EV_LED) | (1 << EV_REP);
    const BTN_MISC: usize = 0x100;
    let has = |code: u32| keys[code as usize / BITS] & (1 << (code as usize % BITS)) != 0;
    events & REQUIRED == REQUIRED
        && events & !ALLOWED == 0
        && misc == MSC_SCAN
        && keys[BTN_MISC / BITS..].iter().all(|&word| word == 0)
        && super::supports_exit(has)
        // 普通数字、回车、字母、空格。宁可让特殊键盘沿用默认订阅。
        && [2, 11, 28, 30, 44, 57].into_iter().all(has)
}

/// EVIOCGBIT 使用原生 unsigned long 位图。短读不足以排除混合设备。
fn capabilities<const N: usize>(fd: BorrowedFd<'_>, family: u32) -> Option<[Word; N]> {
    debug_assert!(matches!(family, 0 | EV_KEY | EV_MSC));
    let mut bits = [0; N];
    let request = libc::_IOR::<[Word; N]>(b'E' as u32, 0x20 + family);
    // SAFETY: 只传入本模块固定的事件族。请求长度和可写缓冲大小一致，内核同步填充。
    let n = unsafe { libc::ioctl(fd.as_raw_fd(), request, bits.as_mut_ptr()) };
    (n == size_of_val(&bits) as i32).then_some(bits)
}

/// EVIOCGMASK 也需要已初始化的 input_mask。位图只在 ioctl 期间借给内核。
fn misc_mask(fd: BorrowedFd<'_>, set: Option<Word>) -> Option<Word> {
    let mut codes = set.unwrap_or_default();
    let mask = libc::input_mask {
        type_: EV_MSC,
        codes_size: size_of::<Word>() as u32,
        codes_ptr: (&raw mut codes) as u64,
    };
    let request = if set.is_some() {
        libc::_IOW::<libc::input_mask>(b'E' as u32, 0x93)
    } else {
        libc::_IOR::<libc::input_mask>(b'E' as u32, 0x92)
    };
    // SAFETY: 两个请求都只读描述结构。其指向的本地位图可读写且不会在调用期间移动。
    let rc = unsafe { libc::ioctl(fd.as_raw_fd(), request, &raw const mask) };
    (rc == 0).then_some(codes)
}

/// 只处理初始全开的订阅，不更改已存在的局部过滤规则。
fn without_scan(current: Word) -> Option<Word> {
    (current == Word::MAX).then_some(current & !MSC_SCAN)
}

/// 记录本轮 libinput 实际修改过的租约，不复制或接管 libseat 的 fd。
/// dup 共享同一个打开文件。正常归还前若掩码没有再变，恢复原值。
#[derive(Default)]
pub(super) struct KeyboardMasks(HashSet<RawFd>);

impl KeyboardMasks {
    /// 热插拔也走此处。不支持查询、设备刚被撤权等均沿用原有输入路径。
    pub(super) fn install(&mut self, fd: BorrowedFd<'_>) {
        if let Some([events]) = capabilities(fd, 0)
            && let Some([misc]) = capabilities(fd, EV_MSC)
            && let Some(keys) = capabilities(fd, EV_KEY)
            && plain_keyboard(events, misc, &keys)
            && let Some(mask) = misc_mask(fd, None).and_then(without_scan)
            && misc_mask(fd, Some(mask)).is_some()
        {
            self.0.insert(fd.as_raw_fd());
        }
    }

    /// 不论设备是否已拔出，先移除本代记录，避免复用的 fd 编号命中旧租约。
    pub(super) fn restore(&mut self, fd: BorrowedFd<'_>) {
        if self.0.remove(&fd.as_raw_fd()) && misc_mask(fd, None) == Some(!MSC_SCAN) {
            // 设备可能已撤权。恢复失败也必须继续走原来的 libseat 关闭路径。
            let _ = misc_mask(fd, Some(Word::MAX));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plain_typing_keyboard_can_omit_scan_codes() {
        // 准备覆盖退出组合键、字母区和数字区的键盘，模拟能力位图，不打开系统设备。
        let mut keys = [0; libc::KEY_CNT.div_ceil(BITS)];
        for code in 1..=58 {
            keys[code / BITS] |= 1 << (code % BITS);
        }
        let basic = (1 << EV_SYN) | (1 << EV_KEY) | (1 << EV_MSC);
        assert!(plain_keyboard(basic, MSC_SCAN, &keys));
        assert!(plain_keyboard(
            basic | (1 << EV_LED) | (1 << EV_REP),
            MSC_SCAN,
            &keys,
        ));

        // 原有混合设备、其他扫描元数据、扩展键或不完整键盘不得改变。
        for extra in [2, 3, 5, 18, 21] {
            assert!(!plain_keyboard(basic | (1 << extra), MSC_SCAN, &keys));
        }
        assert!(!plain_keyboard(basic, MSC_SCAN | (1 << 5), &keys));
        assert!(!plain_keyboard(basic, 0, &keys));
        let mut mixed = keys;
        mixed[0x100 / BITS] |= 1;
        assert!(!plain_keyboard(basic, MSC_SCAN, &mixed));
        keys[0] &= !(1 << 1);
        assert!(!plain_keyboard(basic, MSC_SCAN, &keys));
    }

    #[test]
    fn the_default_filter_changes_only_msc_scan() {
        // 原来每个按放都入队三条事件。省去扫描码仍须保留所有其他位。
        let reduced = without_scan(Word::MAX).unwrap();
        assert_eq!(Word::MAX ^ reduced, 1 << 4);
        assert_eq!(without_scan(reduced), None);
        assert_eq!(without_scan(Word::MAX ^ 1), None);
    }

    #[test]
    fn unsupported_descriptors_are_still_owned_by_the_caller() {
        use std::os::{fd::AsFd, unix::net::UnixStream};

        // 真实 ioctl 返回不支持时，失败不能变成输入初始化失败或接管调用方的 fd。
        let (fd, _peer) = UnixStream::pair().unwrap();
        let mut masks = KeyboardMasks::default();
        masks.install(fd.as_fd());
        assert!(masks.0.is_empty());
        masks.restore(fd.as_fd());
        fd.peer_addr().unwrap();
    }
}
