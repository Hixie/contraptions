use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::decoder::Utf8BinaryProbe;
use crate::languages::binary::{
    BINARY_LANGUAGE, BinaryLineIter, MAX_BINARY_VIEW_BYTES, binary_language, binary_line_count,
    binary_preview_extent,
};
use crate::languages::{
    Language, LanguageInputKind, RenderInputExtent, lookup_language_for_file,
    metadata_names_filename,
};

pub const MAX_RETAINED_INPUT_BYTES: usize = 256 * 1024;
const CHUNK_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Clone)]
pub struct BufferedViewInput {
    pub bytes: Vec<u8>,
    pub language: Option<Arc<dyn Language>>,
    pub byte_language_detection_complete: bool,
    pub extent: RenderInputExtent,
}

impl std::fmt::Debug for BufferedViewInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BufferedViewInput")
            .field("byte_len", &self.bytes.len())
            .field("language", &self.language.as_ref().map(|l| l.id()))
            .field(
                "byte_language_detection_complete",
                &self.byte_language_detection_complete,
            )
            .field("extent", &self.extent)
            .finish()
    }
}

pub struct RenderedStreamInput {
    pub language: Arc<dyn Language>,
    reader: Option<Box<dyn Read + Send>>,
    pub line_count: Option<usize>,
}

impl std::fmt::Debug for RenderedStreamInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderedStreamInput")
            .field("language", &self.language.id())
            .field("line_count", &self.line_count)
            .finish()
    }
}

impl RenderedStreamInput {
    pub fn new(
        language: Arc<dyn Language>,
        reader: Box<dyn Read + Send>,
        line_count: Option<usize>,
    ) -> Self {
        Self {
            language,
            reader: Some(reader),
            line_count,
        }
    }

    pub fn dispose(&mut self) {
        self.reader = None;
    }

    pub fn into_reader(mut self) -> Box<dyn Read + Send> {
        self.reader
            .take()
            .unwrap_or_else(|| Box::new(io::empty()))
    }

    pub fn into_binary_lines(self) -> BinaryLineIter<Self> {
        BinaryLineIter::new(self)
    }

    pub fn chunks(self) -> StreamChunks {
        StreamChunks {
            stream: self,
            buf: Box::new([0u8; CHUNK_BUFFER_BYTES]),
        }
    }
}

impl Read for RenderedStreamInput {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(ref mut reader) = self.reader else {
            return Ok(0);
        };
        let n = reader.read(buf)?;
        if n == 0 {
            self.reader = None;
        }
        Ok(n)
    }
}

pub struct StreamChunks {
    stream: RenderedStreamInput,
    buf: Box<[u8; CHUNK_BUFFER_BYTES]>,
}

impl Iterator for StreamChunks {
    type Item = io::Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.stream.read(&mut *self.buf) {
                Ok(0) => return None,
                Ok(n) => return Some(Ok(self.buf[..n].to_vec())),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.stream.dispose();
                    return Some(Err(e));
                }
            }
        }
    }
}

#[derive(Debug)]
pub enum LoadedViewInput {
    Bytes(BufferedViewInput),
    RenderedStream(RenderedStreamInput),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenFileStat {
    pub is_file: bool,
    pub size: u64,
}

pub trait OpenFile: Send {
    fn read_chunk(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    fn write_chunk(&mut self, data: &[u8]) -> io::Result<usize>;
    fn rewind(&mut self) -> io::Result<()>;
    fn stat(&self) -> io::Result<OpenFileStat>;
    fn close(&mut self) -> io::Result<()>;
}

pub trait LoadInputIo: Send + Sync {
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn OpenFile>>;
    fn open_spool(&self, path: &Path) -> io::Result<Box<dyn OpenFile>>;
    fn make_temp_file(&self, prefix: &str) -> io::Result<PathBuf>;
    fn remove(&self, path: &Path) -> io::Result<()>;
}

pub struct DefaultLoadInputIo;

struct StdOpenFile {
    file: Option<File>,
}

impl StdOpenFile {
    fn new(file: File) -> Self {
        Self { file: Some(file) }
    }
}

impl OpenFile for StdOpenFile {
    fn read_chunk(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(ref mut f) = self.file else {
            return Ok(0);
        };
        loop {
            match f.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }

    fn write_chunk(&mut self, data: &[u8]) -> io::Result<usize> {
        let Some(ref mut f) = self.file else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "spool file already closed",
            ));
        };
        loop {
            match f.write(data) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }

