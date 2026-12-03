//! 图像着色器效果(六边形单元化、波纹、晶格、瀑布、HSL 等)的实现模块。

use image::{Rgba, RgbaImage};

/// 六边形格的行距系数。
const SQRT3: f32 = 1.7320508;
/// 第二套六边形格的错位系数。
const HALF_SQRT3: f32 = 0.8660254;

/// 将 `v` 钳进 `[0, max]` 区间。
fn clamp_lo_hi(v: f32, max: f32) -> f32 {
    if v >= 0.0 {
        if v <= max {
            v
        } else {
            max
        }
    } else {
        0.0
    }
}

/// 对称轴上的钳位:`v` 越界时取 `±bound`。
fn clamp_sym(v: f32, bound: f32) -> f32 {
    if v >= -bound {
        if v <= bound {
            v
        } else {
            bound
        }
    } else {
        -bound
    }
}

/// 波纹块宽钳进 `1..100`。
fn clamp_grid(v: f32) -> f32 {
    if v >= 1.0 {
        if v > 100.0 {
            100.0
        } else {
            v
        }
    } else {
        1.0
    }
}

/// 钳位 + 取整后的采样点。
fn sampled(src: &RgbaImage, x: f32, y: f32) -> Rgba<u8> {
    let (w, h) = src.dimensions();
    let mx = w.saturating_sub(1) as f32;
    let my = h.saturating_sub(1) as f32;
    let ix = clamp_lo_hi(x, mx).round() as u32;
    let iy = clamp_lo_hi(y, my).round() as u32;
    *src.get_pixel(ix.min(mx as u32), iy.min(my as u32))
}

/// 六边形单元化(HexCells):按六边形格将整幅图像素单元化。
pub fn hexcells(img: &mut RgbaImage, cell: f32) {
    if cell < 1.0 {
        return;
    }
    let (w, h) = img.dimensions();
    let src = img.clone();
    let cx = (w / 2) as f32;
    let cy = (h / 2) as f32;
    let row = cell * SQRT3;
    let bx = cx + cell * 0.5;
    let by = cy + cell * HALF_SQRT3;
    for y in 0..h {
        let fy = y as f32;
        for x in 0..w {
            let fx = x as f32;
            let ax = cx + cell * ((fx - cx) / cell + 0.5).floor() - fx;
            let ay = cy + row * ((fy - cy) / row + 0.5).floor() - fy;
            let c_x = bx + cell * ((fx - bx) / cell + 0.5).floor() - fx;
            let c_y = by + row * ((fy - by) / row + 0.5).floor() - fy;
            let (dx, dy) = if c_x * c_x + c_y * c_y <= ax * ax + ay * ay {
                (c_x, c_y)
            } else {
                (ax, ay)
            };
            img.put_pixel(x, y, sampled(&src, fx + dx, fy + dy));
        }
    }
}

/// 块状波纹(RippleBlocks):按横纵正弦/余弦位移对整幅图做波纹扰动。
pub fn ripple_blocks(
    img: &mut RgbaImage,
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    ph_x: f32,
    ph_y: f32,
) {
    let (w, h) = img.dimensions();
    let src = img.clone();
    let bx = clamp_grid(bx);
    let by = clamp_grid(by);
    for y in 0..h {
        let fy = y as f32;
        let sy = fy + ay * (fy / by + ph_y).cos();
        for x in 0..w {
            let fx = x as f32;
            let sx = fx + ax * (fx / bx + ph_x).sin();
            img.put_pixel(x, y, sampled(&src, sx, sy));
        }
    }
}

/// 圆周边缘外翻(CircleSplash):将圆外像素替换为同角度圆周上的像素。
pub fn circle_splash(img: &mut RgbaImage, fx: f32, fy: f32, radius: f32) {
    let (w, h) = img.dimensions();
    if !(0.0..=300.0).contains(&radius) {
        return;
    }
    let (fw, fh) = (w as f32, h as f32);
    let cx = fw * fx;
    let cy = fh * fy;
    if !(0.0..fw).contains(&cx) || !(0.0..fh).contains(&cy) {
        return;
    }
    let src = img.clone();
    for y in 0..h {
        let dy = y as f32 - cy;
        for x in 0..w {
            let dx = x as f32 - cx;
            let r = (dx * dx + dy * dy).sqrt();
            if r < radius {
                continue;
            }
            let k = radius / r;
            img.put_pixel(x, y, sampled(&src, cx + dx * k, cy + dy * k));
        }
    }
}

