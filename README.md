<p align="center">
  <img src=".github/assets/logo.svg" width="96" alt="Pixel Mosaic logo" />
</p>

<h1 align="center">Pixel Mosaic</h1>

<p align="center">
  <strong>Rebuild any image out of another image's pixels</strong>, as a live WebGL particle storm.
</p>

<p align="center">
  <a href="https://pavankumar-dss.github.io/pixel-mosaic/">
    <img src="https://img.shields.io/badge/%E2%96%B6%20%20Try%20Now-38C8E6?style=for-the-badge" height="44" alt="Try Now" />
  </a>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Rust-WebAssembly-B7410E?logo=rust&logoColor=white" alt="Rust compiled to WebAssembly"/>
  <img src="https://img.shields.io/badge/Three.js-WebGL-000000?logo=threedotjs&logoColor=white" alt="Three.js"/>
  <img src="https://img.shields.io/badge/ONNX-U²--Net-005CED?logo=onnx&logoColor=white" alt="U²-Net ONNX model"/>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-4FD08A" alt="MIT License"/></a>
</p>

---

Pick two photos: a **source** and a **target**. Pixel Mosaic finds the subject of each with an
AI saliency model, then rebuilds the target using only pixels taken from the source. Foreground
pixels go to the foreground and background to background, matched by brightness and hue. You
then watch a ten-second animation of every pixel flying into its new place.

Everything runs in your browser. There is no server, no sign-up, and your photos never leave
your device.

## ✨ Features

- **GPU particle animation.** Three.js instanced points with custom shaders move every pixel at
  once, up to two million of them in a single draw call.
- **AI subject extraction.** A [U²-Net](https://github.com/xuebinqin/U-2-Net) saliency model
  separates subject from background in both images.
- **Rust engine.** The model and the pixel matching are Rust compiled to WebAssembly, running in
  a worker so the page stays responsive.
- **Download your mosaic** as a pixel-exact PNG when the animation finishes.

## 🎬 How it works

```mermaid
flowchart TB
    pick["<b>Page</b><br/>decode both photos, scale to ≤2 MP"]
    subgraph worker["Worker · Rust in WebAssembly"]
        lanes["For each photo<br/>U²-Net mask → sort by subject · brightness · hue"]
        map["Match pixel to pixel"]
        lanes --> map
    end
    anim["<b>Page</b><br/>Three.js instanced points · 10-second GPU animation"]
    pick --> lanes
    map -- "7 bytes per pixel" --> anim
```

Each pixel is packed into a single 64-bit key — subject/background bit, brightness, hue, a dither
hash, then x and y — in that order of significance. Sorting the keys is the entire matching
algorithm: it lines up source and target pixels that belong together, so subject pixels fill the
target's subject and background pixels fill its background.

The full design is in **[ARCHITECTURE.md](ARCHITECTURE.md)**.

## 📏 Good to know

- It takes JPEG, PNG and WebP. Anything over 2 megapixels is scaled down first.
- The first visit downloads the engine and model, about 7 MB.
- It needs a browser with WebAssembly SIMD: any recent Chrome, Edge or Firefox, or Safari 16.4+.

## 🦀 Run it yourself

You need [Rust](https://rustup.rs) with the WebAssembly target:

```bash
rustup target add wasm32-unknown-unknown
```

Build the engine, copy it next to the page, and serve the folder:

```bash
cargo build --release --target wasm32-unknown-unknown
cp target/wasm32-unknown-unknown/release/pixel_mosaic.wasm frontend/engine.wasm
python -m http.server 5500 -d frontend
```

Then open <http://localhost:5500>. Run the engine's tests with `cargo test`.

Pushing to `main` or `rust-port` builds and deploys the site through
[`pages.yml`](.github/workflows/pages.yml). GitHub Pages must be on, with **GitHub Actions** as
its source (Settings → Pages).

## 📁 Project layout

```
frontend/
  ├── index.html, style.css   the page
  ├── app.js                  choosing images, animation, download
  └── worker.js               runs the engine
src/
  ├── lib.rs                  the engine's WebAssembly interface
  ├── mask.rs                 U²-Net inference + mask cleanup
  └── mosaic.rs               pack → sort → map
models/u2netp.onnx            saliency model, compiled into the engine
```

## 📄 License

[MIT](LICENSE)
