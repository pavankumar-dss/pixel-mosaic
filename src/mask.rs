//! Finds the subject of an image with the U²-Net saliency model.

use crate::decode::Raster;
use std::sync::Arc;
use tract_onnx::prelude::*;

const SIZE: usize = 320;
const MEAN: [f32; 3] = [0.485, 0.456, 0.406];
const STD: [f32; 3] = [0.229, 0.224, 0.225];

pub type Model = Arc<TypedRunnableModel>;

pub fn load_model() -> TractResult<Model> {
    tract_onnx::onnx()
        .model_for_read(&mut include_bytes!("../models/u2netp.onnx").as_slice())?
        .with_input_fact(0, f32::fact([1, 3, SIZE, SIZE]).into())?
        .into_optimized()?
        .into_runnable()
}

/// One flag per pixel, true where the pixel belongs to the subject.
pub fn subject_mask(model: &Model, raster: &Raster) -> TractResult<Vec<bool>> {
    let input = tract_ndarray::Array4::from_shape_fn((1, 3, SIZE, SIZE), |(_, c, y, x)| {
        let pixel = raster.pixels[nearest(y, raster.height, SIZE) * raster.width + nearest(x, raster.width, SIZE)];
        (f32::from(pixel[c]) / 255.0 - MEAN[c]) / STD[c]
    });
    let output = model.run(tvec!(input.into_tensor().into()))?;
    let saliency: Vec<f32> = output[0].to_plain_array_view::<f32>()?.iter().copied().collect();
    Ok(clean_mask(&saliency, raster.width, raster.height))
}

/// The coordinate among `from` cells nearest to cell `i` of `to`.
fn nearest(i: usize, from: usize, to: usize) -> usize {
    ((i as f32 * from as f32 / to as f32) as usize).min(from - 1)
}

/// Thresholds the saliency map at full size, then opens (drops specks) and closes (fills pinholes).
fn clean_mask(saliency: &[f32], width: usize, height: usize) -> Vec<bool> {
    let mut mask = Vec::with_capacity(width * height);
    for y in 0..height {
        let row = nearest(y, SIZE, height) * SIZE;
        mask.extend((0..width).map(|x| saliency[row + nearest(x, SIZE, width)] > 0.5));
    }
    let erode = |m: Vec<bool>| morph(&m, width, |a, b| a & b);
    let dilate = |m: Vec<bool>| morph(&m, width, |a, b| a | b);
    erode(dilate(dilate(erode(mask))))
}

/// Combines each pixel's 3x3 neighbourhood, one axis at a time; edges repeat.
fn morph(mask: &[bool], width: usize, combine: impl Fn(bool, bool) -> bool) -> Vec<bool> {
    let height = mask.len() / width;
    let mut rows = Vec::with_capacity(mask.len());
    for row in mask.chunks_exact(width) {
        rows.extend((0..width).map(|x| {
            combine(row[x], combine(row[x.saturating_sub(1)], row[(x + 1).min(width - 1)]))
        }));
    }
    let mut out = Vec::with_capacity(mask.len());
    for y in 0..height {
        let (above, below) = (y.saturating_sub(1) * width, (y + 1).min(height - 1) * width);
        out.extend((0..width).map(|x| combine(rows[y * width + x], combine(rows[above + x], rows[below + x]))));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threshold_covers_every_pixel() {
        assert_eq!(clean_mask(&[1.0; SIZE * SIZE], 100, 70), vec![true; 7000]);
        assert_eq!(clean_mask(&[0.5; SIZE * SIZE], 64, 48), vec![false; 64 * 48]);
    }

    #[test]
    fn specks_go_and_pinholes_fill() {
        let mut saliency = vec![0.0; SIZE * SIZE];
        for y in 100..200 {
            saliency[y * SIZE + 100..y * SIZE + 200].fill(1.0);
        }
        let clean: Vec<bool> = saliency.iter().map(|&v| v > 0.5).collect();
        saliency[20 * SIZE + 20] = 1.0;
        saliency[150 * SIZE + 150] = 0.0;
        assert_eq!(clean_mask(&saliency, SIZE, SIZE), clean);
    }
}
