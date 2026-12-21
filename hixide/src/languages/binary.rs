use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{self, Read};
use std::sync::{Arc, OnceLock};

use crate::decoder::DecoderId;
use crate::languages::plain_text::{create_plain_text_highlighter, plain_text_lines};
use crate::languages::{
    Highlighter, HunkStructureContext, Language, LanguageInputKind, LanguageMetadata,
    RenderInputExtent, RenderLineTopology,
};
use crate::model::{Document, Line, StructureNode, TokenClass, ViewMode};
use crate::width::glyph_for;

pub const BYTES_PER_LINE: usize = 16;
pub const MAX_BINARY_VIEW_BYTES: usize = 256 * 1024;
const STREAM_BUFFER_BYTES: usize = 64 * 1024;

pub const BINARY_EXTENSIONS: &[&str] = &[
    ".bin",
    ".db",
    ".db-shm",
    ".db-wal",
    ".gif",
    ".gz",
    ".ico",
    ".jar",
    ".jpeg",
    ".jpg",
    ".pdf",
    ".png",
    ".sqlite",
    ".sqlite-shm",
    ".sqlite-wal",
    ".sqlite3",
    ".sqlite3-shm",
    ".sqlite3-wal",
    ".tar",
    ".tgz",
    ".ttf",
    ".webm",
    ".woff",
    ".woff2",
    ".zst",
    ".zstd",
];

pub const READ_ONLY_REASON: &str = "Binary data is shown as a hex dump and cannot be edited.";

/// Describe a bounded preview after refreshing the source's byte count.
pub fn binary_preview_extent(
    shown_byte_length: usize,
    total_bytes_read: usize,
    reached_eof: bool,
    reported_byte_length: Option<usize>,
) -> RenderInputExtent {
    if reached_eof {
        return RenderInputExtent {
            byte_length: total_bytes_read,
            complete: true,
        };
    }
    if let Some(reported) = reported_byte_length
        && reported >= total_bytes_read
    {
        return RenderInputExtent {
            byte_length: reported,
            complete: true,
        };
    }
    RenderInputExtent {
        byte_length: shown_byte_length,
        complete: false,
    }
}

/// Number of hex dump rows, including the trailing byte-count line.
pub fn binary_line_count(byte_length: usize) -> usize {
    byte_length.div_ceil(BYTES_PER_LINE) + 1
}

/// Format a bounded raw-byte string (`U+0000`..=`U+00FF` per byte) as `hexdump -C` style rows.
pub fn try_render_binary_lines(
    raw: &str,
    extent: Option<RenderInputExtent>,
) -> Result<Vec<Line>, String> {
    let mut shown = Vec::new();
    let mut raw_byte_len = 0usize;
    for (idx, ch) in raw.chars().enumerate() {
        raw_byte_len += 1;
        if shown.len() < MAX_BINARY_VIEW_BYTES {
            let code = ch as u32;
            if code > 0xff {
                return Err(format!(
                    "Binary source contains a character above U+00FF at offset {idx}."
                ));
            }
            shown.push(code as u8);
        }
    }
    let resolved_extent = extent.unwrap_or(RenderInputExtent {
        byte_length: raw_byte_len,
        complete: true,
    });
    let total_byte_len = if resolved_extent.complete {
        resolved_extent.byte_length.max(raw_byte_len)
    } else {
        shown.len()
    };
    Ok(format_bounded_bytes(
        &shown,
        total_byte_len,
        resolved_extent.complete,
    ))
}

/// Format a bounded raw-byte string as canonical `hexdump -C` style rows.
/// Panics if `raw` contains a code point above `U+00FF` within the shown prefix.
pub fn render_binary_lines(raw: &str, extent: Option<RenderInputExtent>) -> Vec<Line> {
    match try_render_binary_lines(raw, extent) {
        Ok(lines) => lines,
        Err(msg) => panic!("{msg}"),
    }
}

