//! Bounded image decoding: refuses bombs from the header, then scales down to the working size.

use image::{DynamicImage, GenericImageView, ImageDecoder, ImageReader};
use std::io::Cursor;
use std::sync::{Mutex, PoisonError};

const MAX_SOURCE_PIXELS: u64 = 100_000_000;
/// Coordinates are 16 bits each in the pixel key and on the wire.
const MAX_DIMENSION: u32 = 65_535;

/// The decoders hold the whole source image, up to 800 MB for a 100 MP 16-bit PNG, so big ones
/// take turns.
const BIG_IMAGE_PIXELS: u64 = 16_000_000;
static BIG_IMAGE: Mutex<()> = Mutex::new(());

pub type Rgb = [u8; 3];

pub struct Raster {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<Rgb>,
}

pub fn decode(bytes: &[u8], max_pixels: u32) -> Result<Raster, String> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_SOURCE_PIXELS * 8);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(|e| e.to_string())?;

    let (width, height) = decoder.dimensions();
    let source_pixels = u64::from(width) * u64::from(height);
    if source_pixels == 0 {
        return Err("image has no pixels".into());
    }
    if source_pixels > MAX_SOURCE_PIXELS {
        return Err(format!("image dimensions too large: {width}x{height}"));
    }

    let sampled = {
        let _turn = (source_pixels > BIG_IMAGE_PIXELS)
            .then(|| BIG_IMAGE.lock().unwrap_or_else(PoisonError::into_inner));
        let image = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
        let step = (source_pixels as f64 / f64::from(max_pixels)).sqrt().floor().max(1.0) as u32;
        subsample(&image, step)
    };
    Ok(fit(sampled, max_pixels))
}

fn subsample(image: &DynamicImage, step: u32) -> Raster {
    let (width, height) = (image.width().div_ceil(step), image.height().div_ceil(step));
    let mut pixels = Vec::with_capacity(width as usize * height as usize);
    for y in 0..height {
        for x in 0..width {
            let [r, g, b, _] = image.get_pixel(x * step, y * step).0;
            pixels.push([r, g, b]);
        }
    }
    Raster { width: width as usize, height: height as usize, pixels }
}

fn fit(raster: Raster, max_pixels: u32) -> Raster {
    let (w, h) = (raster.width as f64, raster.height as f64);
    let max_side = f64::from(MAX_DIMENSION);
    let scale = (f64::from(max_pixels) / (w * h)).sqrt().min(max_side / w).min(max_side / h);
    if scale >= 1.0 {
        return raster;
    }
    let side = |s: f64| (s * scale).floor().clamp(1.0, max_side) as usize;
    resize(&raster, side(w), side(h))
}

/// Corner-aligned bilinear resize.
fn resize(src: &Raster, width: usize, height: usize) -> Raster {
    let ratio = |from: usize, to: usize| if to > 1 { (from - 1) as f32 / (to - 1) as f32 } else { 0.0 };
    let (x_scale, y_scale) = (ratio(src.width, width), ratio(src.height, height));

    let mut pixels = Vec::with_capacity(width * height);
    for y in 0..height {
        let gy = y as f32 * y_scale;
        let y0 = gy as usize;
        let y1 = (y0 + 1).min(src.height - 1);
        let fy = gy - y0 as f32;
        for x in 0..width {
            let gx = x as f32 * x_scale;
            let x0 = gx as usize;
            let x1 = (x0 + 1).min(src.width - 1);
            let fx = gx - x0 as f32;

            let at = |x: usize, y: usize| src.pixels[y * src.width + x];
            let (c00, c10, c01, c11) = (at(x0, y0), at(x1, y0), at(x0, y1), at(x1, y1));
            pixels.push(std::array::from_fn(|c| {
                let lerp = |a: f32, b: f32, t: f32| a + (b - a) * t;
                let top = lerp(c00[c].into(), c10[c].into(), fx);
                let bottom = lerp(c01[c].into(), c11[c].into(), fx);
                (lerp(top, bottom, fy) + 0.5) as u8
            }));
        }
    }
    Raster { width, height, pixels }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use image::{GrayImage, ImageFormat, RgbImage};

    const MAX: u32 = 2_000_000;

    pub fn encode(image: impl Into<DynamicImage>, format: ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        image.into().write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    fn gradient(w: u32, h: u32) -> RgbImage {
        RgbImage::from_fn(w, h, |x, y| {
            image::Rgb([(x * 255 / (w - 1)) as u8, (y * 255 / (h - 1)) as u8, ((x + y) * 255 / (w + h - 2)) as u8])
        })
    }

    #[test]
    fn small_images_keep_their_size_in_every_format() {
        for format in [ImageFormat::Jpeg, ImageFormat::Png, ImageFormat::WebP] {
            let r = decode(&encode(gradient(100, 80), format), MAX).unwrap();
            assert_eq!((r.width, r.height, r.pixels.len()), (100, 80, 8000), "{format:?}");
        }
    }

    #[test]
    fn large_images_are_scaled_under_the_cap() {
        // 2000 only needs the resize; 6000 is subsampled first.
        for side in [2000, 6000] {
            let r = decode(&encode(GrayImage::new(side, side), ImageFormat::Png), MAX).unwrap();
            assert!(r.pixels.len() <= MAX as usize);
            assert_eq!((r.width, r.width * r.height), (r.height, r.pixels.len()));
        }
    }

    #[test]
    fn bomb_is_refused_from_its_header() {
        // A PNG that is only a header claiming 50000x50000.
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\xc3\x50\0\0\xc3\x50\x08\x02\0\0\0".to_vec();
        let crc = png[12..].iter().fold(!0u32, |crc, &b| {
            (0..8).fold(crc ^ u32::from(b), |c, _| (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg()))
        });
        png.extend((!crc).to_be_bytes());
        png.extend(b"\0\0\0\0IDAT\x35\xaf\x06\x1e");
        let error = decode(&png, MAX).err().unwrap();
        assert!(error.contains("too large"), "{error}");
    }

    #[test]
    fn garbage_and_other_formats_are_refused() {
        assert!(decode(b"definitely not an image", MAX).is_err());
        assert!(decode(b"GIF89a\x01\0\x01\0\0\0\0;", MAX).is_err());
    }

    #[test]
    fn resize_is_corner_aligned() {
        let src = Raster { width: 2, height: 2, pixels: vec![[0; 3], [90; 3], [90; 3], [180; 3]] };
        let out = resize(&src, 4, 4).pixels;
        assert_eq!((out[0], out[1], out[4], out[15]), ([0; 3], [30; 3], [30; 3], [180; 3]));
    }
}
