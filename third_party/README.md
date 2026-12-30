# Smithay 0.7.0 维护说明

本仓库为 W05 的断连清理和菜单结束时的指针交接提供两个独立补丁。Nested 负责确认连接、抓取和输入归属。

## 来源与复核

- [上游 Smithay](https://github.com/Smithay/smithay) 的 [crates.io 0.7.0 发布包](https://static.crates.io/crates/smithay/smithay-0.7.0.crate)，包内 `.cargo_vcs_info.json` 记录上游提交 `a166cf4c94b5aedc332a65aa1dd753e8148829c3`。以发布包为准。
- 原包 SHA-256 为 `740cea6927892bc182d5bf70c8f79806c8bc9f68f2fb96e55a30be171b63af98`。保留 [MIT 许可与版权](smithay-0.7.0/LICENSE.txt)。
- 本地原包提交 `3d458fd244c88077e096829fefe2f3fdaf522c86` 在 `third_party/smithay-0.7.0/` 保留全部 270 个文件，包括隐藏文件、上游忽略的 `Cargo.lock` 与唯一可执行文件 `compile_wlcs.sh`。逐项比较归档成员与 `git ls-tree -r` 的路径、模式及 `git cat-file blob` 的原始字节，避免检出时换行转换影响判断。
- [src/input/pointer/mod.rs](smithay-0.7.0/src/input/pointer/mod.rs) 在原包末尾追加 W05 的 131 行和菜单交接的 57 行。W05 单独应用后 Git 文件内容 SHA-256 为 `51655c30a86a5713d9f553341e7ceb03934f217fcced2f0608d563f4def20cdc`，叠加菜单交接后为 `09f9a2299047f7e76e9dbeef6dce811b6fe0a74dd39a488111284f5c35268f93`。
- 菜单交接还在 [src/input/pointer/grab.rs](smithay-0.7.0/src/input/pointer/grab.rs) 新增 7 行。Git 文件内容 SHA-256 为 `0a04b269866bb8ac102cbc8c3989cd0cf7847119d0ff1eb97389b6a209557122`。相对原包只有以上两处差异，清单、锁文件、既有签名、字段可见性和抓取分发均保持原样。
- 根 `Cargo.toml` 通过 `[patch.crates-io]` 指向 `third_party/smithay-0.7.0`，仅 `smithay-linux` 增开 `smithay/wayland-backend`。根 `Cargo.lock` 仅移除 Smithay 的 registry 来源和校验值，并为它增加已锁定的 `wayland-backend` 依赖边。没有增包或升级版本。构建以根锁为准。

## 调用契约

`ClickGrab::new(start_data)` 仅包装已有的 `GrabStartData`。当末级菜单角色退出且实际收件面仍持有效按下时，Nested 用独立按下的原序号和原点安装隐式抓取，保留指焦及有效在握键。构造函数不取号、不发送事件，也不核实输入归属。受控协议回归见 `linux_nested::protocol_tests::menu_press`。

`PointerHandle::discard_pressed_button::<G>(serial, expected, button)` 限至少两键。调用方先核实末级菜单退出、原开菜单键已失效且剩余键同属一个有效面。`discard_revoked_popup_button` 仅在同时开启 `desktop` 和 `wayland_frontend` 时提供，固定核验 `PopupPointerGrab` 并允许移除末键。此入口只用于已确认的收件面卸载、解映或角色销毁，或收到宿主真实放键时，原面已失焦且当前同客另一窗口的未抓弹窗无权接收该键。单纯离开原面不触发清理。

两入口必须在指针锁外调用。单次加锁核验活动抓取类型和原号、完整有序按键快照、全表无重复及目标键存在。成功只移除指定键，由调用方同步本地表。失败返回 `false` 且不写入。两者均不调用回调，不改变焦点或抓取，不生成按放或帧。

上游的待恢复焦点由指针内部持有。只清当前目标会留下抓取结束后恢复旧目标的可能。以下接口均位于 `smithay::input::pointer`，需要 `wayland_frontend`。

| 接口 | 调用方可以依赖的行为 |
| --- | --- |
| `supports_disconnected_focus()` | 比较合并特性后的服务端 `ObjectId` 与 Rust 服务端类型。缺少可选的 `wayland-backend` 或选中系统服务端时返回 `false`。 |
| `PointerHandle::try_matches_grab::<G>(serial)` | 非阻塞核实活动抓取的类型与原序号，不调用抓取回调。锁错误和不匹配分别返回 `Err` 与 `Ok(false)`。 |
| `PointerHandle::invalidate_disconnected_focus(anchor)` | 限 `WlSurface` 焦点。分别核对当前、待恢复目标与锚点是否同一连接代。只清匹配项，随当前目标清除进入序号，保留异主目标、抓取及按键状态，不派发事件。 |
| `FocusRemoval` | 成功回执的 `current`、`pending`、`enter` 分别报告实际清除项。全假表示本次无需清理。 |
| `FocusRefusal` | 写前拒绝原因。仅 `Busy` 可在锁外重新核实身份后有限重试。`Poisoned`、`NullId`、`EnterWithoutFocus`、`UnsupportedBackend` 必须向上传递。 |

**调用方负责证明身份。** 一个 Display 独占同一 Seat。调用方须在锁外确认原始锚点和所有焦点来自同一 Display，且锚点所属的完整客户代已经离表。资源死亡、协议数字 ID、PID 或槽号均不足以证明离表。原语无法自行验证这些前提。禁止跨 Display 比对。

当前锁定的 `wayland-backend` 0.3.15 的 Rust 服务端按完整客户身份比较，系统服务端在对象死亡后会判为不匹配。即使下游只通过特性合并开启 `server_system` 或 Smithay `use_system_lib`，清理入口也会在写前返回 `UnsupportedBackend`。单独的 `client_system` 不触发该限制。后续接入 W05 的 Nested 必须先检查支持性，不支持时在启动阶段明确拒绝。

清理依次尝试获取指针内部锁、`last_enter` 锁，全部检查通过后才写入，解锁后释放旧目标。这个保证限于该次指针操作。键盘查询仍可能阻塞，调用方须避开持锁回调。撤权失败不得继续删除或保存，已发生的其他写入不会自动回滚。正常恢复由调用方在复核身份后协调焦点、命中和布局。

## 回归与升级

在干净的 Linux 检出中使用独立空目标目录，给 `TMPDIR` 和 `XDG_RUNTIME_DIR` 分配短路径、权限 0700 的私有目录。缓存完整时，给 `metadata`、`tree`、`check`、`build` 和 `test` 加上 `--offline`。核实 metadata 里 Smithay 只有一个版本、`source` 为空、清单位于本仓库，默认及 probe 的实际构建图均不启用 Smithay。

```sh
set -eu
cargo fmt --check
cargo metadata --format-version 1 --locked --features smithay-linux
cargo tree --locked --features smithay-linux -e features -i wayland-backend
for feature in default smithay-probe smithay-linux; do
    cargo check --locked --features "$feature" --bins
    cargo build --locked --features "$feature" --bins
    cargo test --locked --features "$feature"
done
git diff --exit-code -- Cargo.lock
```

核对 Linux 测试中 Nested 和协议用例的注册、执行、忽略与首个失败。另用独立消费者覆盖仅开前端、Rust 服务端和下游切换系统服务端，验证实际 EOF 后的非空焦点、异主保留、原抓取、重复清理与拒绝路径。W05 接入后再验证启动拒绝、写前忙重试、写后停止和断连后的实际输入恢复。保留失败记录，另跑干净 CI 与独立验收。

升级时先核新发布包的摘要、许可、文件模式和上游修复。独立提交新原包，再逐项判断补丁是否仍必要，复核服务端身份语义、锁顺序与调用方，更新根路径及锁并重跑上述回归。审查锁差异，避免携带无关更新。

## 切回官方依赖

单独回退菜单交接时，同步撤回 Nested 的调用和相应测试、grab.rs 的 7 行及 mod.rs 尾部的 57 行。保留 W05 的指针 API 和依赖接线，核对还原后的 mod.rs 摘要。

若已接入 W05，先把调用方迁到等价 API，或同步回退相关调用方。先撤销本地补丁提交，恢复根清单及根锁的官方来源、校验值和依赖边，再撤销原包提交。存在后续依赖变更时逐项还原，避免覆盖其他锁定版本。用 `cargo metadata --locked --format-version 1 --features smithay-linux` 确认回到 crates.io，复核构建、协议回归与断连行为。
