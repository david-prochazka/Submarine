// Quick Look for the two file panes: a look at a file without opening it in
// another app or downloading it first.
//
// The pane asks for one of four kinds of preview and draws it itself:
// `bytes` (the whole file, for images and PDFs), `text` (the start of the
// file), `archive` (the names in a zip or tar) and `document` (the plain text
// of a .docx or .odt). Every kind reads a bounded amount: the file is
// something a server or a download handed us, and a preview is a glance, so
// nothing here may fill memory, hang on a special file or write to disk.
//
// A remote file is read over the pane's own SFTP session (root mode and the
// shell fallback included) and never through a command on the server. A local
// file is only read, so the system-folder policy for writes doesn't apply;
// it must still be a full path on this computer and a regular file.
//
// The pane moves quickly between files, so every preview is a cancellable job
// in the transfer-cancel registry (`sftp_cancel_transfer`), under an id the
// pane picks; a cancelled one fails with `CANCELLED`.

use crate::archive::{cancelled, format_of_name, start_job, step_err, CancelRead, Format};
use crate::ssh_manager::SshState;
use std::borrow::Cow;
use std::io::{BufReader, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// The most a whole-file preview reads: an image or a PDF is shown from
/// memory, and a remote archive or document is parsed from memory.
const PREVIEW_BYTES_MAX: u64 = 24 * 1024 * 1024;
/// The most of a text file that is shown, and the most text a document
/// preview returns.
const PREVIEW_TEXT_MAX: usize = 512 * 1024;
/// The most names an archive listing returns; a long list is no glance.
const PREVIEW_ARCHIVE_ENTRIES: usize = 2000;
/// How far into a file a NUL byte makes it binary rather than text.
const BINARY_SNIFF: usize = 8 * 1024;
/// The most of a document's XML that is decompressed: the zip's own sizes
/// can lie, and a few KB can inflate to gigabytes.
const DOCUMENT_XML_MAX: u64 = 16 * 1024 * 1024;
/// How many spaces one ODF `<text:s text:c="N"/>` may stand for; the text is
/// capped anyway, this keeps a silly count from spinning.
const ODT_SPACES_MAX: usize = 1024;
/// One SFTP read, between which a cancel is noticed.
const READ_CHUNK: usize = 256 * 1024;

/// What the pane gets back, tagged by `kind`.
#[derive(serde::Serialize, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Preview {
    /// The whole file, standard base64.
    Bytes { data: String },
    /// The start of the file as text. `binary`: it isn't text (then `text` is
    /// empty).
    Text { text: String, truncated: bool, binary: bool },
    /// The names in an archive.
    Archive { entries: Vec<ArchiveEntry>, truncated: bool },
    /// The plain text of a word-processor document.
    Document { text: String, truncated: bool },
}

/// One name in an archive listing: `/` between folders, no `/` at the end of
/// a folder, and the uncompressed size (0 for a folder).
#[derive(serde::Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveEntry {
    pub path: String,
    pub size: u64,
    pub is_dir: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Doc {
    Docx,
    Odt,
}

/// Document type by file name. The kind is the pane's guess from the name
/// too, so the two agree.
fn doc_of_name(name: &str) -> Option<Doc> {
    let lower = name.to_lowercase();
    if lower.ends_with(".docx") {
        Some(Doc::Docx)
    } else if lower.ends_with(".odt") {
        Some(Doc::Odt)
    } else {
        None
    }
}

/// What a preview will do, settled from the request before any file is
/// touched, so a bad request fails without I/O.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Plan {
    Bytes,
    Text,
    Archive(Format),
    Document(Doc),
}

fn plan(kind: &str, path: &str) -> Result<Plan, String> {
    match kind {
        "bytes" => Ok(Plan::Bytes),
        "text" => Ok(Plan::Text),
        "archive" => format_of_name(path).map(Plan::Archive).ok_or_else(|| "Not a zip or tar archive".to_string()),
        "document" => doc_of_name(path).map(Plan::Document).ok_or_else(|| "Not a .docx or .odt document".to_string()),
        other => Err(format!("Unknown preview kind: {}", other)),
    }
}

/// What a file over the whole-file limit fails with; the pane shows the
/// limit from it.
fn too_large() -> String {
    format!("TOO_LARGE:{}", PREVIEW_BYTES_MAX)
}

/// A job's result, unless it was cancelled meanwhile: the pane has moved on
/// and must not get a preview it no longer asked for.
fn finish(result: Result<Preview, String>, cancel: &AtomicBool) -> Result<Preview, String> {
    if cancel.load(Ordering::Relaxed) {
        Err(cancelled())
    } else {
        result
    }
}

// ---- content ----------------------------------------------------------------

fn bytes_preview(data: &[u8]) -> Preview {
    use base64::Engine as _;
    Preview::Bytes { data: base64::engine::general_purpose::STANDARD.encode(data) }
}

/// Where `data` ends after its last complete UTF-8 character. A cut through
/// the middle of one would decode to a replacement character that isn't in
/// the file.
fn complete_utf8_end(data: &[u8]) -> usize {
    let len = data.len();
    for back in 1..=len.min(4) {
        let byte = data[len - back];
        if byte & 0xC0 != 0x80 {
            let need = match byte {
                0xF0..=0xFF => 4,
                0xE0..=0xEF => 3,
                0xC0..=0xDF => 2,
                _ => 1,
            };
            return if need > back { len - back } else { len };
        }
    }
    len
}

/// The text preview of a file's first bytes; `more` says the file goes on.
/// A NUL early on means it isn't text, and garbage is no use to show.
fn text_preview(mut data: Vec<u8>, more: bool) -> Preview {
    if data[..data.len().min(BINARY_SNIFF)].contains(&0) {
        return Preview::Text { text: String::new(), truncated: more, binary: true };
    }
    if more {
        data.truncate(complete_utf8_end(&data));
    }
    let body = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&data);
    Preview::Text { text: String::from_utf8_lossy(body).into_owned(), truncated: more, binary: false }
}

/// Up to `limit` bytes from the start of `reader` (already cancellable), and
/// whether there is more. One byte past the limit is read to know that, never
/// more.
fn read_prefix<R: Read>(reader: R, limit: u64, cancel: &AtomicBool) -> Result<(Vec<u8>, bool), String> {
    let mut data = Vec::new();
    reader
        .take(limit + 1)
        .read_to_end(&mut data)
        .map_err(|e| step_err(cancel, "Can't read the file", e))?;
    let more = data.len() as u64 > limit;
    data.truncate(limit as usize);
    Ok((data, more))
}

