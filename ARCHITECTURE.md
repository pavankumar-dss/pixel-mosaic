# Pixel Mosaic — Architecture

This document describes the system as it is built. It covers the data representation, the
server pipeline, the wire protocol, the browser renderer, and the concurrency, memory and
safety budgets that make it survivable on a small free host.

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

The browser receives the pairing, not an image. It animates every source pixel flying from its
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

```mermaid
flowchart LR
    subgraph gh["GitHub Pages"]
        fe["frontend/<br/>index.html · app.js · style.css<br/>Three.js from CDN"]
    end
    subgraph hf["Backend host"]
        be["one Rust executable · axum + tokio<br/>/ws/mosaic · /health · /info · /admin/stats"]
        onnx["tract<br/>u2netp.onnx (4.4 MB, embedded)"]
        be --- onnx
    end
    fe <-->|"WSS"| be
```

Two independently deployed halves, no shared state and no database:

| Half | Lives in | Deployed by | Hosted at |
| --- | --- | --- | --- |
| Static client | `frontend/` | `.github/workflows/pages.yml` | GitHub Pages |
| Backend | `src/`, `models/` | `cargo build --release`, then run the executable | any host that runs a binary; the public demo uses a Hugging Face Space |

`.github/workflows/keep-awake.yml` pings `/health` every 12 hours so the Space does not go cold
between visitors.

The client picks its endpoint from the hostname: `ws://localhost:8080/ws/mosaic` when served from
`localhost` or `127.0.0.1`, otherwise `wss://shreyasvn-pixel-mosaic.hf.space/ws/mosaic`
(`CONFIG.WS_URL` in `frontend/app.js`).

### Backend modules

| File | Role |
| --- | --- |
| `main.rs` | configuration, listener, HTTP endpoints, CORS and origin checks |
| `ws.rs` | the protocol, start to finish, and client-IP resolution |
| `admission.rs` | `Queue`, a bounded FIFO with live positions; `RateLimiter`, hourly per client key |
| `decode.rs` | bounded decode + downscale |
| `mask.rs` | U²-Net inference, threshold, morphology |
| `mosaic.rs` | the 64-bit key, sort, split, dual-ratio match, payload writing |
| `tests.rs` | end-to-end tests |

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
`MAX_DIMENSION` in `decode.rs`.

---

## 4. Request lifecycle

```mermaid
flowchart TB
    conn["WebSocket connect<br/>origin check, per-key hourly rate limit"]
    begin["begin_request JSON<br/>validate sizes + formats"]
    recv["two binary frames<br/>source, then target"]
    adm["Queue::enter<br/>slot free? run : wait : reject"]

    subgraph par["mosaic::build — both lanes in parallel"]
        s["source: decode → U²-Net → pack → sort"]
        t["target: decode → U²-Net → pack → sort"]
    end

    map["split, dual-ratio match"]
    rel["slot released"]
    stream["header + 256 KB chunks + complete"]

    conn --> begin --> recv --> adm --> par
    s & t --> map --> rel --> stream
```

Each connection is one async task running `ws::run` from top to bottom, so the order of the
protocol is the order of the code. Only `mosaic::build` leaves it, for a blocking thread.

### 4.1 Startup (once)

The model is compiled into the executable. `mask::load_model` parses and optimises it once, in
about 0.1 s, and every request shares the result. Inference is single-threaded: parallelism comes
from running a request's two lanes at the same time, so a small host is not oversubscribed.

### 4.2 Connection and admission

The upgrade is refused with `403` unless the `Origin` is on the allowlist, is the server itself,
or is absent (non-browser clients). Then `ws::client_key` resolves a rate-limit key and one
request is charged against it:

- `PIXELMOSAIC_TRUSTED_PROXY_HOPS = 0` → the TCP remote address. Right when nothing in front of
  the app adds a forwarded chain it can trust.
- `= n > 0` → `X-Forwarded-For`, flattened across headers, taking the entry `n` hops from the
  right. Only the hops a known proxy appends can be trusted; anything further left is
  client-supplied.
