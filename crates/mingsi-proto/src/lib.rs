//! 音源协议的线格式层：帧、JSON-RPC 2.0 信封、错误码分类、业务数据结构。
//!
//! 依据 `docs/SOURCE_PLUGIN_PROTOCOL.md` 协议文档（核对日期 2026-11-04）实现，
//! 不含任何平台逻辑。宿主与插件双向复用本 crate。

pub mod error;
pub mod frame;
pub mod rpc;
pub mod types;

pub use error::SourceError;
pub use frame::{FrameError, FrameReader, FrameWriter, MAX_FRAME_BYTES};
pub use rpc::{
    ErrorKind, Id, Incoming, Notification, ParseError, Request, Response, RpcError, RpcErrorCode,
};
pub use types::*;
