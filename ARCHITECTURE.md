# Pixel Mosaic — Architecture

This document describes the system as it is built: the data representation, the Rust engine, the
payload it hands to the page, and the renderer.

For how to run it, see [README.md](README.md).

---

## 1. What the system does

Pixel Mosaic takes two images — a **source** and a **target** — and reconstructs the target
using only pixels taken from the source. Every pixel of the output is a real source pixel,
moved to a new coordinate. No colour is invented, blended or interpolated.

The pairing is not arbitrary. Both images are split into subject and background with a saliency
model, and within each of those two groups pixels are ordered by brightness then hue. Source and
target are then matched rank-for-rank. The practical effect: the target's subject is rebuilt from
the source's subject, its background from the source's background, and light areas get light
pixels.

The engine produces the pairing, not an image. The page animates every source pixel flying from its
original coordinate to its mapped coordinate, and can rasterise the final frame to a PNG.

### Accepted consequences

- The target's **geometry is exact**. Every target coordinate receives exactly one source pixel,
  so silhouettes and edges survive intact.
- The source's **spatial arrangement is destroyed**. Only its palette survives.
- The output's colour range is the source's colour range. A monochrome source cannot produce a
  colourful mosaic.
- Particle count equals the target's pixel count, so the source is sampled with repetition when
  it is smaller than the target, and sampled sparsely when it is larger.

---

## 2. Topology

A static site on GitHub Pages. There is no server, and images never leave the browser.

| File | Role |
| --- | --- |
| `frontend/app.js` | decodes and scales the images, renders the animation, exports the PNG |
| `frontend/worker.js` | runs the engine off the main thread |
| `src/lib.rs` | the engine's WebAssembly interface |
| `src/mask.rs` | U²-Net inference, threshold, morphology |
| `src/mosaic.rs` | the 64-bit key, sort, split, dual-ratio match, payload writing |
| `models/u2netp.onnx` | the model, compiled into the engine |

`.github/workflows/pages.yml` compiles the engine to `frontend/engine.wasm` and deploys the
folder. The interface is plain C functions over shared memory, so there are no generated
bindings.

---

## 3. The 64-bit pixel key

Every pixel of both images becomes one `i64`. Sorting that array is the whole matching
algorithm — there is no separate comparator, no bucketing pass and no object allocation per pixel.

```
 bit  63      62────56   55────────40   39──32   31────16   15─────0
     ┌───────┬──────────┬─────────────┬────────┬──────────┬─────────┐
     │ FG/BG │ luminance│     hue     │  hash  │    X     │    Y    │
     │ 1 bit │  7 bits  │   16 bits   │ 8 bits │ 16 bits  │ 16 bits │
     └───────┴──────────┴─────────────┴────────┴──────────┴─────────┘
```

`mosaic::key` builds it for both images.

### Why this layout

Field order is significance order. A plain unsigned comparison of two keys compares subject
membership first, then brightness, then hue, then the dither hash, and only then position. That
is exactly the pairing rule, so a plain `sort_unstable` on the array implements it.

Bit 63 is the sign bit, so foreground pixels (`FG = 1`) sort as negative values and land at the
**front** of the sorted array. `Lane::split` binary-searches for the first non-negative element:
indices `[0, split)` are foreground, `[split, len)` are background. Two contiguous lanes, found in
O(log n), with no second pass over the data.

### Field computation

**Luminance — 7 bits, `0..127`.** Rec. 709 relative luminance of the sRGB triple, quantised:

```
y   = 0.2126·R + 0.7152·G + 0.0722·B      // [0, 255]
lum = (int)(y / 255 · 127)                // [0, 127]
```

7 bits is deliberate: it leaves bit 63 for the subject flag, and ~128 brightness buckets is finer
than the eye resolves while still being coarse enough that the hue field below it does real work
within each bucket.

**Hue — 16 bits, `0..65535`.** Standard HSV hue over the sRGB triple. Near-grey pixels have no
meaningful hue, so when `max − min < 0.04` the field is set to the sentinel `65535`; chromatic
hues are mapped to `0..65534` so they can never collide with it. Greys therefore collect at the
end of each luminance bucket instead of being scattered by numerical noise.

