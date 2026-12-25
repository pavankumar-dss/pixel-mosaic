//! Pixel Mosaic's engine, compiled to WebAssembly and driven by `frontend/worker.js`: call
//! `input_buffer` and `add_image` for the source, again for the target, then `build_mosaic`.

mod mask;
mod mosaic;

use mask::Model;
use mosaic::{Lane, Raster};
use std::cell::RefCell;

#[derive(Default)]
struct Engine {
    model: Option<Model>,
    input: Vec<u8>,
    lanes: Vec<Lane>,
    payload: Vec<u8>,
}

thread_local! {
    static ENGINE: RefCell<Engine> = RefCell::default();
}

/// Where to write the next image's RGBA bytes.
#[unsafe(no_mangle)]
pub extern "C" fn input_buffer(len: usize) -> *mut u8 {
    ENGINE.with_borrow_mut(|e| {
        e.input.resize(len, 0);
        e.input.as_mut_ptr()
    })
}

/// Finds the subject of the image in the input buffer and sorts its pixels.
#[unsafe(no_mangle)]
pub extern "C" fn add_image(width: usize, height: usize) {
    ENGINE.with_borrow_mut(|e| {
        let model = e.model.get_or_insert_with(|| mask::load_model().expect("the bundled model loads"));
        let pixels = e.input.as_chunks().0.iter().map(|&[r, g, b, _]| [r, g, b]).collect();
        let raster = Raster { width, height, pixels };
        let mask = mask::subject_mask(model, &raster).expect("the model runs");
        e.lanes.push(Lane::new(raster, &mask));
    })
}

/// Maps the last two images, source then target. The result is valid until the next call and
/// holds `BYTES_PER_PARTICLE` bytes per target pixel.
#[unsafe(no_mangle)]
pub extern "C" fn build_mosaic() -> *const u8 {
    ENGINE.with_borrow_mut(|e| {
        let target = e.lanes.pop().expect("a target was added");
        let source = e.lanes.pop().expect("a source was added");
        e.payload = mosaic::map(&source, &target);
        e.payload.as_ptr()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mosaic::BYTES_PER_PARTICLE;

    /// A square on white, so the model has a subject to find.
    fn add_picture(side: usize, colour: [u8; 3]) {
        let inside = side / 4..side * 3 / 4;
        let rgba: Vec<u8> = (0..side * side)
            .flat_map(|i| {
                let [r, g, b] = if inside.contains(&(i % side)) && inside.contains(&(i / side)) { colour } else { [255; 3] };
                [r, g, b, 255]
            })
            .collect();
        let buffer = input_buffer(rgba.len());
        unsafe { buffer.copy_from_nonoverlapping(rgba.as_ptr(), rgba.len()) };
        add_image(side, side);
    }

    #[test]
    fn subject_is_rebuilt_from_subject() {
        // Twice, since the page reuses one engine.
        for _ in 0..2 {
            add_picture(96, [255, 0, 0]);
            add_picture(300, [0, 0, 255]);
            let payload = unsafe { std::slice::from_raw_parts(build_mosaic(), 300 * 300 * BYTES_PER_PARTICLE) };
            let colour = |x: usize, y: usize| &payload[(y * 300 + x) * BYTES_PER_PARTICLE + 4..][..3];
            assert_eq!(colour(150, 150), [255, 0, 0], "the blue square is drawn in red");
            assert_eq!(colour(5, 5), [255; 3], "the background stays white");
        }
    }
}