// ---- archives ---------------------------------------------------------------

/// Adds an entry under the name the listing shows: no `./` or `/` in front,
/// no `/` at the end. A name that is nothing but those (a tar's own `./`)
/// isn't an entry.
fn push_entry(list: &mut Vec<ArchiveEntry>, name: &str, size: u64, is_dir: bool) {
    let mut path = name.trim_end_matches('/');
    loop {
        if let Some(rest) = path.strip_prefix("./") {
            path = rest;
        } else if let Some(rest) = path.strip_prefix('/') {
            path = rest;
        } else {
            break;
        }
    }
    if path.is_empty() || path == "." {
        return;
    }
    list.push(ArchiveEntry { path: path.to_string(), size: if is_dir { 0 } else { size }, is_dir });
}

/// The names in a zip, from its central directory alone: no member is
/// decompressed or even located.
fn list_zip<R: Read + Seek>(reader: R, cancel: &AtomicBool) -> Result<Preview, String> {
    let what = "Not a readable zip archive";
    let zip = zip::ZipArchive::new(reader).map_err(|e| step_err(cancel, what, e))?;
    let total = zip.len();
    let mut entries = Vec::new();
    for i in 0..total.min(PREVIEW_ARCHIVE_ENTRIES) {
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled());
        }
        let entry = zip.by_index_data(i).map_err(|e| step_err(cancel, what, e))?;
        let name = match entry.name() {
            Ok(name) => name.into_owned(),
            Err(_) => String::from_utf8_lossy(entry.name_raw()).into_owned(),
        };
        // Zips made on Windows sometimes separate folders with `\`.
        push_entry(&mut entries, &name.replace('\\', "/"), entry.size(), entry.is_dir());
    }
    Ok(Preview::Archive { entries, truncated: total > PREVIEW_ARCHIVE_ENTRIES })
}

/// The names in a tar stream, read until the cap. `cut`: the stream is only
/// the start of the file, so running out of data ends the listing (marked
/// truncated) instead of failing it, once something was listed; a stream
/// broken before its first entry is still not an archive.
fn collect_tar<R: Read>(
    entries: std::io::Result<tar::Entries<'_, R>>,
    what: &str,
    cut: bool,
    cancel: &AtomicBool,
) -> Result<Preview, String> {
    let mut list = Vec::new();
    let mut more = false;
    for entry in entries.map_err(|e| step_err(cancel, what, e))? {
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled());
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) if cut && !list.is_empty() => break,
            Err(e) => return Err(step_err(cancel, what, e)),
        };
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions()
            || kind.is_pax_local_extensions()
            || kind.is_gnu_longname()
            || kind.is_gnu_longlink()
        {
            continue;
        }
        if list.len() == PREVIEW_ARCHIVE_ENTRIES {
            more = true;
            break;
        }
        push_entry(&mut list, &String::from_utf8_lossy(&entry.path_bytes()), entry.size(), kind.is_dir());
    }
    Ok(Preview::Archive { entries: list, truncated: more || cut })
}

/// A tar or tar.gz listing from a stream that can't seek: a .tar.gz always,
/// and anything already in memory.
fn list_tar_stream<R: Read>(reader: R, format: Format, cut: bool, cancel: &AtomicBool) -> Result<Preview, String> {
    if format == Format::TarGz {
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(reader));
        collect_tar(archive.entries(), "Not a readable tar.gz archive", cut, cancel)
    } else {
        let mut archive = tar::Archive::new(reader);
        collect_tar(archive.entries(), "Not a readable tar archive", cut, cancel)
    }
}

// ---- documents --------------------------------------------------------------

/// The plain text of a .docx or .odt: both are zips with the body in one XML
/// part, which is decompressed up to `DOCUMENT_XML_MAX` only.
fn document_text<R: Read + Seek>(reader: R, doc: Doc, cancel: &AtomicBool) -> Result<Preview, String> {
    let what = "Not a readable document";
    let mut zip = zip::ZipArchive::new(reader).map_err(|e| step_err(cancel, what, e))?;
    let part = match doc {
        Doc::Docx => "word/document.xml",
        Doc::Odt => "content.xml",
    };
    let mut xml = Vec::new();
    match zip.by_name(part) {
        Ok(file) => file
            .take(DOCUMENT_XML_MAX + 1)
            .read_to_end(&mut xml)
            .map_err(|e| step_err(cancel, what, e))?,
        Err(zip::result::ZipError::FileNotFound) => return Err(format!("{}: it has no {}", what, part)),
        Err(e) => return Err(step_err(cancel, what, e)),
    };
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled());
    }
    let cut = xml.len() as u64 > DOCUMENT_XML_MAX;
    if cut {
        xml.truncate(DOCUMENT_XML_MAX as usize);
        xml.truncate(complete_utf8_end(&xml));
    }
    let xml = String::from_utf8_lossy(&xml);
    let (text, full) = match doc {
        Doc::Docx => docx_text(&xml),
        Doc::Odt => odt_text(&xml),
    };
    Ok(Preview::Document { text, truncated: full || cut })
}

