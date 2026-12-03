//! 照片拼片:把一组照片合成为 AVI(MJPEG)视频。

use anyhow::{anyhow, Result};
use image::GenericImageView;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// 合成进度事件(供界面展示)。
#[derive(Debug, Clone)]
pub enum Progress {
    Frames { done: usize, total: usize },
    Done { path: PathBuf, frames: usize },
    Failed(String),
}

/// 合成参数:分辨率、帧率、每图停留、渐变帧数、JPEG 质量。
#[derive(Debug, Clone)]
pub struct MovieOptions {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub secs_per_photo: f32,
    pub fade_frames: u32,
    pub quality: u8,
}

impl Default for MovieOptions {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 12,
            secs_per_photo: 2.0,
            fade_frames: 6,
            quality: 85,
        }
    }
}

/// 合法化参数并算总帧数。
fn plan(o: &MovieOptions, photos: usize) -> Result<(usize, usize, usize)> {
    if photos == 0 {
        return Err(anyhow!("没有可合成的照片"));
    }
    if o.fps == 0 || o.width == 0 || o.height == 0 {
        return Err(anyhow!("合成参数无效"));
    }
    let hold = ((o.secs_per_photo * o.fps as f32).round() as usize).max(o.fade_frames as usize + 1);
    let fade = o.fade_frames as usize;
    let total = hold
        .saturating_mul(photos)
        .saturating_add(fade.saturating_mul(photos.saturating_sub(1)));
    Ok((hold, fade, total))
}

fn put<T: Write>(w: &mut T, v: &[u8]) -> Result<()> {
    w.write_all(v).map_err(Into::into)
}

fn u32le(w: &mut impl Write, v: u32) -> Result<()> {
    put(w, &v.to_le_bytes())
}

fn i32le(w: &mut impl Write, v: i32) -> Result<()> {
    put(w, &v.to_le_bytes())
}

fn u16le(w: &mut impl Write, v: u16) -> Result<()> {
    put(w, &v.to_le_bytes())
}

/// 把一张图缩放居中到画布,留黑边不拉伸。
fn fit_canvas(src: &image::DynamicImage, width: u32, height: u32) -> image::RgbaImage {
    let mut canvas = image::RgbaImage::from_pixel(width, height, image::Rgba([0, 0, 0, 255]));
    let resized = src.resize(width, height, image::imageops::FilterType::Lanczos3);
    let (rw, rh) = resized.dimensions();
    let x = (width.saturating_sub(rw)) / 2;
    let y = (height.saturating_sub(rh)) / 2;
    image::imageops::overlay(&mut canvas, &resized, x as i64, y as i64);
    canvas
}

/// 两帧线性渐变。
fn blend(a: &image::RgbaImage, b: &image::RgbaImage, t: f32) -> image::RgbaImage {
    let mut out = a.clone();
    for ((pa, pb), po) in a.pixels().zip(b.pixels()).zip(out.pixels_mut()) {
        for k in 0..3 {
            let v = pa[k] as f32 * (1.0 - t) + pb[k] as f32 * t;
            po[k] = v.round().clamp(0.0, 255.0) as u8;
        }
        po[3] = 255;
    }
    out
}

/// 把一帧编码成 JPEG 字节。
fn jpeg_bytes(frame: &image::RgbaImage, quality: u8) -> Result<Vec<u8>> {
    let rgb = image::DynamicImage::ImageRgba8(frame.clone()).to_rgb8();
    let mut buf = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality)
        .encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| anyhow!("JPEG 编码失败: {e}"))?;
    Ok(buf)
}

fn write_avih(w: &mut impl Write, o: &MovieOptions, total: u32) -> Result<()> {
    put(w, b"avih")?;
    u32le(w, 56)?;
    u32le(w, 1_000_000 / o.fps.max(1))?;
    u32le(w, 0)?;
    u32le(w, 0)?;
    u32le(w, 0x10)?;
    u32le(w, total)?;
    u32le(w, 0)?;
    u32le(w, 1)?;
    u32le(w, o.width * o.height * 3)?;
    u32le(w, o.width)?;
    u32le(w, o.height)?;
    for _ in 0..4 {
        u32le(w, 0)?;
    }
    Ok(())
}