/// 晶格化(Crystallize):按三套叠加格网将整幅图像素单元化。
pub fn crystallize(img: &mut RgbaImage, cell: f32) {
    let (w, h) = img.dimensions();
    if !(1.0..=300.0).contains(&cell) {
        return;
    }
    let src = img.clone();
    let c3 = cell * 0.95;
    for y in 0..h {
        let fy = y as f32;
        for x in 0..w {
            let fx = x as f32;
            let (px, py) = (fx - 2400.0, fy + 100.0);
            let i = ((py * -0.309 + px * 0.951) / cell).floor() + 0.5;
            let j = ((px * 0.309 + py * 0.951) / cell).floor() + 0.5;
            let one = (
                i * cell * 0.951 + j * cell * 0.309 + 2400.0,
                i * cell * -0.309 + j * cell * 0.951 - 100.0,
            );
            let (px, py) = (fx + 100.0, fy - 2400.0);
            let i = ((py * -0.5 + px * 0.866) / cell).floor() + 0.5;
            let j = ((px * 0.5 + py * 0.866) / cell).floor() + 0.5;
            let two = (
                i * cell * 0.866 + j * cell * 0.5 - 100.0,
                i * cell * -0.5 + j * cell * 0.866 + 2400.0,
            );
            let d1 = (one.0 - fx) * (one.0 - fx) + (one.1 - fy) * (one.1 - fy);
            let d2 = (two.0 - fx) * (two.0 - fx) + (two.1 - fy) * (two.1 - fy);
            let (mut bx, mut by) = if d1 <= d2 { one } else { two };
            let three = (
                c3 * ((fx / c3).floor() + 0.5),
                c3 * ((fy / c3).floor() + 0.5),
            );
            let db = (bx - fx) * (bx - fx) + (by - fy) * (by - fy);
            let d3 = (three.0 - fx) * (three.0 - fx) + (three.1 - fy) * (three.1 - fy);
            if d3 < db {
                bx = three.0;
                by = three.1;
            }
            img.put_pixel(x, y, sampled(&src, bx, by));
        }
    }
}

/// 瀑布折叠(Waterfall):按角度把折叠线一侧的内容塌到线上。
pub fn waterfall(img: &mut RgbaImage, fx: f32, fy: f32, angle: f32) {
    let (w, h) = img.dimensions();
    if !(0.0..=270.0).contains(&angle) {
        return;
    }
    let (fw, fh) = (w as f32, h as f32);
    let lx = fw * fx;
    let ly = fh * fy;
    if !(0.0..fw).contains(&lx) || !(0.0..fh).contains(&ly) {
        return;
    }
    let src = img.clone();
    for y in 0..h {
        let fyv = y as f32;
        for x in 0..w {
            let fxv = x as f32;
            let (sx, sy) = if angle < 90.0 {
                if fyv < ly {
                    (fxv, ly)
                } else {
                    (fxv, fyv)
                }
            } else if angle < 180.0 {
                if fxv >= lx {
                    (lx, fyv)
                } else {
                    (fxv, fyv)
                }
            } else if angle < 270.0 {
                if fyv >= ly {
                    (fxv, ly)
                } else {
                    (fxv, fyv)
                }
            } else if fxv < lx {
                (lx, fyv)
            } else {
                (fxv, fyv)
            };
            img.put_pixel(x, y, sampled(&src, sx, sy));
        }
    }
}

