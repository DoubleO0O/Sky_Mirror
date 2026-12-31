//! 默认回归用手排字节，不调用 SHM 画图或读回的坐标转换来生成期望。
use smithay::backend::allocator::Fourcc;

#[test]
fn independent_rows_and_channels_accept_padding_and_reject_corruption() {
    use Fault::*;
    use Scene::*;

    // 物理行成对手算。列、通道和哨兵均独立于下方解码器和真实绘制。
    let samples = [
        (136, 108, 491, [33, 51, 69], [69, 51, 33]),
        (64, 56, 543, [235, 49, 17], [17, 49, 235]),
        (64, 243, 356, [33, 51, 69], [69, 51, 33]),
        (536, 108, 491, [114, 132, 150], [150, 132, 114]),
        (464, 56, 543, [26, 189, 74], [74, 189, 26]),
        (464, 243, 356, [114, 132, 150], [150, 132, 114]),
        (199, 475, 124, [15, 17, 23], [23, 17, 15]),
    ];
    for (format, rgba) in [(Fourcc::Abgr8888, true), (Fourcc::Argb8888, false)] {
        for (flip, stride) in [(false, 3200), (true, 3200), (false, 3220), (true, 3220)] {
            let mut bytes = vec![0xcd; 600 * stride];
            let offset = |i: usize| {
                let (x, y, inv, ..) = samples[i];
                (if flip { inv } else { y }) * stride + 4 * x
            };
            let raw = |i: usize| if rgba { samples[i].3 } else { samples[i].4 };
            for i in 0..samples.len() {
                bytes[offset(i)..offset(i) + 3].copy_from_slice(&raw(i));
            }
            let read = |data: &[u8], scene| -> Result<_, Fault> {
                let image = unpack(data, stride, format, flip)?;
                check(&image, scene)?;
                Ok(image)
            };
            let actual = read(&bytes, Pair).unwrap();
            assert_eq!(actual.len(), 800 * 600);
            assert_eq!(actual[56 * 800 + 464], [26, 189, 74]);
            // Empty 另排五个背景点，保留 B 反点处的面板色。安全背景点在三帧
            // 始终相同，单独取它会把残留一窗或双窗的画面也当作空场。
            let mut empty = vec![0xcd; 600 * stride];
            let bg = if rgba { [15, 17, 23] } else { [23, 17, 15] };
            for i in [0, 1, 3, 4, 6] {
                empty[offset(i)..offset(i) + 3].copy_from_slice(&bg);
            }
            let panel = if rgba { [37, 41, 54] } else { [54, 41, 37] };
            empty[offset(5)..offset(5) + 3].copy_from_slice(&panel);
            read(&empty, Empty).unwrap();
            // 离线负控：重试若完全漏画，第一块原封不动，按双窗读必在 A 主点失败。
            assert_eq!(
                read(&empty, Pair).unwrap_err(),
                Pixel {
                    x: 136,
                    y: 108,
                    want: [33, 51, 69],
                    got: [15, 17, 23]
                }
            );
            let stale = |i: usize, got| Pixel {
                x: samples[i].0,
                y: samples[i].1,
                want: [15, 17, 23],
                got,
            };
            assert_eq!(read(&bytes, Empty).unwrap_err(), stale(0, [33, 51, 69]));
            for (start, count) in [(0, 3), (3, 3), (1, 1), (4, 1)] {
                let mut residue = empty.clone();
                for i in start..start + count {
                    residue[offset(i)..offset(i) + 3].copy_from_slice(&raw(i));
                }
                assert_eq!(
                    read(&residue, Empty).unwrap_err(),
                    stale(start, samples[start].3)
                );
            }
            empty[offset(6)..offset(6) + 3].copy_from_slice(&raw(0));
            assert_eq!(read(&empty, Empty).unwrap_err(), stale(6, [33, 51, 69]));

            // Red：保持元数据不变，实际倒置行或对换 R/B 必须在 A 主点失败。
            let mut reversed = Vec::with_capacity(bytes.len());
            for row in bytes.chunks_exact(stride).rev() {
                reversed.extend_from_slice(row);
            }
            let mismatch = |i: usize, got| {
                let (x, y, _, want, _) = samples[i];
                Pixel { x, y, want, got }
            };
            assert_eq!(read(&reversed, Pair).unwrap_err(), mismatch(0, [0xcd; 3]));
            let mut swapped = bytes.clone();
            for pixel in swapped.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
            assert_eq!(read(&swapped, Pair).unwrap_err(), mismatch(0, [69, 51, 33]));

            // 分别去掉整窗、抹掉标块、把标块复制到反点。
            for (start, count, source) in [
                (0, 3, 6),
                (3, 3, 6),
                (1, 1, 0),
                (4, 1, 3),
                (2, 1, 1),
                (5, 1, 4),
            ] {
                for i in start..start + count {
                    bytes[offset(i)..offset(i) + 3].copy_from_slice(&raw(source));
                }
                assert_eq!(
                    read(&bytes, Pair).unwrap_err(),
                    mismatch(start, samples[source].3)
                );
                for i in start..start + count {
                    bytes[offset(i)..offset(i) + 3].copy_from_slice(&raw(i));
                }
            }
            assert_eq!(read(&bytes[..bytes.len() - 1], Pair).unwrap_err(), Length);
        }
        for (stride, fault) in [(3199, Stride), (usize::MAX, Overflow)] {
            assert_eq!(unpack(&[], stride, format, false).unwrap_err(), fault);
        }
    }
    assert_eq!(
        unpack(&[], 3200, Fourcc::Rgb565, false).unwrap_err(),
        Format
    );
}

