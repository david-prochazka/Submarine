import React, { useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import {
  ExternalLink, File, FileArchive, FileCode, FileImage, FileText, Folder, FolderOpen, RefreshCw, X,
  type LucideIcon,
} from "lucide-react";
import type { FileEntry, FileProvider } from "../fs/types";
import {
  PreviewKind, PreviewResult, TEXT_PREVIEW_LIMIT, ARCHIVE_PREVIEW_LIMIT, base64ToBytes, imageMime, kindLabel,
  newPreviewJobId, previewKindOf, previewRequestOf, splitArchivePath, tooLargeLimit,
} from "../fs/preview";
import { JOB_CANCELLED, cancelArchiveJob } from "../fs/archive";
import { formatRights, formatSize, formatTime } from "../fs/format";
import { useModalDialog } from "../ui/modalDialog";
import type { PDFDocumentProxy, RenderTask } from "./pdfjs";

// Quick Look for a file pane (Space on a row): a look at the file without
// opening it. The pane owns which row is previewed; ↑/↓ here move the pane's
// cursor and the preview follows it.

export type PreviewMove = "ArrowUp" | "ArrowDown" | "Home" | "End";

interface FilePreviewProps {
  /** The row previewed; null closes the panel. */
  entry: FileEntry | null;
  provider: FileProvider;
  /** Files can be opened in another app here (not on Android). */
  canOpenFiles: boolean;
  onOpen: (entry: FileEntry) => void;
  onMove: (to: PreviewMove) => void;
  onClose: () => void;
}

const EXIT_MS = 120;
// Holding ↓ through a remote folder must not download every row on the way.
const REMOTE_DELAY_MS = 120;
// A local file is usually there before this, and then no spinner flashes.
const SPINNER_DELAY_MS = 150;
const PDF_EAGER_PAGES = 3;
const PDF_MAX_WIDTH = 860;
// The most pixels one page's canvas gets, whatever the screen's pixel ratio.
const PDF_MAX_PIXELS = 4096 * 4096;

const KIND_ICON: Record<PreviewKind, LucideIcon> = {
  image: FileImage, pdf: FileText, html: FileCode, archive: FileArchive, document: FileText, text: FileText, none: File,
};
const iconOf = (entry: FileEntry) => (entry.isDir ? Folder : KIND_ICON[previewKindOf(entry)]);

const CHECKER = "repeating-conic-gradient(rgb(127 127 127 / 0.16) 0 25%, transparent 0 50%) 0 0 / 16px 16px";

type Load =
  | { key: string; state: "loading" }
  | { key: string; state: "done"; result: PreviewResult }
  | { key: string; state: "error"; message: string; limit: number | null };

export default function FilePreview({ entry, provider, canOpenFiles, onOpen, onMove, onClose }: FilePreviewProps) {
  const titleId = useId();
  const open = entry !== null;

  // The last row stays on screen while the panel fades out, and the panel
  // stays mounted until then.
  const lastRef = useRef<FileEntry | null>(entry);
  if (entry) lastRef.current = entry;
  const current = entry ?? lastRef.current;
  const [mounted, setMounted] = useState(open);
  if (open && !mounted) setMounted(true);
  const [visible, setVisible] = useState(false);
  const scrimRef = useRef<HTMLDivElement | null>(null);
  useLayoutEffect(() => {
    if (!mounted) return;
    if (open) {
      if (!visible) {
        // The closed look is computed once before the open one applies, so
        // the change transitions.
        scrimRef.current?.getBoundingClientRect();
        setVisible(true);
      }
      return;
    }
    setVisible(false);
    const timer = window.setTimeout(() => setMounted(false), EXIT_MS);
    return () => window.clearTimeout(timer);
  }, [mounted, open, visible]);

  const panelRef = useModalDialog(open, onClose);
  const pressedScrimRef = useRef(false);
  const [body, setBody] = useState<HTMLDivElement | null>(null);

  // What is shown, and what the backend is asked for. A file of a type not
  // known is only asked for as text when the user says so.
  const kind = current ? previewKindOf(current) : "none";
  const entryKey = current ? [provider.id, current.path, current.size, current.modified ?? ""].join("\0") : "";
  const [asTextFor, setAsTextFor] = useState("");
  const request = previewRequestOf(kind) ?? (entryKey && asTextFor === entryKey ? "text" : null);
  const loadKey = request ? `${entryKey}\0${request}` : "";

  const [load, setLoad] = useState<Load | null>(null);
  const loadRef = useRef(load);
  loadRef.current = load;
  // One request at a time: a new row, or closing, cancels the one running,
  // and its late answer is dropped.
  useEffect(() => {
    if (!open || !loadKey || !current || !request) return;
    const had = loadRef.current;
    if (had && had.key === loadKey && had.state === "done") return;
    const path = current.path;
    const jobId = newPreviewJobId();
    let live = true;
    let running = false;
    setLoad({ key: loadKey, state: "loading" });
    const start = () => {
      running = true;
      provider.preview(path, request, jobId).then(
        (result) => {
          running = false;
          if (live) setLoad({ key: loadKey, state: "done", result });
        },
        (err) => {
          running = false;
          const message = String(err);
          if (!live || message === JOB_CANCELLED) return;
          setLoad({ key: loadKey, state: "error", message, limit: tooLargeLimit(message) });
        },
      );
    };
    const timer = provider.id === "remote" ? window.setTimeout(start, REMOTE_DELAY_MS) : null;
    if (timer === null) start();
    return () => {
      live = false;
      if (timer !== null) window.clearTimeout(timer);
      if (running) cancelArchiveJob(jobId).catch(() => {});
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, loadKey]);

  // What the viewers learn while they show the file: an image's size, a
  // PDF's page count, or that they couldn't show it after all.
  const [learned, setLearned] = useState<{ key: string; facts?: string; failure?: string } | null>(null);
  const learnedNow = learned?.key === loadKey ? learned : null;
  const learn = (key: string, update: { facts?: string; failure?: string }) =>
    setLearned((prev) => ({ ...(prev?.key === key ? prev : {}), ...update, key }));

  const [htmlView, setHtmlView] = useState<{ key: string; source: boolean } | null>(null);

  // A closed panel lets go of what it showed (an image can be tens of MB),
  // and the next look at the same file asks again.
  useEffect(() => {
    if (mounted) return;
    setLoad(null);
    setLearned(null);
    setAsTextFor("");
  }, [mounted]);

  // Another file starts at its top.
  useLayoutEffect(() => {
    if (!body) return;
    body.scrollTop = 0;
    body.scrollLeft = 0;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [loadKey, entryKey]);

  // A control that goes away with the file it belonged to (Show as text, the
  // Rendered / Source switch) takes the focus with it: back to the panel, so
  // the keys keep working.
  useEffect(() => {
    const active = document.activeElement;
    if (open && (!active || active === document.body)) panelRef.current?.focus({ preventScroll: true });
  });

  if (!mounted || !current) return null;

  const shown = load?.key === loadKey ? load : null;
  const result = shown?.state === "done" ? shown.result : null;
  const isHtml = kind === "html" && result?.kind === "text" && !result.binary;
  // A cut-off document renders badly: its source is shown first.
  const htmlSource = isHtml && (htmlView?.key === entryKey ? htmlView.source : result.truncated);
  const showOpen = canOpenFiles && !current.isDir && !current.brokenLink;
  const Icon = iconOf(current);

  const meta: string[] = [];
  if (!current.isDir) meta.push(formatSize(current.size));
  if (current.modified) meta.push(formatTime(current.modified));
  if (learnedNow?.facts) meta.push(learnedNow.facts);
  if (result?.kind === "archive") {
    const n = result.entries.length;
    meta.push(`${n} ${n === 1 ? "item" : "items"}${result.truncated ? `, first ${ARCHIVE_PREVIEW_LIMIT} shown` : ""}`);
  }

  const notes: string[] = [];
  if (result?.kind === "document") {
    notes.push("Text only — formatting isn't shown");
    if (result.truncated) notes.push("Showing the first part");
  } else if (result?.kind === "text" && !result.binary) {
    if (isHtml && !htmlSource) notes.push("Rendered without scripts or anything from the network");
    if (result.truncated) notes.push(`Showing the first ${formatSize(TEXT_PREVIEW_LIMIT)}`);
  }

  const card = (message?: string, tone: "info" | "error" = "info", action?: React.ReactNode) => (
    <InfoCard entry={current} icon={Icon} message={message} tone={tone} action={action} />
  );

  const content = (): React.ReactNode => {
    if (!request) {
      if (current.isDir) {
        return card(undefined, "info", (
          <button type="button" onClick={() => onOpen(current)} className="btn btn-sm mt-4">
            <FolderOpen size={12} aria-hidden="true" /> Open folder
          </button>
        ));
      }
      if (current.brokenLink) return card("Its target is missing or not accessible");
      return card(undefined, "info", (
        <button type="button" onClick={() => setAsTextFor(entryKey)} className="btn btn-sm mt-4">
          <FileText size={12} aria-hidden="true" /> Show as text
        </button>
      ));
    }
    if (!shown || shown.state === "loading") return <Loading key={loadKey} />;
    if (shown.state === "error") {
      return shown.limit !== null
        ? card(`Too large to preview (limit ${formatSize(shown.limit)})`)
        : card(shown.message, "error");
    }
    if (learnedNow?.failure) return card(learnedNow.failure, "error");
    const r = shown.result;
    const key = loadKey;
    switch (r.kind) {
      case "bytes":
        return kind === "pdf"
          ? <PdfView data={r.data} scroller={body} onPages={(n) => learn(key, { facts: `${n} ${n === 1 ? "page" : "pages"}` })}
              onFail={(failure) => learn(key, { failure })} />
          : <ImageView name={current.name} data={r.data} onSize={(facts) => learn(key, { facts })}
              onFail={() => learn(key, { failure: "This image couldn't be shown" })} />;
      case "text":
        if (r.binary) return card("This looks like a binary file");
        if (isHtml && !htmlSource) {
          return (
            <iframe
              sandbox=""
              srcDoc={r.text}
              title={`${current.name}, rendered`}
              referrerPolicy="no-referrer"
              className="block w-full h-full border-0 bg-snow"
            />
          );
        }
        return (
          <pre className="m-0 min-w-max p-4 font-mono text-[12px] leading-[18px] whitespace-pre [tab-size:4] select-text cursor-text">
            {r.text}
          </pre>
        );
      case "archive":
        return <ArchiveView items={r.entries} />;
      case "document":
        return <DocumentView text={r.text} />;
    }
  };

  // Space and Esc close (Esc through useModalDialog), Enter opens, ↑/↓
  // Home/End go to another row of the pane. A focused button keeps Space
  // and Enter for itself; a held key repeats only the moves.
  const onKeyDown = (e: React.KeyboardEvent<HTMLDivElement>) => {
    const plain = !e.ctrlKey && !e.metaKey && !e.altKey;
    const onControl = !!(e.target as HTMLElement).closest("button, a, input, select, textarea");
    switch (e.key) {
      case " ":
        if (!plain || onControl) return;
        if (!e.repeat) onClose();
        break;
      case "Enter":
        if (!plain || onControl) return;
        if (!e.repeat) onOpen(current);
        break;
      case "ArrowUp":
      case "ArrowDown":
      case "Home":
      case "End":
        if (!plain || e.shiftKey) return;
        onMove(e.key);
        break;
      case "PageUp":
      case "PageDown":
        if (!body) return;
        body.scrollBy({ top: (e.key === "PageDown" ? 0.9 : -0.9) * body.clientHeight });
        break;
      default:
        return;
    }
    e.preventDefault();
    e.stopPropagation();
  };

  return createPortal(
    <div
      ref={scrimRef}
      inert={open ? undefined : ""}
      onMouseDown={(e) => { pressedScrimRef.current = e.target === e.currentTarget; }}
      onClick={(e) => { if (pressedScrimRef.current && e.target === e.currentTarget) onClose(); }}
      className={`fixed inset-0 z-[9998] flex items-center justify-center p-4 max-sm:p-2 max-sm:pt-[max(0.5rem,env(safe-area-inset-top))] max-sm:pb-[max(0.5rem,env(safe-area-inset-bottom))] bg-scrim transition-opacity ease-out motion-reduce:transition-none ${
        visible ? "opacity-100 duration-150" : "opacity-0 duration-100 pointer-events-none"
      }`}
    >
      <div
        ref={panelRef}
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        tabIndex={-1}
        onKeyDown={onKeyDown}
        className={`flex flex-col w-[min(900px,92vw)] h-[min(80vh,760px)] max-sm:w-full max-sm:h-full bg-elevated rounded-xl shadow-sheet text-[13px] text-white outline-none overflow-hidden transition-transform ease-out motion-reduce:transition-none ${
          visible ? "scale-100 duration-150" : "scale-[0.97] duration-100"
        }`}
      >
        <div className="shrink-0 flex items-center gap-3 min-h-[52px] pl-4 pr-2 py-2 border-b border-white/[0.075]">
          <Icon size={18} aria-hidden="true" className={`shrink-0 ${current.isDir ? "text-primary" : "text-zinc-400"}`} />
          <div className="min-w-0 flex-1">
            <h2 id={titleId} title={current.name} className="text-[13px] font-semibold truncate">{current.name}</h2>
            <p className="text-[12px] text-zinc-400 tabular-nums">{meta.join(" · ") || kindLabel(current)}</p>
          </div>
          {isHtml && (
            <div role="group" aria-label="View" className="seg shrink-0">
              <button type="button" aria-pressed={!htmlSource} onClick={() => setHtmlView({ key: entryKey, source: false })} className="seg-item">
                Rendered
              </button>
              <button type="button" aria-pressed={htmlSource} onClick={() => setHtmlView({ key: entryKey, source: true })} className="seg-item">
                Source
              </button>
            </div>
          )}
          {showOpen && (
            <button
              type="button"
              onClick={() => onOpen(current)}
              title={provider.id === "remote" ? "Edit in the default app; saving uploads it (Enter)" : "Open in the default app (Enter)"}
              className="btn btn-sm shrink-0"
            >
              <ExternalLink size={12} aria-hidden="true" /> Open
            </button>
          )}
          <button type="button" onClick={onClose} title="Close (Space)" aria-label="Close" className="icon-btn shrink-0">
            <X size={14} />
          </button>
        </div>

        {/* One scroller for every kind; it keeps its size from file to file. */}
        <div
          ref={setBody}
          tabIndex={0}
          role="region"
          aria-label="Preview"
          className="flex-1 min-h-0 overflow-auto bg-surface outline-none focus-visible:shadow-[inset_0_0_0_1px_rgb(var(--primary)/0.6)]"
        >
          {content()}
        </div>

        {notes.length > 0 && (
          <p className="shrink-0 px-4 py-1.5 border-t border-white/[0.075] text-[11.5px] text-zinc-500">{notes.join(" · ")}</p>
        )}
      </div>
    </div>,
    document.body,
  );
}

function Loading() {
  const [slow, setSlow] = useState(false);
  useEffect(() => {
    const timer = window.setTimeout(() => setSlow(true), SPINNER_DELAY_MS);
    return () => window.clearTimeout(timer);
  }, []);
  return (
    <div role="status" className="h-full flex items-center justify-center gap-2 text-[12px] text-zinc-500">
      {slow && <><RefreshCw size={14} className="animate-spin" aria-hidden="true" /> Loading…</>}
    </div>
  );
}

function InfoCard({ entry, icon: Icon, message, tone, action }: {
  entry: FileEntry;
  icon: LucideIcon;
  message?: string;
  tone: "info" | "error";
  action?: React.ReactNode;
}) {
  const facts: [string, string][] = [["Kind", kindLabel(entry)]];
  if (!entry.isDir) facts.push(["Size", formatSize(entry.size)]);
  if (entry.modified) facts.push(["Modified", formatTime(entry.modified)]);
  if (entry.permissions !== undefined) facts.push(["Permissions", formatRights(entry.isDir, entry.permissions, entry.isSymlink)]);
  if (entry.isSymlink && !entry.brokenLink) facts.push(["Link", "Symbolic link"]);
  return (
    <div className="min-h-full flex flex-col items-center justify-center p-6 text-center">
      <Icon size={48} strokeWidth={1.25} aria-hidden="true" className={entry.isDir ? "text-primary" : "text-zinc-500"} />
      <p className="mt-3 max-w-full text-[14px] font-medium [overflow-wrap:anywhere]">{entry.name}</p>
      <dl className="mt-3 grid grid-cols-[auto_auto] gap-x-3 gap-y-1 text-[12px] text-left">
        {facts.map(([term, value]) => (
          <React.Fragment key={term}>
            <dt className="text-zinc-500">{term}</dt>
            <dd className={`text-zinc-300 tabular-nums ${term === "Permissions" ? "font-mono text-[11.5px]" : ""}`}>{value}</dd>
          </React.Fragment>
        ))}
      </dl>
      {message && <p className={`mt-4 max-w-[46ch] text-[12.5px] ${tone === "error" ? "text-danger" : "text-zinc-300"}`}>{message}</p>}
      {action}
    </div>
  );
}

// Through a data: URL (the CSP allows no blob: images). An SVG shown by an
// <img> runs no scripts.
function ImageView({ name, data, onSize, onFail }: {
  name: string;
  data: string;
  onSize: (facts: string) => void;
  onFail: () => void;
}) {
  const src = useMemo(() => `data:${imageMime(name)};base64,${data}`, [name, data]);
  return (
    <div className="h-full flex items-center justify-center p-4">
      <img
        src={src}
        alt={name}
        draggable={false}
        onLoad={(e) => {
          const { naturalWidth: w, naturalHeight: h } = e.currentTarget;
          if (w && h) onSize(`${w} × ${h}`);
        }}
        onError={onFail}
        style={{ background: CHECKER }}
        className="max-w-full max-h-full object-contain"
      />
    </div>
  );
}

function ArchiveView({ items }: { items: { path: string; size: number; isDir: boolean }[] }) {
  if (items.length === 0) {
    return <p className="h-full flex items-center justify-center text-zinc-500">This archive is empty</p>;
  }
  return (
    <ul className="py-1.5 px-1.5 select-text">
      {items.map((item, i) => {
        const [dir, base] = splitArchivePath(item.path);
        return (
          <li key={i} title={item.path} className="flex items-center gap-2 h-7 px-2.5">
            {item.isDir
              ? <Folder size={14} aria-hidden="true" className="shrink-0 text-primary" />
              : <File size={14} aria-hidden="true" className="shrink-0 text-zinc-500" />}
            <span className="min-w-0 flex-1 flex">
              <span className="min-w-0 truncate text-zinc-500">{dir}</span>
              <span className="shrink-0 max-w-full truncate">{base}</span>
            </span>
            {!item.isDir && <span className="shrink-0 text-[12px] text-zinc-400 tabular-nums">{formatSize(item.size)}</span>}
          </li>
        );
      })}
    </ul>
  );
}

function DocumentView({ text }: { text: string }) {
  const paragraphs = useMemo(() => text.split("\n").filter((p) => p.trim() !== ""), [text]);
  if (paragraphs.length === 0) {
    return <p className="h-full flex items-center justify-center text-zinc-500">This document has no text</p>;
  }
  return (
    <article className="max-w-[70ch] mx-auto px-6 py-5 text-[14px] leading-[22px] select-text cursor-text">
      {paragraphs.map((p, i) => (
        <p key={i} className="mb-3 last:mb-0 whitespace-pre-wrap [overflow-wrap:anywhere]">{p}</p>
      ))}
    </article>
  );
}

const pdfError = (err: unknown) => {
  const name = (err as { name?: string } | null)?.name;
  if (name === "PasswordException") return "This PDF is password-protected";
  if (name === "InvalidPDFException") return "This file isn't a valid PDF, or it is damaged";
  return `This PDF couldn't be shown: ${(err as { message?: string } | null)?.message ?? String(err)}`;
};

// Pages as canvases in a column as wide as the panel. The first few render
// at once, the others as they scroll near, and a page far from view gives
// its canvas back.
function PdfView({ data, scroller, onPages, onFail }: {
  data: string;
  scroller: HTMLDivElement | null;
  onPages: (count: number) => void;
  onFail: (message: string) => void;
}) {
  const [doc, setDoc] = useState<PDFDocumentProxy | null>(null);
  // The first page's height over its width, for the pages not measured yet.
  const [ratio, setRatio] = useState(Math.SQRT2);
  const [width, setWidth] = useState(0);
  const callbacks = useRef({ onPages, onFail });
  callbacks.current = { onPages, onFail };

  useEffect(() => {
    let cancelled = false;
    let task: { destroy: () => Promise<void> } | null = null;
    setDoc(null);
    import("./pdfjs")
      .then(async ({ openPdf }) => {
        if (cancelled) return;
        const loading = openPdf(base64ToBytes(data));
        task = loading;
        const pdf = await loading.promise;
        const first = await pdf.getPage(1);
        if (cancelled) return;
        const viewport = first.getViewport({ scale: 1 });
        setRatio(viewport.height / viewport.width);
        setDoc(pdf);
        callbacks.current.onPages(pdf.numPages);
      })
      .catch((err) => { if (!cancelled) callbacks.current.onFail(pdfError(err)); });
    return () => {
      cancelled = true;
      task?.destroy().catch(() => {});
    };
  }, [data]);

  useLayoutEffect(() => {
    if (!scroller) return;
    const measure = () => setWidth(Math.floor(Math.min(PDF_MAX_WIDTH, scroller.clientWidth - 32)));
    measure();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(measure);
    observer.observe(scroller);
    return () => observer.disconnect();
  }, [scroller]);

  if (!doc || width <= 0) return <Loading />;
  return (
    <div className="flex flex-col items-center gap-3 p-4">
      {Array.from({ length: doc.numPages }, (_, i) => (
        <PdfPage key={i} doc={doc} index={i} total={doc.numPages} width={width} ratio={ratio} root={scroller} />
      ))}
    </div>
  );
}

function PdfPage({ doc, index, total, width, ratio, root }: {
  doc: PDFDocumentProxy;
  index: number;
  total: number;
  width: number;
  ratio: number;
  root: HTMLDivElement | null;
}) {
  const boxRef = useRef<HTMLDivElement | null>(null);
  const eager = index < PDF_EAGER_PAGES;
  const [near, setNear] = useState(eager);
  const [ownRatio, setOwnRatio] = useState<number | null>(null);

  useEffect(() => {
    const box = boxRef.current;
    if (eager || !box) return;
    if (typeof IntersectionObserver === "undefined") { setNear(true); return; }
    const observer = new IntersectionObserver(([e]) => setNear(e.isIntersecting), { root, rootMargin: "150% 0px" });
    observer.observe(box);
    return () => observer.disconnect();
  }, [eager, root]);

  // A fresh canvas for every render: pdf.js refuses a canvas another render
  // of it may still be drawing on.
  useEffect(() => {
    const box = boxRef.current;
    if (!near || !box || width <= 0) return;
    let cancelled = false;
    let task: RenderTask | null = null;
    const canvas = document.createElement("canvas");
    canvas.className = "block w-full h-full";
    doc.getPage(index + 1)
      .then((page) => {
        if (cancelled) return;
        const base = page.getViewport({ scale: 1 });
        const height = (width * base.height) / base.width;
        setOwnRatio(base.height / base.width);
        const pixelRatio = Math.min(window.devicePixelRatio || 1, Math.sqrt(PDF_MAX_PIXELS / (width * height)));
        const viewport = page.getViewport({ scale: (width / base.width) * pixelRatio });
        canvas.width = Math.floor(viewport.width);
        canvas.height = Math.floor(viewport.height);
        box.appendChild(canvas);
        task = page.render({ canvas, viewport });
        return task.promise;
      })
      // A page that can't be drawn stays blank; a cancelled render ends here too.
      .catch(() => {});
    return () => {
      cancelled = true;
      task?.cancel();
      canvas.remove();
      canvas.width = 0;
      canvas.height = 0;
    };
  }, [doc, index, near, width]);

  return (
    <div
      ref={boxRef}
      role="img"
      aria-label={`Page ${index + 1} of ${total}`}
      style={{ width, height: Math.round(width * (ownRatio ?? ratio)) }}
      className="shrink-0 bg-snow shadow-pop"
    />
  );
}
