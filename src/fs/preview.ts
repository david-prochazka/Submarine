// Quick Look in the file panes: what a file's preview is, by its name, and
// what the backend sends for it (`local_preview` / `sftp_preview`, see
// FileProvider.preview). The panel itself is components/FilePreview.tsx.

import { archiveKind } from "./archive";
import type { FileEntry } from "./types";

/** How a file is shown. `none`: only its facts (folders, links, unknown types). */
export type PreviewKind = "image" | "pdf" | "html" | "archive" | "document" | "text" | "none";

/** What the backend is asked for. */
export type PreviewRequest = "bytes" | "text" | "archive" | "document";

export interface ArchiveItem { path: string; size: number; isDir: boolean }

export type PreviewResult =
  /** The whole file, base64. */
  | { kind: "bytes"; data: string }
  /** The first 512 KiB; `binary` (text then empty) when it isn't text. */
  | { kind: "text"; text: string; truncated: boolean; binary: boolean }
  /** Up to 2000 entries, "/"-separated paths. */
  | { kind: "archive"; entries: ArchiveItem[]; truncated: boolean }
  /** The plain text of a .docx or .odt. */
  | { kind: "document"; text: string; truncated: boolean };

/** How much of a text file the backend sends. */
export const TEXT_PREVIEW_LIMIT = 512 * 1024;
/** How many archive entries the backend lists at most. */
export const ARCHIVE_PREVIEW_LIMIT = 2000;

const IMAGE_MIME: Record<string, string> = {
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  webp: "image/webp",
  bmp: "image/bmp",
  ico: "image/x-icon",
  avif: "image/avif",
  svg: "image/svg+xml",
};

const TEXT_EXTS = new Set([
  // prose and logs
  "txt", "text", "md", "markdown", "mdx", "rst", "adoc", "org", "tex", "bib", "log", "srt", "vtt",
  // data and config
  "json", "jsonc", "json5", "ndjson", "geojson", "yml", "yaml", "toml", "ini", "conf", "cfg", "cnf", "config",
  "properties", "env", "xml", "xsd", "xsl", "xslt", "plist", "csv", "tsv", "lock", "example", "sample",
  "editorconfig", "list", "repo", "rules", "nginx", "hcl", "tf", "tfvars", "nix",
  // shell
  "sh", "bash", "zsh", "fish", "ksh", "csh", "tcsh", "ps1", "psm1", "bat", "cmd",
  // web
  "js", "mjs", "cjs", "ts", "mts", "cts", "tsx", "jsx", "css", "scss", "sass", "less", "styl",
  "vue", "svelte", "astro", "graphql", "gql",
  // templates
  "twig", "tpl", "tmpl", "mustache", "hbs", "handlebars", "ejs", "erb", "jinja", "j2", "liquid", "njk", "latte", "blade",
  // code
  "php", "phtml", "py", "pyw", "pyi", "rb", "rake", "gemspec", "go", "rs", "java", "kt", "kts", "scala", "groovy",
  "gradle", "c", "h", "cc", "cpp", "cxx", "hpp", "hh", "hxx", "m", "mm", "cs", "fs", "vb", "swift", "dart", "sql",
  "lua", "pl", "pm", "r", "jl", "ex", "exs", "erl", "hrl", "hs", "elm", "clj", "cljs", "edn", "el", "vim", "asm",
  "s", "proto", "cmake", "mk", "diff", "patch",
  // systemd and friends
  "service", "socket", "timer", "mount", "target", "path", "desktop",
  // dotfiles, by what follows the dot
  "htaccess", "htpasswd", "gitignore", "gitattributes", "gitmodules", "gitconfig", "dockerignore", "npmignore",
  "npmrc", "nvmrc", "yarnrc", "dockerfile", "containerfile", "makefile",
  // keys and certificates (text in PEM form)
  "pem", "crt", "cer", "csr", "pub",
]);

// Known files without an extension, lower case. "Dockerfile.dev" counts too
// (see textByName).
const TEXT_NAMES = new Set([
  "dockerfile", "containerfile", "makefile", "gnumakefile", "rakefile", "gemfile", "procfile", "vagrantfile",
  "brewfile", "justfile", "jenkinsfile", "license", "licence", "copying", "notice", "authors", "contributors",
  "changelog", "changes", "readme", "todo", "install", "version", "hosts", "hostname", "fstab", "crontab",
  "passwd", "group", "sudoers", "environment", "motd", "issue", "profile", "config", "authorized_keys",
  "known_hosts", "id_rsa", "id_ed25519", "id_ecdsa", "id_dsa",
  "bashrc", "bash_profile", "bash_login", "bash_logout", "bash_history", "zshrc", "zprofile", "zshenv",
  "zlogin", "zlogout", "zsh_history", "vimrc", "inputrc", "screenrc", "tmux.conf", "gitconfig", "netrc",
  "mailmap", "htaccess", "env",
]);