/// A piece of XML, as the scanner sees it.
#[derive(Debug, PartialEq)]
enum Token<'a> {
    /// A start tag; `empty` for `<x/>`. `attrs` is the raw rest of the tag.
    Open { name: &'a str, attrs: &'a str, empty: bool },
    Close(&'a str),
    /// Character data, entities still escaped.
    Text(&'a str),
    /// A CDATA section's content, which is literal.
    CData(&'a str),
}

/// Where the tag whose name starts at `from` ends: its `>`, skipping any in a
/// quoted attribute value (XML allows a bare `>` there).
fn tag_end(xml: &[u8], from: usize) -> Option<usize> {
    let mut quote = None;
    for (i, &b) in xml.iter().enumerate().skip(from) {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
    }
    None
}

/// Just past the first `end` at or after `from`, or the end of `xml`.
fn skip_past(xml: &str, from: usize, end: &str) -> usize {
    xml.get(from..).and_then(|rest| rest.find(end)).map_or(xml.len(), |at| from + at + end.len())
}

/// Walks `xml` and hands each tag and run of text to `on`, which returns
/// false to stop. A hand-rolled scanner, not a parser: the two document
/// formats need only tags and text, and it has to survive anything a file
/// holds. Comments, processing instructions and declarations are skipped; a
/// tag that never closes ends the walk. Every slice is cut at an ASCII
/// delimiter, so none can land inside a character.
fn scan_xml<'a>(xml: &'a str, mut on: impl FnMut(Token<'a>) -> bool) {
    let bytes = xml.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            let end = xml[i..].find('<').map_or(xml.len(), |at| i + at);
            if !on(Token::Text(&xml[i..end])) {
                return;
            }
            i = end;
            continue;
        }
        let rest = &xml[i..];
        if rest.starts_with("<!--") {
            i = skip_past(xml, i + 4, "-->");
            continue;
        }
        if rest.starts_with("<![CDATA[") {
            let start = i + 9;
            let stop = xml[start..].find("]]>").map_or(xml.len(), |at| start + at);
            if !on(Token::CData(&xml[start..stop])) {
                return;
            }
            i = skip_past(xml, stop, "]]>");
            continue;
        }
        if rest.starts_with("<?") {
            i = skip_past(xml, i + 2, "?>");
            continue;
        }
        if rest.starts_with("<!") {
            i = skip_past(xml, i + 2, ">");
            continue;
        }
        let Some(end) = tag_end(bytes, i + 1) else {
            return;
        };
        let inner = &xml[i + 1..end];
        i = end + 1;
        let token = if let Some(name) = inner.strip_prefix('/') {
            Token::Close(name.trim())
        } else {
            let (inner, empty) = match inner.strip_suffix('/') {
                Some(inner) => (inner, true),
                None => (inner, false),
            };
            let name_end = inner.find(|c: char| c.is_ascii_whitespace()).unwrap_or(inner.len());
            Token::Open { name: &inner[..name_end], attrs: &inner[name_end..], empty }
        };
        if !on(token) {
            return;
        }
    }
}

/// The value of attribute `key` in a tag's raw attributes, still escaped.
fn attr<'a>(attrs: &'a str, key: &str) -> Option<&'a str> {
    let mut from = 0;
    while let Some(at) = attrs[from..].find(key) {
        let start = from + at;
        from = start + key.len();
        if !attrs[..start].chars().next_back().is_none_or(|c| c.is_ascii_whitespace()) {
            continue;
        }
        let Some(rest) = attrs[from..].trim_start().strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim_start();
        let quote = rest.chars().next().filter(|&c| c == '"' || c == '\'')?;
        let body = &rest[1..];
        return body.find(quote).map(|end| &body[..end]);
    }
    None
}

/// One entity or character reference, without its `&` and `;`. A reference
/// to a character XML can't hold (NUL, a surrogate, past U+10FFFF) becomes
/// the replacement character.
fn entity(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => {
            let num = name.strip_prefix('#')?;
            let code = match num.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => num.parse::<u32>().ok()?,
            };
            Some(char::from_u32(code).filter(|&c| c != '\0').unwrap_or('\u{FFFD}'))
        }
    }
}