    fn rewind(&mut self) -> io::Result<()> {
        if let Some(ref mut f) = self.file {
            f.seek(SeekFrom::Start(0))?;
        }
        Ok(())
    }

    fn stat(&self) -> io::Result<OpenFileStat> {
        let Some(ref f) = self.file else {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "cannot stat closed file",
            ));
        };
        let meta = f.metadata()?;
        Ok(OpenFileStat {
            is_file: meta.is_file(),
            size: meta.len(),
        })
    }

    fn close(&mut self) -> io::Result<()> {
        self.file = None;
        Ok(())
    }
}

impl LoadInputIo for DefaultLoadInputIo {
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn OpenFile>> {
        let file = File::open(path)?;
        Ok(Box::new(StdOpenFile::new(file)))
    }

    fn open_spool(&self, path: &Path) -> io::Result<Box<dyn OpenFile>> {
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let file = opts.open(path)?;
        Ok(Box::new(StdOpenFile::new(file)))
    }

    fn make_temp_file(&self, prefix: &str) -> io::Result<PathBuf> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        for attempt in 0..256u32 {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = dir.join(format!("{prefix}{pid}-{seq}-{attempt}.tmp"));
            let mut opts = OpenOptions::new();
            opts.read(true).write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&candidate) {
                Ok(_f) => return Ok(candidate),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate temporary spool path",
        ))
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

pub fn default_load_input_io() -> Arc<dyn LoadInputIo> {
    Arc::new(DefaultLoadInputIo)
}

pub enum InputSource {
    RegularFile {
        reader: Box<dyn Read + Send>,
        snapshot_bytes: Option<usize>,
        byte_count: Box<dyn FnMut() -> io::Result<Option<usize>> + Send>,
    },
    Stream {
        reader: Box<dyn Read + Send>,
    },
}

impl InputSource {
    pub fn from_reader<R: Read + Send + 'static>(reader: R) -> Self {
        Self::Stream {
            reader: Box::new(reader),
        }
    }
}

#[derive(Clone)]
pub struct LoadInputOptions {
    pub known_byte_language: Option<Arc<dyn Language>>,
    pub detect_byte_language: bool,
    pub interactive: bool,
    pub stream_rendered: bool,
}

impl Default for LoadInputOptions {
    fn default() -> Self {
        Self {
            known_byte_language: None,
            detect_byte_language: true,
            interactive: true,
            stream_rendered: true,
        }
    }
}

/// Load source bytes while bounding interactive binary previews to `256 KiB`
/// and streaming unbounded redirected binary dumps without buffering the file in RAM.
pub fn load_view_input(
    path: Option<&Path>,
    file_name: Option<&str>,
    explicit_language: Option<Arc<dyn Language>>,
    interactive: bool,
    stream_rendered: bool,
) -> io::Result<LoadedViewInput> {
    load_view_input_with_io(
        path,
        file_name,
        explicit_language,
        interactive,
        stream_rendered,
        default_load_input_io(),
    )
}

pub fn load_view_input_with_io(
    path: Option<&Path>,
    file_name: Option<&str>,
    explicit_language: Option<Arc<dyn Language>>,
    interactive: bool,
    stream_rendered: bool,
    io: Arc<dyn LoadInputIo>,
) -> io::Result<LoadedViewInput> {
    let detect_byte_language = explicit_language.is_none();
    let filename_language = explicit_language.unwrap_or_else(|| resolve_file_language(file_name));
    let known_byte_language = if filename_language.input_kind() == LanguageInputKind::Bytes {
        Some(filename_language)
    } else {
        None
    };

    let source = match path {
        None => open_stdin_source(),
        Some(p) => open_file_source(p, &*io)?,
    };

    if let Some(ref lang) = known_byte_language
        && !interactive
        && stream_rendered
    {
        return Ok(LoadedViewInput::RenderedStream(direct_rendered_stream(
            source,
            lang.clone(),
        )));
    }

    load_view_input_from_source_with_io(
        source,
        LoadInputOptions {
            known_byte_language,
            detect_byte_language,
            interactive,
            stream_rendered,
        },
        io,
    )
}