/// HSL 三通道滤镜(HslFilter):对色相、饱和度、亮度三轴做偏移调整。
pub fn hsl_filter(img: &mut RgbaImage, hue: f32, sat: f32, lum: f32) {
    let hue = clamp_sym(hue, 180.0);
    let sat = clamp_sym(sat, 100.0);
    let lum = clamp_sym(lum, 100.0);
    for p in img.pixels_mut() {
        let r = p[0] as f32 / 255.0;
        let g = p[1] as f32 / 255.0;
        let b = p[2] as f32 / 255.0;
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let delta = max - min;
        let light = (max + min) * 0.5;
        let mut h = if max == min {
            0.0
        } else if r == max {
            let mut v = (g - b) / delta * 60.0;
            while v >= 360.0 {
                v -= 360.0;
            }
            while v < 0.0 {
                v += 360.0;
            }
            v
        } else if g == max {
            (b - r) / delta * 60.0 + 120.0
        } else {
            (r - g) / delta * 60.0 + 240.0
        };
        let s = if max == min {
            0.0
        } else if light > 0.5 {
            delta / (2.0 - (max + min))
        } else {
            delta / (max + min)
        };
        h -= hue;
        let s = s * (sat / 100.0 + 1.0);
        let l = light + lum / 100.0;
        let q = if l >= 0.5 {
            (s + l) - s * l
        } else {
            (s + 1.0) * l
        };
        let pp = l * 2.0 - q;
        let base = h / 360.0;
        let mut rgb = [
            hue_channel(wrap(base + 1.0 / 3.0), q, pp),
            hue_channel(wrap(base), q, pp),
            hue_channel(wrap(base - 1.0 / 3.0), q, pp),
        ];
        for v in rgb.iter_mut() {
            *v = clamp_lo_hi(*v, 1.0);
        }
        p[0] = (rgb[0] * 255.0).round() as u8;
        p[1] = (rgb[1] * 255.0).round() as u8;
        p[2] = (rgb[2] * 255.0).round() as u8;
    }
}

/// 把色相分量绕回一圈。
fn wrap(t: f32) -> f32 {
    if t >= 0.0 {
        if t > 1.0 {
            t - 1.0
        } else {
            t
        }
    } else {
        t + 1.0
    }
}

/// 单个通道的扇区混合。
fn hue_channel(t: f32, q: f32, p: f32) -> f32 {
    if t < 1.0 / 6.0 {
        p + (q - p) * 6.0 * t
    } else if t < 0.5 {
        q
    } else if t < 2.0 / 3.0 {
        p + (q - p) * 6.0 * (2.0 / 3.0 - t)
    } else {
        p
    }
}

/// 涂抹:按双余弦位移采样,强度与尺度分别钳进 0..5、2..40。
pub fn smudge(img: &mut RgbaImage, strength: f32, scale: f32) {
    let strength = clamp_lo_hi(strength, 5.0);
    let scale = if scale < 2.0 {
        2.0
    } else if scale > 40.0 {
        40.0
    } else {
        scale
    };
    let amp = strength * 5.0 / scale;
    let src = img.clone();
    for y in 0..src.height() {
        for x in 0..src.width() {
            let fx = x as f32;
            let fy = y as f32;
            let wave = (fy / scale).cos() * (fx / (1.2 * scale)).cos();
            let d = amp * scale * scale * wave;
            img.put_pixel(x, y, sampled(&src, fx + d, fy + d));
        }
    }
}

/// 把 `v` 绕回 `[0, period)` 区间:负数先加整数倍,超出上界再减整数倍。
fn wrap_period(v: f32, period: f32) -> f32 {
    if !(period > 0.0) {
        return 0.0;
    }
    let mut v = v;
    if v < 0.0 {
        v += period * (-v / period).ceil();
    }
    if v >= period {
        v -= period * (v / period).floor();
    }
    v
}

