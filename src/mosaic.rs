//! Rebuilds the target image out of source pixels.
//!
//! Every pixel becomes one sortable key, most significant field first. Sorting both images' keys
//! is the whole matching algorithm:
//!
//! ```text
//! bit 63      subject (1) or background (0); the sign bit, so subject pixels sort first
//! bits 62-56  luminance, 0-127
//! bits 55-40  hue, 0-65534; 65535 marks greys
//! bits 39-32  spatial hash, scatters ties
//! bits 31-16  x
//! bits 15-0   y
//! ```

use crate::decode::{Raster, Rgb, decode};
use crate::mask::{Model, subject_mask};

pub const BYTES_PER_PARTICLE: usize = 7;

pub enum Error {
    /// The client sent something that is not a usable image.
    BadImage(String),
    Internal(String),
}

pub struct Mosaic {
    /// One particle per target pixel in raster order: source x and y (u16 big-endian), r, g, b.
    pub payload: Vec<u8>,
    pub source_size: (usize, usize),
    pub target_size: (usize, usize),
}

struct Lane {
    raster: Raster,
    keys: Vec<i64>,
}

pub fn build(model: &Model, source: &[u8], target: &[u8], max_pixels: u32) -> Result<Mosaic, Error> {
    let lane = |bytes| -> Result<Lane, Error> {
        let raster = decode(bytes, max_pixels).map_err(Error::BadImage)?;
        let mask = subject_mask(model, &raster).map_err(|e| Error::Internal(format!("{e:#}")))?;
        Ok(Lane::new(raster, &mask))
    };
    let (source, target) = std::thread::scope(|s| {
        let source = s.spawn(|| lane(source));
        let target = lane(target);
        (source.join().expect("source lane panicked"), target)
    });
    let (source, target) = (source?, target?);
    Ok(Mosaic {
        payload: map(&source, &target),
        source_size: (source.raster.width, source.raster.height),
        target_size: (target.raster.width, target.raster.height),
    })
}

impl Lane {
    fn new(raster: Raster, mask: &[bool]) -> Self {
        let mut keys: Vec<i64> = raster
            .pixels
            .iter()
            .zip(mask)
            .enumerate()
            .map(|(i, (&rgb, &subject))| key(subject, rgb, i % raster.width, i / raster.width))
            .collect();
        keys.sort_unstable();
        Lane { raster, keys }
    }

    /// Keys before this index are subject pixels, the rest are background.
    fn split(&self) -> usize {
        self.keys.partition_point(|&k| k < 0)
    }
}

fn map(source: &Lane, target: &Lane) -> Vec<u8> {
    let (src_len, tgt_len) = (source.keys.len(), target.keys.len());
    let (mut src_split, mut tgt_split) = (source.split(), target.split());
    // Without both a subject and a background on each side, match the images as one lane.
    if src_split == 0 || src_split == src_len || tgt_split == 0 || tgt_split == tgt_len {
        (src_split, tgt_split) = (src_len, tgt_len);
    }
    let subject_ratio = src_split as f32 / tgt_split as f32;
    let background_ratio = (src_len - src_split) as f32 / (tgt_len - tgt_split) as f32;

    let mut payload = vec![0; tgt_len * BYTES_PER_PARTICLE];
    for (i, &tgt_key) in target.keys.iter().enumerate() {
        // f32 can round past the end of a lane, hence the min.
        let src_index = if i < tgt_split {
            ((i as f32 * subject_ratio) as usize).min(src_split - 1)
        } else {
            (src_split + ((i - tgt_split) as f32 * background_ratio) as usize).min(src_len - 1)
        };
        let (src_x, src_y) = position(source.keys[src_index]);
        let (tgt_x, tgt_y) = position(tgt_key);

        let at = (tgt_y * target.raster.width + tgt_x) * BYTES_PER_PARTICLE;
        payload[at..at + 2].copy_from_slice(&(src_x as u16).to_be_bytes());
        payload[at + 2..at + 4].copy_from_slice(&(src_y as u16).to_be_bytes());
        payload[at + 4..at + 7].copy_from_slice(&source.raster.pixels[src_y * source.raster.width + src_x]);
    }
    payload
}