- IPv4 keys are the address verbatim; IPv6 keys are truncated to the `/64` prefix, since a single
  subscriber routinely holds a whole /64 and per-address limiting would be trivially evaded.

Over the limit closes the socket with status `1008`. `RateLimiter` keeps fixed one-hour windows
that start at a client's first request, for at most 100,000 clients.

### 4.3 Handshake and upload

Any frame arriving out of order closes the connection. `begin_request` is validated before a
single image byte is accepted: both declared sizes must be in `(0, max-image-bytes]`, and both
declared formats must be in `{image/jpeg, image/png, image/webp}`. The client gets `accepted`
with a request id, then sends two binary frames. A frame larger than the cap is refused by the
WebSocket layer whatever size was declared.

### 4.4 Admission

`Queue::enter` returns a `Ticket` that either runs at once, waits in a FIFO, or is refused. A
refusal sends `rejected / queue_full` and closes — a bounded refusal is a better experience than
an unbounded wait.

A waiting client gets a `queued` frame each time its position changes, and positions only ever
count down. Dropping a ticket gives up its place or hands its slot to the next in line, so a
disconnect, an error and a panic all release it the same way. Once processing has started the
ticket belongs to the work, not the connection: a client that leaves cannot free its slot while
its mosaic is still using the CPU.

### 4.5 Parallel lanes: decode → mask → pack → sort

**Decode (`decode.rs`).**

1. The header's `width × height` is checked against 100 MP before any pixel is decoded. This is
   the decompression-bomb defence: a 50 KB PNG declaring 30000×30000 is refused without ever
   allocating its raster.
2. The image is decoded, then sampled every `step = floor(sqrt(w·h / max-pixels))` pixels. The
   decoders materialise the full source, up to 800 MB for a 100 MP 16-bit PNG, so images over
   16 MP take turns.
3. A corner-aligned bilinear resize brings the result to exactly `≤ max-pixels` and `≤ 65535` per
   axis.

Alpha is dropped: the mosaic only moves RGB.

**Mask (`mask.rs`).** Nearest-neighbour resize to 320×320 and ImageNet normalisation
(`mean .485/.456/.406`, `std .229/.224/.225`) into a `1×3×320×320` tensor. The first output is
thresholded at `> 0.5`, nearest-upsampled to full resolution, then cleaned with a morphological
**open then close** using a 3×3 border-clamped kernel — open removes speckle outside the subject,
close fills pinholes inside it.

Nearest-neighbour is the right choice at both ends here: the input is about to be mangled by a
saliency net that does not care about resampling quality, and the output is a binary mask where
interpolation would only invent intermediate values that the threshold then discards.

**Pack and sort.** One pass over the raster builds the keys, and one sort orders them.

### 4.6 Map (`mosaic::map`)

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
by the slot, so only the source coordinate and the RGB triple need to be on the wire.

### 4.7 Release and stream

The slot is released as soon as the mosaic is built. **Processing holds a slot; streaming does
not.** A client on a slow link cannot block the queue — the alternative would let one mobile
connection idle a scarce compute slot for the length of a 14 MB transfer.

The task sends the 32-byte header, then the payload as independent 256 KB binary messages, then
`complete`. A frame that takes more than 30 s to send ends the connection.

---

## 5. Wire protocol

One mosaic per WebSocket connection, at `/ws/mosaic`. Control frames are JSON text; images and
payload are binary. All multi-byte integers are **big-endian** (the client reads with
`DataView` and `littleEndian = false`).

```mermaid
sequenceDiagram
    participant B as Browser
    participant S as Server
    B->>S: connect (rate limit charged)
    B->>S: {"type":"begin_request", source_bytes, target_bytes, source_format, target_format}
    S-->>B: {"type":"accepted","request_id":"…"}
    B->>S: source image (binary)
    B->>S: target image (binary)
    alt slot free
        S-->>B: {"type":"processing"}
    else queued
        S-->>B: {"type":"queued","position":N}
        Note over S,B: repeated as the line moves
        S-->>B: {"type":"processing"}
    else line full
        S-->>B: {"type":"rejected","reason":"queue_full"}
        S--xB: close
    end
    S-->>B: 32-byte header (binary)
    loop until payload sent
        S-->>B: ≤256 KB payload chunk (binary)
    end
    S-->>B: {"type":"complete","particle_count":N}
```

