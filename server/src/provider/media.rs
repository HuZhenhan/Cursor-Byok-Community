//! 压缩请求里附带的图片。
//!
//! Cursor 会把整段对话里的历史截图原样放进每一轮请求：实测一条 666 条消息的会话
//! 带着 66 张截图，图片 base64 共 33.9 MB，经本机代理上传要 30–55 秒，首字延迟与
//! 上传中途断连都来自这里。这里采用 Baocode 的规则：长边超过 1568 像素的等比缩小，
//! 不透明 PNG（截图）转成 JPEG q80，透明 PNG 只缩放并做无损重压。
use std::{borrow::Cow, io::Cursor};

use image::{codecs::png::PngEncoder, DynamicImage, ImageEncoder};

/// 小于这个字节数的 PNG 不值得转成 JPEG。
const JPEG_FROM: usize = 64 * 1024;
/// 图片长边的上限，超过就等比缩小。
const MAX_SIDE: u32 = 1568;
/// 截图转 JPEG 的质量。
const JPEG_QUALITY: u8 = 80;
/// 透明 PNG 无损重压的门槛。
const RECODE_THRESHOLD: usize = 200 * 1024;

pub(crate) struct Media<'a> {
    pub mime_type: Cow<'a, str>,
    pub data: Cow<'a, [u8]>,
}

/// 缩放超长边的图片，并把不透明 PNG 截图转成 JPEG；没有收益或无法解码时保持原样。
pub(crate) fn shrink<'a>(mime_type: &'a str, data: &'a [u8]) -> Media<'a> {
    let original = || Media {
        mime_type: Cow::Borrowed(mime_type),
        data: Cow::Borrowed(data),
    };
    let Ok(format) = image::guess_format(data) else {
        return original();
    };
    if !matches!(
        format,
        image::ImageFormat::Png | image::ImageFormat::Jpeg | image::ImageFormat::WebP
    ) {
        return original();
    }
    let Ok(decoded) = image::load_from_memory_with_format(data, format) else {
        return original();
    };
    let oversized = decoded.width().max(decoded.height()) > MAX_SIDE;
    if !oversized && (format != image::ImageFormat::Png || data.len() < JPEG_FROM) {
        return original();
    }
    let opaque = is_opaque(&decoded);
    let resized = oversized.then(|| {
        decoded.resize(
            MAX_SIDE,
            MAX_SIDE,
            image::imageops::FilterType::Triangle,
        )
    });
    let source = resized.as_ref().unwrap_or(&decoded);
    if opaque {
        if let Some(jpeg) = encode_jpeg(source) {
            if oversized || jpeg.len() < data.len() {
                return Media {
                    mime_type: Cow::Borrowed("image/jpeg"),
                    data: Cow::Owned(jpeg),
                };
            }
        }
    }
    if oversized {
        if let Some(png) = encode_png(source) {
            return Media {
                mime_type: Cow::Borrowed("image/png"),
                data: Cow::Owned(png),
            };
        }
        return original();
    }
    if data.len() >= RECODE_THRESHOLD {
        if let Some(png) = encode_png(source) {
            if png.len() < data.len() {
                return Media {
                    mime_type: Cow::Borrowed("image/png"),
                    data: Cow::Owned(png),
                };
            }
        }
    }
    original()
}

fn is_opaque(image: &DynamicImage) -> bool {
    if !image.color().has_alpha() {
        return true;
    }
    image.to_rgba8().pixels().all(|pixel| pixel[3] == 255)
}

fn encode_jpeg(image: &DynamicImage) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY);
    encoder.encode_image(image).ok()?;
    Some(out)
}

