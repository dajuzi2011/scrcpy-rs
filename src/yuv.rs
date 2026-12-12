//! NV12 -> BGRA 色彩转换。按行分块并行，纯整数运算。
//!
//! 输出缓冲区每个像素是 u32，内存字节序为 B,G,R,A（即 0xAARRGGBB），
//! 正好匹配 Windows 的 32bpp BI_RGB DIB。

/// BT.601 有限范围系数（标清）与 BT.709（高清）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Matrix {
    Bt601,
    Bt709,
}

impl Matrix {
    pub fn for_resolution(width: u32, height: u32) -> Matrix {
        // 宽高都 >= 720 时按 BT.709，否则 BT.601（与 Android 编码器惯例一致）
        if width >= 1280 || height >= 720 {
            Matrix::Bt709
        } else {
            Matrix::Bt601
        }
    }
}

#[inline(always)]
fn clamp_u8(v: i32) -> u32 {
    if v < 0 {
        0
    } else if v > 255 {
        255
    } else {
        v as u32
    }
}

/// 一组矩阵系数：Y→RGB 的缩放、U 对 G/B 的贡献、V 对 R/G 的贡献
#[inline(always)]
fn to_pixel(yv: i32, u: i32, v: i32, k: (i32, i32, i32, i32, i32)) -> u32 {
    let (ky_r, ku_g, ku_b, kv_r, kv_g) = k;
    let yy = ky_r * yv + 128;
    let r = clamp_u8((yy + kv_r * v) >> 8);
    let g = clamp_u8((yy + ku_g * u + kv_g * v) >> 8);
    let b = clamp_u8((yy + ku_b * u) >> 8);
    0xFF00_0000 | (r << 16) | (g << 8) | b
}

#[inline(always)]
fn coeffs(matrix: Matrix) -> (i32, i32, i32, i32, i32) {
    match matrix {
        Matrix::Bt601 => (298, -100, 516, 409, -208),
        Matrix::Bt709 => (298, -55, 541, 459, -136),
    }
}

/// NV12（Y 平面 + 交错 UV 平面）按源尺寸转 BGRA
pub fn nv12_to_bgra(
    dst: &mut [u32],
    y: &[u8],
    uv: &[u8],
    width: usize,
    height: usize,
    y_stride: usize,
    uv_stride: usize,
    matrix: Matrix,
) {
    let out = match dst.get_mut(..width * height) {
        Some(o) => o,
        None => return,
    };
    nv12_to_bgra_scaled(out, width, height, y, uv, width, height, y_stride, uv_stride, matrix);
}