fn write_strh(w: &mut impl Write, o: &MovieOptions, total: u32) -> Result<()> {
    put(w, b"strh")?;
    u32le(w, 56)?;
    put(w, b"vids")?;
    put(w, b"MJPG")?;
    u32le(w, 0)?;
    u16le(w, 0)?;
    u16le(w, 0)?;
    u32le(w, 0)?;
    u32le(w, 1)?;
    u32le(w, o.fps)?;
    u32le(w, 0)?;
    u32le(w, total)?;
    u32le(w, o.width * o.height * 3)?;
    u32le(w, u32::MAX)?;
    u32le(w, 0)?;
    i32le(w, 0)?;
    i32le(w, 0)?;
    i32le(w, o.width as i32)?;
    i32le(w, o.height as i32)?;
    Ok(())
}

fn write_strf(w: &mut impl Write, o: &MovieOptions) -> Result<()> {
    put(w, b"strf")?;
    u32le(w, 40)?;
    u32le(w, 40)?;
    i32le(w, o.width as i32)?;
    i32le(w, o.height as i32)?;
    u16le(w, 1)?;
    u16le(w, 24)?;
    put(w, b"MJPG")?;
    u32le(w, o.width * o.height * 3)?;
    i32le(w, 0)?;
    i32le(w, 0)?;
    u32le(w, 0)?;
    u32le(w, 0)?;
    Ok(())
}

/// 写一帧 JPEG 数据块(00dc)并记索引;返回块偏移。
fn write_frame(
    w: &mut BufWriter<File>,
    frame: &image::RgbaImage,
    o: &MovieOptions,
    movi_start: u64,
) -> Result<(u32, u32)> {
    let jpg = jpeg_bytes(frame, o.quality)?;
    let chunk_start = w.stream_position()?;
    put(w, b"00dc")?;
    u32le(w, jpg.len() as u32)?;
    put(w, &jpg)?;
    if jpg.len() % 2 == 1 {
        put(w, &[0])?;
    }
    Ok(((chunk_start - movi_start + 4) as u32, jpg.len() as u32))
}