/// Character data with its entities decoded. An `&` that starts nothing
/// known is kept as it is.
fn unescape(text: &str) -> Cow<'_, str> {
    if !text.contains('&') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let decoded = rest[1..]
            .find(';')
            .filter(|&semi| semi <= 10)
            .and_then(|semi| entity(&rest[1..1 + semi]).map(|c| (c, semi + 2)));
        match decoded {
            Some((c, len)) => {
                out.push(c);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// A document's text as it is written, capped at `PREVIEW_TEXT_MAX` bytes on
/// a character boundary; `full` once the cap is hit.
#[derive(Default)]
struct TextOut {
    text: String,
    full: bool,
}

impl TextOut {
    fn push(&mut self, c: char) {
        if self.full {
            return;
        }
        if self.text.len() + c.len_utf8() > PREVIEW_TEXT_MAX {
            self.full = true;
        } else {
            self.text.push(c);
        }
    }

    fn push_str(&mut self, s: &str) {
        for c in s.chars() {
            self.push(c);
            if self.full {
                break;
            }
        }
    }

    /// The text and whether it was cut. The newline after the last paragraph
    /// (and any empty ones at the end) is dropped.
    fn finish(mut self) -> (String, bool) {
        if !self.full {
            let kept = self.text.trim_end_matches('\n').len();
            self.text.truncate(kept);
        }
        (self.text, self.full)
    }
}

/// The text of a .docx body (`word/document.xml`): `<w:t>` runs, a newline
/// after each `<w:p>`, `<w:tab/>` and the breaks. Everything outside `<w:t>`
/// is markup or hidden (deleted text is `<w:delText>`, field codes are
/// `<w:instrText>`). A `<w:tab>` inside `<w:tabs>` defines a tab stop, not a
/// tab.
fn docx_text(xml: &str) -> (String, bool) {
    let mut out = TextOut::default();
    let mut in_text = false;
    let mut tab_stops = 0usize;
    scan_xml(xml, |token| {
        match token {
            Token::Open { name, empty, .. } => match name {
                "w:t" => in_text = !empty,
                "w:tabs" if !empty => tab_stops += 1,
                "w:tab" if tab_stops == 0 => out.push('\t'),
                "w:br" | "w:cr" => out.push('\n'),
                "w:p" if empty => out.push('\n'),
                _ => {}
            },
            Token::Close(name) => match name {
                "w:t" => in_text = false,
                "w:tabs" => tab_stops = tab_stops.saturating_sub(1),
                "w:p" => out.push('\n'),
                _ => {}
            },
            Token::Text(text) if in_text => out.push_str(&unescape(text)),
            Token::CData(text) if in_text => out.push_str(text),
            Token::Text(_) | Token::CData(_) => {}
        }
        !out.full
    });
    out.finish()
}

/// The text of an .odt body (`content.xml`): the text of `<text:p>` and
/// `<text:h>`, spans and links within them included, a newline after each.
/// ODF collapses white space in a paragraph the way HTML does: a run of
/// spaces, tabs and newlines is one space, and there is none at either end.
/// Real spaces, tabs and line breaks are `<text:s text:c="N"/>`,
/// `<text:tab/>` and `<text:line-break/>`. Comments and the tracked-changes
/// log (which holds deleted text) are left out.
fn odt_text(xml: &str) -> (String, bool) {
    let mut out = TextOut::default();
    let mut depth = 0usize;
    let mut skip = 0usize;
    // Inside a paragraph: whether anything is written yet (white space before
    // that is dropped), and a collapsed space waiting for what comes next (one
    // at the paragraph's end is dropped).
    let mut started = false;
    let mut space = false;
    fn flush(out: &mut TextOut, space: &mut bool) {
        if std::mem::take(space) {
            out.push(' ');
        }
    }
    scan_xml(xml, |token| {
        match token {
            Token::Open { name, attrs, empty } => match name {
                "office:annotation" | "text:tracked-changes" if !empty => skip += 1,
                _ if skip > 0 => {}
                "text:p" | "text:h" if empty => out.push('\n'),
                "text:p" | "text:h" => {
                    depth += 1;
                    started = false;
                    space = false;
                }
                "text:tab" | "text:line-break" | "text:s" if depth > 0 => {
                    flush(&mut out, &mut space);
                    started = true;
                    match name {
                        "text:tab" => out.push('\t'),
                        "text:line-break" => out.push('\n'),
                        _ => {
                            let count = attr(attrs, "text:c")
                                .and_then(|c| c.trim().parse::<usize>().ok())
                                .unwrap_or(1)
                                .min(ODT_SPACES_MAX);
                            for _ in 0..count {
                                out.push(' ');
                            }
                        }
                    }
                }
                _ => {}
            },
            Token::Close(name) => match name {
                "office:annotation" | "text:tracked-changes" => skip = skip.saturating_sub(1),
                _ if skip > 0 => {}
                "text:p" | "text:h" if depth > 0 => {
                    depth -= 1;
                    out.push('\n');
                    space = false;
                }
                _ => {}
            },
            Token::Text(raw) | Token::CData(raw) if depth > 0 && skip == 0 => {
                let text = match token {
                    Token::Text(_) => unescape(raw),
                    _ => Cow::Borrowed(raw),
                };
                for c in text.chars() {
                    if matches!(c, ' ' | '\t' | '\n' | '\r') {
                        space = started;
                    } else {
                        flush(&mut out, &mut space);
                        out.push(c);
                        started = true;
                    }
                }
            }
            Token::Text(_) | Token::CData(_) => {}
        }
        !out.full
    });
    out.finish()
}

// ---- local ------------------------------------------------------------------

/// The local file a preview reads. A full path: a relative one would resolve
/// against the app's own folder. And a file on this computer: a network share
/// (`\\host\share`, also spelled with `/`) or a device path is refused before
/// anything touches it, since just looking one up makes Windows sign in to
/// that host. The verbatim form of a drive path (`\\?\C:\…`) is fine: the
/// listing hands it back for paths too long for the plain form.
fn local_target(path: &str) -> Result<PathBuf, String> {
    use std::path::{Component, Prefix};
    let p = Path::new(path);
    crate::require_full_path(p)?;
    if let Some(Component::Prefix(prefix)) = p.components().next() {
        if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
            return Err(format!("{} isn't a file on this computer", path));
        }
    }
    Ok(p.to_path_buf())
}

/// Only a regular file has something to show; a FIFO or a device would block
/// the read or never end.
fn check_regular(meta: &std::fs::Metadata) -> Result<(), String> {
    if meta.is_dir() {
        Err("This is a folder, not a file".into())
    } else if !meta.is_file() {
        Err("Not a regular file".into())
    } else {
        Ok(())
    }
}

/// Opens a regular file (following links) and gives its size. The path is
/// checked before it is opened, so a FIFO isn't opened at all, and the open
/// handle again, in case the path was swapped in between.
fn open_local(path: &Path) -> Result<(std::fs::File, u64), String> {
    let unreadable = |e: std::io::Error| format!("Can't read {}: {}", path.display(), e);
    check_regular(&std::fs::metadata(path).map_err(unreadable)?)?;
    let file = std::fs::File::open(path).map_err(unreadable)?;
    let meta = file.metadata().map_err(unreadable)?;
    check_regular(&meta)?;
    Ok((file, meta.len()))
}

/// A local preview, blocking. Every read checks the cancel flag; a listing
/// checks it between entries too.
fn preview_local(path: &Path, plan: Plan, cancel: &AtomicBool) -> Result<Preview, String> {
    let (file, size) = open_local(path)?;
    let whole = matches!(plan, Plan::Bytes | Plan::Document(_));
    if whole && size > PREVIEW_BYTES_MAX {
        return Err(too_large());
    }
    let reader = CancelRead { inner: BufReader::new(file), cancel };
    match plan {
        Plan::Bytes => match read_prefix(reader, PREVIEW_BYTES_MAX, cancel)? {
            (_, true) => Err(too_large()),
            (data, false) => Ok(bytes_preview(&data)),
        },
        Plan::Text => {
            let (data, more) = read_prefix(reader, PREVIEW_TEXT_MAX as u64, cancel)?;
            Ok(text_preview(data, more))
        }
        Plan::Archive(Format::Zip) => list_zip(reader, cancel),
        // A plain tar on disk can seek past each member's data instead of
        // reading through it.
        Plan::Archive(Format::Tar) => {
            let mut archive = tar::Archive::new(reader);
            collect_tar(archive.entries_with_seek(), "Not a readable tar archive", false, cancel)
        }
        Plan::Archive(format) => list_tar_stream(reader, format, false, cancel),
        Plan::Document(doc) => document_text(reader, doc, cancel),
    }
}

/// Previews a local file. See `Preview` for the kinds.
#[tauri::command]
pub async fn local_preview(
    state: tauri::State<'_, SshState>,
    path: String,
    kind: String,
    job_id: String,
) -> Result<Preview, String> {
    let plan = plan(&kind, &path)?;
    let target = local_target(&path)?;
    let (cancel, _job) = start_job(&state, &job_id).await?;
    let flag = Arc::clone(&cancel);
    let result = tokio::task::spawn_blocking(move || preview_local(&target, plan, &flag))
        .await
        .map_err(|e| e.to_string())?;
    finish(result, &cancel)
}

// ---- remote -----------------------------------------------------------------

/// The size the server reports, after refusing what isn't a regular file
/// (the server's sftp-server would block on a FIFO the same way). Only the
/// type bits it actually sends are trusted: a server that sends none, or
/// can't stat, is left to the open and the capped read.
async fn remote_size(sftp: &russh_sftp::client::SftpSession, path: &str) -> Result<Option<u64>, String> {
    let Ok(meta) = sftp.metadata(path).await else {
        return Ok(None);
    };
    match meta.permissions.map(|mode| mode & 0o170000) {
        Some(0o040000) => Err("This is a folder, not a file".into()),
        Some(0o010000 | 0o020000 | 0o060000 | 0o140000) => Err("Not a regular file".into()),
        _ => Ok(meta.size),
    }
}

/// Up to `limit` bytes from the start of a remote file, and whether there is
/// more. Bounded by the read itself, not the size the server reported: a
/// server can under-report or stream without end. The cancel flag is checked
/// before every chunk.
async fn read_remote_prefix(
    sftp: &russh_sftp::client::SftpSession,
    path: &str,
    limit: u64,
    cancel: &AtomicBool,
) -> Result<(Vec<u8>, bool), String> {
    use tokio::io::AsyncReadExt;
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled());
    }
    let what = "Failed to read remote file";
    let mut file = sftp.open(path).await.map_err(|e| step_err(cancel, what, e))?;
    let want = limit + 1;
    let mut data = Vec::new();
    let mut buf = vec![0u8; READ_CHUNK];
    let mut failed = None;
    while (data.len() as u64) < want {
        if cancel.load(Ordering::Relaxed) {
            failed = Some(cancelled());
            break;
        }
        let room = (want - data.len() as u64).min(READ_CHUNK as u64) as usize;
        match file.read(&mut buf[..room]).await {
            Ok(0) => break,
            Ok(n) => data.extend_from_slice(&buf[..n]),
            Err(e) => {
                failed = Some(step_err(cancel, what, e));
                break;
            }
        }
    }
    // Closed, not dropped: a dropped handle stays counted as open, and the
    // pane previews file after file (crate::close_remote_file).
    crate::close_remote_file(file).await;
    if let Some(e) = failed {
        return Err(e);
    }
    let more = data.len() as u64 > limit;
    data.truncate(limit as usize);
    Ok((data, more))
}