/// Format a bounded byte slice directly without intermediate string encoding.
pub fn render_binary_bytes(bytes: &[u8], extent: Option<RenderInputExtent>) -> Vec<Line> {
    let shown = &bytes[..bytes.len().min(MAX_BINARY_VIEW_BYTES)];
    let resolved_extent = extent.unwrap_or(RenderInputExtent {
        byte_length: bytes.len(),
        complete: true,
    });
    let total_byte_len = if resolved_extent.complete {
        resolved_extent.byte_length.max(bytes.len())
    } else {
        shown.len()
    };
    format_bounded_bytes(shown, total_byte_len, resolved_extent.complete)
}

fn format_bounded_bytes(shown: &[u8], byte_length: usize, complete: bool) -> Vec<Line> {
    let mut out = Vec::with_capacity(shown.len().div_ceil(BYTES_PER_LINE) + 2);
    let mut offset = 0usize;
    while offset < shown.len() {
        let end = (offset + BYTES_PER_LINE).min(shown.len());
        out.push(dump_byte_line(&shown[offset..end], offset));
        offset = end;
    }
    if !complete {
        out.push(Line::single_span(
            format!(
                "{}  … preview stopped; total byte count unavailable …",
                hex_offset(shown.len())
            ),
            TokenClass::Plain,
        ));
        return out;
    }
    if byte_length > shown.len() {
        out.push(Line::single_span(
            format!(
                "{}  … {} bytes omitted; use --plain for the complete dump …",
                hex_offset(shown.len()),
                byte_length - shown.len()
            ),
            TokenClass::Plain,
        ));
    }
    out.push(Line::single_span(hex_offset(byte_length), TokenClass::Number));
    out
}

pub fn dump_byte_line(bytes: &[u8], offset: usize) -> Line {
    let length = bytes.len().min(BYTES_PER_LINE);
    let shown = &bytes[..length];
    let mut row = String::with_capacity(80);
    let _ = write!(row, "{}  ", hex_offset(offset));
    for (index, &b) in shown.iter().enumerate() {
        if index == 8 {
            row.push(' ');
        }
        let _ = write!(row, "{b:02x}");
        if index + 1 < BYTES_PER_LINE {
            row.push(' ');
        }
    }
    for index in length..BYTES_PER_LINE {
        if index == 8 {
            row.push(' ');
        }
        row.push_str("  ");
        if index + 1 < BYTES_PER_LINE {
            row.push(' ');
        }
    }
    row.push_str("  |");
    for &b in shown {
        row.push(byte_glyph(b));
    }
    row.push('|');
    Line::single_span(row, TokenClass::Plain)
}

fn byte_glyph(byte: u8) -> char {
    if (0x20..=0x7e).contains(&byte) {
        byte as char
    } else if byte <= 0x7f {
        glyph_for(byte as char)
    } else {
        glyph_for('\u{0080}')
    }
}

fn hex_offset(offset: usize) -> String {
    format!("{offset:08x}")
}

/// Streaming hex-dump row iterator reading arbitrary byte chunks from any `Read` source
/// with constant memory usage.
pub struct BinaryLineIter<R> {
    reader: R,
    buf: Box<[u8; STREAM_BUFFER_BYTES]>,
    buf_pos: usize,
    buf_len: usize,
    pending: [u8; BYTES_PER_LINE],
    pending_len: usize,
    offset: usize,
    eof: bool,
    emitted_footer: bool,
}

impl<R: Read> BinaryLineIter<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            buf: Box::new([0u8; STREAM_BUFFER_BYTES]),
            buf_pos: 0,
            buf_len: 0,
            pending: [0u8; BYTES_PER_LINE],
            pending_len: 0,
            offset: 0,
            eof: false,
            emitted_footer: false,
        }
    }
}

impl<R: Read> Iterator for BinaryLineIter<R> {
    type Item = io::Result<Line>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.emitted_footer {
            return None;
        }

