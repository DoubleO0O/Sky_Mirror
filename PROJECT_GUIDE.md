# Sky Mirror 项目指南

> 当前真值入口。动态代码基线以 Git 的当前 HEAD 与 CI 为准；本指南按 Ubuntu 26.04.1 环境整理。
> 历史演进与旧文档来源见 PROJECT_HISTORY.md；代理工程约束以 AGENTS.md 为准。

本文件是 Sky Mirror 的唯一项目主入口。后续项目说明、提交说明、当前状态和未来改动规划优先集中写入本文件；PROJECT_HISTORY.md 仅作为不可丢失的历史证据、旧文档来源映射与演进背景，不承担日常主入口职责。

## 1. 项目定位

Sky Mirror 是使用 Rust 与 Smithay 构建的 Linux Wayland 合成器／窗口管理器项目。workspace 表达工作空间，固定 slot 表达平面位置，stack 表达同一位置中的深度。纯数据 Core 由多个入口复用。默认示例、有限批次的协议验证和可交互的 `sky_mirror_nested` 各有独立的运行边界。

当前仓库只有一个 binary package，版本 0.1.0，使用 Rust 2024 edition。已有供 Arch 测试来宾使用的本地打包脚本和 Wayland 会话文件。当前仍是开发候选版，没有稳定发行包、配置格式或兼容性承诺。

## 2. 真实性分级

阅读代码、报告和测试时必须使用以下分级，不能从局部证据外推产品能力：

- production fact：真实路径已经连接，资源、生命周期和失败语义在该窄范围内成立。
- controlled proof：受控测试环境中的真实或半真实证明，只覆盖明确测试的链路。
- callback observation：只证明回调被观察到，不证明后续状态或业务结果完成。
- report、descriptor、readiness：纯数据描述、决策或准备条件，不代表动作发生。
- skeleton：结构、接口或 owner 位置存在，但关键资源或执行仍未接通。
- mock：替身行为，只能证明调用契约或编排。
- unimplemented：目标能力尚无实现。

MockRenderer、DummyRenderer、InputSimulator、source guard、回调计数、报告字段、编译通过、单元测试绿色和 CI 绿色都不能称为 production compositor 能力。

## 3. 当前真实能力

### 交互式 Nested 入口

可选原生输入法的启动约定见 [RUN_NESTED.md](RUN_NESTED.md)。专用连接持有输入法与虚拟键盘权限。普通程序只能为当前文本焦点提交编辑状态。键盘路由、预编辑、候选窗和回送按键由 Linux 入口管理，Core 不保存协议资源。执行 `cargo test --locked --features smithay-session --bin sky_mirror_nested protocol_tests::ime` 可复核同代响应、失焦、按放配对、点击顺序和敏感字段撤权。该组属于 controlled proof，不能代替外部引擎、真实应用、VT 或设备突发输入的验收。

输入法可以消费切换键，只回送修饰状态。当前抓取中，已交付的按下可由对应设备确认的真实松键配平。按键与修饰历史各保留至多 4096 条，只有该代已抓取的边沿能用于回送。多台虚拟键盘的确认按物理顺序交付，失焦或设备撤销后不能沿用旧确认。某台虚拟键盘销毁或键图失效时，按应用实收的按下配平松键，并保留其他设备尚未确认的释放顺序。已显式回送松键但尚未回送掩码的情形，只同步已交付释放对应的状态。仅被输入法消费的边沿不能充当这份凭据。`exchange::returns::modifier_ack` 用真实协议连接与模拟服务验证这些条件。它不证明实际引擎时延或设备突发输入完整性。

输入法仍在申请键盘时，点击另一可见格会先把已配平、从未交给输入法的普通按键按原序送给旧编辑器，再切换焦点。仍按住的键不会随新窗口的 `enter` 送出，之后的松键由撤权记录接收。如果原焦点不再有权收键，则按完整原序取消交接。`exchange::activation::pointer::cross_slot` 与 `exchange::activation::slot_click_revoke` 分别验证跨窗点击和模拟拒绝交付。它们不覆盖实际输入法的响应时间或设备队列溢出。

快捷键切格、翻卡和通过快捷键或顶栏切换布局时，先由 Core 确定最终可见焦点。只有焦点确实改变，才在原窗口收到键盘 `leave` 前按相同规则结算。仍聚焦原窗口时，已暂存的按放继续等待输入法接手。常规布局同步、宿主失焦、销毁和席位暂停不触发这条路径。快捷键与顶栏分屏的协议测试属于受控验证，尚不能证明真实输入引擎在所有切换时序下的行为。

