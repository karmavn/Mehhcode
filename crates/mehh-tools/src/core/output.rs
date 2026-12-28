use std::collections::VecDeque;

pub use mehh_ai::{floor_char_boundary, truncate_head};

/// A bounded byte buffer whose head starts on a UTF-8 character boundary
/// for valid UTF-8 input (binary input may retain leading continuation
/// bytes beyond the first three). Used for streaming subprocess output:
/// `Vec::drain(..n)` on raw bytes can split a multi-byte character and
/// produce invalid text.
#[derive(Debug)]
pub struct RollingBytes {
    buf: VecDeque<u8>,
    cap: usize,
}

impl RollingBytes {
    pub fn new(cap: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(cap.min(64 * 1024)),
            cap,
        }
    }

    pub fn extend(&mut self, chunk: &[u8]) {
        if self.cap == 0 {
            self.buf.clear();
            return;
        }
        if chunk.len() > self.cap {
            self.buf.clear();
            self.buf.extend(chunk[chunk.len() - self.cap..].iter().copied());
            self.pop_leading_continuation_bytes();
            return;
        }
        let total = self.buf.len() + chunk.len();
        if total > self.cap {
            let excess = total - self.cap;
            self.buf.drain(..excess);
            self.buf.extend(chunk.iter().copied());
            self.pop_leading_continuation_bytes();
        } else {
            self.buf.extend(chunk.iter().copied());
        }
    }

    // A trimmed head may start mid-character; drop at most 3 leading
    // continuation bytes (the tail of one split multi-byte char) so the
    // buffer decodes from a boundary without eating binary data.
    fn pop_leading_continuation_bytes(&mut self) {
        for _ in 0..3 {
            if self
                .buf
                .front()
                .is_some_and(|b| b & 0xC0 == 0x80)
            {
                self.buf.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn to_vec(&self) -> Vec<u8> {
        let (a, b) = self.buf.as_slices();
        let mut out = Vec::with_capacity(a.len() + b.len());
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        out
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_head_never_splits_a_character() {
        let mut s = "a".repeat(23_999);
        s.push('\u{251c}'); // 3 bytes
        s.push_str("bcdef");
        let out = truncate_head(&s, 24_000, "...[cut]");
        assert!(out.ends_with("...[cut]"));
        let body = out.strip_suffix("...[cut]").unwrap();
        assert!(body.is_char_boundary(body.len()));
        assert_eq!(body.len(), 23_999);
    }

    #[test]
    fn rolling_bytes_head_stays_on_char_boundary() {
        let mut rolling = RollingBytes::new(4);
        rolling.extend("aé".as_bytes()); // a + 2-byte e-acute = 3 bytes
        rolling.extend("é".as_bytes()); // -> 5 bytes, one byte trimmed
        let bytes = rolling.to_vec();
        let decoded = String::from_utf8_lossy(&bytes);
        assert!(!decoded.contains('\u{fffd}'), "unexpected: {decoded:?}");
    }

    #[test]
    fn rolling_bytes_eviction_strips_at_most_three_continuation_bytes() {
        let mut rolling = RollingBytes::new(6);
        rolling.extend(b"ab");
        // Eviction drains "ab"; the five leading continuation bytes that
        // follow are binary data, of which at most 3 may be dropped as the
        // tail of a split multi-byte character.
        rolling.extend(&[0x80, 0x80, 0x80, 0x80, 0x80, b'x']);
        assert_eq!(rolling.to_vec(), vec![0x80, 0x80, b'x']);
    }

    #[test]
    fn rolling_bytes_oversized_chunk_strips_at_most_three_continuation_bytes() {
        let mut rolling = RollingBytes::new(8);
        // Single chunk larger than cap: only the last 8 bytes are kept
        // ([0x80 x4, a, b, c, d]); at most 3 leading continuations drop.
        rolling.extend(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x80, b'a', b'b', b'c', b'd']);
        assert_eq!(rolling.to_vec(), vec![0x80, b'a', b'b', b'c', b'd']);
    }

    #[test]
    fn rolling_bytes_does_not_strip_continuation_bytes_without_eviction() {
        let mut rolling = RollingBytes::new(16);
        // Leading continuation byte 0x80 with total length <= cap: no eviction occurred.
        rolling.extend(&[0x80, b'o', b'k']);
        assert_eq!(rolling.to_vec(), vec![0x80, b'o', b'k']);
    }

    #[test]
    fn short_strings_are_not_annotated() {
        assert_eq!(truncate_head("hello", 100, "...[cut]"), "hello");
    }
}
