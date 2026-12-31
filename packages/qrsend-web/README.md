# @qrsend/web

**Send files, folders and text from one screen to another device's camera, as
a stream of QR codes.** No network, no server, no pairing: one page shows the
codes, the other reads them with its camera and gets the files back.

- **Any order, any gaps.** The codes are fountain-coded (RaptorQ): the
  receiver can start at any point and miss any of them; enough of them
  rebuild the data.
- **Checked.** Every part and every file is checked against BLAKE3 hashes
  before you get it, and paths are made safe to save.
- **Compatible.** The stream is the one of the [QRSend](https://github.com/igarinpiano/qrsend)
  app and CLI, so either side can be them (unencrypted transfers).
- **Small API.** `QrPlayer` shows, `QrScanner` reads; `Encoder` and `Decoder`
  underneath, for codes you show or read some other way. The encoding and
  decoding also run in Node.

## Install

```bash
npm install @qrsend/web
```

The package is ES modules with TypeScript types. Its core is WebAssembly
(about 320 kB gzipped), loaded with `new URL(…, import.meta.url)`, as is the
scanner's worker: Vite, webpack 5 and other bundlers that understand that
pattern pick both up without any configuration (tested with Vite).

## Send

```html
<canvas id="codes" style="width: 480px; height: 480px"></canvas>
<input type="file" id="files" multiple />
<script type="module">
  import { QrPlayer } from "@qrsend/web/player";

  const player = new QrPlayer(document.getElementById("codes"), { interval: 100 });
  document.getElementById("files").onchange = (e) => player.play(e.target.files);
</script>
```

`play()` takes:

| Content | Sent as |
|---|---|
| a string | a text |
| a `File` | one file with its name |
| a `Blob`, `ArrayBuffer` or typed array | one file named `options.name` (default `data`) |
| a `FileList` or an array of `File`s | several files, in their folders when they come from `<input webkitdirectory>` |
| an array of `{ path, data?, lastModified? }` | files (and, without `data`, folders) at the paths you give |

Paths that a receiver would not save are refused before anything is sent:
ones that reach outside the receiver's folder (`../x`, `C:/x`),
and a path given twice (two files, or a file and a folder, at the same path).

The player goes on until `stop()`. Give the canvas its size with CSS; the
codes are drawn sharp at the device's pixel ratio.

### Controls

| | |
|---|---|
| `pause()`, `resume()`, `toggle()` | Stay on the picture shown, and go on from it. `paused` tells which. |
| `stepForward()` | Pause and show the next picture. |
| `stepBack()` | Pause and show the picture before, as it was (the last `history` pictures are kept). Returns `false` at the oldest one. Going on from there replays the pictures stepped back over, then new ones follow. |
| `interval` | Milliseconds each picture stays: `player.interval = 250`. Takes effect at once, also while playing. |
| `grid` | Codes per picture, for the pictures made from now on. |
| `stop()` | Clear the canvas and let go of the transfer. |

`onpicture` is called with `{ picture, pictures, count, codesPerRound, codes,
modulePixels, paused }` whenever a picture is drawn and when playing is
paused or resumed: `picture` is the number of the picture on the canvas (1
for the first), `pictures` how many were made, `count` how many codes.
`play(content, { paused: true })` loads the transfer and stays on its first
picture.

The example page (`example/index.html`) puts these on buttons, a number
field for the milliseconds, and the keyboard (space, ← and →).

### Options

| Option | Default | |
|---|---|---|
| `interval` | `100` | Milliseconds each picture stays (100: ten a second). Longer is easier for a weak camera; shorter sends more. A picture cannot change more often than the display does (about 16 ms at 60 Hz). |
| `grid` | `1` | Codes per picture: a number, `[columns, rows]`, or `"fill"` (as many as fit). More codes send more, but each comes out smaller. |
| `minModulePixels` | `4` | With `grid: "fill"`: the smallest module, in device pixels. |
| `history` | `300` | Pictures kept for stepping back. |
| `qrVersion` | chosen | QR version 1–40. Left out, small transfers get small codes and the rest version 25. The smallest that work are 3 with `"L"`, 4 with `"M"` or `"Q"`, and 5 with `"H"` (smaller ones are refused); version 4 with `"Q"` and 5 with `"H"` send about 1 MB at most. |
| `errorCorrection` | `"M"` | With `qrVersion`: `"L"`, `"M"`, `"Q"` or `"H"`. |
| `compress` | `true` | zstd. Turn off for data that is compressed already (photos, videos, archives). |
| `redundancy` | `0.1` | Extra codes in each round, as a fraction of what the data takes. |

The same content always makes the same transfer: a receiver that stopped
halfway continues where it was when you send it again.

## Receive

```html
<video id="camera"></video>
<progress id="bar" max="1"></progress>
<script type="module">
  import { QrScanner } from "@qrsend/web/scanner";

  const scanner = new QrScanner(document.getElementById("camera"));
  scanner.onprogress = (p) => (document.getElementById("bar").value = p.ratio);

  const received = await scanner.receive();
  if (received.kind === "text") {
    console.log(received.text);
  } else {
    for (const file of received.files) {
      // file.path ("photos/a.jpg"), file.name, file.data (a Blob), file.lastModified
    }
  }
</script>
```

`receive()` opens the camera, reads until everything is there and checked,
closes the camera and resolves. `stop()` makes it reject with an
`AbortError`; a later `receive()` goes on where it was (`reset()` starts
over).

The browser lets a page use the camera only over HTTPS (or from
`localhost`), and asks the user first.

Options of `QrScanner`:

| Option | |
|---|---|
| `deviceId` | The camera to use (`QrScanner.cameras()` lists them). |
| `facingMode` | Without `deviceId`: `"environment"` (default, the back camera) or `"user"`. |
| `stream` | Read this `MediaStream` instead of a camera: a shared screen (`getDisplayMedia()`), a `canvas.captureStream()`, … |
| `worker` | Find the codes on a worker, off the page's main thread (default `true`). |
| `zxingWasmUrl` | Where ZXing's WebAssembly is served from (see below). |

`progress` (also `scanner.decoder.progress`) tells `state` (`"waiting"`,
`"receiving"`, `"complete"`), `ratio` (0 to 1), `receivedBytes` /
`totalBytes`, `usefulCodes`, `remainingCodes`, and once the list of files has
arrived `kind`, `fileCount` and `size`; `scanner.decoder.entries()` lists the
files before they arrive. `encrypted` is set when codes of an encrypted
QRSend transfer were read: those cannot be opened with this library and are
passed over.

### Finding the codes

Where the browser has a `BarcodeDetector` for QR codes (Chrome on Android
and macOS), the scanner uses it. Elsewhere (Safari, iPhone and iPad, Firefox,
Chrome on Windows and Linux) it uses [ZXing](https://github.com/Sec-ant/zxing-wasm),
whose WebAssembly (about 1 MB) is fetched from the jsDelivr CDN unless you
serve it yourself:

```js
// With Vite:
import zxingWasmUrl from "zxing-wasm/reader/zxing_reader.wasm?url";
const scanner = new QrScanner(video, { zxingWasmUrl });
```

## Lower level: `Encoder` and `Decoder`

For codes you draw or read some other way, from `@qrsend/web` (these also
run in Node):

```js
import { Decoder, Encoder } from "@qrsend/web";

const encoder = await Encoder.create(files);
encoder.next();         // the text of the next code (QR alphanumeric mode, version `encoder.qrVersion`)
encoder.nextModules();  // or the code drawn: encoder.size × encoder.size, 1 = dark
encoder.render(text);   // a code's text drawn the same way (to show it again)
encoder.codesPerRound;  // codes that hold everything once

const decoder = await Decoder.create();
decoder.push(text);     // the text of any code read; returns whether progress changed
if (decoder.complete) decoder.result();  // { kind: "text", text } or { kind: "files", files, directories }
```

`readCodes(picture)` from `@qrsend/web/scanner` finds the codes in one
picture (an image, a canvas, a `Blob`). `init(source)` loads the
WebAssembly from somewhere else than next to the module (its URL or bytes);
everything that needs it calls `init()` itself.

Codes are made in QR alphanumeric mode at a fixed version: to draw them
with a QR library of your own, make it use that mode and version, or use
`nextModules()`.

## Things to know

- **Unencrypted only.** Anyone who can see the codes can read the data. For
  encryption to paired devices, use the QRSend app or CLI.
- **Memory.** A transfer is held in memory while it is sent or put together
  (as compressed, plus the files once received). That suits what QR codes
  carry, tens of kilobytes a second; for hundreds of megabytes, use the QRSend
  app or CLI.
- **Codes from anyone.** Whatever a camera sees is taken for a transfer, and
  what a transfer says about itself is its sender's word. Paths are made safe
  and every byte is checked against the sender's checksums, but how large the
  result is, is up to the sender: a few codes can unpack to a great deal
  (compressed data). The list of files comes first: in `onprogress` (or
  before `decoder.result()`), look at `size` and `fileCount`, and `stop()`
  when it is more than your page expects. A text is taken up to 256 MiB.
- **Content-Security-Policy.** WebAssembly needs `script-src 'wasm-unsafe-eval'`,
  the scanner's worker `worker-src 'self'` (without it, the codes are found
  on the page instead), and ZXing from the CDN `connect-src https://fastly.jsdelivr.net`.
- **Without a bundler**, map `zxing-wasm` with an import map (the package
  imports `zxing-wasm/reader`).

## Trademark

"QR Code" is a registered trademark of DENSO WAVE INCORPORATED. A page or app
that shows QR codes made with this library, or names them, should carry the
notice where people see it: a footer, an about page, the help. The sentence
is exported as `QR_CODE_TRADEMARK`:

```js
import { QR_CODE_TRADEMARK } from "@qrsend/web";
document.querySelector("footer").textContent = QR_CODE_TRADEMARK;
```

```
QR Code is a registered trademark of DENSO WAVE INCORPORATED in Japan and in other countries.
```

## License

Apache-2.0

QR Code is a registered trademark of DENSO WAVE INCORPORATED in Japan and in other countries.
