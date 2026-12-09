// How the file panes and the preview write a size, a time and a mode.

export const formatRights = (isDir: boolean, perm?: number, isSymlink?: boolean) => {
  const kind = isSymlink ? "l" : isDir ? "d" : "-";
  if (perm === undefined) return kind + "---------";
  const r = (v: number) => (v & 4 ? "r" : "-");
  const w = (v: number) => (v & 2 ? "w" : "-");
  const x = (v: number) => (v & 1 ? "x" : "-");
  const u = (perm >> 6) & 7, g = (perm >> 3) & 7, o = perm & 7;
  return kind + r(u) + w(u) + x(u) + r(g) + w(g) + x(g) + r(o) + w(o) + x(o);
};

export const formatTime = (ts?: number) => {
  if (!ts) return "-";
  const d = new Date(ts * 1000);
  const pad = (n: number) => n.toString().padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
};

export const formatSize = (bytes: number) => {
  if (!bytes) return "0 B";
  const k = 1024;
  const sizes = ["B", "KB", "MB", "GB", "TB"];
  const i = Math.floor(Math.log(bytes) / Math.log(k));
  return parseFloat((bytes / Math.pow(k, i)).toFixed(1)) + " " + sizes[i];
};
