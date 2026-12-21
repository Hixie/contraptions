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
    values.partition_point(|&v| v < bound)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_starts_and_indices_handle_lf_crlf_and_trailing_newlines() {
        assert_eq!(compute_line_starts(""), vec![0]);
        assert_eq!(compute_line_starts("abc"), vec![0]);
        assert_eq!(compute_line_starts("ab\ncd"), vec![0, 3]);
        assert_eq!(compute_line_starts("ab\ncd\n"), vec![0, 3, 6]);
        assert_ne!(compute_line_starts("ab\ncd"), compute_line_starts("ab\ncd\n"));

        let crlf = "ab\r\ncd\r\n";
        let starts = compute_line_starts(crlf);
        assert_eq!(starts, vec![0, 4, 8]);
        assert_eq!(line_index_of(&starts, 0), 0);
        assert_eq!(line_index_of(&starts, 2), 0);
        assert_eq!(line_index_of(&starts, 3), 0);
        assert_eq!(line_index_of(&starts, 4), 1);
        assert_eq!(line_index_of(&starts, 7), 1);
        assert_eq!(line_index_of(&starts, 8), 2);
        assert_eq!(line_index_of(&starts, 999), 2);
        assert_eq!(line_index_of(&[], 10), 0);

        assert_eq!(first_index_at_least(&[2, 5, 9], 0), 0);
        assert_eq!(first_index_at_least(&[2, 5, 9], 5), 1);
        assert_eq!(first_index_at_least(&[2, 5, 9], 6), 2);
        assert_eq!(first_index_at_least(&[2, 5, 9], 10), 3);
    }

    #[test]
    fn code_point_columns_count_multibyte_scalars_and_clamp_before_line_start() {
        let text = "aé中🦀\nxyz";
        let starts = compute_line_starts(text);
        let cols = CodePointColumns::new(text, starts.clone());
        assert_eq!(cols.line_starts(), starts.as_slice());

        // Byte offsets on line 0: 'a' = 0 (1B), 'é' = 1 (2B), '中' = 3 (3B), '🦀' = 6 (4B), '\n' = 10.
        assert_eq!(cols.column_of(0, 0), 0);
        assert_eq!(cols.column_of(0, 1), 1);
        assert_eq!(cols.column_of(0, 3), 2);
        assert_eq!(cols.column_of(0, 6), 3);
        assert_eq!(cols.column_of(0, 10), 4);
        assert_ne!(cols.column_of(0, 10), 10);

        // Line 1 starts at byte 11; offsets prior to line start clamp to column 0.
        assert_eq!(cols.column_of(1, 0), 0);
        assert_eq!(cols.column_of(1, 11), 0);
        assert_eq!(cols.column_of(1, 13), 2);
    }
}
