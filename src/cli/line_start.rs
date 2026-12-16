use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn ends_a_line(byte: &u8) -> bool {
    matches!(byte, b'\n' | b'\r')
}

pub(super) trait LineAware: Write {
    fn at_line_start(&self) -> bool;
}

impl LineAware for Vec<u8> {
    fn at_line_start(&self) -> bool {
        self.last().is_none_or(ends_a_line)
    }
}

pub(super) struct LineTracked<W> {
    inner: W,
    at_line_start: Arc<AtomicBool>,
}

impl<W: Write> LineTracked<W> {
    pub(super) fn new(inner: W) -> Self {
        Self { inner, at_line_start: Arc::new(AtomicBool::new(true)) }
    }

    pub(super) fn sharing<V: Write>(&self, inner: V) -> LineTracked<V> {
        LineTracked { inner, at_line_start: self.at_line_start.clone() }
    }
}

impl<W: Write> Write for LineTracked<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buf)?;
        if let Some(last) = buf[..written].last() {
            self.at_line_start.store(ends_a_line(last), Ordering::Relaxed);
        }
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl<W: Write> LineAware for LineTracked<W> {
    fn at_line_start(&self) -> bool {
        self.at_line_start.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_start_follows_the_last_byte_written_through_any_sharing_writer() {
        let out = LineTracked::new(Vec::new());
        let mut other = out.sharing(Vec::new());
        let mut out = out;
        assert!(out.at_line_start(), "a fresh terminal starts at a line start");
        out.write_all(b"streamed").unwrap();
        assert!(!out.at_line_start(), "text without a newline leaves the line open");
        assert!(!other.at_line_start(), "the sharing writer sees the same line");
        other.write_all(b"note\n").unwrap();
        assert!(out.at_line_start(), "a newline through the other writer closes the line");
        out.write_all(b"").unwrap();
        assert!(out.at_line_start(), "an empty write changes nothing");
        out.write_all(b"draft\x08 \x08\r").unwrap();
        assert!(out.at_line_start(), "a carriage return puts the cursor at a line start");
    }

    #[test]
    fn a_buffer_is_at_a_line_start_when_empty_or_ending_in_a_newline() {
        for (bytes, expected) in [(&b""[..], true), (b"a\n", true), (b"a\r", true), (b"a", false)] {
            assert_eq!(bytes.to_vec().at_line_start(), expected, "{bytes:?}");
        }
    }
}