/// An archive or document already read into memory, parsed. `cut`: `data`
/// is only the start of the file (a tar listing then shows what it holds).
fn parse_in_memory(data: Vec<u8>, plan: Plan, cut: bool, cancel: &AtomicBool) -> Result<Preview, String> {
    let reader = std::io::Cursor::new(data);
    match plan {
        Plan::Archive(Format::Zip) => list_zip(reader, cancel),
        // Through CancelRead: skipping one huge entry of a tar.gz inflates
        // all of it, and the listing checks `cancel` only between entries.
        Plan::Archive(format) => list_tar_stream(CancelRead { inner: reader, cancel }, format, cut, cancel),
        Plan::Document(doc) => document_text(reader, doc, cancel),
        Plan::Bytes | Plan::Text => Err("Nothing to parse".into()),
    }
}

async fn preview_remote(
    sftp: &russh_sftp::client::SftpSession,
    path: &str,
    plan: Plan,
    cancel: &Arc<AtomicBool>,
) -> Result<Preview, String> {
    // A zip's directory is at its end and a document is a zip, so these need
    // the whole file; a tar is a stream, and its start is worth listing.
    let whole = matches!(plan, Plan::Bytes | Plan::Document(_) | Plan::Archive(Format::Zip));
    let size = remote_size(sftp, path).await?;
    if whole && size.is_some_and(|size| size > PREVIEW_BYTES_MAX) {
        return Err(too_large());
    }
    let limit = if plan == Plan::Text { PREVIEW_TEXT_MAX as u64 } else { PREVIEW_BYTES_MAX };
    let (data, more) = read_remote_prefix(sftp, path, limit, cancel).await?;
    if whole && more {
        return Err(too_large());
    }
    match plan {
        Plan::Bytes => Ok(bytes_preview(&data)),
        Plan::Text => Ok(text_preview(data, more)),
        Plan::Archive(_) | Plan::Document(_) => {
            let flag = Arc::clone(cancel);
            tokio::task::spawn_blocking(move || parse_in_memory(data, plan, more, &flag))
                .await
                .map_err(|e| e.to_string())?
        }
    }
}