pub fn load_view_input_from_reader<R: Read + Send + 'static>(
    reader: R,
    file_name: Option<&str>,
    explicit_language: Option<Arc<dyn Language>>,
    interactive: bool,
    stream_rendered: bool,
) -> io::Result<LoadedViewInput> {
    let detect_byte_language = explicit_language.is_none();
    let filename_language = explicit_language.unwrap_or_else(|| resolve_file_language(file_name));
    let known_byte_language = if filename_language.input_kind() == LanguageInputKind::Bytes {
        Some(filename_language)
    } else {
        None
    };
    let source = InputSource::from_reader(reader);
    if let Some(ref lang) = known_byte_language
        && !interactive
        && stream_rendered
    {
        return Ok(LoadedViewInput::RenderedStream(direct_rendered_stream(
            source,
            lang.clone(),
        )));
    }
    load_view_input_from_source(
        source,
        LoadInputOptions {
            known_byte_language,
            detect_byte_language,
            interactive,
            stream_rendered,
        },
    )
}

pub fn load_view_input_from_source(
    source: InputSource,
    options: LoadInputOptions,
) -> io::Result<LoadedViewInput> {
    load_view_input_from_source_with_io(source, options, default_load_input_io())
}

fn resolve_file_language(file_name: Option<&str>) -> Arc<dyn Language> {
    let resolved = lookup_language_for_file(file_name);
    if resolved.id() == "plain-text"
        && metadata_names_filename(BINARY_LANGUAGE.metadata(), file_name)
    {
        return binary_language();
    }
    resolved
}

fn direct_rendered_stream(source: InputSource, language: Arc<dyn Language>) -> RenderedStreamInput {
    match source {
        InputSource::RegularFile {
            reader,
            snapshot_bytes,
            ..
        } => RenderedStreamInput::new(language, reader, snapshot_bytes.map(binary_line_count)),
        InputSource::Stream { reader } => RenderedStreamInput::new(language, reader, None),
    }
}

struct SharedOpenFile {
    inner: Arc<std::sync::Mutex<Box<dyn OpenFile>>>,
    remaining: Option<usize>,
}

impl Drop for SharedOpenFile {
    fn drop(&mut self) {
        if let Ok(mut f) = self.inner.lock() {
            let _ = f.close();
        }
    }
}

impl Read for SharedOpenFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(rem) = self.remaining
            && rem == 0
        {
            return Ok(0);
        }
        let limit = match self.remaining {
            Some(rem) => buf.len().min(rem),
            None => buf.len(),
        };
        let mut f = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("poisoned file mutex"))?;
        let n = f.read_chunk(&mut buf[..limit])?;
        if n == 0 {
            drop(f);
            if let Ok(mut f2) = self.inner.lock() {
                let _ = f2.close();
            }
            return Ok(0);
        }
        if let Some(ref mut rem) = self.remaining {
            *rem -= n;
        }
        Ok(n)
    }
}

fn open_file_source(path: &Path, io: &dyn LoadInputIo) -> io::Result<InputSource> {
    let mut file = io.open_read(path)?;
    let stat = match file.stat() {
        Ok(s) => s,
        Err(e) => {
            let _ = file.close();
            return Err(e);
        }
    };
    let snapshot_bytes = if stat.is_file && stat.size > 0 {
        usize::try_from(stat.size).ok()
    } else {
        None
    };
    let shared = Arc::new(std::sync::Mutex::new(file));
    let reader = Box::new(SharedOpenFile {
        inner: shared.clone(),
        remaining: snapshot_bytes,
    });
    if !stat.is_file {
        return Ok(InputSource::Stream { reader });
    }
    Ok(InputSource::RegularFile {
        reader,
        snapshot_bytes,
        byte_count: Box::new(move || {
            let guard = shared
                .lock()
                .map_err(|_| io::Error::other("poisoned file mutex"))?;
            let st = guard.stat()?;
            Ok(if st.is_file && st.size > 0 {
                usize::try_from(st.size).ok()
            } else {
                None
            })
        }),
    })
}

