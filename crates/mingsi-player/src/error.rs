//! 播放编排层的领域错误。

use thiserror::Error;

use mingsi_library::LibraryError;
use mingsi_proto::error::SourceError;

use crate::model::RecordingId;

/// 编排链路里任何一步可能出的错。音源与曲库的错误直接透传,另加几个编排独有的判定。
#[derive(Debug, Error)]
pub enum PlayerError {
    /// 音源调用失败(搜索 / 解析 / 歌词)。
    #[error(transparent)]
    Source(#[from] SourceError),
    /// 本地曲库读写失败。
    #[error(transparent)]
    Library(#[from] LibraryError),
    /// 这条录音在库里一个来源都没有,无从取流。
    #[error("录音 {0} 没有任何来源")]
    NoSource(RecordingId),
    /// 有来源,但每个都拿不到可播地址(未注册 / 不支持 / 空 URL)。
    #[error("录音 {0} 的所有可用来源都拿不到可播地址")]
    NoPlayableStream(RecordingId),
    /// 需要的音源没注册进编排器。
    #[error("音源 `{0}` 未注册")]
    SourceNotRegistered(String),
    /// 需要登录才能播(解析时命中 Login 类错误)。`reason` 抄的是音源原话:只报「需要登录」
    /// 分不出是压根没登录过还是票已作废。
    #[error("音源 `{source_id}` 需要登录后才能播放: {reason}")]
    NeedsLogin { source_id: String, reason: String },
    /// 队列为空却要求播放。
    #[error("队列为空")]
    QueueEmpty,
    /// 队列操作给了一个不存在的下标。
    #[error("队列下标 {0} 越界")]
    QueueIndexOutOfBounds(usize),
    /// 当前没有正在播放的曲目却要求取状态 / 歌词。
    #[error("当前没有正在播放的曲目")]
    NothingPlaying,
}

pub type Result<T> = std::result::Result<T, PlayerError>;