旧抓取留下的普通键松开时，合成器会消费这次松开。若物理修饰状态没有变化，合成器不再把当前物理掩码发送给编辑器，以免越过新抓取尚未回送的 Shift。`revoked_modifiers` 和 `revoked_text_release` 覆盖旧键松开、同码再按和继承 Alt 的受控协议场景。旧 Alt 松开与新 Shift 等待回送同时发生时仍须单独验证。

独立登录支持在布局文件旁用 [input-method](packaging/arch/README.md#在独立登录中选择中文输入法) 显式选择 Fcitx5 或 IBus。配置只选择固定前台程序和首次激活策略，不能写命令行。默认关闭，显式环境路径仍优先。Nested 不读取独立登录预设。`ime_launcher::profile_tests` 只验证选择、文件边界和启动参数。登录器、引擎和真实应用须分别实测。

编辑器本次启用以来，若每次生效的上下文都有效、光标与锚点相同，且输入法尚未发起实质编辑，单独的空串预编辑和零光标等于 text-input-v3 初值。即使正文非空，也只发送本批 `done` 并保留启动应答。浏览器重新获得焦点时可能只报告选区起点，多发一次空预编辑会替换实际选中文字。应用已明确报告选区、上下文未知或无效，或已有提交、删除、隐藏光标、真实预编辑及取消时，仍转发显式编辑。受控协议回归入口为 `exchange::activation::initial`。浏览器的全选、部分选中、未选中和真实取消须分别核对最终文字。

选词上屏后，部分输入法紧接着单独清空预编辑。对于已有非空预编辑、明确无选区的当前编辑器，若同次服务端分发内的两笔编辑相邻且均使用最新序号，合成器会把显式清空放进上屏批次，仍发送两次 `done`。遇到其它编辑、失焦或分发结束，已接受的正文只交给原资源。分开发送的请求仍可产生独立组合事件。可用 `exchange::activation::initial::choice` 复核双端协议和撤权边界。

在已运行的 Linux 图形会话中执行 `cargo run --locked --features smithay-linux --bin sky_mirror_nested`。按 [RUN_NESTED.md](RUN_NESTED.md) 将测试客户端连接到启动时打印的专用 Wayland socket。关闭宿主窗口会尝试保存布局，宿主断连、事件分发和保存失败会向调用方报告非零退出状态。

WSLg 和 Arch 虚拟机的受控验证覆盖了多个独立终端、窗口高亮和键盘实际接收者。分屏只显示前两格。新焦点可见时使用它，否则保留仍可见的旧目标，再按布局顺序回退。没有可见窗口时撤销键盘焦点。切换布局也会重新命中静止指针。可用 `cargo test --locked --features smithay-linux --bin sky_mirror_nested linux_nested::protocol_tests` 复核协议分发。截图与真实客户端收键仍需在图形会话里同时确认。

在按住鼠标期间，合成器保留原窗口的隐式抓取。顶层关闭、弹窗角色销毁或弹窗不再映射时，撤销相应抓取并按当前布局重新命中指针。普通松开、拖放结束及原窗口关闭各有独立的协议测试。可用 `cargo test --locked --features smithay-session --bin sky_mirror_nested protocol_tests::click_grab` 检查。这些受控测试使用真实客户端连接，顶层图像接受由测试模拟。

该入口使用 Winit 宿主窗口、GLES 和独立的 Wayland 监听器。输入、连接与客户端请求可以唤醒事件循环。动画以 60 Hz 为目标，帧回调在成功提交后发送。下文的 R2、有限批次驱动和默认 main 的限制各自适用于对应入口。上述证据属于 controlled proof，未覆盖物理显卡、屏幕实际呈现时刻或长时间桌面可靠性。

Nested 和独立会话都先区分桌面快捷键、应用组合键与单独点按。未交付的 Alt 前缀等到组合动作或松键时决定归属，不使用固定延时。桌面操作不能让编辑器只收到 Alt 按放，应用组合仍按顺序交付。焦点切换撤销旧前缀，宿主失焦或席位暂停时清理已按键。普通字符不进入前缀队列。

启用原生输入法后，编辑器重新激活、有效抓取交接、已授权虚拟键盘撤销或键图失效时，未交付的 Alt 不能跨过收键归属的变化。无效设备、未聚焦的编辑器和单纯移动光标不能取消已有组合。用 `protocol_tests::ime::exchange::alt_prefix` 过滤同一组受控协议测试。

独立会话中，顶栏或帮助遮罩接管点击时，已按下的修饰键归本次桌面操作。此后新按的 Shift 不因松开鼠标而丢失。点击期间按下的 Alt 不会单独传给底窗，仍可参与后续应用组合键。受控协议测试覆盖鼠标与左右 Alt、Shift 的不同释放顺序。

用 `cargo test --locked --features smithay-session --bin sky_mirror_nested -- protocol_tests::alt_shortcuts` 运行受控协议回归。用例核对客户端实际收到的按键、修饰状态与指针事件，图像接受使用测试替身。浏览器菜单、真实设备突发完整性和 VT 往返仍需独立验收。

宿主可能分批发送布局快捷键和紧随的普通按键。Nested 在首批事件后仍需运行且动画即将绘制首帧时，先刷出已有客户端消息，再以零超时额外分发一次就绪事件。任一批次收到正常关闭请求时，退出前会尝试刷出同批排队的按键等事件，不再绘制。刷出成功不能证明客户端已处理或画面已更新。

用 `cargo test --locked --features smithay-linux --bin sky_mirror_nested -- nested_close_flushes_the_last_key_release nested_animation_handles_the_next_ready_input_before_paint` 可检查首批关闭、动画第二批关闭、隐藏第三窗后的收键目标和分发错误。两项测试通过真实 Wayland 客户端核对按下与释放，宿主事件由测试驱动。

Nested 成功提交首个获得焦点的单一顶层后，可能同时收到宿主重绘请求和同一顶层的空提交。若没有新缓冲、损伤、几何变化或待处理的帧回调，这类重复绘制可以合并。期限从首次提交起固定为一个帧间隔。到期时若仍有请求未被新提交覆盖，就补画一次。新的内容、其他顶层和待处理的回调仍走正常绘制路径。这里的期限只约束合并请求，不保证实际呈现时间。

### 单输出独立会话候选

`smithay-session` 在交互式程序中增加显式 `--session`。登录器启动的普通用户进程通过 libseat 获取设备，使用 libinput 接收键鼠。GLES 在离屏目标绘制场景，再将像素拷贝到 DRM/KMS 扫描缓冲。两种入口共享 Core、窗口映射、按键分发、菜单、布局和绘制。直接会话以 KMS 接受的提交建立回调批次，收到对应完成事件后才交付。暂停后清理焦点和旧输入，在原连接器重新获权后重建扫描缓冲。

Arch 来宾上的受控验证已覆盖 SDDM 选择独立会话、启动 foot 和 Thunar、鼠标菜单操作、用快捷键切换窗口布局、正常注销、切回 Sway 及单包卸载。早期候选曾在切换 VT 时异常退出，GTK 窗口也曾出现阴影偏移和边缘截断。每个待安装版本仍需按 [Arch 验收步骤](packaging/arch/README.md) 复查这些行为。此处的证据属于 controlled proof，不覆盖物理显示器、锁屏、挂起和长期运行。

独立会话通过 `cursor-shape-v1` 提供自绘命名光标，按需缓存图案。只有当前指针焦点所属的客户端才能用最近一次进入的序号更新光标。客户端可以隐藏指针，合成器面板仍使用箭头。自定义位图暂以默认箭头代替。Nested 由宿主提供光标，不广播这项协议。可用 `cargo test --locked --features smithay-session --bin sky_mirror_nested cursor` 检查协议和离屏像素。支持命名光标的客户端可以省去本地主题加载，首键实收和回显仍需分别测量。

独立会话在至少 640×360 的输出上为顶栏预留 44 像素。当前工作区有应用时，顶栏显示可见焦点的格号与标题、当前布局和被布局隐藏的非空格数。窗口标题和应用 ID 仅用于显示，不能用作身份凭据。取消映射时清除这两个字段，诊断快照和会话文件不保存应用文本。Nested 仍按宿主窗口的完整客户区布局。

顶层以窗口几何与已导入缓冲区逻辑边界的交集参与绘制和指针换算。第一张可用图像导入前，窗口只登记角色和身份，不占槽位或接收按键。同一轮提交的菜单等待父窗口完成导入和定位。替换图像失效时保留旧视图，显式取消映射后重新走初始握手。帧回调只能证明批次得到处理，不能证明某个窗口的像素已在物理屏幕上可见。

Nested 在开始绘制整帧时，使用 GLES 清除整个颜色缓冲，并恢复清屏色。此处依赖 Smithay 0.7 在新帧绑定时设置的全屏裁剪范围。若以后改为局部重绘，需要重新核对清除区域。独立会话继续使用 Smithay 的整帧清除路径。

Nested 在绘制后先封存本帧回调。键盘焦点未变且没有弹窗抓取时，等待渲染的间隙可以继续处理输入并发送 Wayland 事件。若等待中宿主尺寸、焦点、动画状态或弹窗抓取发生变化，提交前最多重画一次。单轮主动等待受次数和时间预算限制，宿主提交仍可能阻塞。

独立会话只在当前设备租约内复用两块扫描缓冲各自的 CPU 映射。首次向后备面复制时建立映射，每次写入仍须确认设备授权和翻页状态。复制中断、处理暂停或销毁缓冲时解除映射。驱动不接受短映射，或无法禁止映射被子进程继承或写入转储时，退回逐次映射。此改动减少重复映射开销，不能避免所有极端突发输入的丢失。

独立会话在导入、绘制和复制扫描缓冲时分段读取设备。暂停、设备移除或输出变化优先于提交。涉及新窗口换焦时，先处理已就绪的输入，首图提交受阻时有界暂存后续事件，暂停时清空暂存事件和上次提交的焦点。在导入完成后、开始渲染前、等待绘制完成时和分段复制扫描缓冲期间，只有设备授权有效、焦点仍落在上次提交的同一窗口，且没有键盘抓取、动画或快捷键等冲突时，才可通过原 Seat 提前转发整批普通键。混有指针或设备通知的批次留在原队列。提前转发不处理新的客户端请求，也不提前发送帧回调。

独立会话的输入和席位控制共用一个事件循环。读取输入后，或仍有待交付事件时，在交付前再以零超时分发两轮控制事件，分别接收已就绪的席位通知及其暂停回调。其间不继续读取输入，留给下一批按原序处理。实际暂停或设备移除会取消旧批次。仅有 DRM 拒绝访问时，不能据此忽略输入错误。

用 `cargo test --locked --features smithay-session --bin sky_mirror_nested direct::intake::tests` 可复核通知顺序和错误处理。测试以非阻塞套接字模拟水平触发的输入源，使用真实 calloop 轮询，属于 controlled proof。它不覆盖检查之后才到达的撤权，也不能证明突发输入没有丢失。

独立会话只在唯一根窗口首次呈现并发出有效帧回调的当轮，才考虑让出一次普通重绘的读回。绘制前后都要确认收键目标、缓冲和回调状态。仍有其他客户连接、未释放的指针按键、抓取、菜单或动画时沿用正常提交。只有绘制完成且显示连接可读时才保留脏标记，回到原事件循环处理新请求。可读也可能只是同步请求，下一轮按原调度重绘，无需等客户提交新图。测试使用真实客户端连接和软件 EGL，由夹具模拟接受提交和翻页完成，只覆盖这条受控路径（controlled proof），不保证首键时延或突发输入完整性。

独立会话在绘制前检查已经读到的设备事件。上次提交的收键目标不变且整批都可转发时，至少四条普通键按放事件可让主循环先回到原设备分发入口。之后每次让出都需要新键，期限不续延，取当前帧间隔与约 16.7 毫秒的较短值。提交成功、提交被拒或会话撤权都会结束本轮预算。这一限制只约束是否继续让出，其他窗口的更新也可能稍后才绘制。线程长时间未读取设备时，内核输入队列仍可能溢出。

在独立会话中，仅对能识别为普通键盘、且事件掩码仍为全开的 evdev 节点，尝试从本次打开的输入流中排除附带的 `MSC_SCAN`。按键、释放和同步事件仍由 libinput 读取。同一打开文件的副本共享掩码，独立打开的读者不受影响。正常归还前若掩码仍匹配本次设置，则尝试恢复。混合事件、扩展按键、其他扫描元数据和不支持该接口的设备保留原订阅。此举减少突发期间排队的记录数，不能恢复已经丢失的按放，也不保证任意长度的突发都能收齐。

复测时分别记录启动至终端回执、首个目标画面采样后立即送键至终端实收、送键至回显采样三段时间。批量输入须对照控制台和来宾内输入，核对设备、Wayland 客户端、交互终端与专用接收程序各自实收。记录调试器是否附加及是否出现 `SYN_DROPPED`。这些受控验证（controlled proof）不能证明物理显示延迟或长期无丢键。

已登记的顶层窗口按整张 SHM 图像导入、整帧绘制。每次提交都清空当前的表面和缓冲区损伤记录，保留列表容量供后续提交复用。已映射窗口仅上报损伤仍请求重绘。若改为增量渲染，需要把损伤范围交给渲染器，并重新验证取消映射和缓冲复用。

未映射窗口的空提交仍处理初始配置和待交付的帧回调，单独一次空提交不会要求重绘整帧。窗口客户区变化只更新当前悬停窗口或抓取中的指针坐标。布局变化仍会重新命中静止指针。可用 `cargo test --locked --features smithay-session --bin sky_mirror_nested linux_nested::protocol_tests` 检查独立会话的协议分发和离屏绘制，真实登录与外层输入另行验收。

全屏布局的首次握手会建议当前可用的客户区尺寸，扣除为顶栏预留的空间和窗口间距。客户端可以忽略建议。分屏与四格仍在窗口入槽后给出精确尺寸。如果等待首幅图像期间布局或输出发生变化，导入后按最新工作区重新配置。判断是否少建了缓冲区需要检查客户端实际提交的图像，不能只统计配置事件。

### 3.1 已成立的代码能力

- Core 是以纯数据为主的集中状态机，表达 workspace、四个 slot、slot 内 stack、focus、Fullscreen／Split／Grid、逻辑 output size，以及 client、surface、window registry。
- 平台事件的标准状态入口已经定义为 BackendEvent -> CoreCommand -> State；CoreRuntimeBridge 负责翻译、执行和命令后验证。
- client 关闭可级联关闭其 surface 与 window；toplevel detach 可结束 window 而保留底层 surface；registry 保留 alive=false 的诊断 tombstone。
- session JSON 可保存 workspace、slot、stack、focus 与下一个 window ID，并恢复为纯数据状态。
- Linux 内部 production nested constructor 能依次创建 Display、初始化 wl_compositor、wl_shm 和 xdg_wm_base、绑定 Wayland socket、注册 calloop source，并接受／插入 client；wl_shm global 的存在不代表 buffer import 或 render 已发生。
- Phase 56P/56Q 的有界外部客户端测试真实发现并 bind wl_compositor、wl_shm 与 xdg_wm_base；当前 narrow production path 还能创建 wl_surface、xdg_surface、xdg_toplevel，完成 initial configure/ack/commit，并经同一 session mapping admission 到 Core，再消费 toplevel unmap；单客户端断连、双客户端共存、A 断连后 B 新 sync 隔离均已推送并通过 CI（均为 bounded proof）。
- `NestedRuntimeOrchestrator` 新增 crate 内部 `run_next_batch` seam：只允许从 Started 执行一批有界 pump；`MaxIterationsReached`／`Idle` 后回到 Started 并保留 owner，`StopRequested`／`Interrupted` 后进入 Stopped，Error 或 validation 脏进入 Failed；现有 `run()`／`stop()` 语义未变。
- 独立非测试 `src/bin/sky_mirror_bounded_session_runner.rs`（基础功能已提交；XDG admission（bd5dea5）、断连验证（64dfd0c）、readmit 七批＋finish（782d9d7）均已提交、推送并通过对应 CI；readmit-close 扩展仍未提交）复用该 seam。默认模式保持原有行为：最多三个正常批次，或批间观察到八秒预算耗尽后经 stop handle 停止；八秒只是批间检查预算，不是能中断当前批次的硬超时。`--step-batches` 受控模式每批前输出 `batch ready: n=N` 并有界等待精确命令 `run N`（单例 reader 线程＋固定容量同步通道，每门十秒等待预算，读取过程按 128 字节含行终止符限长），停止消费批次不设门；八秒预算不用于 step 模式。`--verify-xdg-admission`（仅配合 step）在 batch3 完成后、owner 释放前，经同一 `State` 的启动前基线差分确认动态 client/surface/window 身份、归属、存活、workspace 与 validation，成功才打印 Core 证据行。`--verify-xdg-disconnect`（仅配合 step，与 admission 验证互斥）仅该模式增加第四个正常批次：第三批后保存 admission 动态三元组，经 harness 发 release、等待客户端 exit 0 并回收后才放行第四批，随后在同一 `State`、owner 释放前验证同一组 client/surface/window 的 tombstone 与 alive=false、surface→client 归属、窗口移出 slot/stack、基线窗口与 workspace 归属保持、validation clean；本次实测正向 batches=4、pumps=800 并正常停止释放，保持客户端连接的负向场景因“仍 alive”非零退出（均为实测，非所有运行保证）。新增 `--verify-xdg-readmit`（仅配合 step，与另两个 verify 三选一）：仅该模式七个正常批次，旧模式批数与预算不变，client 未修改；A admission→release A 并由 harness 等待 exit 0 回收→第四批验证 A 关闭→才启动独立客户端 B→第五至七批完成 B admission；同一 orchestrator、State、socket 保持，动态识别 B 并确认 A/B 对应类别 ID 不同、A tombstone 保留、B 存活与归属正确、基线窗口及 workspace 归属保持、validation clean；B 证据后 harness release B 并等待 exit 0 回收，再发 `finish`，runner 零迭代停止消费与释放——`finish` 不算第八个正常批次，runner 只收到 harness 确认，不直接观察 B 进程退出，也未 pump 或验证 B 的 Core 关闭。新增 `--verify-xdg-readmit-close`（仅配合 step，与其余 verify 四选一；仍未提交）：沿用 A admission→A 关闭→B admission 的七批流程；B 验证证据后 harness release B 并等待 exit 0 回收，再发送真实第八批命令 `run 8`（旧 readmit 继续用 `finish`，不执行第八批）；第八批实际 pump 后，在同一 orchestrator、State、socket 内、owner 释放前验证 B 三类记录存在且 dead、surface→client 归属保留、B 窗口退出布局、A 关闭证据保持、workspace 窗口列表恢复启动基线、validation clean，成功后才执行既有零迭代停止消费并释放。socket/lock 隔离在 XDG 下的独占私有 0700 子目录内，不删除外层 XDG。
- 独立非测试 `src/bin/sky_mirror_session_probe_client.rs`（双 sync 与 xdg 模式均已提交，bd5dea5）：同一连接完成 registry 请求及两次带独立标识的 sync，不创建 surface/toplevel。已验证因果链：收到 sync1 done 后才发 run 2，收到 done2 后才发 continue，第二次 sync 在 batch3 得到回包；仅证明同一外部客户端连接跨越完整服务端批次后仍能响应新 sync。新增显式 `--xdg-admission` 模式：真实绑定所需 globals，创建 wl_surface/xdg_surface/xdg_toplevel，处理 configure、ack 及无 buffer commit，保持对象至 `release` 门控。门控只保证请求在指定批次开始前已发送，不保证其首次处理发生在指定批次；实际正向日志中 Core 窗口已于 batch1 出现，最终在 batch3 后验证。两控制入口均用固定容量同步通道（容量为 1），输入上限 128 字节含行终止符且在读取过程中限长；已验证 EOF、超长无换行输入、128 字节内容加换行的拒绝与清理。reader 线程的阻塞读取不可由 `recv_timeout` 取消，主流程超时后收尾并退出进程，线程随进程退出回收（不宣称已 join）。门控超时、错误编号、输出故障等负向场景仍未验证。默认 main 仍未接入 nested。

### 3.2 仅受控证明或骨架

- 独立入口 `sky_mirror_nested` 先画背景、窗外空心光晕与边框，再画客户端纹理。几何回归（controlled proof）覆盖输出裁剪后装饰与所属客户区无交集，包含贴边和部分越界窗口。

- wl_surface、xdg_surface、xdg_toplevel 的创建、configure/ack、commit、new_toplevel 回调、identity registration、同会话 admission 与 toplevel unmap 已在 bounded production socket tracer 中成立。
- adapter 有 ObjectId 到 AdapterSurfaceId／AdapterToplevelId 的映射与 tombstone 模型；narrow production path 已完成外部 toplevel 到 Core window 的 create/admit/unmap 窄闭环，但仍不是 long-running compositor，也未把 disconnect cleanup 与 surface/resource lifecycle 宣称为完整产品能力。
- R2 受控 binary 在进程主线程持有真实 Winit/EGL/GLES target，外部 client 从同一 production socket 提交 2×2 XRGB8888 SHM buffer。coordinator 在转移 WlBuffer 前重新核对 session、adapter surface/toplevel、admission ledger、live Core surface/window 与 exact commit token；随后完成真实 SHM import、texture 内存回读、texture draw、Winit backbuffer submit 与 output damage submit。回读的红／绿／蓝／白像素与 client 原始图样逐像素一致；只有 presentation、identity、damage 与 callback 数量全部匹配时才发送一次 frame done。该结果是 bounded controlled proof，不是 production desktop。
- Linux adapter 能构造并持有 Smithay DummyRenderer，只证明 concrete type、owner、storage 与 drop cleanup seam；它不创建可显示 texture，也不绘制。
- 默认 main 使用三个 mock window、InputSimulator 和 MockRenderer 日志输出。它与 production nested orchestrator 尚未汇合。

### 3.3 尚未实现

- main 启动 production nested session。
- 有限批次 orchestrator 与默认 main 的持续渲染和输入接入（其 `long_running_loop_available` 仍为 false）。
- production external XDG 的长时 create／map／unmap／destroy／disconnect 到 adapter、ledger、Core 的完整产品闭环（当前只有 bounded tracer 的 create/configure/admit/unmap 与独立真实 disconnect callback proof）。
- 长时 owned WlBuffer 替换／release、surface-tree 合成、任意尺寸与变换、精确 per-surface damage tracking、持续帧调度及 production main 中的可见输出；当前 R2 只覆盖单个受控 SHM 首帧，成功 source buffer 保留到 output owner drop。
- 触摸输入及跨设备的完整输入兼容性。
- 多输出、XWayland、GBM／dmabuf 零拷贝桌面路径、Vulkan／WGPU，以及可用于日常桌面的电源管理和设备兼容性。
- 已承诺版本的会话格式、应用进程恢复和完整崩溃恢复。
- 最终用户配置、安装、启动、安全退出和故障排查体验。

## 4. 架构地图

当前 binary 路径：

    main
      -> State::new + load_session
      -> core::EventLoop
           InputSimulator -> InputEvent -> Action -> State
           State -> LayoutEngine -> SceneBuilder -> RenderPlanner -> MockRenderer

feature-gated Linux nested 路径：

    NestedRuntimeOrchestrator
      -> run_next_batch（crate 内重复有界批次 seam；由独立 bounded_session_runner 调用，另有 session_probe_client 独立验收；断连验证扩展未提交）
      -> NestedRuntimeLoop
        -> NestedRuntimeCoordinator
          -> NestedRealAcceptFlow
            -> Smithay Display + Wayland socket + calloop source
            -> wl_compositor + wl_shm + xdg_wm_base
            -> client/session mapping
            -> adapter observation / queues / ledger
               -> BackendEvent -> CoreRuntimeBridge -> CoreCommand -> State
          -> R2 atomic SHM admission owner
             -> Winit/EGL/GLES import + readback + draw + submit
             -> success + damage + exact callback completion gate

边界原则：Core 不持有 Smithay、Wayland 或 Linux 对象；backend 不得直接修改 workspace、slot、stack、focus 或 registry；ObjectId、adapter ID、session ID 与 core ID 必须显式转换；资源创建、登记、注销、销毁、断连与补偿必须有唯一 owner。

## 5. Cargo feature 分层

- default：空 feature 集。编译 Core、旧原型入口与默认可见纯数据边界，不引入 Smithay crate。
- smithay-probe：加入后端中立的纯数据事件、driver、runtime、scenario、surface lifecycle／trace／admission 等证明层，不应引入平台资源。
- smithay-linux：包含 smithay-probe，并启用 Smithay 0.7、wayland-client、wayland-protocols、Smithay renderer_test 与 backend_winit；仅允许 Linux。
- smithay-backend：smithay-linux 的兼容别名，不是独立实现。
- `smithay-session` 包含 `smithay-linux`，另启用 DRM、libinput、libseat、udev 及 Cairo。用 `cargo test --locked --features smithay-session --bin sky_mirror_nested` 验证该组合。单元测试不申请真实登录设备。

Smithay 关闭默认 features。Linux 路径按需选用 Wayland 前端、desktop 工具、Winit 和各设备后端。renderer_test 只用于 DummyRenderer 证明。无参数运行 `sky_mirror_nested` 仍使用宿主窗口，独立会话不经 Winit。

## 6. Ubuntu 开发环境

本项目已在 Ubuntu 26.04.1 LTS x86_64 上恢复并验证。建议使用 Rust 官方 rustup 的最新 stable，而不是 Ubuntu 的旧版 Rust 包。

已验证基线：

- rustup 1.29.1
- rustc／cargo 1.98.1 stable
- rustfmt 1.9.0-stable
- clippy 0.1.98
- GCC／G++ 15.2、GNU Make 4.4.1、build-essential
- libxkbcommon-dev 1.13.1
- VS Code rust-lang.rust-analyzer 0.3.3041

最小系统依赖：

    sudo apt-get update
    sudo apt-get install --yes --no-install-recommends build-essential libxkbcommon-dev

Wayland socket 测试必须使用短、存在且权限为 0700 的 XDG_RUNTIME_DIR。过长路径会触发 Unix SUN_LEN 限制，这属于 harness 环境错误，不能伪装成代码 Red。例如：

    export XDG_RUNTIME_DIR=/tmp/smrt-test
    install -d -m 700 "$XDG_RUNTIME_DIR"

## 7. 构建与验证

在仓库根执行，不要直接运行 binary 来做健康检查：

    cargo fmt --check
    cargo check --locked
    cargo test --locked
    cargo check --locked --features smithay-probe
    cargo test --locked --features smithay-probe
    cargo check --locked --features smithay-linux
    cargo test --locked --features smithay-linux
    cargo check --locked --all-features
    cargo test --locked --all-features
    cargo clippy --locked --all-features --tests

历史基线（此前某轮）：default 352 tests、smithay-probe 634 tests。

readmit-close 回归轮的新鲜结果：回归矩阵（/tmp/sm-rrc-PJcOrI/）default 353 passed、smithay-probe 635 passed、smithay-linux 913 passed、0 failed、1 ignored（该 ignored 项仍是 Winit 必须在进程主线程创建的 unit test；controlled_winit、bounded_session_runner、session_probe_client 三个辅助 test binary 均为 0 tests，0 tests 不是功能验收；watchdog child 复跑输出不重复计数）。定向进程验收（/tmp/sm-rc-gaqBne/）：readmit-close 正向实测 A=(1,1,4)、B=(2,2,5)、batches=8、pumps=1600，Stopped 且清理成功；B 保持连接的负向因“仍 alive”非零，无第二次断连成功行（首次正向曾因 harness 解包错误失败，修正 harness 后通过，该失败非生产行为失败）；旧 readmit（finish）、disconnect、admission、双 sync、默认无参定向验收均通过。ID 与计数是本次实测，不是硬编码成功条件。两处日志均为临时目录证据，不保证永久保留。all-features 本轮未重跑，不得引用旧 all-features 数字作为本轮结论（此前某轮 all-features 908 tests／907 passed／1 ignored、clippy 退出码 0 附 113 条既有非致命 warning 仍为历史记录）。readmit-close 扩展尚未提交、推送或取得对应 CI。

CI 位于 .github/workflows/ci.yml，在 ubuntu-latest 安装 stable Rust 与 libxkbcommon-dev，创建短 runtime 目录，然后运行 fmt、default、probe 和 Linux check/test。CI 配置本身是独立自动化真值，不由本文替代。

## 8. 运行限制

默认示例 `sky_mirror` 使用模拟输入和日志渲染。图形验证请显式选择 `sky_mirror_nested`，隔离测试套接字、配置目录和临时文件，设置超时和退出机制。独立登录只在可回滚的专用来宾验证，保留原会话和独立管理通道。

## 9. 当前阶段与风险

Phase 56Q 描述的是有限批次路径。交互式 Nested 的实际进展见第 3 节，当前状态以实时 Git、源码及与声明相匹配的新鲜验证为准。

主要风险按优先级为：

1. 用户路径仍未汇合：默认 main 尚未接入 production nested orchestrator；已有独立非测试 bounded_session_runner 候选驱动有限批次，但不等于日常桌面入口或 long-running compositor。
2. production XDG lifecycle 仍不是长时 create／destroy／disconnect 完整产品闭环；当前只覆盖 bounded tracer 与独立 disconnect callback proof。
3. R2 只证明受控单帧 nested SHM 可见链路；默认 main、长时渲染、buffer release 与输入仍未实现，尚无可投入使用的桌面。
4. 多层 identity 与 owner 若处理不严会造成错绑、重复 cleanup 或幽灵窗口。
5. Linux 会话文件先写同目录临时文件再替换。Nested 和独立登录分别使用 `session.json` 与 `session-kms.json`，运行失败或历史文件损坏时保留原内容。尚未处理同一模式的并发写入冲突，也缺少版本迁移和完整语义校验。
6. 大量 report／readiness／proof 造成认知负担；测试数量远大于真实集成覆盖。
7. 关键 Core 字段仍较公开，部分边界靠约定而非类型系统强制。
8. 默认三个 workspace，但快捷键含 Super+4 -> ID 3，第四项当前无目标 workspace。

## 10. 恢复路线

- R0：Ubuntu Rust／native 依赖／rust-analyzer 与完整矩阵恢复。已完成。
- R1／Phase 56Q：production nested public path 的真实外部 toplevel lifecycle tracer bullet（已完成窄切片，后续仍需扩大可靠性与长时语义）。
- R2：SHM-first 的 owned buffer、texture readback、render、damage、frame done 最小可见闭环（已完成 bounded controlled proof；未接入默认 main 或长时资源调度）。
- R3：nested keyboard／pointer 输入与焦点、workspace、slot、stack、layout 交互。
- R4：多客户端可靠性、协议错误、session 安全、README／运行说明与产品化。
- R5 的单输出 DRM/KMS、libinput 与 seat 已进入可测试的独立会话候选。多输出、硬件兼容和 XWayland 尚待后续工作。

## 11. 验收边界

历史 R1、R2 和 `run_next_batch` 的结论仅覆盖相应的有限批次。交互式入口以真实客户端接收、窗口截图和退出状态互证。独立登录还需检查设备授权与回收、备用会话、用户文件保留和快照回退。默认示例、交互式 Nested 与直接会话的证据应分开记录。

## 12. 文档权威顺序

1. 实时 Git、源码与 CI。
2. AGENTS.md 的长期工程规则。
3. 本文件的规范化当前状态。
4. PROJECT_HISTORY.md 的演进、旧证据与来源映射。
5. archive/handoff 中保留的 patch／zip 原始交付归档。

历史测试只证明当时提交和环境；每个新阶段必须取得本阶段的新鲜验证。
