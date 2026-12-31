use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeError {
    UnknownQuery(String),
    WrongArgumentCount { expected: usize, found: usize },
    NegativeLimit(i64),
    NegativeOffset(i64),
    StepBudgetExceeded(usize),
    CallDepthExceeded(usize),
    AstNodeBudgetExceeded(usize),
    ArenaBudgetExceeded(usize),
    QueryBudgetExceeded(usize),
    DivisionByZero,
    NonExhaustiveMatch,
    HostError(String),
    AssertionFailed(String),
    InternalTypeError(String),
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownQuery(name) => write!(f, "unknown query `{name}`"),
            Self::WrongArgumentCount { expected, found } => {
                write!(f, "expected {expected} argument(s), found {found}")
            }
            Self::NegativeLimit(n) => write!(f, "`limit` must be non-negative, got {n}"),
            Self::NegativeOffset(n) => write!(f, "`offset` must be non-negative, got {n}"),
            Self::StepBudgetExceeded(max) => {
                write!(f, "script step budget exceeded (limit: {max})")
            }
            Self::CallDepthExceeded(max) => {
                write!(f, "script recursion depth exceeded (limit: {max})")
            }
            Self::AstNodeBudgetExceeded(max) => {
                write!(f, "query AST node budget exceeded (limit: {max})")
            }
            Self::ArenaBudgetExceeded(max) => {
                write!(f, "script pointer arena budget exceeded (limit: {max})")
            }
            Self::QueryBudgetExceeded(max) => {
                write!(f, "query count budget exceeded (limit: {max})")
            }
            Self::DivisionByZero => write!(f, "division by zero"),
            Self::NonExhaustiveMatch => write!(f, "no match arm matched (internal error)"),
            Self::HostError(msg) => write!(f, "host runtime error: {msg}"),
            Self::AssertionFailed(msg) => write!(f, "assertion failed: {msg}"),
            Self::InternalTypeError(msg) => write!(f, "internal interpreter type error: {msg}"),
        }
    }
}

impl std::error::Error for RuntimeError {}
