use std::collections::VecDeque;

/// Fixed-capacity ring buffer for per-service logs.
/// Capacity is exactly 1 MiB per service.
pub const RINGBUF_CAPACITY: usize = 1024 * 1024;

#[derive(Debug)]
pub struct RingBuffer {
    buf: Box<[u8]>,
    /// Index of the oldest byte.
    start: usize,
    /// Number of valid bytes.
    len: usize,
}

impl RingBuffer {
    pub fn new() -> Self {
        Self::with_capacity(RINGBUF_CAPACITY)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        assert!(capacity > 0, "ring buffer capacity must be > 0");
        Self {
            buf: vec![0u8; capacity].into_boxed_slice(),
            start: 0,
            len: 0,
        }
    }

    pub fn capacity(&self) -> usize {
        self.buf.len()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Push bytes into the buffer. Oldest bytes are overwritten when full.
    pub fn push_bytes(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let cap = self.buf.len();
        // If input is larger than capacity, keep only the tail.
        let (data, overflow_old) = if data.len() >= cap {
            (&data[data.len() - cap..], true)
        } else {
            (data, false)
        };

        if overflow_old {
            self.buf.copy_from_slice(data);
            self.start = 0;
            self.len = cap;
            return;
        }

        let free = cap - self.len;
        if data.len() > free {
            let drop = data.len() - free;
            self.start = (self.start + drop) % cap;
            self.len -= drop;
        }

        let write_pos = (self.start + self.len) % cap;
        let first = (cap - write_pos).min(data.len());
        self.buf[write_pos..write_pos + first].copy_from_slice(&data[..first]);
        let rest = data.len() - first;
        if rest > 0 {
            self.buf[0..rest].copy_from_slice(&data[first..]);
        }
        self.len += data.len();
        debug_assert!(self.len <= cap);
    }

    /// Return the whole buffer contents in logical order.
    pub fn to_vec(&self) -> Vec<u8> {
        let mut out = vec![0u8; self.len];
        let cap = self.buf.len();
        let first = (cap - self.start).min(self.len);
        out[..first].copy_from_slice(&self.buf[self.start..self.start + first]);
        let rest = self.len - first;
        if rest > 0 {
            out[first..].copy_from_slice(&self.buf[0..rest]);
        }
        out
    }

    /// Return the last `max_lines` lines as UTF-8-lossy strings.
    pub fn tail_lines(&self, max_lines: usize) -> Vec<String> {
        if max_lines == 0 || self.len == 0 {
            return Vec::new();
        }
        let data = self.to_vec();
        // Split on \n, keep line content without trailing \n/\r.
        let mut lines: VecDeque<String> = VecDeque::new();
        for raw in data.split(|b| *b == b'\n') {
            let mut line = raw;
            if line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            // Skip a single trailing empty fragment caused by final newline.
            // (Handled after loop.)
            lines.push_back(String::from_utf8_lossy(line).into_owned());
            if lines.len() > max_lines + 1 {
                lines.pop_front();
            }
        }
        // If buffer ends with newline, split() yields a trailing empty element; drop it.
        if data.last() == Some(&b'\n') {
            if let Some(last) = lines.back() {
                if last.is_empty() {
                    lines.pop_back();
                }
            }
        }
        while lines.len() > max_lines {
            lines.pop_front();
        }
        lines.into_iter().collect()
    }
}

impl Default for RingBuffer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_is_one_mib() {
        let rb = RingBuffer::new();
        assert_eq!(rb.capacity(), 1024 * 1024);
    }

    #[test]
    fn push_and_read_back() {
        let mut rb = RingBuffer::with_capacity(8);
        rb.push_bytes(b"hello");
        assert_eq!(rb.to_vec(), b"hello");
        rb.push_bytes(b" world");
        // "hello world" (11 bytes), capacity 8 => keeps last 8: "lo world"
        assert_eq!(rb.to_vec(), b"lo world");
    }

    #[test]
    fn overwrite_keeps_tail() {
        let mut rb = RingBuffer::with_capacity(5);
        rb.push_bytes(b"abcde");
        assert_eq!(rb.to_vec(), b"abcde");
        rb.push_bytes(b"fg");
        assert_eq!(rb.to_vec(), b"cdefg");
    }

    #[test]
    fn large_input_keeps_only_tail() {
        let mut rb = RingBuffer::with_capacity(4);
        rb.push_bytes(b"0123456789");
        assert_eq!(rb.to_vec(), b"6789");
    }

    #[test]
    fn tail_lines_returns_last_n() {
        let mut rb = RingBuffer::with_capacity(1024);
        rb.push_bytes(b"line1\nline2\nline3\nline4\n");
        let lines = rb.tail_lines(2);
        assert_eq!(lines, vec!["line3".to_string(), "line4".to_string()]);
    }

    #[test]
    fn tail_lines_handles_partial_last_line() {
        let mut rb = RingBuffer::with_capacity(1024);
        rb.push_bytes(b"a\nb\npartial");
        let lines = rb.tail_lines(2);
        assert_eq!(lines, vec!["b".to_string(), "partial".to_string()]);
    }

    #[test]
    fn wraparound_preserves_order() {
        let mut rb = RingBuffer::with_capacity(6);
        rb.push_bytes(b"1234");
        rb.push_bytes(b"56");
        assert_eq!(rb.to_vec(), b"123456");
        rb.push_bytes(b"78");
        assert_eq!(rb.to_vec(), b"345678");
        rb.push_bytes(b"9");
        assert_eq!(rb.to_vec(), b"456789");
    }
}
