use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub const fn merge(self, other: Span) -> Span {
        let start = if self.start < other.start {
            self.start
        } else {
            other.start
        };
        let end = if self.end > other.end {
            self.end
        } else {
            other.end
        };
        Span { start, end }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spanned<T> {
    pub node: T,
    pub span: Span,
}

impl<T> Spanned<T> {
    pub const fn new(node: T, span: Span) -> Self {
        Self { node, span }
    }

    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Spanned<U> {
        Spanned {
            node: f(self.node),
            span: self.span,
        }
    }
}

/// Precomputed line-start table for fast byte-offset ↔ line/column conversions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineIndex {
    line_starts: Vec<usize>,
}

impl LineIndex {
    pub fn new(source: &str) -> Self {
        let mut line_starts = vec![0];
        for (idx, byte) in source.bytes().enumerate() {
            if byte == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self { line_starts }
    }

    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    /// Converts a byte offset into a 0-based `(line, char_col)` pair (clamped to `source`).
    pub fn line_col_utf8(&self, source: &str, offset: usize) -> (u32, u32) {
        let clamped = source.floor_char_boundary(offset.min(source.len()));
        let line = match self.line_starts.binary_search(&clamped) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let line_start = self.line_starts[line];
        let col = source[line_start..clamped].chars().count();
        (line as u32, col as u32)
    }

    /// Converts a byte offset into a 0-based `(line, utf16_col)` pair matching LSP `Position`.
    pub fn line_col_utf16(&self, source: &str, offset: usize) -> (u32, u32) {
        let clamped = source.floor_char_boundary(offset.min(source.len()));
        let line = match self.line_starts.binary_search(&clamped) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let line_start = self.line_starts[line];
        let col: usize = source[line_start..clamped]
            .chars()
            .map(char::len_utf16)
            .sum();
        (line as u32, col as u32)
    }

    /// Converts a 0-based `(line, utf16_col)` LSP `Position` into a byte offset in `source`.
    pub fn offset_from_utf16(&self, source: &str, line: u32, col_utf16: u32) -> usize {
        let line_idx = line as usize;
        let Some(&line_start) = self.line_starts.get(line_idx) else {
            return source.len();
        };
        let line_end = self
            .line_starts
            .get(line_idx + 1)
            .copied()
            .unwrap_or(source.len());
        let line_text = &source[line_start..line_end];
        let target = col_utf16 as usize;
        let mut seen = 0usize;
        for (rel_byte, ch) in line_text.char_indices() {
            if seen >= target || ch == '\n' || ch == '\r' {
                return line_start + rel_byte;
            }
            seen += ch.len_utf16();
        }
        line_end
    }
}