fn open_stdin_source() -> InputSource {
    let stdin = io::stdin();
    if stdin.is_terminal() {
        return InputSource::Stream {
            reader: Box::new(io::empty()),
        };
    }
    InputSource::Stream {
        reader: Box::new(stdin),
    }
}

struct Spool {
    file: Option<Box<dyn OpenFile>>,
    path: PathBuf,
    io: Arc<dyn LoadInputIo>,
}

impl Spool {
    fn create(io: Arc<dyn LoadInputIo>, initial: &[u8]) -> io::Result<Self> {
        let path = io.make_temp_file("hixide-input-")?;
        let file = match io.open_spool(&path) {
            Ok(f) => f,
            Err(e) => {
                let _ = io.remove(&path);
                return Err(e);
            }
        };
        let mut spool = Self {
            file: Some(file),
            path,
            io,
        };
        if !initial.is_empty() {
            spool.write_all_bytes(initial)?;
        }
        Ok(spool)
    }

    fn write_all_bytes(&mut self, data: &[u8]) -> io::Result<()> {
        let f = self.file.as_mut().expect("open spool");
        let mut offset = 0usize;
        while offset < data.len() {
            let written = f.write_chunk(&data[offset..])?;
            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "hixide: temporary file accepted no bytes.",
                ));
            }
            offset += written;
        }
        Ok(())
    }

    fn rewind(&mut self) -> io::Result<()> {
        self.file.as_mut().expect("open spool").rewind()
    }

    fn read_exact_bytes(&mut self, total_bytes: usize) -> io::Result<Vec<u8>> {
        let f = self.file.as_mut().expect("open spool");
        let mut out = vec![0u8; total_bytes];
        let mut offset = 0usize;
        while offset < total_bytes {
            let n = f.read_chunk(&mut out[offset..])?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "hixide: temporary file ended before all input bytes were read.",
                ));
            }
            offset += n;
        }
        Ok(out)
    }
}

impl Read for Spool {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(ref mut f) = self.file else {
            return Ok(0);
        };
        f.read_chunk(buf)
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        if let Some(mut f) = self.file.take() {
            let _ = f.close();
        }
        let _ = self.io.remove(&self.path);
    }
}

struct ChainedStreamReader {
    memory_prefix: io::Cursor<Vec<u8>>,
    has_memory_prefix: bool,
    spool: Option<Spool>,
    tail: Option<Box<dyn Read + Send>>,
}

impl Read for ChainedStreamReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.has_memory_prefix {
            let n = self.memory_prefix.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            self.has_memory_prefix = false;
            self.memory_prefix = io::Cursor::new(Vec::new());
        }
        if let Some(ref mut spool) = self.spool {
            let n = spool.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            // Drop spool immediately once exhausted so the temp file is closed and removed.
            self.spool = None;
        }
        if let Some(ref mut tail) = self.tail {
            let n = tail.read(buf)?;
            if n == 0 {
                self.tail = None;
            }
            return Ok(n);
        }
        Ok(0)
    }
}