### Header — 32 bytes

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | magic `0x4D4F5302` |
| 4 | 4 | protocol version (`1`) |
| 8 | 4 | particle count = `tgtWidth × tgtHeight` |
| 12 | 4 | source width |
| 16 | 4 | source height |
| 20 | 4 | target width |
| 24 | 4 | target height |
| 28 | 4 | reserved (`0`) |

### Particle — 7 bytes

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 2 | source X (`uint16`) |
| 2 | 2 | source Y (`uint16`) |
| 4 | 1 | red |
| 5 | 1 | green |
| 6 | 1 | blue |

Particle `i` is the target pixel at `(i mod tgtWidth, floor(i / tgtWidth))`. Total payload is
`particleCount × 7` bytes — 14 MB at the 2 MP cap. Each 256 KB chunk is its own WebSocket
message, so the client can report progress and nothing has to buffer a single
multi-megabyte frame.

### Errors

Every failure is a single JSON frame followed by a close. `error` reasons:
`expected_begin_request`, `invalid_json`, `unexpected_message`, `source_too_large`,
`target_too_large`, `unsupported_source_format`, `unsupported_target_format`, `invalid_image`,
`processing_failed`. `rejected` reasons: `queue_full`. Close code `1008` means the hourly rate
limit was exceeded; `1002` an unexpected binary frame; `1009` a control frame over 8 KB.

