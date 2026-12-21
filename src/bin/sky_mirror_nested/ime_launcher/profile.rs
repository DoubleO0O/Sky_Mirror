//! 独立登录只在启动时读取一次固定服务名称。此文件不能指定可执行路径、
//! 追加参数或触发命令解释，也不会让普通 Wayland 连接获得输入法权限。
use super::StartPolicy;
use smithay::reexports::rustix::{
    fs::{Mode, OFlags, open, openat},
    io::Errno,
    process::geteuid,
};
use std::{
    fs::File,
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::Path,
    process::Command,
};

/// 检查已打开的对象，不在检查后按路径重新打开。目录和选择文件都须由本用户
/// 持有，不能让同组或其他账户通过替换条目来决定专线交给谁。
fn check_owner(file: &File, directory: bool) -> io::Result<()> {
    let meta = file.metadata()?;
    let valid = if directory {
        meta.is_dir()
    } else {
        meta.is_file() && meta.nlink() == 1
    };
    if !valid || meta.uid() != geteuid().as_raw() || meta.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "输入法配置目录或文件的类型、归属或权限不符合要求",
        ));
    }
    Ok(())
}

/// 配置缺失即保持关闭。只允许准确的单值和可选行尾，损坏或越界不能降级到其他配置。
pub(super) fn select(directory: &Path) -> io::Result<Option<(Command, StartPolicy)>> {
    if !directory.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "独立会话输入法要求绝对配置目录",
        ));
    }
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let parent = match open(directory, flags | OFlags::DIRECTORY, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT) => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    check_owner(&parent, true)?;
    // 只在已核对的目录中打开单一文件。即使遇到管道也不能挂住登录，禁止取得控制终端。
    let file = match openat(
        &parent,
        "input-method",
        flags | OFlags::NOCTTY,
        Mode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT) => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    check_owner(&file, false)?;
    let mut bytes = Vec::new();
    // 最长合法值连 CRLF 也小于读取上限，超长前缀不可能误当成完整名称。
    file.take(16).read_to_end(&mut bytes)?;
    let value = bytes
        .strip_suffix(b"\r\n")
        .or_else(|| bytes.strip_suffix(b"\n"))
        .unwrap_or(&bytes);
    let (program, arg, policy) = match value {
        b"off" => return Ok(None),
        b"fcitx5" => ("/usr/bin/fcitx5", "-D", StartPolicy::Grab),
        b"ibus" => (
            "/usr/lib/ibus/ibus-ui-gtk3",
            "--enable-wayland-im",
            StartPolicy::Preedit,
        ),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "input-method 只接受 fcitx5、ibus 或 off",
            ));
        }
    };
    let mut command = Command::new(program);
    command.arg(arg);
    Ok(Some((command, policy)))
}