        if self.pending_len == 0 && self.buf_len - self.buf_pos >= BYTES_PER_LINE {
            let slice = &self.buf[self.buf_pos..self.buf_pos + BYTES_PER_LINE];
            let line = dump_byte_line(slice, self.offset);
            self.buf_pos += BYTES_PER_LINE;
            self.offset += BYTES_PER_LINE;
            return Some(Ok(line));
        }

        while self.pending_len < BYTES_PER_LINE {
            if self.buf_pos < self.buf_len {
                let take = (BYTES_PER_LINE - self.pending_len).min(self.buf_len - self.buf_pos);
                self.pending[self.pending_len..self.pending_len + take]
                    .copy_from_slice(&self.buf[self.buf_pos..self.buf_pos + take]);
                self.pending_len += take;
                self.buf_pos += take;
                continue;
            }
            if self.eof {
                break;
            }
            loop {
                match self.reader.read(&mut *self.buf) {
                    Ok(0) => {
                        self.eof = true;
                        break;
                    }
                    Ok(n) => {
                        self.buf_pos = 0;
                        self.buf_len = n;
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        self.emitted_footer = true;
                        return Some(Err(e));
                    }
                }
            }
        }

        if self.pending_len > 0 {
            let len = self.pending_len;
            self.pending_len = 0;
            let line = dump_byte_line(&self.pending[..len], self.offset);
            self.offset += len;
            return Some(Ok(line));
        }

        self.emitted_footer = true;
        Some(Ok(Line::single_span(
            hex_offset(self.offset),
            TokenClass::Number,
        )))
    }
}

pub struct BinaryLanguage;

