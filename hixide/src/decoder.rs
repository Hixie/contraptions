#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecoderId {
    Utf8,
    RawBytes,
}

impl DecoderId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::RawBytes => "raw-bytes",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DecodedLanguageSource {
    pub text: String,
    pub has_utf8_bom: bool,
    pub decoder_id: DecoderId,
}

impl DecodedLanguageSource {
    pub fn encode(&self, text: &str) -> Result<Vec<u8>, String> {
        match self.decoder_id {
            DecoderId::Utf8 => {
                if self.has_utf8_bom {
                    Ok(encode_utf8_with_bom(text))
                } else {
                    Ok(text.as_bytes().to_vec())
                }
            }
            DecoderId::RawBytes => encode_raw_bytes(text),
        }
    }
}

pub const UTF8_BOM: [u8; 3] = [0xef, 0xbb, 0xbf];

pub fn has_utf8_bom_bytes(bytes: &[u8]) -> bool {
    bytes.starts_with(&UTF8_BOM)
}

/// Strict UTF-8 decoding: strips a leading UTF-8 BOM (recording `has_utf8_bom = true`)
/// and rejects invalid UTF-8 sequences.
pub fn decode_utf8(bytes: &[u8]) -> Result<DecodedLanguageSource, String> {
    let had_bom = has_utf8_bom_bytes(bytes);
    let body = if had_bom { &bytes[3..] } else { bytes };
    let text = std::str::from_utf8(body)
        .map_err(|e| format!("Invalid UTF-8 byte sequence: {e}"))?
        .to_owned();
    Ok(DecodedLanguageSource {
        text,
        has_utf8_bom: had_bom,
        decoder_id: DecoderId::Utf8,
    })
}

/// Byte-preserving Latin-1 (`U+0000`..=`U+00FF`) string representation where each
/// Unicode scalar stores one raw input byte.
pub fn decode_raw_bytes(bytes: &[u8]) -> DecodedLanguageSource {
    let mut text = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        text.push(char::from(b));
    }
    DecodedLanguageSource {
        text,
        has_utf8_bom: false,
        decoder_id: DecoderId::RawBytes,
    }
}

pub fn encode_utf8(text: &str) -> Vec<u8> {
    text.as_bytes().to_vec()
}

pub fn encode_utf8_with_bom(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(3 + text.len());
    out.extend_from_slice(&UTF8_BOM);
    out.extend_from_slice(text.as_bytes());
    out
}

pub fn encode_raw_bytes(text: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(text.len());
    for (idx, ch) in text.chars().enumerate() {
        let code = ch as u32;
        if code > 0xff {
            return Err(format!(
                "Raw-byte source contains a character above U+00FF at offset {idx}."
            ));
        }
        out.push(code as u8);
    }
    Ok(out)
}

/// Incremental NUL-byte and invalid-UTF-8 detector across arbitrary byte chunks.
#[derive(Debug, Default, Clone)]
pub struct Utf8BinaryProbe {
    binary: bool,
    tail: [u8; 4],
    tail_len: usize,
}

impl Utf8BinaryProbe {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn write(&mut self, bytes: &[u8]) -> bool {
        if self.binary {
            return true;
        }
        if bytes.contains(&0) {
            self.binary = true;
            return true;
        }
        let mut cursor = 0usize;
        if self.tail_len > 0 {
            while self.tail_len < 4 && cursor < bytes.len() {
                self.tail[self.tail_len] = bytes[cursor];
                self.tail_len += 1;
                cursor += 1;
                if std::str::from_utf8(&self.tail[..self.tail_len]).is_ok() {
                    self.tail_len = 0;
                    break;
                }
            }
            if self.tail_len > 0 {
                match std::str::from_utf8(&self.tail[..self.tail_len]) {
                    Ok(_) => self.tail_len = 0,
                    Err(e) => {
                        if e.error_len().is_some() {
                            self.binary = true;
                            return true;
                        }
                        if cursor < bytes.len() {
                            self.binary = true;
                            return true;
                        }
                        return false;
                    }
                }
            }
        }
        let rest = &bytes[cursor..];
        match std::str::from_utf8(rest) {
            Ok(_) => false,
            Err(e) => {
                if e.error_len().is_some() {
                    self.binary = true;
                    return true;
                }
                let rem = &rest[e.valid_up_to()..];
                if rem.len() >= 4 {
                    self.binary = true;
                    return true;
                }
                self.tail[..rem.len()].copy_from_slice(rem);
                self.tail_len = rem.len();
                false
            }
        }
    }

