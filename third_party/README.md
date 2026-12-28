# Smithay 0.7.0 维护说明

本仓库为 W05 的断连清理提供指针 API。此补丁只改依赖及其接线，未修改 Nested、Core 或事件循环。现有 Nested 不会因此自动拒绝启动或执行撤权。

## 来源与复核

- [上游 Smithay](https://github.com/Smithay/smithay) 的 [crates.io 0.7.0 发布包](https://static.crates.io/crates/smithay/smithay-0.7.0.crate)，包内 `.cargo_vcs_info.json` 记录上游提交 `a166cf4c94b5aedc332a65aa1dd753e8148829c3`。以发布包为准。
- 原包 SHA-256 为 `740cea6927892bc182d5bf70c8f79806c8bc9f68f2fb96e55a30be171b63af98`。保留 [MIT 许可与版权](smithay-0.7.0/LICENSE.txt)。
- 本地原包提交 `3d458fd244c88077e096829fefe2f3fdaf522c86` 在 `third_party/smithay-0.7.0/` 保留全部 270 个文件，包括隐藏文件、上游忽略的 `Cargo.lock` 与唯一可执行文件 `compile_wlcs.sh`。逐项比较归档成员与 `git ls-tree -r` 的路径、模式及 `git cat-file blob` 的原始字节，避免检出时换行转换影响判断。
- 包内仅 [src/input/pointer/mod.rs](smithay-0.7.0/src/input/pointer/mod.rs) 末尾新增 131 行。当前补丁结果的 Git 文件内容 SHA-256 为 `51655c30a86a5713d9f553341e7ceb03934f217fcced2f0608d563f4def20cdc`。包内清单、锁文件、既有签名和结构布局保持原样。
- 根 `Cargo.toml` 通过 `[patch.crates-io]` 指向 `third_party/smithay-0.7.0`，仅 `smithay-linux` 增开 `smithay/wayland-backend`。根 `Cargo.lock` 仅移除 Smithay 的 registry 来源和校验值，并为它增加已锁定的 `wayland-backend` 依赖边。没有增包或升级版本。构建以根锁为准。

## 调用契约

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

若已接入 W05，先把调用方迁到等价 API，或同步回退相关调用方。先撤销本地补丁提交，恢复根清单及根锁的官方来源、校验值和依赖边，再撤销原包提交。存在后续依赖变更时逐项还原，避免覆盖其他锁定版本。用 `cargo metadata --locked --format-version 1 --features smithay-linux` 确认回到 crates.io，复核构建、协议回归与断连行为。