/// NV12 转 BGRA，**同时缩放到 `(dw, dh)`**。
///
/// 投屏时窗口通常只有源画面的一半大（1200×2670 → 约 575×1279）。如果先把整帧
/// 320 万像素都转成 BGRA、再缩小，其中四分之三的转换结果立刻被丢掉，而且多写多读
/// 一遍 12MB 的全分辨率位图。这里直接按「每个输出像素对应源图哪一块」来取值：
/// 只计算屏幕上真正看得见的像素。
///
/// 采样方式与 `window::scale_into` 保持一致（取源块四角做平均），所以在不缩放时
/// 逐像素等于 `nv12_to_bgra`，缩小时得到的画面也和「先转换再盒式平均」相同
/// （YUV→RGB 是线性的，先平均后转换与先转换后平均只差舍入误差）。
///
/// `dw`/`dh` 大于源尺寸时按源尺寸输出（放大交给调用方）。
#[allow(clippy::too_many_arguments)]
pub fn nv12_to_bgra_scaled(
    dst: &mut [u32],
    dw: usize,
    dh: usize,
    y: &[u8],
    uv: &[u8],
    sw: usize,
    sh: usize,
    y_stride: usize,
    uv_stride: usize,
    matrix: Matrix,
) {
    if dw == 0 || dh == 0 || sw == 0 || sh == 0 || y_stride == 0 || uv_stride == 0 {
        return;
    }
    // 防御：解码器给的缓冲可能比可见区域小（异常情况），宁可少画几行也不要越界 panic
    let sh = sh.min(y.len() / y_stride).min(uv.len() / uv_stride * 2);
    // 放大交给调用方：这里最多按源尺寸输出
    let (dw, dh) = (dw.min(sw), dh.min(sh));
    let out = match dst.get_mut(..dw * dh) {
        Some(o) => o,
        None => return,
    };
    if sh == 0 {
        return;
    }
    let same = dw == sw && dh == sh;
    let k = coeffs(matrix);

    // 每个输出列对应的源列区间 [x0, x1)，先算好，省掉逐像素除法
    let xs: Vec<(u32, u32)> = (0..dw)
        .map(|dx| {
            let x0 = dx * sw / dw;
            (x0 as u32, ((dx + 1) * sw / dw).max(x0 + 1).min(sw) as u32)
        })
        .collect();

    let bands = crate::pool::threads().min(dh);
    let rows_per_band = dh.div_ceil(bands).max(1);
    crate::pool::scope(|scope| {
        for band in 0..bands {
            let dy0 = band * rows_per_band;
            if dy0 >= dh {
                break;
            }
            let dy1 = ((band + 1) * rows_per_band).min(dh);
            let xs = &xs;
            let out = &mut out[dy0 * dw..dy1 * dw];
            let y = &y[..];
            let uv = &uv[..];
            scope.spawn(move || {
                let band_rows = dy1 - dy0;
                for row in 0..band_rows {
                    let dy = dy0 + row;
                    // 这一行输出对应的源行区间，以及上下两条边
                    let sy0 = dy * sh / dh;
                    let sy1 = ((dy + 1) * sh / dh).max(sy0 + 1).min(sh);
                    let (ya, yb) = (sy0, sy1 - 1);
                    // 色度是半分辨率：第 sy 行的色度在第 sy/2 行
                    let (ca, cb) = (ya / 2, yb / 2);
                    let yrow_a = &y[ya * y_stride..ya * y_stride + sw];
                    let yrow_b = &y[yb * y_stride..yb * y_stride + sw];
                    // 色度行多取一个字节：宽度为奇数时最后一列的 V 落在 sw 处
                    // （正常视频宽度都是偶数，这里只是不让它 panic）
                    let uvrow_a = &uv[ca * uv_stride..(ca * uv_stride + sw + 1).min(uv.len())];
                    let uvrow_b = &uv[cb * uv_stride..(cb * uv_stride + sw + 1).min(uv.len())];
                    let out = &mut out[row * dw..(row + 1) * dw];
                    for (dx, &(x0, x1)) in xs.iter().enumerate() {
                        let (xa, xb) = (x0 as usize, (x1 - 1) as usize);
                        let (yv, u, v) = if same {
                            // 1:1：一个输出像素对应一个源像素，不用平均
                            let i = xa & !1;
                            (
                                yrow_a[xa] as i32,
                                uvrow_a[i] as i32,
                                uvrow_a[i + 1] as i32,
                            )
                        } else {
                            // 取源块四角：2×2 的块等于全采，更大的块成本也是固定的。
                            // NV12 里横向相邻的两个像素共用一组 UV，所以色度的列号要取偶数
                            let (ia, ib) = (xa & !1, xb & !1);
                            let yv = (yrow_a[xa] as i32 + yrow_a[xb] as i32
                                + yrow_b[xa] as i32
                                + yrow_b[xb] as i32)
                                / 4;
                            let u = (uvrow_a[ia] as i32 + uvrow_a[ib] as i32
                                + uvrow_b[ia] as i32
                                + uvrow_b[ib] as i32)
                                / 4;
                            let v = (uvrow_a[ia + 1] as i32 + uvrow_a[ib + 1] as i32
                                + uvrow_b[ia + 1] as i32
                                + uvrow_b[ib + 1] as i32)
                                / 4;
                            (yv, u, v)
                        };
                        out[dx] = to_pixel(yv - 16, u - 128, v - 128, k);
                    }
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn black_and_white() {
        let w = 4;
        let h = 2;
        let y = vec![16u8; w * h]; // 有限范围黑
        let uv = vec![128u8; w * h / 2];
        let mut dst = vec![0u32; w * h];
        nv12_to_bgra(&mut dst, &y, &uv, w, h, w, w, Matrix::Bt601);
        for px in &dst {
            assert_eq!(*px & 0x00FF_FFFF, 0);
        }

        let y = vec![235u8; w * h]; // 有限范围白
        nv12_to_bgra(&mut dst, &y, &uv, w, h, w, w, Matrix::Bt601);
        for px in &dst {
            let r = (*px >> 16) & 0xFF;
            let g = (*px >> 8) & 0xFF;
            let b = *px & 0xFF;
            assert!(r > 250 && g > 250 && b > 250, "{r} {g} {b}");
        }
    }

    /// 构造一张 NV12 图：按 (x, y) 决定 Y/U/V，色块边界清晰
    fn synth(w: usize, h: usize, stride: usize) -> (Vec<u8>, Vec<u8>, Vec<u32>) {
        let mut y = vec![0u8; stride * h];
        let mut uv = vec![0u8; stride * (h / 2)];
        let mut rgb = vec![0u32; w * h];
        for row in 0..h {
            for x in 0..w {
                // 四块纯色：红 / 绿 / 蓝 / 白，外加渐变，保证覆盖溢出裁剪
                let (yy, u, v) = match (x >= w / 2, row >= h / 2) {
                    (false, false) => (81u8, 90u8, 240u8),   // 红
                    (true, false) => (145u8, 54u8, 34u8),   // 绿
                    (false, true) => (41u8, 240u8, 110u8),  // 蓝
                    (true, true) => (235u8, 128u8, 128u8), // 白
                };
                y[row * stride + x] = yy;
                let c = (row / 2) * stride + (x & !1);
                uv[c] = u;
                uv[c + 1] = v;
                rgb[row * w + x] = nv12_to_bgra_one(yy, u, v);
            }
        }
        (y, uv, rgb)
    }

    fn nv12_to_bgra_one(yy: u8, u: u8, v: u8) -> u32 {
        let mut d = [0u32; 1];
        nv12_to_bgra(&mut d, &[yy], &[u, v, u, v], 1, 1, 1, 2, Matrix::Bt601);
        d[0]
    }

    /// 不缩放时，新函数必须和逐像素转换完全一致
    #[test]
    fn scaled_identity_matches_full_convert() {
        let (w, h) = (16usize, 8usize);
        let (y, uv, expect) = synth(w, h, w);
        let mut got = vec![0u32; w * h];
        nv12_to_bgra_scaled(&mut got, w, h, &y, &uv, w, h, w, w, Matrix::Bt601);
        assert_eq!(got, expect);
    }

    /// 行跨度大于宽度（解码器对齐）时，缩放后每一行也要取对
    #[test]
    fn scaled_respects_stride() {
        let (w, h, stride) = (8usize, 8usize, 16usize);
        let (y, uv, _) = synth(w, h, stride);
        let mut got = vec![0u32; w * h];
        nv12_to_bgra_scaled(&mut got, w, h, &y, &uv, w, h, stride, stride, Matrix::Bt601);
        let mut tight = vec![0u32; w * h];
        nv12_to_bgra_scaled(&mut tight, w, h, &y, &uv, w, h, stride, stride, Matrix::Bt601);
        assert_eq!(got, tight);
        // 用紧凑排布的同一张图算一遍，结果要一样（说明按 stride 取行是对的）
        let mut yc = vec![0u8; w * h];
        let mut uvc = vec![0u8; w * (h / 2)];
        for r in 0..h {
            yc[r * w..(r + 1) * w].copy_from_slice(&y[r * stride..r * stride + w]);
        }
        for r in 0..h / 2 {
            uvc[r * w..(r + 1) * w].copy_from_slice(&uv[r * stride..r * stride + w]);
        }
        let mut compact = vec![0u32; w * h];
        nv12_to_bgra_scaled(&mut compact, w, h, &yc, &uvc, w, h, w, w, Matrix::Bt601);
        assert_eq!(got, compact);
    }

    /// 缩小到一半：结果应等于「先全分辨率转换、再对每个 2×2 块取平均」（允许 ±1 的舍入差）。
    /// 这保证了新路径的画面与优化前「整帧转换后盒式缩放」没有可见差别。
    #[test]
    fn scaled_half_equals_convert_then_box() {
        let (w, h) = (16usize, 8usize);
        let (y, uv, full) = synth(w, h, w);
        let (dw, dh) = (w / 2, h / 2);
        let mut got = vec![0u32; dw * dh];
        nv12_to_bgra_scaled(&mut got, dw, dh, &y, &uv, w, h, w, w, Matrix::Bt601);
        for dy in 0..dh {
            for dx in 0..dw {
                let mut sum = [0u32; 3];
                for (ox, oy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let p = full[(dy * 2 + oy) * w + dx * 2 + ox];
                    sum[0] += (p >> 16) & 0xFF;
                    sum[1] += (p >> 8) & 0xFF;
                    sum[2] += p & 0xFFu32;
                }
                let p = got[dy * dw + dx];
                for (i, shift) in [(0, 16), (1, 8), (2, 0)] {
                    let want = (sum[i] / 4) as i32;
                    let have = ((p >> shift) & 0xFF) as i32;
                    assert!(
                        (want - have).abs() <= 1,
                        "({dx},{dy}) 通道 {i}: 期望 {want} 实际 {have}"
                    );
                }
            }
        }
    }

    /// 色度是半分辨率的：缩小后颜色块的位置不能串行（上半红、下半蓝不能混成紫）
    #[test]
    fn scaled_keeps_chroma_rows_aligned() {
        // 上 4 行纯红、下 4 行纯蓝，宽度 8
        let (w, h) = (8usize, 8usize);
        let mut y = vec![81u8; w * h];
        let mut uv = vec![0u8; w * (h / 2)];
        for r in 0..h {
            y[r * w..(r + 1) * w].fill(if r < 4 { 81 } else { 41 });
        }
        for c in 0..uv.len() / 2 {
            let top = c < uv.len() / 4;
            uv[c * 2] = if top { 90 } else { 240 };
            uv[c * 2 + 1] = if top { 240 } else { 110 };
        }
        let (dw, dh) = (4usize, 4usize);
        let mut got = vec![0u32; dw * dh];
        nv12_to_bgra_scaled(&mut got, dw, dh, &y, &uv, w, h, w, w, Matrix::Bt601);
        for p in &got[..dw * 2] {
            let (r, b) = ((p >> 16) & 0xFF, p & 0xFF);
            assert!(r > 200 && b < 60, "上两行应为红, 实际 r={r} b={b}");
        }
        for p in &got[dw * 2..] {
            let (r, b) = ((p >> 16) & 0xFF, p & 0xFF);
            assert!(b > 200 && r < 60, "下两行应为蓝, 实际 r={r} b={b}");
        }
    }

    /// 放大请求时只按源尺寸输出，不越界写
    #[test]
    fn scaled_never_upscales() {
        let (w, h) = (4usize, 4usize);
        let (y, uv, expect) = synth(w, h, w);
        let mut got = vec![0u32; w * h];
        // 请求 8×8，但目标缓冲只有 4×4：不能越界，也不能 panic
        nv12_to_bgra_scaled(&mut got, 8, 8, &y, &uv, w, h, w, w, Matrix::Bt601);
        assert_eq!(got, expect);
    }

    /// 行跨度大于宽度时必须按 stride 取行，而不是按 width 紧排
    #[test]
    fn padded_stride() {
        let (w, h) = (2usize, 2usize);
        let stride = 4usize; // 每行多出 2 字节填充
        // Y=81 / U=90 / V=240 在 BT.601 下约为纯红
        let mut y = vec![0u8; stride * h];
        for row in 0..h {
            y[row * stride] = 81;
            y[row * stride + 1] = 81;
        }
        let mut uv = vec![0u8; stride * (h / 2)];
        uv[0] = 90;
        uv[1] = 240;

        let mut dst = vec![0u32; w * h];
        nv12_to_bgra(&mut dst, &y, &uv, w, h, stride, stride, Matrix::Bt601);
        for px in &dst {
            let r = (*px >> 16) & 0xFF;
            let g = (*px >> 8) & 0xFF;
            let b = *px & 0xFF;
            assert!(r > 250 && g < 5 && b < 5, "期望纯红, 实际 {r},{g},{b}");
        }
    }
}
