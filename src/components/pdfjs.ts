// pdf.js for the PDF preview, loaded with `import("./pdfjs")` so it is a
// chunk of its own, fetched on the first PDF shown. The legacy build runs in
// the older WebKit the app meets on Linux and older macOS. The worker is
// bundled as a same-origin file, which the CSP's script-src 'self' allows.

import { GlobalWorkerOptions, getDocument } from "pdfjs-dist/legacy/build/pdf.mjs";
import workerUrl from "pdfjs-dist/legacy/build/pdf.worker.min.mjs?url";

GlobalWorkerOptions.workerSrc = workerUrl;

export type { PDFDocumentProxy, RenderTask } from "pdfjs-dist/legacy/build/pdf.mjs";

// The CSP has no 'wasm-unsafe-eval', so the decoders stay in JavaScript, and
// connect-src is the app itself: no CMaps, standard fonts or wasm are fetched.
// pdf.js falls back to system fonts, and the few images that need a wasm
// decoder (JPEG 2000, JBIG2) are left out.
export const openPdf = (data: Uint8Array) =>
  getDocument({ data, useWasm: false, enableXfa: false });