fn encode_png(image: &DynamicImage) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let encoder = PngEncoder::new_with_quality(
        Cursor::new(&mut out),
        image::codecs::png::CompressionType::Best,
        image::codecs::png::FilterType::Adaptive,
    );
    encoder
        .write_image(
            image.as_bytes(),
            image.width(),
            image.height(),
            image.color().into(),
        )
        .ok()?;
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GenericImageView, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};

    /// 生成一张带条纹的“截图”：大面积白底加黑条，弱压缩保存，用来验证能压小。
    fn screenshot(width: u32, height: u32) -> Vec<u8> {
        let mut buffer = RgbImage::from_pixel(width, height, Rgb([255, 255, 255]));
        for y in (0..height).step_by(24) {
            for x in 0..width {
                for dy in 0..10 {
                    if y + dy < height {
                        buffer.put_pixel(x, y + dy, Rgb([20, 20, 20]));
                    }
                }
            }
        }
        let mut out = Vec::new();
        PngEncoder::new_with_quality(
            Cursor::new(&mut out),
            image::codecs::png::CompressionType::Fast,
            image::codecs::png::FilterType::NoFilter,
        )
        .write_image(
            buffer.as_raw(),
            width,
            height,
            image::ExtendedColorType::Rgb8,
        )
        .expect("encode");
        out
    }

    fn jpeg(width: u32, height: u32) -> Vec<u8> {
        let mut buffer = RgbImage::from_pixel(width, height, Rgb([200, 30, 30]));
        for (x, y, pixel) in buffer.enumerate_pixels_mut() {
            *pixel = Rgb([(x % 251) as u8, (y % 251) as u8, ((x + y) % 251) as u8]);
        }
        let mut out = Vec::new();
        buffer
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Jpeg)
            .expect("encode");
        out
    }

    fn transparent_png(width: u32, height: u32) -> Vec<u8> {
        let mut buffer = RgbaImage::from_pixel(width, height, Rgba([255, 255, 255, 255]));
        for (x, y, pixel) in buffer.enumerate_pixels_mut() {
            if x < width / 2 {
                *pixel = Rgba([(x % 251) as u8, (y % 251) as u8, 10, 128]);
            }
        }
        let mut out = Vec::new();
        PngEncoder::new_with_quality(
            Cursor::new(&mut out),
            image::codecs::png::CompressionType::Fast,
            image::codecs::png::FilterType::NoFilter,
        )
        .write_image(
            buffer.as_raw(),
            width,
            height,
            image::ExtendedColorType::Rgba8,
        )
        .expect("encode");
        out
    }

    #[test]
    fn large_png_screenshot_becomes_smaller_jpeg() {
        let source = screenshot(1200, 800);
        assert!(source.len() > JPEG_FROM, "fixture too small");

        let shrunk = shrink("image/png", &source);
        assert_eq!(shrunk.mime_type, "image/jpeg");
        assert!(shrunk.data.len() < source.len() / 4);

        let after = image::load_from_memory(shrunk.data.as_ref()).expect("decodable");
        assert_eq!(after.dimensions(), (1200, 800));
    }

    #[test]
    fn oversized_screenshot_is_scaled_to_max_side() {
        let source = screenshot(2400, 1600);
        let shrunk = shrink("image/png", &source);
        assert_eq!(shrunk.mime_type, "image/jpeg");
        let after = image::load_from_memory(shrunk.data.as_ref()).expect("decodable");
        assert_eq!(after.dimensions().0.max(after.dimensions().1), MAX_SIDE);
        assert!(shrunk.data.len() < source.len());
    }

    #[test]
    fn oversized_jpeg_is_scaled_to_max_side() {
        let source = jpeg(2400, 1600);
        let shrunk = shrink("image/jpeg", &source);
        assert_eq!(shrunk.mime_type, "image/jpeg");
        let after = image::load_from_memory(shrunk.data.as_ref()).expect("decodable");
        assert_eq!(after.dimensions().0.max(after.dimensions().1), MAX_SIDE);
    }

    #[test]
    fn transparent_png_stays_png() {
        let source = transparent_png(1200, 800);
        assert!(source.len() > JPEG_FROM);
        let shrunk = shrink("image/png", &source);
        assert_eq!(shrunk.mime_type, "image/png");
        let after = image::load_from_memory(shrunk.data.as_ref()).expect("decodable");
        assert_eq!(after.dimensions(), (1200, 800));
    }

    #[test]
    fn small_jpeg_passes_through() {
        let source = jpeg(800, 600);
        let shrunk = shrink("image/jpeg", &source);
        assert_eq!(shrunk.mime_type, "image/jpeg");
        assert_eq!(shrunk.data.as_ref(), source.as_slice());
    }

    #[test]
    fn small_images_pass_through() {
        let source = screenshot(16, 16);
        let shrunk = shrink("image/png", &source);
        assert_eq!(shrunk.data.as_ref(), source.as_slice());
    }
}
