// Runs the Rust engine (src/lib.rs) off the main thread, so the page stays responsive.
const BYTES_PER_PARTICLE = 7;

const engine = WebAssembly.instantiateStreaming(fetch("engine.wasm")).then(
  ({ instance }) => instance.exports
);
engine.catch(() => {}); // reported when a mosaic is asked for

// Takes [source, target], each { width, height, pixels } with RGBA pixels.
onmessage = async ({ data: images }) => {
  try {
    const { memory, input_buffer, add_image, build_mosaic } = await engine;
    images.forEach(({ width, height, pixels }, step) => {
      postMessage({ step });
      const at = input_buffer(pixels.length);
      new Uint8Array(memory.buffer).set(pixels, at);
      add_image(width, height);
    });
    postMessage({ step: images.length });

    const at = build_mosaic();
    const { width, height } = images[1];
    const payload = memory.buffer.slice(at, at + width * height * BYTES_PER_PARTICLE);
    postMessage({ payload }, [payload]);
  } catch (error) {
    postMessage({ error: String(error) });
  }
};
