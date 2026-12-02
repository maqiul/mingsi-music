//! 播放编排层。
//!
//! 三层机制之上的「导演」:把
//! - [`mingsi_plugin`] 的音源客户端(搜索 / 解析 / 歌词),
//! - [`mingsi_library`] 的队列与收藏(录音行 ID、多平台来源),
//! - [`mingsi_lyrics`] 的歌词时间轴(行级 / 字级同步)
//!
//! 串成一条 **搜索 → 取流 → 播放** 的完整链路,对外只暴露 [`Player`] 一台状态机。
//!
//! 设计上刻意做了两处抽象,使本 crate 无需真实子进程与音频设备即可编译、离线单测:
//! - [`PlayableSource`]:音源能力子集,[`mingsi_plugin::PluginClient`] 已 blanket 实现,
//!   宿主也可自行实现(内存假源 / 本地文件源皆可)。
//! - [`AudioSink`]:音频输出,[`NullSink`] 为无头实现;真实接入用 `rodio` / `cpal` 包一层。
//!
//! ```no_run
//! use std::sync::Arc;
//! use mingsi_library::Library;
//! use mingsi_player::{Player, PlayableSource, SourceError, Page, Track};
//!
//! # struct Mem;
//! # impl PlayableSource for Mem {
//! #   fn id(&self)->&str{"mem"} fn supports(&self,_:&str)->bool{true}
//! #   fn search(&self,_q:&str,_c:&str,_l:u32)->Result<Page<Track>,SourceError>{unimplemented!()}
//! #   fn resolve(&self,_t:&Track,_q:&str)->Result<mingsi_proto::types::Playback,SourceError>{unimplemented!()}
//! #   fn lyrics(&self,_i:&str)->Result<Vec<mingsi_proto::types::LyricLine>,SourceError>{unimplemented!()}
//! # }
//! let mut player = Player::new(Library::open_in_memory().unwrap());
//! player.register_source(Arc::new(Mem));
//! let _ = player.search("mem", "周杰伦", 20); // 拿到结果后 play_track / set_queue 起播
//! ```

pub mod error;
pub mod model;
pub mod player;
pub mod sink;
pub mod source;

pub use error::{PlayerError, Result};
pub use model::{NowPlaying, PlayMode, QueueEntry};
pub use player::Player;
pub use sink::{AudioSink, NullSink, SinkState, StreamTarget};
pub use source::{PlayableSource, SourceRegistry};

// 宿主常用的上游类型,集中再导出一处即可。
pub use mingsi_library::{PlaylistId, RecordingId};
pub use mingsi_lyrics::Lyrics;
pub use mingsi_lyrics::timing::Progress;
pub use mingsi_proto::error::SourceError;
pub use mingsi_proto::types::{Access, LyricLine, Page, Playback, Track};