/// Previews a file on the server of the pane's session. See `Preview` for
/// the kinds.
#[tauri::command]
pub async fn sftp_preview(
    state: tauri::State<'_, SshState>,
    session_id: String,
    path: String,
    kind: String,
    job_id: String,
) -> Result<Preview, String> {
    let plan = plan(&kind, &path)?;
    if path.is_empty() || path.contains('\0') {
        return Err("Invalid path".into());
    }
    let (cancel, _job) = start_job(&state, &job_id).await?;
    let sftp = crate::get_sftp_session(&state, &session_id).await?;
    let result = preview_remote(&sftp, &path, plan, &cancel).await;
    finish(result, &cancel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    fn go() -> AtomicBool {
        AtomicBool::new(false)
    }

    fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        for (name, data) in files {
            if let Some(dir) = name.strip_suffix('/') {
                zip.add_directory(dir, options).unwrap();
            } else {
                zip.start_file(*name, options).unwrap();
                zip.write_all(data).unwrap();
            }
        }
        zip.finish().unwrap().into_inner()
    }

    fn tar_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, data) in files {
            let mut header = tar::Header::new_gnu();
            if name.ends_with('/') {
                header.set_entry_type(tar::EntryType::Directory);
                header.set_size(0);
                header.set_mode(0o755);
                header.set_cksum();
                builder.append_data(&mut header, name, std::io::empty()).unwrap();
            } else {
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, name, *data).unwrap();
            }
        }
        builder.into_inner().unwrap()
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(data).unwrap();
        gz.finish().unwrap()
    }

    fn entries(preview: Preview) -> (Vec<(String, u64, bool)>, bool) {
        match preview {
            Preview::Archive { entries, truncated } => {
                (entries.into_iter().map(|e| (e.path, e.size, e.is_dir)).collect(), truncated)
            }
            other => panic!("not a listing: {:?}", other),
        }
    }

    fn text_of(preview: Preview) -> (String, bool, bool) {
        match preview {
            Preview::Text { text, truncated, binary } => (text, truncated, binary),
            other => panic!("not text: {:?}", other),
        }
    }

    fn document(preview: Result<Preview, String>) -> (String, bool) {
        match preview.unwrap() {
            Preview::Document { text, truncated } => (text, truncated),
            other => panic!("not a document: {:?}", other),
        }
    }

    // ---- text ----

    #[test]
    fn text_is_cut_on_a_character_boundary() {
        // "aé€" is 1 + 2 + 3 bytes; cutting anywhere inside "€" drops it whole.
        let bytes = "aé€".as_bytes();
        for cut in 4..bytes.len() {
            let (text, truncated, binary) = text_of(text_preview(bytes[..cut].to_vec(), true));
            assert_eq!(text, "aé", "cut at {}", cut);
            assert!(truncated && !binary);
        }
        let (text, ..) = text_of(text_preview(bytes.to_vec(), true));
        assert_eq!(text, "aé€");
        let four = "x😀".as_bytes();
        for cut in 2..four.len() {
            assert_eq!(text_of(text_preview(four[..cut].to_vec(), true)).0, "x");
        }
    }

    #[test]
    fn complete_file_keeps_its_invalid_bytes_visible() {
        let (text, truncated, _) = text_of(text_preview(b"ab\xE2\x82".to_vec(), false));
        assert_eq!(text, "ab\u{FFFD}");
        assert!(!truncated);
    }

    #[test]
    fn text_bom_is_stripped() {
        let (text, ..) = text_of(text_preview(b"\xEF\xBB\xBFhello".to_vec(), false));
        assert_eq!(text, "hello");
        let (text, ..) = text_of(text_preview(b"\xEF\xBB\xBF".to_vec(), false));
        assert_eq!(text, "");
    }

    #[test]
    fn nul_early_on_is_binary() {
        let (text, truncated, binary) = text_of(text_preview(b"PNG\0\x01\x02".to_vec(), true));
        assert!(binary && truncated);
        assert!(text.is_empty());
        let mut late = vec![b'a'; BINARY_SNIFF];
        late.push(0);
        let (text, _, binary) = text_of(text_preview(late, false));
        assert!(!binary);
        assert_eq!(text.len(), BINARY_SNIFF + 1);
        assert!(!text_of(text_preview(Vec::new(), false)).2);
    }

    #[test]
    fn read_prefix_reads_one_byte_past_the_limit_only() {
        let (data, more) = read_prefix(Cursor::new(vec![7u8; 10]), 4, &go()).unwrap();
        assert_eq!((data.len(), more), (4, true));
        let (data, more) = read_prefix(Cursor::new(vec![7u8; 4]), 4, &go()).unwrap();
        assert_eq!((data.len(), more), (4, false));
    }

    #[test]
    fn cancelled_read_fails_with_cancelled() {
        let cancel = AtomicBool::new(true);
        let reader = CancelRead { inner: Cursor::new(vec![1u8; 10]), cancel: &cancel };
        assert_eq!(read_prefix(reader, 4, &cancel).unwrap_err(), "CANCELLED");
        let zip = zip_of(&[("a.txt", b"a")]);
        assert_eq!(list_zip(Cursor::new(zip), &cancel).unwrap_err(), "CANCELLED");
    }

    // ---- archives ----

    #[test]
    fn zip_listing() {
        let zip = zip_of(&[("docs/", b""), ("docs/a.txt", b"hello world!"), ("b.bin", &[0u8; 300])]);
        let (list, truncated) = entries(list_zip(Cursor::new(zip), &go()).unwrap());
        assert!(!truncated);
        assert_eq!(
            list,
            vec![
                ("docs".to_string(), 0, true),
                ("docs/a.txt".to_string(), 12, false),
                ("b.bin".to_string(), 300, false),
            ]
        );
    }

    #[test]
    fn zip_listing_is_capped() {
        let names: Vec<String> = (0..PREVIEW_ARCHIVE_ENTRIES + 5).map(|i| format!("f{}.txt", i)).collect();
        let files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b"x"[..])).collect();
        let (list, truncated) = entries(list_zip(Cursor::new(zip_of(&files)), &go()).unwrap());
        assert_eq!(list.len(), PREVIEW_ARCHIVE_ENTRIES);
        assert!(truncated);
        let exact: Vec<(&str, &[u8])> = files[..PREVIEW_ARCHIVE_ENTRIES].to_vec();
        let (list, truncated) = entries(list_zip(Cursor::new(zip_of(&exact)), &go()).unwrap());
        assert_eq!(list.len(), PREVIEW_ARCHIVE_ENTRIES);
        assert!(!truncated);
    }

    #[test]
    fn corrupt_zip_is_a_plain_error() {
        let err = list_zip(Cursor::new(b"definitely not a zip".to_vec()), &go()).unwrap_err();
        assert!(err.starts_with("Not a readable zip archive: "), "{}", err);
    }

    #[test]
    fn tar_gz_listing() {
        let tar = tar_of(&[("./top/", b""), ("./top/a.txt", b"hello"), ("b.txt", b"12345678")]);
        let (list, truncated) = entries(list_tar_stream(Cursor::new(gzip(&tar)), Format::TarGz, false, &go()).unwrap());
        assert!(!truncated);
        assert_eq!(
            list,
            vec![
                ("top".to_string(), 0, true),
                ("top/a.txt".to_string(), 5, false),
                ("b.txt".to_string(), 8, false),
            ]
        );
        let (plain, _) = entries(list_tar_stream(Cursor::new(tar.clone()), Format::Tar, false, &go()).unwrap());
        assert_eq!(plain, list);
        let mut archive = tar::Archive::new(Cursor::new(tar));
        let (seeked, _) = entries(collect_tar(archive.entries_with_seek(), "x", false, &go()).unwrap());
        assert_eq!(seeked, list);
    }

    #[test]
    fn long_tar_names_are_listed_whole() {
        let long = format!("{}/file.txt", "d".repeat(150));
        let tar = tar_of(&[(long.as_str(), b"x")]);
        let (list, _) = entries(list_tar_stream(Cursor::new(tar), Format::Tar, false, &go()).unwrap());
        assert_eq!(list, vec![(long, 1, false)]);
    }

    #[test]
    fn tar_listing_is_capped() {
        let names: Vec<String> = (0..PREVIEW_ARCHIVE_ENTRIES + 1).map(|i| format!("f{}", i)).collect();
        let files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b""[..])).collect();
        let tar = gzip(&tar_of(&files));
        let (list, truncated) = entries(list_tar_stream(Cursor::new(tar), Format::TarGz, false, &go()).unwrap());
        assert_eq!(list.len(), PREVIEW_ARCHIVE_ENTRIES);
        assert!(truncated);
        let exact = tar_of(&files[..PREVIEW_ARCHIVE_ENTRIES]);
        let (list, truncated) = entries(list_tar_stream(Cursor::new(exact), Format::Tar, false, &go()).unwrap());
        assert_eq!(list.len(), PREVIEW_ARCHIVE_ENTRIES);
        assert!(!truncated);
    }

    #[test]
    fn tar_listing_from_a_truncated_prefix() {
        // Noise, so the gzip of it is long enough to cut in half meaningfully.
        let mut seed = 0x2545_f491_u32;
        let big: Vec<u8> = (0..200_000)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            })
            .collect();
        let tar = tar_of(&[("a.txt", b"aaa"), ("big.bin", &big), ("c.txt", b"c")]);
        // Cut in the middle of big.bin's data: a.txt and big.bin are listed.
        let prefix = tar[..4096].to_vec();
        let (list, truncated) = entries(list_tar_stream(Cursor::new(prefix.clone()), Format::Tar, true, &go()).unwrap());
        assert!(truncated);
        assert_eq!(list, vec![("a.txt".to_string(), 3, false), ("big.bin".to_string(), 200_000, false)]);
        // The same bytes as a whole file are a broken archive.
        assert!(list_tar_stream(Cursor::new(prefix), Format::Tar, false, &go()).is_err());
        // Compressed, cut part way: whatever the prefix holds.
        let gz = gzip(&tar);
        let (list, truncated) =
            entries(list_tar_stream(Cursor::new(gz[..gz.len() / 2].to_vec()), Format::TarGz, true, &go()).unwrap());
        assert!(truncated);
        assert_eq!(list[0].0, "a.txt");
        // A prefix that isn't gzip at all is still an error.
        let err = list_tar_stream(Cursor::new(b"nope nope nope".to_vec()), Format::TarGz, true, &go()).unwrap_err();
        assert!(err.starts_with("Not a readable tar.gz archive: "), "{}", err);
    }

    #[test]
    fn entry_names_are_normalised() {
        let mut list = Vec::new();
        push_entry(&mut list, "./", 0, true);
        push_entry(&mut list, "/abs/dir/", 9, true);
        push_entry(&mut list, "././x", 4, false);
        assert_eq!(
            list,
            vec![
                ArchiveEntry { path: "abs/dir".into(), size: 0, is_dir: true },
                ArchiveEntry { path: "x".into(), size: 4, is_dir: false },
            ]
        );
    }

    // ---- documents ----

    #[test]
    fn docx_text_extraction() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:pPr><w:tabs><w:tab w:val="left" w:pos="720"/></w:tabs></w:pPr>
      <w:r><w:t>Hello</w:t></w:r><w:r><w:tab/><w:t xml:space="preserve">world &amp; &lt;friends&gt;</w:t></w:r>
    </w:p>
    <w:p><w:r><w:t>line</w:t><w:br/><w:t>two</w:t><w:cr/><w:t>&#x41;&#66;&quot;&apos;&#10;</w:t></w:r></w:p>
    <w:p/>
    <w:p><w:r><w:delText>gone</w:delText><w:instrText>PAGE</w:instrText><w:t>kept</w:t></w:r></w:p>
  </w:body>
