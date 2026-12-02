//! 本机曲库。
//!
//! 三层机制里的第二层(曲库设计 §3):**一首录音一行,多平台版本作为「来源」挂在下面;
//! 收藏 / 歌单 / 队列只引用本地行 ID**,所以换源、换账号、甚至某平台下架都不丢收藏。
//! 导入走完整快照语义:遍历到末页才一次性原子提交。
//!
//! - [`model`]  —— 领域类型与跨平台身份判定(标题 + 排序艺人名的归一化匹配键,外加版本互斥校验)。
//! - [`library`] —— SQLite 读写核心:`upsert_track` 去重入库,收藏 / 最近播放 / 歌单 / 队列 / 搜索,
//!   外加一份歌词缓存(`lyric` 表,按平台 + 平台曲目 ID 记账)。
//! - [`import`] —— 快照导入器 [`import::Importer`]:累积分页,末页才 [`import::Importer::commit`]。
//!
//! 持久化用 `rusqlite`(bundled)。一个 `Library` 持有一个连接;跨线程共享请自行
//! `Mutex<Library>`(rusqlite 的 `Connection` 非 `Sync`)。对外方法一律 `&self`。

pub mod error;
pub mod import;
pub mod library;
pub mod model;
pub mod schema;

pub use error::{LibraryError, Result};
pub use import::{CommitStats, Importer};
pub use library::{HISTORY_CAP, LYRIC_CAP, Library};
pub use model::{
    CachedLyric, HistoryEntry, Playlist, PlaylistId, Recording, RecordingId, SourceRef,
};