fn key(subject: bool, rgb: Rgb, x: usize, y: usize) -> i64 {
    let (x, y) = (x as u64, y as u64);
    let hash = ((x * 2_654_435_761) ^ (y * 40_503)) & 0xFF;
    (u64::from(subject) << 63 | luminance(rgb) << 56 | hue(rgb) << 40 | hash << 32 | x << 16 | y) as i64
}

fn position(key: i64) -> (usize, usize) {
    ((key >> 16 & 0xFFFF) as usize, (key & 0xFFFF) as usize)
}

/// Rec. 709 luminance, 0-127.
fn luminance([r, g, b]: Rgb) -> u64 {
    let y = 0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b);
    (y / 255.0 * 127.0) as u64
}

/// HSV hue over 0-65534, or 65535 for greys, whose hue is noise.
fn hue(rgb: Rgb) -> u64 {
    let [r, g, b] = rgb.map(|c| f32::from(c) / 255.0);
    let max = r.max(g).max(b);
    let delta = max - r.min(g).min(b);
    if delta < 0.04 {
        return 65_535;
    }
    let mut degrees = 60.0
        * if max == r {
            (g - b) / delta % 6.0
        } else if max == g {
            (b - r) / delta + 2.0
        } else {
            (r - g) / delta + 4.0
        };
    if degrees < 0.0 {
        degrees += 360.0;
    }
    (degrees / 360.0 * 65_534.0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn luminance_and_hue_edges() {
        assert_eq!((luminance([0; 3]), luminance([255; 3])), (0, 127));
        assert_eq!((hue([0; 3]), hue([255; 3]), hue([255, 0, 0])), (65_535, 65_535, 0));
        assert_eq!(hue([0, 255, 0]), 65_534 / 3);
        assert_eq!(hue([255, 0, 255]), 54_611, "negative hues wrap");
    }

    #[test]
    fn subject_sorts_first_and_position_survives() {
        let (subject, background) = (key(true, [9, 80, 7], 123, 456), key(false, [9, 80, 7], 123, 456));
        assert!(subject < 0 && background >= 0);
        assert_eq!(position(subject), (123, 456));
        assert_eq!(position(key(true, [255; 3], 65_535, 65_535)), (65_535, 65_535));
    }

    /// The first `subject` pixels are the subject; colours are unique per pixel.
    fn lane(width: usize, height: usize, subject: usize) -> Lane {
        let pixels = (0..width * height).map(|i| [(i * 7) as u8, (i >> 8) as u8, i as u8]).collect();
        let mask: Vec<bool> = (0..width * height).map(|i| i < subject).collect();
        Lane::new(Raster { width, height, pixels }, &mask)
    }

    #[test]
    fn particles_are_in_target_order_and_stay_in_their_lane() {
        // The second case squeezes 1000 subject pixels into a single source pixel.
        for (src, src_subject, tgt, tgt_subject) in [((12, 9), 40, (20, 15), 110), ((2, 1), 1, (50, 40), 1000)] {
            let source = lane(src.0, src.1, src_subject);
            let payload = map(&source, &lane(tgt.0, tgt.1, tgt_subject));
            assert_eq!(payload.len(), tgt.0 * tgt.1 * BYTES_PER_PARTICLE);
            for (slot, p) in payload.chunks_exact(BYTES_PER_PARTICLE).enumerate() {
                let (x, y) = (u16::from_be_bytes([p[0], p[1]]) as usize, u16::from_be_bytes([p[2], p[3]]) as usize);
                assert!(x < src.0 && y < src.1);
                let from = y * src.0 + x;
                assert_eq!(slot < tgt_subject, from < src_subject, "slot {slot} crossed lanes");
                assert_eq!(p[4..], source.raster.pixels[from]);
            }
        }
    }

    #[test]
    fn a_missing_lane_falls_back_to_one() {
        for (src_subject, tgt_subject) in [(100, 50), (0, 50), (50, 100), (50, 0), (0, 0), (100, 100)] {
            let payload = map(&lane(10, 10, src_subject), &lane(10, 10, tgt_subject));
            let mut used: Vec<_> = payload.chunks_exact(BYTES_PER_PARTICLE).map(|p| p[..4].to_vec()).collect();
            used.sort();
            used.dedup();
            assert_eq!(used.len(), 100, "equal sizes must use every source pixel once");
        }
    }
}
