//! 使用独立的 surfaceless EGL 上下文复用 Nested 的 GLES 绘制逻辑。
//! 只负责图像读回。是否成功扫描到显示器由 KMS 的提交和翻页事件决定。

use smithay::{
    backend::{
        allocator::Fourcc,
        egl::{EGLContext, EGLDevice, EGLDisplay, native::EGLSurfacelessDisplay},
        renderer::{
            Bind, ExportMem, Offscreen as _, Texture, TextureMapping,
            gles::{GlesError, GlesMapping, GlesRenderbuffer, GlesRenderer, GlesTarget},
        },
    },
    utils::{Buffer, Physical, Rectangle, Size},
};

use super::Result;

/// 在下一次 draw 前有效。扫描后端只在复制期间借用像素，不持有 GL 资源。
pub(crate) struct Readback<'a> {
    /// 小端 XRGB8888 的 B、G、R、X 字节序，忽略最后一个字节。
    pub(crate) pixels: &'a [u8],
    /// 原始读回每行字节数，与 DRM 缓冲的 pitch 相互独立。
    pub(crate) stride: usize,
    /// 共用绘制使用 Flipped180，读自下向上的行时由扫描后端一次性翻转。
    pub(crate) flip_y: bool,
}

/// 按字段顺序先释放映射和渲染目标，最后由创建它们的渲染器回收 GL 资源。
pub(crate) struct Offscreen {
    mapping: Option<GlesMapping>,
    target: GlesRenderbuffer,
    renderer: GlesRenderer,
    region: Rectangle<i32, Buffer>,
    format: Fourcc,
    converted: Vec<u8>,
}

impl Offscreen {
    /// 在持有会话主循环的线程创建离屏目标，不打开父 Wayland/X11 窗口。
    pub(crate) fn new(size: Size<i32, Physical>) -> Result<Self> {
        // Smithay 0.7 的 PBO 长度计算使用 i32；须在调用底层乘法和分配前检查。
        if size.w <= 0
            || size.h <= 0
            || size
                .w
                .checked_mul(size.h)
                .and_then(|n| n.checked_mul(4))
                .is_none()
        {
            return Err("离屏目标的尺寸超出 GLES 可读回范围".into());
        }
        // SAFETY: 此入口由 Smithay 独占 EGLDisplay 生命周期，没有外部 eglTerminate。
        let display = unsafe { EGLDisplay::new(EGLSurfacelessDisplay)? };
        if EGLDevice::device_for_display(&display).is_ok_and(|device| device.is_software()) {
            eprintln!("[Sky Mirror] EGL surfaceless 使用 Mesa 软件渲染");
        }
        let context = EGLContext::new(&display)?;
        // SAFETY: 上下文刚在本线程创建，未供其它线程绑定或共享。
        let mut renderer = unsafe { GlesRenderer::new(context)? };
        let region = Rectangle::from_size((size.w, size.h).into());
        let target = renderer.create_buffer(Fourcc::Abgr8888, region.size)?;
        Ok(Self {
            mapping: None,
            target,
            renderer,
            region,
            format: Fourcc::Argb8888,
            converted: Vec::new(),
        })
    }

    /// 测试只检查是否实际创建了本轮 PBO，不持有或复制像素。
    #[cfg(test)]
    pub(crate) fn has_readback(&self) -> bool {
        self.mapping.is_some()
    }

    /// 原有软件 EGL 验证也走相同路径，无需让出提交时始终允许读回。
    #[cfg(test)]
    pub(crate) fn draw(
        &mut self,
        paint: impl FnOnce(&mut GlesRenderer, &mut GlesTarget<'_>) -> Result<()>,
    ) -> Result<Readback<'_>> {
        self.draw_checked(|r, t| paint(r, t).map(|_| true))?
            .ok_or_else(|| "测试帧意外放弃读回".into())
    }

    /// finish 和正常 fence 处理之后才可返回 false。此时没有本轮 PBO，
    /// 不返回上帧像素，扫描后端也没有收到新的提交。
    pub(crate) fn draw_checked(
        &mut self,
        paint: impl FnOnce(&mut GlesRenderer, &mut GlesTarget<'_>) -> Result<bool>,
    ) -> Result<Option<Readback<'_>>> {
        // 在本帧 finish 清理队列前归还上一帧的 PBO。借用规则保证调用方已读完。
        drop(self.mapping.take());
        let mut target = self.renderer.bind(&mut self.target)?;
        if !paint(&mut self.renderer, &mut target)? {
            return Ok(None);
        }
        let mapping = match self
            .renderer
            .copy_framebuffer(&target, self.region, self.format)
        {
            // GLES 保证 RGBA；只有无法直接按 BGRA 读回时才做通道交换，后续复用该格式。
            Err(GlesError::UnsupportedPixelFormat(Fourcc::Argb8888)) => {
                self.format = Fourcc::Abgr8888;
                self.renderer
                    .copy_framebuffer(&target, self.region, self.format)?
            }
            result => result?,
        };
        let mapping = self.mapping.insert(mapping);
        let flip_y = mapping.flipped();
        let pixels = self.renderer.map_texture(mapping)?;
        let stride = self.region.size.w as usize * 4;
        if pixels.len() != stride * self.region.size.h as usize {
            return Err("GLES 读回长度与离屏尺寸不一致".into());
        }
        let pixels = match Texture::format(mapping) {
            Some(Fourcc::Argb8888 | Fourcc::Xrgb8888) => pixels,
            Some(Fourcc::Abgr8888 | Fourcc::Xbgr8888) => {
                self.converted.clear();
                self.converted.try_reserve_exact(pixels.len())?;
                // 前面已检查四字节像素的总长度，复制和换序一次完成。
                for &[r, g, b, x] in pixels.as_chunks::<4>().0 {
                    self.converted.extend_from_slice(&[b, g, r, x]);
                }
                &self.converted
            }
            _ => return Err("离屏读回返回了不支持的像素格式".into()),
        };
        Ok(Some(Readback {
            pixels,
            stride,
            flip_y,
        }))
    }
}

