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

/// Slice the 0-based `idx`-th `\n`-delimited line from `text` using `line_starts`.
pub fn slice_line<'a>(text: &'a str, line_starts: &[usize], idx: usize) -> Option<&'a str> {
    let &start = line_starts.get(idx)?;
    let end = if idx + 1 < line_starts.len() {
        line_starts[idx + 1] - 1
    } else {
        text.len()
    };
    Some(&text[start..end])
}

/// Zero-copy line accessor over `'\n'`-delimited `text` and its `compute_line_starts` table.
#[derive(Debug, Clone, Copy)]
pub struct LineSlice<'a> {
    text: &'a str,
    line_starts: &'a [usize],
}

impl<'a> LineSlice<'a> {
    pub fn new(text: &'a str, line_starts: &'a [usize]) -> Self {
        Self { text, line_starts }
    }

    pub fn text(&self) -> &'a str {
        self.text
    }

    pub fn line_starts(&self) -> &'a [usize] {
        self.line_starts
    }

    pub fn len(&self) -> usize {
        self.line_starts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.line_starts.is_empty()
    }

    pub fn get(&self, idx: usize) -> Option<&'a str> {
        slice_line(self.text, self.line_starts, idx)
    }

    pub fn line(&self, idx: usize) -> &'a str {
        self.get(idx).unwrap_or("")
    }
}

/// Compare two string slices by checking pointer and length equality before comparing bytes.
#[inline]
pub(crate) fn same_str(a: &str, b: &str) -> bool {
    (std::ptr::eq(a.as_ptr(), b.as_ptr()) && a.len() == b.len()) || a == b
}

/// Whether `lines` joined by `'\n'` equals `text`, checking the total byte length first.
pub fn lines_equal_text(lines: &[String], text: &str) -> bool {
    let Some((first, rest)) = lines.split_first() else {
        return text.is_empty();
    };
    let mut total_len = first.len();
    for line in rest {
        let Some(next) = total_len
            .checked_add(1)
            .and_then(|n| n.checked_add(line.len()))
        else {
            return false;
        };
        total_len = next;
    }
    if total_len != text.len() {
        return false;
    }
    let bytes = text.as_bytes();
    if &bytes[..first.len()] != first.as_bytes() {
        return false;
    }
    let mut pos = first.len();
    for line in rest {
        if bytes[pos] != b'\n' {
            return false;
        }
        pos += 1;
        let end = pos + line.len();
        if &bytes[pos..end] != line.as_bytes() {
            return false;
        }
        pos = end;
    }
    true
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
    fn line_slice_preserves_cr_and_matches_split_newline() {
        let empty_slice = LineSlice::new("", &[]);
        assert!(empty_slice.is_empty());
        assert_eq!(empty_slice.len(), 0);
        assert_eq!(empty_slice.get(0), None);
        assert_eq!(empty_slice.line(0), "");

        let samples = [
            "",
            "single",
            "alpha\nbeta\ngamma",
            "alpha\nbeta\n",
            "\n\n",
            "ab\r\ncd\r\nef",
            "aé中🦀\nxyz\r\n",
        ];
        for sample in samples {
            let starts = compute_line_starts(sample);
            let slice = LineSlice::new(sample, &starts);
            assert!(!slice.is_empty());
            assert_eq!(slice.text(), sample);
            assert_eq!(slice.line_starts(), starts.as_slice());
            let expected: Vec<&str> = sample.split('\n').collect();
            assert_eq!(slice.len(), expected.len());
            for (idx, &exp) in expected.iter().enumerate() {
                assert_eq!(slice.get(idx), Some(exp));
                assert_eq!(slice.line(idx), exp);
            }
            assert_eq!(slice.get(expected.len()), None);
            assert_eq!(slice.line(expected.len()), "");
        }

        let crlf = "ab\r\ncd\r\n";
        let crlf_starts = compute_line_starts(crlf);
        let crlf_slice = LineSlice::new(crlf, &crlf_starts);
        assert_eq!(crlf_slice.get(0), Some("ab\r"));
        assert_ne!(crlf_slice.get(0), Some("ab"));
        assert_eq!(crlf_slice.get(1), Some("cd\r"));
        assert_eq!(crlf_slice.get(2), Some(""));
    }

    #[test]
    fn lines_equal_text_compares_without_joining_and_detects_mismatches() {
        let owned = |parts: &[&str]| -> Vec<String> {
            parts.iter().map(|&s| s.to_owned()).collect()
        };

        assert!(lines_equal_text(&[], ""));
        assert!(!lines_equal_text(&[], "a"));
        assert!(!lines_equal_text(&[], "\n"));

        assert!(lines_equal_text(&owned(&[""]), ""));
        assert!(!lines_equal_text(&owned(&[""]), "\n"));
        assert!(!lines_equal_text(&owned(&["", ""]), ""));
        assert!(lines_equal_text(&owned(&["", ""]), "\n"));

        let three = owned(&["alpha", "beta", "gamma"]);
        assert!(lines_equal_text(&three, "alpha\nbeta\ngamma"));
        assert!(!lines_equal_text(&three, "alpha\nbeta\ngamma\n"));
        assert!(!lines_equal_text(&three, "alpha\nbetX\ngamma"));
        assert!(!lines_equal_text(&three, "alphaXbeta\ngamma"));
        assert!(!lines_equal_text(&three, "alpha\nbetaXgamma"));

        let crlf = owned(&["ab\r", "cd\r", ""]);
        assert!(lines_equal_text(&crlf, "ab\r\ncd\r\n"));
        assert!(!lines_equal_text(&crlf, "ab\ncd\n"));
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

    #[test]
    fn same_str_checks_pointer_and_length_before_bytes() {
        let buf = String::from("abcdef");
        assert!(same_str(&buf, &buf));
        assert!(same_str(&buf[1..4], &buf[1..4]));
        assert!(!same_str(&buf[..3], &buf[..4]));

        let separate_equal = String::from("abcdef");
        assert!(!std::ptr::eq(buf.as_ptr(), separate_equal.as_ptr()));
        assert!(same_str(&buf, &separate_equal));

        let separate_diff = String::from("abcdeg");
        assert!(!same_str(&buf, &separate_diff));
        assert!(same_str("", ""));
        assert!(!same_str("", "a"));
    }
}