static BINARY_METADATA: LanguageMetadata = LanguageMetadata {
    extensions: BINARY_EXTENSIONS,
    filenames: &[],
    filename_patterns: &[],
    aliases: &["bytes"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

impl Language for BinaryLanguage {
    fn id(&self) -> &str {
        "binary"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &BINARY_METADATA
    }

    fn input_kind(&self) -> LanguageInputKind {
        LanguageInputKind::Bytes
    }

    fn decoder_id(&self) -> DecoderId {
        DecoderId::RawBytes
    }

    fn read_only_reason(&self) -> Option<&'static str> {
        Some(READ_ONLY_REASON)
    }

    fn preview_byte_limit(&self) -> usize {
        MAX_BINARY_VIEW_BYTES
    }

    fn default_view_mode(&self) -> ViewMode {
        ViewMode::Rendered
    }

    fn render_line_topology(&self) -> RenderLineTopology {
        RenderLineTopology::Independent
    }

    fn allows_empty_input(&self) -> bool {
        true
    }

    fn has_renderer(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        Document {
            text: text.to_owned(),
            lines: Vec::new(),
            structure: Vec::new(),
            flat_structure: Vec::new(),
            definitions: HashMap::new(),
        }
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        plain_text_lines(text)
    }

    fn render_lines(
        &self,
        text: &str,
        _file_name: Option<&str>,
        extent: Option<RenderInputExtent>,
    ) -> Option<Vec<Line>> {
        Some(render_binary_lines(text, extent))
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_plain_text_highlighter(text)
    }

    fn hunk_structure(&self, _ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        Vec::new()
    }
}

pub static BINARY_LANGUAGE: BinaryLanguage = BinaryLanguage;

pub fn binary_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE.get_or_init(|| Arc::new(BinaryLanguage)).clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder::decode_raw_bytes;
    use crate::languages::{can_render_diff_lines, rendered_lines_for};

    struct ChunkedReader {
        chunks: Vec<Vec<u8>>,
        chunk_idx: usize,
        byte_idx: usize,
    }

    impl ChunkedReader {
        fn new(chunks: Vec<Vec<u8>>) -> Self {
            Self {
                chunks,
                chunk_idx: 0,
                byte_idx: 0,
            }
        }
    }

    impl Read for ChunkedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            while self.chunk_idx < self.chunks.len() {
                let chunk = &self.chunks[self.chunk_idx];
                if self.byte_idx >= chunk.len() {
                    self.chunk_idx += 1;
                    self.byte_idx = 0;
                    continue;
                }
                let take = buf.len().min(chunk.len() - self.byte_idx);
                buf[..take].copy_from_slice(&chunk[self.byte_idx..self.byte_idx + take]);
                self.byte_idx += take;
                return Ok(take);
            }
            Ok(0)
        }
    }

    #[test]
    fn renders_canonical_hex_rows_with_control_pictures() {
        let bytes = [
            0x00, 0x09, 0x0a, 0x0d, 0x1b, 0x1f, 0x20, 0x41, 0x7e, 0x7f, 0x80, 0x9f, 0xa0, 0xff,
            0x31, 0x32,
        ];
        let raw = decode_raw_bytes(&bytes).text;
        let lines: Vec<String> = render_binary_lines(&raw, None)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(
            lines,
            vec![
                "00000000  00 09 0a 0d 1b 1f 20 41  7e 7f 80 9f a0 ff 31 32  |␀␉␊␍␛␟ A~␡␦␦␦␦12|",
                "00000010",
            ]
        );
    }

    #[test]
    fn independent_layout_and_diff_rendering_flags() {
        let raw = decode_raw_bytes(&[0x00, 0x0a, 0xff]).text;
        let rendered = rendered_lines_for(&BINARY_LANGUAGE, &raw, Some("payload.data"), None)
            .expect("valid render")
            .expect("has renderer");
        assert_eq!(rendered.len(), 2);
        assert!(rendered[0].text.contains("00 0a ff"));
        assert_eq!(rendered[1].text, "00000003");
        assert!(!can_render_diff_lines(&BINARY_LANGUAGE));
    }

    #[test]
    fn streams_rows_across_arbitrary_chunk_boundaries() {
        let bytes: Vec<u8> = (0u8..35).collect();
        let reader = ChunkedReader::new(vec![
            bytes[..5].to_vec(),
            bytes[5..19].to_vec(),
            bytes[19..].to_vec(),
        ]);
        let streamed: Vec<String> = BinaryLineIter::new(reader)
            .map(|r| r.expect("read ok").text)
            .collect();
        let expected: Vec<String> = render_binary_bytes(&bytes, None)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(streamed, expected);
        assert_eq!(streamed.len(), binary_line_count(35));
    }

    #[test]
    fn bounds_previews_and_marks_incomplete_streams() {
        let raw = "A".repeat(MAX_BINARY_VIEW_BYTES + 16);
        let lines = render_binary_lines(&raw, None);
        assert_eq!(lines.len(), MAX_BINARY_VIEW_BYTES / 16 + 2);
        assert!(lines[lines.len() - 2].text.contains("16 bytes omitted"));
        assert!(lines[lines.len() - 2].text.contains("use --plain"));
        assert_eq!(lines.last().unwrap().text, "00040010");

        let incomplete = render_binary_lines(
            "ABC",
            Some(RenderInputExtent {
                byte_length: 3,
                complete: false,
            }),
        );
        assert_eq!(incomplete.len(), 2);
        assert!(incomplete[0].text.ends_with("|ABC|"));
        assert_eq!(
            incomplete[1].text,
            "00000003  … preview stopped; total byte count unavailable …"
        );
    }

    #[test]
    fn preview_extent_and_non_byte_validation() {
        assert_eq!(
            binary_preview_extent(256, 300, false, Some(299)),
            RenderInputExtent {
                byte_length: 256,
                complete: false
            }
        );
        assert_eq!(
            binary_preview_extent(256, 300, false, Some(320)),
            RenderInputExtent {
                byte_length: 320,
                complete: true
            }
        );
        assert_eq!(
            binary_preview_extent(256, 300, true, Some(299)),
            RenderInputExtent {
                byte_length: 300,
                complete: true
            }
        );

        let err = try_render_binary_lines("Aλ", None).unwrap_err();
        assert!(err.contains("above U+00FF at offset 1"));
    }
}