#[cfg(test)]
impl Offscreen {
    /// 子进程独占软件 EGL，避免测试之间共享当前上下文、宿主显示或驱动环境变量。
    pub(crate) fn test_with_software_egl(check: impl FnOnce() -> Result<()>) -> Result<()> {
        use std::{env, process::Command};

        // 只在子进程选择软件驱动并移除父显示，避免修改并发单测的全局环境。
        const CHILD: &str = "SKY_MIRROR_HEADLESS_TEST_CHILD";
        const PASS: &str = "software-egl-check-ok";
        if env::var_os(CHILD).is_none() {
            let thread = std::thread::current();
            let result = Command::new("timeout")
                .args(["--kill-after=2s", "20s"])
                .arg(env::current_exe()?)
                .arg("--exact")
                .arg(thread.name().ok_or("未取得当前测试名称")?)
                .arg("--nocapture")
                .env(CHILD, "1")
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("WAYLAND_SOCKET")
                .env("LIBGL_ALWAYS_SOFTWARE", "1")
                .env("GALLIUM_DRIVER", "llvmpipe")
                .env("LP_NUM_THREADS", "2")
                .output()?;
            // 精确过滤没有匹配时 libtest 也可能返回 0，必须另外核实子测试完成标记。
            assert!(
                result.status.success() && String::from_utf8_lossy(&result.stdout).contains(PASS),
                "离屏测试未完成，状态 {}，诊断 {}",
                result.status,
                String::from_utf8_lossy(&result.stderr)
            );
            return Ok(());
        }
        assert!(
            ["DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"]
                .iter()
                .all(|key| env::var_os(key).is_none())
        );
        check()?;
        println!("{PASS}");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::{
        backend::renderer::{Color32F, Frame, Renderer},
        utils::Transform,
    };

    #[test]
    fn invalid_size_is_rejected_before_initializing_egl() {
        // Smithay 的 Size 构造器本身禁止负数，边界测试从可构造的零尺寸和乘积溢出开始。
        for dimensions in [(0, 1), (1, 0), (i32::MAX, 1), (50_000, 50_000)] {
            assert!(Offscreen::new(dimensions.into()).is_err());
        }
    }

    #[test]
    fn software_egl_reads_top_down_xrgb_without_a_display_server() -> Result<()> {
        Offscreen::test_with_software_egl(check_pixels)
    }

    fn check_pixels() -> Result<()> {
        let size = (2, 2).into();
        let mut output = Offscreen::new(size)?;
        assert!(
            EGLDevice::device_for_display(output.renderer.egl_context().display())?.is_software()
        );
        // 首帧上行红绿、下行蓝白。第二帧主动交换上下行，防止重复返回旧映射也通过测试。
        for format in [Fourcc::Argb8888, Fourcc::Abgr8888] {
            output.format = format;
            let invert = format == Fourcc::Abgr8888;
            let result = output.draw(|renderer, target| {
                let mut frame = renderer.render(target, size, Transform::Flipped180)?;
                for (x, y, r, g, b) in [
                    (0, 0, 1., 0., 0.),
                    (1, 0, 0., 1., 0.),
                    (0, 1, 0., 0., 1.),
                    (1, 1, 1., 1., 1.),
                ] {
                    let y = if invert { 1 - y } else { y };
                    let rect = Rectangle::new((x, y).into(), (1, 1).into());
                    frame.draw_solid(
                        rect,
                        &[Rectangle::from_size(rect.size)],
                        Color32F::new(r, g, b, 1.),
                    )?;
                }
                let _ = frame.finish()?;
                Ok(())
            })?;
            assert_eq!(result.stride, 8);
            let mut rows = result.pixels.chunks_exact(result.stride);
            let (top, bottom) = if result.flip_y {
                (rows.next_back(), rows.next())
            } else {
                (rows.next(), rows.next_back())
            };
            let red_green = [0, 0, 255, 255, 0, 255, 0, 255];
            let blue_white = [255, 0, 0, 255, 255, 255, 255, 255];
            assert_eq!(top.unwrap(), if invert { &blue_white } else { &red_green });
            assert_eq!(
                bottom.unwrap(),
                if invert { &red_green } else { &blue_white }
            );
            assert!(output.draw(|_, _| Err("受控绘制错误".into())).is_err());
        }
        // 在标记成功前释放渲染资源。父进程有界等待并回收子进程。
        drop(output);
        Ok(())
    }
}
