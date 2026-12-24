use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Open,
    Lock,
    Intent,
    Capture,
    Seal,
    Place,
    Protect,
    Publish,
    Index,
    Recover,
    Export,
    Delete,
    Retire,
    Verify,
    Git,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    InvalidArgument,
    AlreadyExists,
    NotFound,
    UnknownStore,
    UnsupportedFormat,
    Busy,
    Conflict,
    Cancelled,
    Incomplete,
    Corrupt,
    MissingObject,
    PathRejected,
    DestinationNotEmpty,
    Io,
    Git,
    Sqlite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PublishStatus {
    Published,
    PublishedPendingPostProcess,
    Uncertain,
    NotPublished,
}

#[derive(Debug, Clone)]
pub struct HistoryError {
    pub code: ErrorCode,
    pub stage: Stage,
    pub target_id: Option<String>,
    pub retryable: bool,
    pub publish_status: PublishStatus,
    pub next_actions: Vec<String>,
    pub message: String,
}

impl HistoryError {
    pub fn new(
        code: ErrorCode,
        stage: Stage,
        message: impl Into<String>,
        retryable: bool,
        next_actions: &[&str],
    ) -> Self {
        Self {
            code,
            stage,
            target_id: None,
            retryable,
            publish_status: PublishStatus::NotPublished,
            next_actions: next_actions.iter().map(|s| (*s).to_string()).collect(),
            message: message.into(),
        }
    }

    pub fn with_target(mut self, id: impl Into<String>) -> Self {
        self.target_id = Some(id.into());
        self
    }

    pub fn with_publish_status(mut self, status: PublishStatus) -> Self {
        self.publish_status = status;
        self
    }

    pub fn io(stage: Stage, path: impl Into<PathBuf>, err: std::io::Error) -> Self {
        let path = path.into();
        Self::new(
            ErrorCode::Io,
            stage,
            format!("{} を扱えません: {err}", path.display()),
            true,
            &["再試行", "保存先の権限と空き容量を確認"],
        )
    }
}

impl fmt::Display for HistoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for HistoryError {}

pub type Result<T> = std::result::Result<T, HistoryError>;