    pub fn finish(&mut self) -> bool {
        if self.binary {
            return true;
        }
        if self.tail_len > 0 {
            self.binary = true;
        }
        self.binary
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_and_latin1_raw_bytes_round_trip_and_preserve_bom_state() {
        assert_eq!(DecoderId::Utf8.as_str(), "utf-8");
        assert_eq!(DecoderId::RawBytes.as_str(), "raw-bytes");

        let plain = b"hello \xe4\xb8\xad\xf0\x9f\xa6\x80\n";
        let decoded_plain = decode_utf8(plain).expect("valid utf-8");
        assert!(!decoded_plain.has_utf8_bom);
        assert_eq!(decoded_plain.decoder_id, DecoderId::Utf8);
        assert_eq!(decoded_plain.encode(&decoded_plain.text).unwrap(), plain);

        let mut with_bom = UTF8_BOM.to_vec();
        with_bom.extend_from_slice(plain);
        assert!(has_utf8_bom_bytes(&with_bom));
        assert!(!has_utf8_bom_bytes(plain));
        let decoded_bom = decode_utf8(&with_bom).expect("valid utf-8 with bom");
        assert!(decoded_bom.has_utf8_bom);
        assert_eq!(decoded_bom.text, decoded_plain.text);
        assert_eq!(decoded_bom.encode(&decoded_bom.text).unwrap(), with_bom);
        assert_ne!(
            decoded_bom.encode(&decoded_bom.text).unwrap(),
            encode_utf8(&decoded_bom.text)
        );

        let all_bytes: Vec<u8> = (0u8..=255).collect();
        let raw_decoded = decode_raw_bytes(&all_bytes);
        assert_eq!(raw_decoded.decoder_id, DecoderId::RawBytes);
        assert!(!raw_decoded.has_utf8_bom);
        assert_eq!(raw_decoded.text.chars().count(), 256);
        assert_eq!(raw_decoded.encode(&raw_decoded.text).unwrap(), all_bytes);

        assert!(encode_raw_bytes("latin-\u{00ff}").is_ok());
        assert!(encode_raw_bytes("above-\u{0100}").is_err());
        assert!(encode_raw_bytes("emoji-🦀").is_err());
    }

    #[test]
    fn utf16_and_malformed_bytes_are_rejected_and_flagged_as_binary() {
        let utf16_le = [0xff, 0xfe, b'h', 0x00, b'i', 0x00];
        let utf16_be = [0xfe, 0xff, 0x00, b'h', 0x00, b'i'];
        for sample in [&utf16_le[..], &utf16_be[..], &[0x80][..], &[0xc3, 0x28][..]] {
            assert!(decode_utf8(sample).is_err(), "must reject {sample:?}");
            let mut probe = Utf8BinaryProbe::new();
            assert!(probe.write(sample) || probe.finish(), "must detect binary {sample:?}");
        }

        // Valid multi-byte UTF-8 streamed one byte at a time is not binary.
        let mut clean_probe = Utf8BinaryProbe::new();
        for &b in "é中🦀\n".as_bytes() {
            assert!(!clean_probe.write(&[b]));
        }
        assert!(!clean_probe.finish());

        // NUL bytes and truncated multi-byte UTF-8 tails at EOF are binary.
        let mut nul_probe = Utf8BinaryProbe::new();
        assert!(nul_probe.write(b"abc\0def"));
        assert!(nul_probe.write(b"still sticky"));

        let mut truncated_probe = Utf8BinaryProbe::new();
        assert!(!truncated_probe.write(&[0xe4, 0xb8]));
        assert!(truncated_probe.finish());
    }
}