/// 把照片拼成 AVI 文件,返回实际帧数。
pub fn make_movie(
    photos: &[PathBuf],
    out: &Path,
    o: &MovieOptions,
    mut report: impl FnMut(usize, usize),
) -> Result<usize> {
    let (hold, fade, total) = plan(o, photos.len())?;

    let file = File::create(out).map_err(|e| anyhow!("创建视频失败: {e}"))?;
    let mut w = BufWriter::new(file);

    put(&mut w, b"RIFF")?;
    u32le(&mut w, 0)?;
    put(&mut w, b"AVI ")?;

    put(&mut w, b"LIST")?;
    u32le(&mut w, 4 + (8 + 56) + 8 + (4 + 8 + 56 + 8 + 40))?;
    put(&mut w, b"hdrl")?;
    write_avih(&mut w, o, total as u32)?;
    put(&mut w, b"LIST")?;
    u32le(&mut w, 4 + (8 + 56) + (8 + 40))?;
    put(&mut w, b"strl")?;
    write_strh(&mut w, o, total as u32)?;
    write_strf(&mut w, o)?;

    put(&mut w, b"LIST")?;
    let movi_size_pos = w.stream_position()?;
    u32le(&mut w, 0)?;
    put(&mut w, b"movi")?;
    let movi_start = w.stream_position()?;

    let mut index: Vec<(u32, u32)> = Vec::with_capacity(total);
    let mut done = 0usize;
    let mut cur: Option<image::RgbaImage> = None;

    for (i, path) in photos.iter().enumerate() {
        let img = image::open(path)
            .map_err(|e| anyhow!("读取图片失败 {}: {e}", path.display()))?;
        let next = fit_canvas(&img, o.width, o.height);
        drop(img);

        let base = cur.take();
        if let Some(a) = base {
            for step in 1..=fade {
                let t = step as f32 / (fade + 1) as f32;
                let frame = blend(&a, &next, t);
                index.push(write_frame(&mut w, &frame, o, movi_start)?);
                done += 1;
                report(done.min(total), total);
            }
        }
        for _ in 0..hold {
            index.push(write_frame(&mut w, &next, o, movi_start)?);
            done += 1;
            report(done.min(total), total);
        }
        cur = Some(next);
        let _ = i;
    }
    let movi_end = w.stream_position()?;

    put(&mut w, b"idx1")?;
    u32le(&mut w, (index.len() as u32) * 16)?;
    for (off, size) in &index {
        put(&mut w, b"00dc")?;
        u32le(&mut w, 0x10)?;
        u32le(&mut w, *off)?;
        u32le(&mut w, *size)?;
    }
    let file_end = w.stream_position()?;

    w.seek(SeekFrom::Start(movi_size_pos))?;
    u32le(&mut w, (movi_end - movi_start + 4) as u32)?;
    w.seek(SeekFrom::Start(4))?;
    u32le(&mut w, (file_end - 8) as u32)?;
    w.flush()?;

    Ok(index.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny(path: &std::path::Path, color: [u8; 3]) {
        let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([color[0], color[1], color[2], 255]));
        img.save(path).unwrap();
    }

    #[test]
    fn options_default_is_sane() {
        let o = MovieOptions::default();
        assert!(o.fps > 0);
        assert!(o.width > 0 && o.height > 0);
        assert!(o.quality > 0 && o.quality <= 100);
    }

    #[test]
    fn make_movie_rejects_empty() {
        let dir = std::env::temp_dir().join(format!("ml-movie-empty-{}", std::process::id()));
        let o = MovieOptions::default();
        let e = make_movie(&[], &dir.join("x.avi"), &o, |_, _| {}).unwrap_err();
        assert!(e.to_string().contains("没有"));
    }

    #[test]
    fn plan_counts_hold_plus_fades() {
        let o = MovieOptions {
            fps: 10,
            secs_per_photo: 0.3,
            fade_frames: 2,
            ..Default::default()
        };
        let (hold, fade, total) = plan(&o, 3).unwrap();
        assert_eq!(hold, 3);
        assert_eq!(fade, 2);
        assert_eq!(total, 3 * 3 + 2 * 2);
    }

    #[test]
    fn make_movie_writes_valid_avi_structure() {
        let dir = std::env::temp_dir().join(format!("ml-movie-avi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.png");
        let b = dir.join("b.png");
        tiny(&a, [255, 0, 0]);
        tiny(&b, [0, 0, 255]);
        let out = dir.join("out.avi");
        let o = MovieOptions {
            width: 64,
            height: 48,
            fps: 10,
            secs_per_photo: 0.2,
            fade_frames: 2,
            quality: 80,
        };
        let frames = make_movie(&[a, b], &out, &o, |_, _| {}).unwrap();
        let bytes = std::fs::read(&out).unwrap();
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"AVI ");
        let txt = String::from_utf8_lossy(&bytes);
        assert!(txt.contains("avih"));
        assert!(txt.contains("strh"));
        assert!(txt.contains("strf"));
        assert!(txt.contains("movi"));
        assert!(txt.contains("idx1"));
        assert_eq!(frames, 3 * 2 + 2);

        let rd32 = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let riff_size = rd32(4);
        assert_eq!(riff_size as usize, bytes.len() - 8);
        let movi = bytes.windows(4).position(|w| w == b"movi").unwrap();
        let movi_size = rd32(movi - 4);
        assert!(movi_size > 0 && (movi + 4 + movi_size as usize) <= bytes.len());
        let idx = bytes.windows(4).position(|w| w == b"idx1").unwrap();
        let n = rd32(idx + 4) / 16;
        assert_eq!(n as usize, frames);
        for i in 0..n as usize {
            let e = idx + 8 + i * 16;
            assert_eq!(&bytes[e..e + 4], b"00dc");
            let off = rd32(e + 8) as usize;
            let at = movi + off;
            assert_eq!(&bytes[at..at + 4], b"00dc", "第 {i} 帧索引偏移未指向数据块");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