const lowerName = (name: string) => name.toLowerCase();

/** The extension, lower case, without the dot; "" for none. A leading dot is part of the name. */
export const extensionOf = (name: string) => {
  const lower = lowerName(name);
  const dot = lower.lastIndexOf(".");
  return dot > 0 ? lower.slice(dot + 1) : "";
};

const textByName = (name: string) => {
  const lower = lowerName(name);
  if (/^\.env(\..+)?$/.test(lower)) return true;
  const bare = lower.startsWith(".") ? lower.slice(1) : lower;
  if (TEXT_NAMES.has(bare) || TEXT_EXTS.has(bare)) return true;
  // .eslintrc, .prettierrc, .curlrc…
  if (lower.startsWith(".") && !bare.includes(".") && bare.endsWith("rc")) return true;
  const stem = bare.split(".")[0];
  return ["dockerfile", "containerfile", "makefile", "readme", "license", "licence", "changelog"].includes(stem);
};

/** What the preview of `entry` is, by its name. */
export function previewKindOf(entry: Pick<FileEntry, "name" | "isDir" | "brokenLink">): PreviewKind {
  if (entry.isDir || entry.brokenLink) return "none";
  const { name } = entry;
  if (archiveKind(name)) return "archive";
  const ext = extensionOf(name);
  if (IMAGE_MIME[ext]) return "image";
  if (ext === "pdf") return "pdf";
  if (ext === "html" || ext === "htm") return "html";
  if (ext === "docx" || ext === "odt") return "document";
  if (TEXT_EXTS.has(ext) || textByName(name)) return "text";
  return "none";
}

/** What to ask the backend for to show `kind`; null for `none`. */
export function previewRequestOf(kind: PreviewKind): PreviewRequest | null {
  switch (kind) {
    case "image":
    case "pdf": return "bytes";
    case "html":
    case "text": return "text";
    case "archive": return "archive";
    case "document": return "document";
    case "none": return null;
  }
}

/** The MIME type of an image file, for its data: URL. */
export const imageMime = (name: string) => IMAGE_MIME[extensionOf(name)] ?? "application/octet-stream";

/** "Folder", "PNG image", "ZIP archive", "File"… */
export function kindLabel(entry: Pick<FileEntry, "name" | "isDir" | "brokenLink">): string {
  if (entry.brokenLink) return "Broken link";
  if (entry.isDir) return "Folder";
  const lower = lowerName(entry.name);
  const archive = archiveKind(entry.name);
  if (archive) return `${lower.endsWith(".tgz") ? "TGZ" : archive.toUpperCase()} archive`;
  const ext = extensionOf(entry.name);
  if (ext === "jpg" || ext === "jpeg") return "JPEG image";
  if (IMAGE_MIME[ext]) return `${ext.toUpperCase()} image`;
  if (ext === "pdf") return "PDF document";
  if (ext === "html" || ext === "htm") return "HTML document";
  if (ext === "docx") return "Word document";
  if (ext === "odt") return "OpenDocument text";
  if (ext === "txt" || ext === "text") return "Plain text";
  if (ext === "md" || ext === "markdown") return "Markdown file";
  if (ext && /^[a-z0-9_+-]{1,8}$/.test(ext)) return `${ext.toUpperCase()} file`;
  return textByName(entry.name) ? "Text file" : "File";
}

/** The limit in a `TOO_LARGE:<bytes>` rejection; null for any other error. */
export function tooLargeLimit(error: string): number | null {
  const m = /^TOO_LARGE:(\d+)$/.exec(error);
  return m ? Number(m[1]) : null;
}

/** An id for a new preview request; `cancelArchiveJob` stops it by it. */
export function newPreviewJobId(): string {
  const random = typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
    ? crypto.randomUUID()
    : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
  return `preview-${random}`;
}

export function base64ToBytes(data: string): Uint8Array {
  const binary = atob(data);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
  return bytes;
}

/** "docs/api/index.md" → ["docs/api/", "index.md"]; a folder's trailing "/" is dropped. */
export function splitArchivePath(path: string): [string, string] {
  const trimmed = path.replace(/\/+$/, "");
  const slash = trimmed.lastIndexOf("/");
  return [trimmed.slice(0, slash + 1), trimmed.slice(slash + 1)];
}
