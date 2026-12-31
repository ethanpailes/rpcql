pub use rpcql_core::LineIndex;
use rpcql_core::Span;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub span: Span,
    pub message: String,
    pub notes: Vec<String>,
    /// Module path where this diagnostic occurred (`None` or empty `vec![]` for the entry file).
    pub module: Option<Vec<String>>,
}

impl Diagnostic {
    pub fn error(span: Span, message: impl Into<String>) -> Self {
        Self {
            span,
            message: message.into(),
            notes: Vec::new(),
            module: None,
        }
    }

    pub fn with_module(mut self, module: Vec<String>) -> Self {
        if !module.is_empty() {
            self.module = Some(module);
        }
        self
    }

    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    /// Formats the diagnostic with 1-based line and column numbers against `source`.
    pub fn format(&self, source: &str) -> String {
        let mut out = if let Some(module) = &self.module {
            let mod_path = module.join("::");
            format!("error in module `{mod_path}`: {}", self.message)
        } else {
            let (line, col) = byte_offset_to_line_col(source, self.span.start);
            format!("error:{line}:{col}: {}", self.message)
        };
        for note in &self.notes {
            out.push_str(&format!("\n  note: {note}"));
        }
        out
    }

    /// Formats the diagnostic using the source text of whichever file `self` belongs to.
    pub fn format_in_file(&self, file_label: &str, file_source: &str) -> String {
        let (line, col) = byte_offset_to_line_col(file_source, self.span.start);
        let mut out = format!("{file_label}:{line}:{col}: error: {}", self.message);
        for note in &self.notes {
            out.push_str(&format!("\n  note: {note}"));
        }
        out
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "error ({}..{}): {}",
            self.span.start, self.span.end, self.message
        )
    }
}

impl std::error::Error for Diagnostic {}

pub type CompileResult<T> = Result<T, Vec<Diagnostic>>;

pub fn byte_offset_to_line_col(source: &str, offset: usize) -> (usize, usize) {
    let (line, col) = LineIndex::new(source).line_col_utf8(source, offset);
    (line as usize + 1, col as usize + 1)
}
