use std::fmt::{self, Display};
use thiserror::Error;

#[derive(Debug, Clone)]
pub struct Exception {
    pub name: String,
    pub message: String,
    pub stack: String,
    /// JS 抛出的原值在运行时里的编号（见 `RuntimeState::keep_thrown`）。宿主函数把这个错误
    /// 原样返回时，按编号取回原值重新抛出，JS 侧的 `instanceof`、自定义字段都还在。
    pub(crate) thrown: Option<u64>,
}

impl Display for Exception {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.name.is_empty(), self.message.is_empty()) {
            (false, false) => write!(f, "{}: {}", self.name, self.message)?,
            (true, false) => write!(f, "{}", self.message)?,
            _ => write!(f, "{}", self.name)?,
        }
        if !self.stack.is_empty() {
            write!(f, "\n{}", self.stack)?;
        }
        Ok(())
    }
}

#[derive(Error, Debug)]
pub enum Error {
    #[error("execution interrupted")]
    Interrupted,
    #[error("{0}")]
    Exception(Exception),
    #[error("type mismatch: expected {expected}, got tag {got}")]
    Type { expected: &'static str, got: i32 },
    #[error("string contains an interior NUL byte")]
    NulString,
    #[error("{0} returned null")]
    Null(&'static str),
    #[error("{0}")]
    Argument(&'static str),
}