An image that cannot be decoded is `invalid_image` (the client's fault); anything else that goes
wrong is `processing_failed` (ours). Both are logged. The client translates reasons to sentences
in `ERROR_MESSAGES`; raw reason strings never reach the UI.

---

## 6. Frontend

A single page, no build step, no framework. `frontend/app.js` is an ES module importing Three.js;
the page must be served over HTTP because browsers refuse module imports from `file://`.

### State machine

`EMPTY → READY → WORKING → ANIMATING → DONE`, with `ERROR` reachable from anywhere. `setState`
owns all DOM visibility: it hides every `.state-panel`, shows `state-<name>`, and gates the
Generate and Download buttons. Entering `ANIMATING` is what starts the renderer.

### Client-side downscale

`prepareUpload` reads the file with `createImageBitmap`, and if it exceeds
`MAX_UPLOAD_PIXELS` (2 MP) redraws it to the scaled size on an `OffscreenCanvas` and re-encodes —
PNG stays PNG, everything else becomes JPEG at quality 0.9. Images already under the cap are
uploaded untouched.

The server would downscale anyway, so this is about the upload: a 10 MB phone photo becomes a few
hundred KB, which is the difference between a usable and an unusable experience on mobile. If
`createImageBitmap` or `OffscreenCanvas` is missing, or either throws, it falls back to the
original bytes and the server does the work. A per-slot token guards against a user picking a
second file while the first is still being resized.

### Receive and parse

Binary frames are accumulated as `ArrayBuffer`s; the first is the header, which also sets the
canvas `aspect-ratio` to the target's so the layout settles before the animation starts. On
`complete` the chunks are concatenated once and `parsePayload` fans the bytes out into the typed
arrays the GPU wants:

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

## 7. Concurrency and memory

| Work | Runs on | Bounded by |
| --- | --- | --- |
| Connections, uploads, streaming | tokio's async threads | `PIXELMOSAIC_MAX_STREAMS` (16) for streaming |
| Building a mosaic | one blocking thread, plus one for its second lane | `Queue`, `PIXELMOSAIC_MAX_CONCURRENT` (2) |

Memory per running mosaic, at 2,000,000 pixels per image:

| Data | Size |
| --- | --- |
| Keys, `i64` per pixel | 16 MB per image |
| Raster, 3 bytes per pixel | 6 MB per image |
| Payload, 7 bytes per target pixel | 14 MB, held until the stream finishes |

These are allocated per request; the queue is what bounds them. Two million pixels per image is
the number everything else is sized against: it is enough that a mosaic looks like a photograph,
and small enough that this table stays well inside a free host.

Decoding a large source is the peak. Ordinary photos took the process to about 240 MB; two
clients each sending two 100 MP 16-bit PNGs at the same time took it to about 960 MB.

---

## 8. Limits and hardening

| Guard | Value | Where | Against |
| --- | --- | --- | --- |
| Declared size check | 10 MB per image | `ws.rs` | oversized uploads, before any bytes |
| WebSocket message cap | 10 MB | `main.rs` | oversized frames, whatever was declared |
| Control frame cap | 8 KB | `ws.rs` | oversized JSON |
| Header pixel check | 100 MP | `decode.rs` | decompression bombs, before decoding |
| Large images take turns | over 16 MP | `decode.rs` | several huge rasters in memory at once |
| Dimension clamp | 65535 per axis | `decode.rs` | the 16-bit coordinate fields |
| Format allowlist | JPEG, PNG, WebP | `ws.rs`, `Cargo.toml` | unexpected codecs; no others are compiled in |
| Rate limit | 30/hour per key | `admission.rs` | one client monopolising the host |
| Concurrency | 2 running, 8 waiting | `admission.rs` | memory and CPU exhaustion |
| Send time limit | 30 s per frame | `ws.rs` | stalled clients pinning a stream |
| Origin allowlist | `PIXELMOSAIC_ALLOWED_ORIGINS` | `main.rs` | cross-origin use of the backend |
| Admin token | constant-time compare | `main.rs` | token guessing; 404 when unset |

`/admin/stats` returns **404**, not 401, when the token is unset or wrong — an endpoint that
denies its own existence cannot be probed for the shape of a valid token.

### Configuration

Environment variables only; the full table is in [README.md](README.md#-run-it-yourself).

### HTTP endpoints

| Endpoint | Returns |
| --- | --- |
| `GET /health` | `OK` — used by the keep-awake workflow |
| `GET /info` | version, `maxConcurrent`, `modelLoaded` (always true: the server does not start without it) |
| `GET /admin/stats` | processed count and start time; needs `X-Admin-Token` |

---

## 9. Tests

```bash
cargo test --release
```

Unit tests sit at the bottom of each module. `tests.rs` starts a real server on a free port and
drives it over a WebSocket: a full round trip with the real model, the queue moving, filling and
surviving disconnects, every kind of refusal, and the origin checks.

---

## 10. Trade-offs and known limits

- **Mapping is rank-based, not perceptual.** Pixels are matched by sorted position within a lane,
  not by colour distance. A nearest-neighbour match in Lab space would look better and cost far
  more than one sort; the subject split plus brightness ordering carries most of the quality.
- **Saliency is binary.** One threshold at 0.5, two lanes. Soft mattes and multiple subjects are
  out of scope.
- **The hue field is unused for greys.** By design — all near-greys share the sentinel and are
  separated only by luminance and the dither hash.
- **No persistence.** No accounts, no stored images, no history. The processed count is in
  memory and resets on restart.
- **One mosaic per connection.** No reuse; the client reconnects for each generate.
- **Cold starts.** The free Space suspends when idle; the first request after a suspension waits
  for it to start. The keep-awake workflow reduces but does not remove
  this.
- **`max-pixels` bounds everything.** Working resolution, memory, payload size and the download are
  all derived from it. Raising it means re-deriving §7.

---

## 11. Stack

| Layer | Choice |
| --- | --- |
| Language | Rust, 2024 edition |
| Server | axum on tokio |
| Inference | tract, U²-Net (`u2netp`, 4.4 MB) |
| Imaging | `image` crate (JPEG, PNG, WebP) |
| Client | Three.js (WebGL), vanilla ES modules, no build step |
| CI/CD | GitHub Actions → GitHub Pages for the frontend |

---

Released under the [MIT License](LICENSE).