**Spatial hash — 8 bits.** `(x · 2654435761 ^ y · 40503) & 0xFF`. A tiebreaker, not a feature.
Pixels that agree on subject, luminance and hue would otherwise sort by X then Y, which maps
whole runs of a flat region to one contiguous run of the source and produces visible banding. The
hash shuffles those ties deterministically, scattering the choice of source pixel inside each
equivalence class.

**X and Y — 16 bits each.** The payload coordinate. Capped at 65535 per axis, which is also
more than any browser canvas allows.

---

## 4. Building a mosaic

The worker calls `input_buffer` and `add_image` for the source, again for the target, then
`build_mosaic`. It reports each step to the page for the progress bar. If the engine fails, the
page discards the worker and starts a new one for the next attempt.

### 4.1 Load

Choosing the first image starts the worker, which downloads the engine: about 7 MB compressed, of
which the model is 4.2 MB. The first image also parses and optimises the model, about 0.3 s.

### 4.2 Decode

`readPixels` decodes with `createImageBitmap`, so the browser handles formats, colour profiles and
photo orientation, then draws to a canvas scaled to at most `MAX_PIXELS` (2 MP). The engine
receives RGBA and ignores alpha.

### 4.3 Mask

Nearest-neighbour resize to 320×320 and ImageNet normalisation (`mean .485/.456/.406`,
`std .229/.224/.225`) into a `1×3×320×320` tensor. The first output is thresholded at `> 0.5`,
nearest-upsampled to full resolution, then cleaned with a morphological **open then close** using
a 3×3 border-clamped kernel — open removes speckle outside the subject, close fills pinholes
inside it.

Nearest-neighbour is the right choice at both ends here: the input is about to be mangled by a
saliency net that does not care about resampling quality, and the output is a binary mask where
interpolation would only invent intermediate values that the threshold then discards.

### 4.4 Pack and sort

One pass over the pixels builds the keys, and one sort orders them.

### 4.5 Map

If all four lanes are non-empty, two independent ratios are computed and each target pixel pulls
from its own lane:

```
fgRatio = srcSplit / tgtSplit
bgRatio = (srcLen - srcSplit) / (tgtLen - tgtSplit)

i <  tgtSplit:  srcIdx = min((int)(i * fgRatio),                       srcSplit - 1)
i >= tgtSplit:  srcIdx = min(srcSplit + (int)((i-tgtSplit) * bgRatio), srcLen - 1)
```

Two ratios rather than one is what keeps the subject intact. A single global ratio would let
background pixels bleed into the subject whenever the two images disagree about how much of the
frame the subject occupies — which is the normal case. Both branches clamp because float
multiplication at the top of a lane can round past its last index.

**Degenerate fallback.** If any of the four lanes is empty — a fully-salient image, or one the
model found nothing in — each image is treated as one undivided lane. The subject/background
guarantee is lost; brightness and hue ordering still holds.

Each particle takes the source pixel's true colour from the raster (the key carries quantised
luminance and hue, never the colour itself) and is written at `(tgtY · tgtWidth + tgtX) · 7`.
Writing **in target raster order** is what shrinks the particle: the target coordinate is implied
by the slot, so only the source coordinate and the RGB triple are stored.

---

## 5. Payload

### Particle — 7 bytes

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 2 | source X (`uint16`) |
| 2 | 2 | source Y (`uint16`) |
| 4 | 1 | red |
| 5 | 1 | green |
| 6 | 1 | blue |

Integers are big-endian. Particle `i` is the target pixel at `(i mod tgtWidth, floor(i / tgtWidth))`. Total payload is
`particleCount × 7` bytes — 14 MB at the 2 MP cap.

---

## 6. Frontend

A single page with no framework. `frontend/app.js` is an ES module importing Three.js, so the page
must be served over HTTP: browsers refuse module imports from `file://`.

### State machine

`EMPTY → READY → WORKING → ANIMATING → DONE`, with `ERROR` reachable from anywhere. `setState`
owns all DOM visibility: it hides every `.state-panel`, shows `state-<name>`, and gates the
Generate and Download buttons. Entering `ANIMATING` is what starts the renderer.

### Parse

`parsePayload` fans the bytes out into the typed arrays the GPU wants:

```js
startX[i] = view.getUint16(off)     / srcW;   // normalised [0,1]
startY[i] = view.getUint16(off + 2) / srcH;
endX[i]   = (i % tgtW) / tgtW;                // implied by the slot
endY[i]   = Math.floor(i / tgtW) / tgtH;
colors[i*3 .. i*3+2] = bytes 4,5,6 / 255;
```

