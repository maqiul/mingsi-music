//! 领域错误。把 rusqlite / 校验错误收敛成上层可决策的类型。

use thiserror::Error;

#[derive(Debug, Error)]
pub enum LibraryError {
    #[error("数据库错误: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("序列化错误: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Invalid(String),
    /// 快照导入未到末页就 commit:必须走完遍历才能提交。
    #[error("导入尚未到达末页,不能提交快照")]
    ImportNotFinished,
    #[error("歌单 {0} 不存在")]
    NoSuchPlaylist(i64),
    #[error("录音 {0} 不存在")]
    NoSuchRecording(i64),
}

pub type Result<T> = std::result::Result<T, LibraryError>;