pub fn load_view_input_from_source_with_io(
    source: InputSource,
    options: LoadInputOptions,
    io: Arc<dyn LoadInputIo>,
) -> io::Result<LoadedViewInput> {
    let LoadInputOptions {
        known_byte_language,
        detect_byte_language,
        interactive,
        stream_rendered,
    } = options;

    let (mut reader, snapshot_bytes, mut byte_count_fn) = match source {
        InputSource::RegularFile {
            reader,
            snapshot_bytes,
            byte_count,
        } => (reader, snapshot_bytes, Some(byte_count)),
        InputSource::Stream { reader } => (reader, None, None),
    };

    let mut detector = if detect_byte_language && known_byte_language.is_none() {
        Some(Utf8BinaryProbe::new())
    } else {
        None
    };

    let preview_byte_limit = match known_byte_language {
        Some(ref lang) => lang.preview_byte_limit(),
        None => {
            if detector.is_some() {
                MAX_BINARY_VIEW_BYTES
            } else {
                0
            }
        }
    };

    let mut prefix = if interactive && preview_byte_limit > 0 {
        Some(Vec::with_capacity(preview_byte_limit.min(CHUNK_BUFFER_BYTES)))
    } else {
        None
    };

    let retain_cap = preview_byte_limit.max(MAX_RETAINED_INPUT_BYTES);
    let mut retained: Vec<u8> = Vec::new();
    let mut spool: Option<Spool> = None;
    let mut total_bytes = 0usize;
    let mut selected_byte_language = known_byte_language;

    let mut read_buf = Box::new([0u8; CHUNK_BUFFER_BYTES]);

    loop {
        let n = loop {
            match reader.read(&mut *read_buf) {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        };
        if n == 0 {
            break;
        }
        let chunk = &read_buf[..n];

        if let Some(ref mut pref) = prefix
            && pref.len() < preview_byte_limit
        {
            let take = chunk.len().min(preview_byte_limit - pref.len());
            pref.extend_from_slice(&chunk[..take]);
        }
        total_bytes += chunk.len();

        if selected_byte_language.is_none()
            && let Some(ref mut probe) = detector
            && probe.write(chunk)
        {
            selected_byte_language = Some(binary_language());
        }

        if let Some(ref lang) = selected_byte_language
            && interactive
        {
            let limit = lang.preview_byte_limit();
            retained.clear();
            retained.shrink_to_fit();
            spool = None;

            let pref_bytes = prefix.as_ref().expect("interactive prefix");
            if byte_count_fn.is_none() {
                let shown_len = pref_bytes.len().min(limit);
                return Ok(LoadedViewInput::Bytes(BufferedViewInput {
                    bytes: pref_bytes[..shown_len].to_vec(),
                    language: Some(lang.clone()),
                    byte_language_detection_complete: false,
                    extent: RenderInputExtent {
                        byte_length: pref_bytes.len(),
                        complete: false,
                    },
                }));
            }
            if pref_bytes.len() >= limit {
                let current_bytes = byte_count_fn.as_mut().unwrap()()?;
                let extent =
                    binary_preview_extent(pref_bytes.len(), total_bytes, false, current_bytes);
                return Ok(LoadedViewInput::Bytes(BufferedViewInput {
                    bytes: pref_bytes[..limit].to_vec(),
                    language: Some(lang.clone()),
                    byte_language_detection_complete: false,
                    extent,
                }));
            }
            continue;
        }

        if spool.is_none() && retained.len() + chunk.len() <= retain_cap {
            retained.extend_from_slice(chunk);
        } else {
            if spool.is_none() {
                let created = Spool::create(io.clone(), &retained)?;
                retained.clear();
                retained.shrink_to_fit();
                spool = Some(created);
            }
            spool.as_mut().unwrap().write_all_bytes(chunk)?;
        }

        if stream_rendered && let Some(lang) = selected_byte_language {
            if let Some(ref mut sp) = spool {
                sp.rewind()?;
            }
            let has_mem = !retained.is_empty();
            let chained = ChainedStreamReader {
                memory_prefix: io::Cursor::new(retained),
                has_memory_prefix: has_mem,
                spool,
                tail: Some(reader),
            };
            return Ok(LoadedViewInput::RenderedStream(RenderedStreamInput::new(
                lang,
                Box::new(chained),
                snapshot_bytes.map(binary_line_count),
            )));
        }
    }

    if selected_byte_language.is_none()
        && let Some(ref mut probe) = detector
        && probe.finish()
    {
        selected_byte_language = Some(binary_language());
        if interactive {
            retained.clear();
            spool = None;
        }
    }

    if let Some(ref lang) = selected_byte_language {
        if interactive {
            let limit = lang.preview_byte_limit();
            let pref_bytes = prefix.unwrap_or_default();
            let shown_len = pref_bytes.len().min(limit);
            return Ok(LoadedViewInput::Bytes(BufferedViewInput {
                bytes: pref_bytes[..shown_len].to_vec(),
                language: Some(lang.clone()),
                byte_language_detection_complete: false,
                extent: RenderInputExtent {
                    byte_length: total_bytes,
                    complete: true,
                },
            }));
        }
        if stream_rendered {
            if let Some(ref mut sp) = spool {
                sp.rewind()?;
            }
            let has_mem = !retained.is_empty();
            let chained = ChainedStreamReader {
                memory_prefix: io::Cursor::new(retained),
                has_memory_prefix: has_mem,
                spool,
                tail: None,
            };
            return Ok(LoadedViewInput::RenderedStream(RenderedStreamInput::new(
                lang.clone(),
                Box::new(chained),
                snapshot_bytes.map(binary_line_count),
            )));
        }
    }

    let bytes = if let Some(mut sp) = spool {
        sp.rewind()?;
        sp.read_exact_bytes(total_bytes)?
    } else {
        retained
    };

    let detection_complete = detector.is_some() && selected_byte_language.is_none();
    let byte_length = bytes.len();
    Ok(LoadedViewInput::Bytes(BufferedViewInput {
        bytes,
        language: selected_byte_language,
        byte_language_detection_complete: detection_complete,
        extent: RenderInputExtent {
            byte_length,
            complete: true,
        },
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    use super::*;

    struct MultiChunkReader {
        chunks: Vec<Vec<u8>>,
        idx: usize,
        on_drop: Option<Arc<AtomicUsize>>,
    }

    impl MultiChunkReader {
        fn new(chunks: Vec<Vec<u8>>, on_drop: Option<Arc<AtomicUsize>>) -> Self {
            Self {
                chunks,
                idx: 0,
                on_drop,
            }
        }
    }

    impl Drop for MultiChunkReader {
        fn drop(&mut self) {
            if let Some(ref counter) = self.on_drop {
                counter.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    impl Read for MultiChunkReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            while self.idx < self.chunks.len() {
                let chunk = &mut self.chunks[self.idx];
                if chunk.is_empty() {
                    self.idx += 1;
                    continue;
                }
                let take = buf.len().min(chunk.len());
                buf[..take].copy_from_slice(&chunk[..take]);
                chunk.drain(..take);
                if chunk.is_empty() {
                    self.idx += 1;
                }
                return Ok(take);
            }
            Ok(0)
        }
    }

    #[test]
    fn closes_file_when_initial_stat_fails() {
        struct FailingStatFile {
            closes: Arc<AtomicUsize>,
        }
        impl OpenFile for FailingStatFile {
            fn read_chunk(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Ok(0)
            }
            fn write_chunk(&mut self, _data: &[u8]) -> io::Result<usize> {
                Ok(0)
            }
            fn rewind(&mut self) -> io::Result<()> {
                Ok(())
            }
            fn stat(&self) -> io::Result<OpenFileStat> {
                Err(io::Error::other("stat failed"))
            }
            fn close(&mut self) -> io::Result<()> {
                self.closes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }
        struct TestIo {
            closes: Arc<AtomicUsize>,
        }
        impl LoadInputIo for TestIo {
            fn open_read(&self, _path: &Path) -> io::Result<Box<dyn OpenFile>> {
                Ok(Box::new(FailingStatFile {
                    closes: self.closes.clone(),
                }))
            }
            fn open_spool(&self, path: &Path) -> io::Result<Box<dyn OpenFile>> {
                DefaultLoadInputIo.open_spool(path)
            }
            fn make_temp_file(&self, prefix: &str) -> io::Result<PathBuf> {
                DefaultLoadInputIo.make_temp_file(prefix)
            }
            fn remove(&self, path: &Path) -> io::Result<()> {
                DefaultLoadInputIo.remove(path)
            }
        }

        let closes = Arc::new(AtomicUsize::new(0));
        let io = Arc::new(TestIo {
            closes: closes.clone(),
        });
        let err =
            load_view_input_with_io(Some(Path::new("unused")), None, None, true, true, io)
                .unwrap_err();
        assert!(err.to_string().contains("stat failed"));
        assert_eq!(closes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn discards_retained_text_before_binary_detection_in_interactive_streams() {
        let drops = Arc::new(AtomicUsize::new(0));
        let reader = MultiChunkReader::new(
            vec![b"text".to_vec(), vec![0u8], b"never read".to_vec()],
            Some(drops.clone()),
        );
        let loaded = load_view_input_from_source(
            InputSource::from_reader(reader),
            LoadInputOptions::default(),
        )
        .expect("load succeeds");

        let LoadedViewInput::Bytes(buf) = loaded else {
            panic!("expected buffered preview");
        };
        assert_eq!(buf.language.as_ref().map(|l| l.id()), Some("binary"));
        assert_eq!(buf.bytes, vec![0x74, 0x65, 0x78, 0x74, 0x00]);
        assert_eq!(
            buf.extent,
            RenderInputExtent {
                byte_length: 5,
                complete: false,
            }
        );
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn detects_truncated_utf8_at_eof_in_interactive_and_streaming_modes() {
        let interactive = load_view_input_from_source(
            InputSource::from_reader(MultiChunkReader::new(vec![vec![0xe2]], None)),
            LoadInputOptions::default(),
        )
        .expect("interactive load");
        let LoadedViewInput::Bytes(buf) = interactive else {
            panic!("expected bytes");
        };
        assert_eq!(buf.language.as_ref().map(|l| l.id()), Some("binary"));
        assert_eq!(buf.bytes, vec![0xe2]);
        assert_eq!(
            buf.extent,
            RenderInputExtent {
                byte_length: 1,
                complete: true,
            }
        );

        let streamed = load_view_input_from_source(
            InputSource::from_reader(MultiChunkReader::new(vec![vec![0xe2]], None)),
            LoadInputOptions {
                interactive: false,
                ..LoadInputOptions::default()
            },
        )
        .expect("streamed load");
        let LoadedViewInput::RenderedStream(mut stream) = streamed else {
            panic!("expected rendered stream");
        };
        assert_eq!(stream.language.id(), "binary");
        let mut collected = Vec::new();
        stream.read_to_end(&mut collected).expect("read stream");
        assert_eq!(collected, vec![0xe2]);
    }

    #[test]
    fn distinguishes_stale_and_complete_sizes_for_interactive_regular_files() {
        let mut raw = vec![0x41u8; MAX_BINARY_VIEW_BYTES + 16];
        raw[0] = 0;

        for current_bytes in [MAX_BINARY_VIEW_BYTES - 1, raw.len()] {
            let source = InputSource::RegularFile {
                reader: Box::new(io::Cursor::new(raw.clone())),
                snapshot_bytes: Some(raw.len()),
                byte_count: Box::new(move || Ok(Some(current_bytes))),
            };
            let loaded =
                load_view_input_from_source(source, LoadInputOptions::default()).unwrap();
            let LoadedViewInput::Bytes(buf) = loaded else {
                panic!("expected bytes");
            };
            assert_eq!(buf.language.as_ref().map(|l| l.id()), Some("binary"));
            assert_eq!(buf.bytes.len(), MAX_BINARY_VIEW_BYTES);
            let expected = if current_bytes < raw.len() {
                RenderInputExtent {
                    byte_length: MAX_BINARY_VIEW_BYTES,
                    complete: false,
                }
            } else {
                RenderInputExtent {
                    byte_length: raw.len(),
                    complete: true,
                }
            };
            assert_eq!(buf.extent, expected);
        }
    }

    #[test]
    fn spools_large_text_and_cleans_up_temp_file() {
        let recorded_spool: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
        struct RecordingIo {
            recorded: Arc<Mutex<Option<PathBuf>>>,
        }
        impl LoadInputIo for RecordingIo {
            fn open_read(&self, path: &Path) -> io::Result<Box<dyn OpenFile>> {
                DefaultLoadInputIo.open_read(path)
            }
            fn open_spool(&self, path: &Path) -> io::Result<Box<dyn OpenFile>> {
                DefaultLoadInputIo.open_spool(path)
            }
            fn make_temp_file(&self, prefix: &str) -> io::Result<PathBuf> {
                let p = DefaultLoadInputIo.make_temp_file(prefix)?;
                *self.recorded.lock().unwrap() = Some(p.clone());
                Ok(p)
            }
            fn remove(&self, path: &Path) -> io::Result<()> {
                DefaultLoadInputIo.remove(path)
            }
        }

        let io = Arc::new(RecordingIo {
            recorded: recorded_spool.clone(),
        });
        let reader = MultiChunkReader::new(
            vec![
                vec![b'A'; 200 * 1024],
                vec![b'A'; 100 * 1024],
                vec![b'A'; 16 * 1024],
            ],
            None,
        );
        let loaded = load_view_input_from_source_with_io(
            InputSource::from_reader(reader),
            LoadInputOptions {
                interactive: false,
                stream_rendered: false,
                ..LoadInputOptions::default()
            },
            io,
        )
        .expect("spooled text load");

        let LoadedViewInput::Bytes(buf) = loaded else {
            panic!("expected bytes");
        };
        assert!(buf.language.is_none());
        assert!(buf.byte_language_detection_complete);
        assert_eq!(buf.bytes.len(), 316 * 1024);
        let path = recorded_spool.lock().unwrap().clone().expect("created spool");
        assert!(!path.exists(), "spool temporary file was removed");
    }

    #[test]
    fn streams_spool_and_remaining_source_after_late_binary_detection() {
        let recorded_spool: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
        struct RecordingIo {
            recorded: Arc<Mutex<Option<PathBuf>>>,
        }
        impl LoadInputIo for RecordingIo {
            fn open_read(&self, path: &Path) -> io::Result<Box<dyn OpenFile>> {
                DefaultLoadInputIo.open_read(path)
            }
            fn open_spool(&self, path: &Path) -> io::Result<Box<dyn OpenFile>> {
                DefaultLoadInputIo.open_spool(path)
            }
            fn make_temp_file(&self, prefix: &str) -> io::Result<PathBuf> {
                let p = DefaultLoadInputIo.make_temp_file(prefix)?;
                *self.recorded.lock().unwrap() = Some(p.clone());
                Ok(p)
            }
            fn remove(&self, path: &Path) -> io::Result<()> {
                DefaultLoadInputIo.remove(path)
            }
        }

        let io = Arc::new(RecordingIo {
            recorded: recorded_spool.clone(),
        });
        let reader = MultiChunkReader::new(
            vec![
                vec![b'A'; 200 * 1024],
                vec![b'A'; 100 * 1024],
                vec![0u8],
                vec![0x42u8],
            ],
            None,
        );
        let loaded = load_view_input_from_source_with_io(
            InputSource::from_reader(reader),
            LoadInputOptions {
                interactive: false,
                ..LoadInputOptions::default()
            },
            io,
        )
        .expect("late binary stream");

        let LoadedViewInput::RenderedStream(mut stream) = loaded else {
            panic!("expected rendered stream");
        };
        assert_eq!(stream.language.id(), "binary");
        let path = recorded_spool.lock().unwrap().clone().expect("created spool");
        assert!(path.exists(), "spool exists until streamed");

        let mut collected = Vec::new();
        stream.read_to_end(&mut collected).expect("stream read");
        assert_eq!(collected.len(), 300 * 1024 + 2);
        assert_eq!(collected[300 * 1024], 0);
        assert_eq!(*collected.last().unwrap(), 0x42);
        assert!(!path.exists(), "spool deleted after streaming");
    }

    #[test]
    fn direct_rendered_stream_for_known_binary_extension() {
        let tmp = DefaultLoadInputIo
            .make_temp_file("hixide-test-bin-")
            .unwrap();
        std::fs::write(&tmp, [0xde, 0xad, 0xbe, 0xef]).unwrap();
        let loaded = load_view_input(Some(&tmp), Some("archive.bin"), None, false, true).unwrap();
        let LoadedViewInput::RenderedStream(stream) = loaded else {
            let _ = std::fs::remove_file(&tmp);
            panic!("expected direct rendered stream");
        };
        assert_eq!(stream.language.id(), "binary");
        assert_eq!(stream.line_count, Some(2));
        let lines: Vec<String> = stream
            .into_binary_lines()
            .map(|l| l.unwrap().text)
            .collect();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("de ad be ef"));
        assert_eq!(lines[1], "00000004");
    }
}