/// 螺旋(Hypnotic):以中心为原点做角度-半径扭曲采样,并按半径衰减提亮。
///
/// `p0..p5` 依次为:中心横比例、中心纵比例、横向半径、纵向半径、横向相位、纵向相位;
/// 后两根轴必须落在 `0..=1`,否则整幅原样返回。参考 Picasa 3 同名着色器。
pub fn hypnotic(img: &mut RgbaImage, p0: f32, p1: f32, rx: f32, ry: f32, ph: f32, pv: f32) {
    let (w, h) = img.dimensions();
    let wm1 = w.saturating_sub(1) as f32;
    let hm1 = h.saturating_sub(1) as f32;
    // 越界的相位/中心参数按整幅直通处理,这里同样短路。
    if !(0.0 <= ph && ph <= 1.0 && 0.0 <= pv && pv <= 1.0) {
        return;
    }
    let cx = clamp_lo_hi(w as f32 * p0, wm1);
    let cy = clamp_lo_hi(h as f32 * p1, hm1);
    // 半径为 0 时除法失效,同样直通。
    if !(rx > 0.0 && ry > 0.0) {
        return;
    }
    let rx = clamp_lo_hi(rx, wm1);
    let ry = clamp_lo_hi(ry, hm1);
    let src = img.clone();
    for y in 0..h {
        for x in 0..w {
            let u = (x as f32 - cx) / rx;
            let v = (y as f32 - cy) / ry;
            let theta = v.atan2(u);
            let r = (u * u + v * v).sqrt();
            let gain = 1.0 / r.powf(0.1);
            let sx = wrap_period((theta.cos() / r + ph) * rx, rx);
            let sy = wrap_period(ry * (theta.sin() / r + pv), ry);
            let px = sampled(&src, sx, sy);
            // 三通道按增益放大后就近取整、超界钳到 255;透明度按参考件的做法置为不透明。
            let mul = |c: u8| -> u8 {
                let t = (c as f32 * gain).round();
                if t >= 256.0 || !t.is_finite() {
                    255
                } else if t < 0.0 {
                    0
                } else {
                    t as u8
                }
            };
            *img.get_pixel_mut(x, y) = Rgba([mul(px[0]), mul(px[1]), mul(px[2]), 255]);
        }
    }
}