</w:document>"#;
        let (text, full) = docx_text(xml);
        assert!(!full);
        assert_eq!(text, "Hello\tworld & <friends>\nline\ntwo\nAB\"'\n\n\nkept");
    }

    #[test]
    fn odt_text_extraction() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="o" xmlns:text="t">
  <office:body><office:text>
    <text:tracked-changes><text:changed-region><text:deletion><text:p>deleted</text:p></text:deletion></text:changed-region></text:tracked-changes>
    <text:h text:outline-level="1">Title</text:h>
    <text:p>Hello <text:span text:style-name="b">bold <text:span>nested</text:span></text:span>!</text:p>
    <text:p>a<text:tab/>b<text:line-break/>c<text:s/>d<text:s text:c="3"/>e &amp; &#x41;</text:p>
    <text:p>  spread
       over   lines  </text:p>
    <text:p>note<office:annotation><dc:creator>Me</dc:creator><text:p>a comment</text:p></office:annotation> here</text:p>
    <text:p/>
  </office:text></office:body>
</office:document-content>"#;
        let (text, full) = odt_text(xml);
        assert!(!full);
        assert_eq!(text, "Title\nHello bold nested!\na\tb\nc d   e & A\nspread over lines\nnote here");
    }

    #[test]
    fn documents_from_zips() {
        let docx = zip_of(&[
            ("[Content_Types].xml", b"<Types/>"),
            ("word/document.xml", b"<w:document><w:body><w:p><w:r><w:t>Hi there</w:t></w:r></w:p></w:body></w:document>"),
        ]);
        assert_eq!(document(document_text(Cursor::new(docx), Doc::Docx, &go())), ("Hi there".to_string(), false));
        let odt = zip_of(&[
            ("mimetype", b"application/vnd.oasis.opendocument.text"),
            ("content.xml", b"<office:text><text:p>One</text:p><text:p>Two</text:p></office:text>"),
        ]);
        assert_eq!(document(document_text(Cursor::new(odt.clone()), Doc::Odt, &go())), ("One\nTwo".to_string(), false));
        let err = document_text(Cursor::new(odt), Doc::Docx, &go()).unwrap_err();
        assert!(err.contains("word/document.xml"), "{}", err);
        let err = document_text(Cursor::new(b"PK nope".to_vec()), Doc::Docx, &go()).unwrap_err();
        assert!(err.starts_with("Not a readable document: "), "{}", err);
    }

    #[test]
    fn document_text_is_capped() {
        let para = format!("<w:p><w:r><w:t>{}</w:t></w:r></w:p>", "é".repeat(1000));
        let xml = para.repeat(PREVIEW_TEXT_MAX / 2000 + 10);
        let (text, full) = docx_text(&xml);
        assert!(full);
        assert!(text.len() <= PREVIEW_TEXT_MAX && text.len() > PREVIEW_TEXT_MAX - 4);
        let (text, full) = odt_text(r#"<text:p><text:s text:c="99999999999"/></text:p>"#);
        assert!(!full);
        assert_eq!(text.len(), ODT_SPACES_MAX);
    }

    #[test]
    fn malformed_xml_does_not_panic() {
        let nasty = [
            "",
            "<",
            "<<<>>>",
            "<w:p",
            "<w:t>unterminated",
            "<w:t>&",
            "<w:t>&#;&#x;&#xZZ;&#99999999999;&#0;&#xD800;&bogus;&amp</w:t>",
            "<!--",
            "<![CDATA[",
            "<w:t><![CDATA[a<b]]></w:t>",
            "<?",
            "<!DOCTYPE",
            "</w:p></w:p></w:t></w:tabs>",
            "<w:t a=\"unterminated>text",
            "<text:p><text:s text:c=\"/><text:s text:c=></text:p>",
            "<text:p>é<text:s text:c='2'/>ü</text:p>&",
            "<\u{e9}\u{1F600}>x</\u{1F600}>",
            "\u{FFFD}<text:p\u{1F600}>",
        ];
        for xml in nasty {
            let _ = docx_text(xml);
            let _ = odt_text(xml);
        }
        assert_eq!(docx_text("<w:t>&#;&#0;&#xD800;&bogus;&amp</w:t>").0, "&#;\u{FFFD}\u{FFFD}&bogus;&amp");
        assert_eq!(docx_text("<w:t><![CDATA[a<b]]></w:t>").0, "a<b");
        assert_eq!(odt_text("<text:p>é<text:s text:c='2'/>ü</text:p>").0, "é  ü");
        assert!(document_text(Cursor::new(Vec::new()), Doc::Odt, &go()).is_err());
    }

    #[test]
    fn attributes_are_found_by_whole_name() {
        assert_eq!(attr(r#" xtext:c="9" text:c="2""#, "text:c"), Some("2"));
        assert_eq!(attr(r#" text:c = '5'"#, "text:c"), Some("5"));
        assert_eq!(attr(r#" text:c"#, "text:c"), None);
        assert_eq!(attr(r#" text:c="open"#, "text:c"), None);
    }

    // ---- requests ----

    #[test]
    fn plans() {
        assert_eq!(plan("bytes", "/a.png"), Ok(Plan::Bytes));
        assert_eq!(plan("text", "/a"), Ok(Plan::Text));
        assert_eq!(plan("archive", "/A.TGZ"), Ok(Plan::Archive(Format::TarGz)));
        assert_eq!(plan("archive", "/a.tar"), Ok(Plan::Archive(Format::Tar)));
        assert_eq!(plan("document", "/a.DOCX"), Ok(Plan::Document(Doc::Docx)));
        assert_eq!(plan("document", "/a.odt"), Ok(Plan::Document(Doc::Odt)));
        assert!(plan("archive", "/a.rar").is_err());
        assert!(plan("document", "/a.doc").is_err());
        assert!(plan("video", "/a.mp4").is_err());
    }

    #[test]
    fn local_paths() {
        assert!(local_target("relative/file.txt").is_err());
        #[cfg(windows)]
        {
            assert!(local_target(r"\\host\share\file.txt").is_err());
            assert!(local_target(r"\\.\COM1").is_err());
            assert!(local_target(r"C:\file.txt").is_ok());
            assert!(local_target(r"\\?\C:\file.txt").is_ok());
        }
        #[cfg(unix)]
        assert!(local_target("/etc/hosts").is_ok());
    }

    #[test]
    fn local_previews() {
        let dir = std::env::temp_dir().join(format!("submarine-preview-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("note.txt");
        std::fs::write(&file, "hi there").unwrap();
        assert_eq!(text_of(preview_local(&file, Plan::Text, &go()).unwrap()).0, "hi there");
        assert_eq!(preview_local(&file, Plan::Bytes, &go()).unwrap(), Preview::Bytes { data: "aGkgdGhlcmU=".into() });
        let tar = dir.join("x.tar");
        std::fs::write(&tar, tar_of(&[("a/", b""), ("a/b", b"bb")])).unwrap();
        let (list, _) = entries(preview_local(&tar, Plan::Archive(Format::Tar), &go()).unwrap());
        assert_eq!(list, vec![("a".to_string(), 0, true), ("a/b".to_string(), 2, false)]);
        let err = preview_local(&dir, Plan::Text, &go()).unwrap_err();
        assert!(err.contains("folder"), "{}", err);
        let big = dir.join("big.bin");
        std::fs::File::create(&big).unwrap().set_len(PREVIEW_BYTES_MAX + 1).unwrap();
        assert_eq!(preview_local(&big, Plan::Bytes, &go()).unwrap_err(), "TOO_LARGE:25165824");
        let (text, truncated, binary) = text_of(preview_local(&big, Plan::Text, &go()).unwrap());
        assert!(truncated && binary && text.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- the wire format ----

    #[test]
    fn json_shapes() {
        use serde_json::json;
        assert_eq!(
            serde_json::to_value(Preview::Bytes { data: "AA==".into() }).unwrap(),
            json!({"kind": "bytes", "data": "AA=="})
        );
        assert_eq!(
            serde_json::to_value(Preview::Text { text: "t".into(), truncated: false, binary: false }).unwrap(),
            json!({"kind": "text", "text": "t", "truncated": false, "binary": false})
        );
        assert_eq!(
            serde_json::to_value(Preview::Archive {
                entries: vec![ArchiveEntry { path: "a/b.txt".into(), size: 12, is_dir: false }],
                truncated: false
            })
            .unwrap(),
            json!({"kind": "archive", "entries": [{"path": "a/b.txt", "size": 12, "isDir": false}], "truncated": false})
        );
        assert_eq!(
            serde_json::to_value(Preview::Document { text: "d".into(), truncated: true }).unwrap(),
            json!({"kind": "document", "text": "d", "truncated": true})
        );
        assert_eq!(too_large(), "TOO_LARGE:25165824");
    }
}