type Rgb = [u8; 3];

/// 空桌面含中央面板，不能把双窗的采样点一律当作空场背景。
#[derive(Clone, Copy)]
pub(super) enum Scene {
    Empty,
    Pair,
}

/// 长度与步幅先于取样检查，颜色错误保留逻辑坐标和通道值。
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Fault {
    Format,
    Stride,
    Overflow,
    Length,
    MissedDraw(Rgb),
    Pixel {
        x: usize,
        y: usize,
        want: Rgb,
        got: Rgb,
    },
}

pub(super) const STRIDE: usize = 800 * 4;

/// 按实际读回格式还原逻辑行序。只比较有效 RGB，忽略 alpha 和行尾填充。
pub(super) fn unpack(
    bytes: &[u8],
    stride: usize,
    format: Fourcc,
    flipped: bool,
) -> Result<Vec<Rgb>, Fault> {
    let (red, blue) = match format {
        Fourcc::Abgr8888 => (0, 2),
        Fourcc::Argb8888 => (2, 0),
        _ => return Err(Fault::Format),
    };
    if stride < STRIDE {
        return Err(Fault::Stride);
    }
    if stride.checked_mul(600).ok_or(Fault::Overflow)? != bytes.len() {
        return Err(Fault::Length);
    }
    // 乘积已验证且 x < 800、y < 600，每行只取前 3200 字节。
    let row = |y: usize| {
        let start = if flipped { 599 - y } else { y } * stride;
        &bytes[start..start + STRIDE]
    };
    let rgb = |p: &[u8]| [p[red], p[1], p[blue]];
    let mut image = Vec::with_capacity(800 * 600);
    for y in 0..600 {
        image.extend(row(y).chunks_exact(4).map(rgb));
    }
    Ok(image)
}

pub(super) fn check(image: &[Rgb], scene: Scene) -> Result<(), Fault> {
    let probes: &[(usize, usize, Rgb)] = match scene {
        Scene::Empty => &[
            (199, 475, [15, 17, 23]),
            (136, 108, [15, 17, 23]),
            (64, 56, [15, 17, 23]),
            (536, 108, [15, 17, 23]),
            (464, 56, [15, 17, 23]),
        ],
        Scene::Pair => &[
            (136, 108, [33, 51, 69]),
            (64, 56, [235, 49, 17]),
            (64, 243, [33, 51, 69]),
            (536, 108, [114, 132, 150]),
            (464, 56, [26, 189, 74]),
            (464, 243, [114, 132, 150]),
        ],
    };
    for &(x, y, want) in probes {
        let got = image[800 * y + x];
        if got != want {
            return Err(Fault::Pixel { x, y, want, got });
        }
    }
    Ok(())
}
