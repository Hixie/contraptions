/// UTF-8 byte offsets where each `\n`-delimited line begins.
pub fn compute_line_starts(text: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let mut starts = vec![0];
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

/// Index of the first element in ascending `values` that is at least `bound`,
/// or `values.len()` when none is.
pub fn first_index_at_least(values: &[usize], bound: usize) -> usize {
    let mut lo = 0usize;
    let mut hi = values.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        if values[mid] < bound {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

/// 0-based line index containing `byte_offset`.
pub fn line_index_of(line_starts: &[usize], byte_offset: usize) -> usize {
    first_index_at_least(line_starts, byte_offset.saturating_add(1)).saturating_sub(1)
}

/// Fast O(log N) converter from `(line, byte_offset)` to 0-based `char` column on `line`,
/// even for megabyte single-line inputs.
#[derive(Debug, Clone)]
pub struct CodePointColumns {
    line_starts: Vec<usize>,
    /// Byte offsets of every non-leading UTF-8 continuation byte (`(b & 0xc0) == 0x80`).
    continuation_bytes: Vec<usize>,
}

impl CodePointColumns {
    pub fn new(text: &str, line_starts: Vec<usize>) -> Self {
        let mut continuation_bytes = Vec::new();
        for (i, &b) in text.as_bytes().iter().enumerate() {
            if (b & 0xc0) == 0x80 {
                continuation_bytes.push(i);
            }
        }
        Self {
            line_starts,
            continuation_bytes,
        }
    }

    pub fn line_starts(&self) -> &[usize] {
        &self.line_starts
    }

    pub fn column_of(&self, line: usize, byte_offset: usize) -> usize {
        let start = self.line_starts.get(line).copied().unwrap_or(0);
        let clamped = byte_offset.max(start);
        let cont_before_offset = first_index_at_least(&self.continuation_bytes, clamped);
        let cont_before_start = first_index_at_least(&self.continuation_bytes, start);
        (clamped - start).saturating_sub(cont_before_offset.saturating_sub(cont_before_start))
    }
}