### Renderer

`MosaicRenderer` builds one `THREE.Points` over an `InstancedBufferGeometry` with
`instanceCount = particleCount` and five instanced attributes (`aStartX`, `aStartY`, `aEndX`,
`aEndY`, `aColor`). A `RawShaderMaterial` keeps Three.js from injecting its standard uniform
preamble. An `OrthographicCamera(-1, 1, 1, -1, 0, 1)` makes clip space the unit square, so the
normalised coordinates map to NDC with one multiply-add.

One draw call moves two million particles. Positions are interpolated on the GPU from the start
and end attributes, so no buffer is ever re-uploaded during the animation; the only per-frame
work on the CPU is writing `uProgress`.

Vertex shader:

```glsl
float adjustedProgress = max(0.0, (uProgress - uHoldTime) / (1.0 - uHoldTime));
float t = easeOutExpo(clamp(adjustedProgress, 0.0, 1.0));
float x =  mix(aStartX, aEndX, t) * 2.0 - 1.0;
float y = -(mix(aStartY, aEndY, t) * 2.0 - 1.0);   // image Y is top-down, GL is bottom-up
gl_Position  = vec4(x, y, 0.0, 1.0);
gl_PointSize = mix(uStartSize, uEndSize, t);
```

`uHoldTime` is `HOLD_MS / ANIMATION_DURATION_MS` = 0.1, so the source image holds for one second
before it flies apart — long enough to register what the source was. `easeOutExpo` puts most of
the travel in the first moments; the long tail is what reads as pixels "settling" into the target.

`computePointSizes` sizes a particle from its real pixel spacing:
`ceil(max(bufferWidth / imageWidth, bufferHeight / imageHeight))`, clamped to the GL
`ALIASED_POINT_SIZE_RANGE` maximum and recomputed on resize. Points are sized independently for
the start and end images and interpolated, because a small target spread over a large canvas
needs several device pixels per particle to render solid rather than as a sparse dot grid.

The fragment shader discards fragments outside a radius that grows with `t`
(`dot(coord,coord) > mix(0.25, 0.5, vT)`): tight circles while the source image is legible,
wider discs on arrival so neighbours overlap and the mosaic reads as continuous. Depth test and
write are off — the particles are coplanar, so depth would only cost bandwidth.

### Download

`downloadMosaic` writes the final frame straight into an `ImageData` at the target's exact
dimensions and converts to a PNG blob. This rasterises the mapping rather than reading the
canvas back, so the PNG is pixel-exact and independent of canvas size, device pixel ratio and the
particle radius the animation used.

---

## 7. Time and memory

On a desktop a mosaic takes about 3.5 s: 1.5 s of inference per image, then a few hundred
milliseconds to sort and match. The two images run one after the other in one worker.

| Data at 2,000,000 pixels per image | Size |
| --- | --- |
| RGBA from the canvas | 8 MB per image |
| Keys, `i64` per pixel | 16 MB per image |
| Raster, 3 bytes per pixel | 6 MB per image |
| Payload, 7 bytes per target pixel | 14 MB |

---

## 8. Tests

`cargo test` covers the key, the mapping and the mask cleanup, and runs the whole engine with the
real model.

---

## 9. Trade-offs and known limits

- **Mapping is rank-based, not perceptual.** Pixels are matched by sorted position within a lane,
  not by colour distance. A nearest-neighbour match in Lab space would look better and cost far
  more than one sort; the subject split plus brightness ordering carries most of the quality.
- **Saliency is binary.** One threshold at 0.5, two lanes. Soft mattes and multiple subjects are
  out of scope.
- **The hue field is unused for greys.** By design — all near-greys share the sentinel and are
  separated only by luminance and the dither hash.
- **`MAX_PIXELS` bounds everything.** Working resolution, memory, payload size and the download are
  all derived from it. Raising it means re-deriving §7.

---

## 10. Stack

| Layer | Choice |
| --- | --- |
| Language | Rust, 2024 edition |
| Inference | tract, U²-Net (`u2netp`, 4.4 MB) |
| Page | Three.js (WebGL), vanilla ES modules |
| Hosting | GitHub Pages, deployed by GitHub Actions |

---

Released under the [MIT License](LICENSE).