/// 可调阈值:灰度低于低阈置黑、高于高阈置白,中间线性拉伸到三通道。
pub fn adjustable_threshold(img: &mut RgbaImage, lo: f32, hi: f32) {
    let mut lo = clamp_lo_hi(lo, 1.0);
    let mut hi = clamp_lo_hi(hi, 1.0);
    if lo > hi {
        std::mem::swap(&mut lo, &mut hi);
    }
    let span = hi - lo;
    for p in img.pixels_mut() {
        let t = (p[0] as f32 + p[1] as f32 + p[2] as f32) / (3.0 * 255.0);
        let v = if span <= 0.0 {
            if t >= hi {
                1.0
            } else {
                0.0
            }
        } else if t <= lo {
            0.0
        } else if t >= hi {
            1.0
        } else {
            (t - lo) / span
        };
        let b = (v * 255.0) as u8;
        p[0] = b;
        p[1] = b;
        p[2] = b;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 生成像素色值互不相同的渐变测试图。
    fn gradient(w: u32, h: u32) -> RgbaImage {
        let mut img = RgbaImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                img.put_pixel(
                    x,
                    y,
                    Rgba([
                        (x * 7 + y * 3) as u8 % 251,
                        (x * 13 + 5) as u8 % 253,
                        (y * 17 + 9) as u8 % 249,
                        255,
                    ]),
                );
            }
        }
        img
    }

    /// 断言输出图只使用原图已有的色值。
    fn assert_only_existing_colors(out: &RgbaImage, src: &RgbaImage) {
        let mut palette: std::collections::HashSet<[u8; 4]> = std::collections::HashSet::new();
        for p in src.pixels() {
            palette.insert(p.0);
        }
        for (i, p) in out.pixels().enumerate() {
            assert!(
                palette.contains(&p.0),
                "第 {i} 个像素 {:?} 不是原图里的色值",
                p.0
            );
        }
    }

    #[test]
    fn hexcells_keeps_grid_centre_and_replaces_its_neighbour() {
        let src = gradient(16, 16);
        let mut img = src.clone();
        hexcells(&mut img, 4.0);
        assert_eq!(
            img.get_pixel(8, 8).0,
            src.get_pixel(8, 8).0,
            "格心应保持自身颜色"
        );
        assert_eq!(
            img.get_pixel(9, 8).0,
            src.get_pixel(8, 8).0,
            "紧邻格心的像素应被换成格心颜色"
        );
        assert_ne!(img.as_raw(), src.as_raw(), "整体应被单元化");
        assert_only_existing_colors(&img, &src);
    }

    #[test]
    fn hexcells_below_unit_grid_is_identity() {
        let src = gradient(16, 16);
        let mut img = src.clone();
        hexcells(&mut img, 0.5);
        assert_eq!(img.as_raw(), src.as_raw(), "格长小于 1 时应整幅恒等");
    }

    #[test]
    fn ripple_blocks_shifts_only_the_amplified_axis() {
        let src = gradient(16, 16);
        // 振幅为 0:恒等
        let mut none = src.clone();
        ripple_blocks(&mut none, 0.0, 0.0, 20.0, 20.0, 0.0, 0.0);
        assert_eq!(none.as_raw(), src.as_raw(), "两根振幅都是 0 时应恒等");
        // 只给横轴振幅
        let mut img = src.clone();
        ripple_blocks(&mut img, 3.0, 0.0, 20.0, 20.0, 0.0, 0.0);
        for y in 0..16 {
            assert_eq!(
                img.get_pixel(0, y).0,
                src.get_pixel(0, y).0,
                "x=0 处相位为 0,应原地不动"
            );
        }
        assert_ne!(img.as_raw(), src.as_raw(), "有振幅时应产生位移");
        assert_only_existing_colors(&img, &src);
    }

    #[test]
    fn ripple_blocks_clamps_the_block_width() {
        // 块宽小于 1 与负块宽结果必须一致
        let src = gradient(16, 16);
        let mut a = src.clone();
        let mut b = src.clone();
        ripple_blocks(&mut a, 2.0, 0.0, 0.2, 20.0, 0.0, 0.0);
        ripple_blocks(&mut b, 2.0, 0.0, -7.0, 20.0, 0.0, 0.0);
        assert_eq!(a.as_raw(), b.as_raw(), "越界块宽都应钳到 1");
        let mut wide = src.clone();
        ripple_blocks(&mut wide, 2.0, 0.0, 5000.0, 5000.0, 0.0, 0.0);
        assert_only_existing_colors(&wide, &src);
    }

    #[test]
    fn circle_splash_pulls_outside_onto_the_ring() {
        let src = gradient(16, 16);
        let mut img = src.clone();
        circle_splash(&mut img, 0.5, 0.5, 4.0);
        // 圆心(半径内)与圆周上的像素保持原样
        assert_eq!(img.get_pixel(8, 8).0, src.get_pixel(8, 8).0, "圆内应原样");
        assert_eq!(
            img.get_pixel(8, 12).0,
            src.get_pixel(8, 12).0,
            "圆周本身原样"
        );
        assert_eq!(
            img.get_pixel(8, 0).0,
            src.get_pixel(8, 4).0,
            "圆外应换成同角度的圆周像素"
        );
        assert_only_existing_colors(&img, &src);
    }

    #[test]
    fn circle_splash_out_of_range_radius_is_identity() {
        let src = gradient(16, 16);
        let mut img = src.clone();
        circle_splash(&mut img, 0.5, 0.5, 301.0);
        assert_eq!(img.as_raw(), src.as_raw(), "半径超过 300 应整幅恒等");
        let mut img = src.clone();
        circle_splash(&mut img, 0.5, 0.5, -1.0);
        assert_eq!(img.as_raw(), src.as_raw(), "半径为负应整幅恒等");
        let mut img = src.clone();
        circle_splash(&mut img, 1.5, 0.5, 4.0);
        assert_eq!(img.as_raw(), src.as_raw(), "圆心落在图外应整幅恒等");
    }

    #[test]
    fn crystallize_collapses_colours_without_inventing_any() {
        let src = gradient(32, 32);
        let mut img = src.clone();
        crystallize(&mut img, 8.0);
        let unique = |im: &RgbaImage| -> usize {
            let mut set = std::collections::HashSet::new();
            for p in im.pixels() {
                set.insert(p.0);
            }
            set.len()
        };
        assert!(
            unique(&img) * 2 < unique(&src),
            "晶格化应大幅减少色数,实得 {} → {}",
            unique(&src),
            unique(&img)
        );
        assert_only_existing_colors(&img, &src);
        // 格长出界:两侧都恒等
        for bad in [0.5, 301.0] {
            let mut im = src.clone();
            crystallize(&mut im, bad);
            assert_eq!(im.as_raw(), src.as_raw(), "格长 {bad} 出界应恒等");
        }
    }

    #[test]
    fn waterfall_collapses_one_side_onto_the_line_and_keeps_the_other() {
        let src = gradient(16, 16);
        let mut img = src.clone();
        waterfall(&mut img, 0.5, 0.5, 0.0);
        // 角度 <90:上方行塌到折叠线
        for x in 0..16 {
            assert_eq!(
                img.get_pixel(x, 3).0,
                src.get_pixel(x, 8).0,
                "上方行应塌到折叠线"
            );
        }
        // 线下方保持原样
        assert_eq!(
            img.get_pixel(3, 12).0,
            src.get_pixel(3, 12).0,
            "另一侧应原样"
        );
        assert_eq!(
            img.get_pixel(3, 8).0,
            src.get_pixel(3, 8).0,
            "折叠线本身不变"
        );
    }

    #[test]
    fn waterfall_quadrants_pick_the_collapsing_axis() {
        let src = gradient(16, 16);
        // 90..180:线右侧的列塌到线上
        let mut img = src.clone();
        waterfall(&mut img, 0.5, 0.5, 120.0);
        assert_eq!(
            img.get_pixel(15, 2).0,
            src.get_pixel(8, 2).0,
            "右侧应塌到线上"
        );
        assert_eq!(img.get_pixel(2, 15).0, src.get_pixel(2, 15).0, "左侧应原样");
        // 270:线左侧的列塌到线上
        let mut img = src.clone();
        waterfall(&mut img, 0.5, 0.5, 270.0);
        assert_eq!(
            img.get_pixel(0, 2).0,
            src.get_pixel(8, 2).0,
            "左侧应塌到线上"
        );
        assert_eq!(img.get_pixel(15, 2).0, src.get_pixel(15, 2).0, "右侧应原样");
        // 出界恒等
        for bad in [-1.0, 271.0] {
            let mut im = src.clone();
            waterfall(&mut im, 0.5, 0.5, bad);
            assert_eq!(im.as_raw(), src.as_raw(), "角度 {bad} 出界应恒等");
        }
        assert_only_existing_colors(&img, &src);
    }

    #[test]
    fn hsl_filter_neutral_params_are_identity() {
        let src = gradient(16, 16);
        let mut img = src.clone();
        hsl_filter(&mut img, 0.0, 0.0, 0.0);
        assert_eq!(img.as_raw(), src.as_raw(), "三根轴都是 0 时应逐像素恒等");
    }

    #[test]
    fn hsl_filter_rotates_hue_by_the_signed_axis() {
        let mut img = RgbaImage::from_pixel(1, 1, Rgba([255, 0, 0, 128]));
        // hue=180 把红转成青
        hsl_filter(&mut img, 180.0, 0.0, 0.0);
        let p = img.get_pixel(0, 0).0;
        assert_eq!(p[0], 0, "红色转 180° 后红通道应归零,实得 {}", p[0]);
        assert_eq!((p[1], p[2]), (255, 255), "应得到青色,实得 {:?}", p);
        assert_eq!(p[3], 128, "透明度必须原样透传");
    }

    #[test]
    fn hsl_filter_saturates_and_lightens_on_the_documented_axes() {
        // sat = −100 应去色且亮度不变
        let mut img = RgbaImage::from_pixel(1, 1, Rgba([200, 60, 20, 255]));
        hsl_filter(&mut img, 0.0, -100.0, 0.0);
        let p = img.get_pixel(0, 0).0;
        assert_eq!(p[0], p[1]);
        assert_eq!(p[1], p[2]);
        assert_eq!(p[0], 110, "去色后应等于亮度 (max+min)/2,实得 {}", p[0]);
        // lum = +100 应得到纯白
        let mut img = RgbaImage::from_pixel(1, 1, Rgba([200, 60, 20, 255]));
        hsl_filter(&mut img, 0.0, 0.0, 100.0);
        assert_eq!(img.get_pixel(0, 0).0, [255, 255, 255, 255]);
        // 越界参数钳到边界:hue=9999 与 180 必须同结果
        let mut a = RgbaImage::from_pixel(1, 1, Rgba([10, 200, 90, 255]));
        let mut b = a.clone();
        hsl_filter(&mut a, 9999.0, 0.0, 0.0);
        hsl_filter(&mut b, 180.0, 0.0, 0.0);
        assert_eq!(a.as_raw(), b.as_raw(), "色相偏移应钳进 ±180");
    }

    #[test]
    fn smudge_zero_strength_is_identity() {
        let src = gradient(16, 16);
        let mut img = src.clone();
        smudge(&mut img, 0.0, 10.0);
        assert_eq!(img.as_raw(), src.as_raw(), "零强度应整幅恒等");
    }

    #[test]
    fn smudge_shifts_and_clamps_scale() {
        let src = gradient(24, 24);
        let mut img = src.clone();
        smudge(&mut img, 2.0, 10.0);
        assert_ne!(img.as_raw(), src.as_raw(), "有强度时应产生涂抹位移");
        assert_only_existing_colors(&img, &src);
        // 尺度越界钳到边界:2 与 -5 同结果,40 与 99 同结果
        let mut a = src.clone();
        let mut b = src.clone();
        smudge(&mut a, 2.0, 2.0);
        smudge(&mut b, 2.0, -5.0);
        assert_eq!(a.as_raw(), b.as_raw(), "尺度下界应钳到 2");
        let mut c = src.clone();
        let mut d = src.clone();
        smudge(&mut c, 2.0, 40.0);
        smudge(&mut d, 2.0, 99.0);
        assert_eq!(c.as_raw(), d.as_raw(), "尺度上界应钳到 40");
    }

    #[test]
    fn adjustable_threshold_binarises_and_stretches() {
        // 低于低阈置黑
        let mut img = RgbaImage::from_pixel(1, 1, Rgba([30, 30, 30, 200]));
        adjustable_threshold(&mut img, 0.2, 0.8);
        assert_eq!(img.get_pixel(0, 0).0, [0, 0, 0, 200]);
        // 高于高阈置白
        let mut img = RgbaImage::from_pixel(1, 1, Rgba([240, 240, 240, 77]));
        adjustable_threshold(&mut img, 0.2, 0.8);
        assert_eq!(img.get_pixel(0, 0).0, [255, 255, 255, 77]);
        // 中间线性:灰度 128/255 落在 (0.2,0.8) 内,拉伸后仍接近原值
        let mut img = RgbaImage::from_pixel(1, 1, Rgba([128, 128, 128, 255]));
        adjustable_threshold(&mut img, 0.2, 0.8);
        let p = img.get_pixel(0, 0).0;
        assert_eq!((p[0], p[1], p[2]), (128, 128, 128));
        assert_eq!(p[3], 255, "透明度必须原样透传");
    }

    #[test]
    fn adjustable_threshold_swaps_reversed_thresholds_and_clamps() {
        // 反序阈值应与正序同结果
        let mut a = RgbaImage::from_pixel(1, 1, Rgba([128, 128, 128, 255]));
        let mut b = a.clone();
        adjustable_threshold(&mut a, 0.2, 0.8);
        adjustable_threshold(&mut b, 0.8, 0.2);
        assert_eq!(a.as_raw(), b.as_raw());
        // 越界阈值钳进 0..1:0/1 与 -5/9 同结果
        let mut c = a.clone();
        adjustable_threshold(&mut c, -5.0, 9.0);
        assert_eq!(a.as_raw(), c.as_raw());
    }

    #[test]
    fn hypnotic_basic_behavior() {
        let sample = || {
            let mut img = RgbaImage::new(24, 24);
            for y in 0..24u32 {
                for x in 0..24u32 {
                    img.put_pixel(
                        x,
                        y,
                        Rgba([(x * 9 + y) as u8, (y * 7 + 3) as u8, (x * 3 + y * 5) as u8, 200]),
                    );
                }
            }
            img
        };
        // 相位越界 / 零半径都应整幅直通
        let mut gated = sample();
        hypnotic(&mut gated, 0.5, 0.5, 12.0, 12.0, 1.5, 0.5);
        assert_eq!(gated.as_raw(), sample().as_raw());
        let mut zero = sample();
        hypnotic(&mut zero, 0.5, 0.5, 0.0, 12.0, 0.5, 0.5);
        assert_eq!(zero.as_raw(), sample().as_raw());
        // 正常参数必须改变像素,且输出透明度置为不透明
        let mut out = sample();
        hypnotic(&mut out, 0.5, 0.5, 12.0, 12.0, 0.5, 0.5);
        assert_ne!(out.as_raw(), sample().as_raw());
        assert!(out.pixels().all(|p| p[3] == 255));
    }
}
