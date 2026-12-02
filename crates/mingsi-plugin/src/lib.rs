//! 音源插件协议 v1 的双端实现。
//!
//! 分两侧，共用同一套帧与 RPC 机器（[`mingsi_proto`]）：
//!
//! - [`client`]：宿主侧。拉起子进程、握手、按能力调用 `source.*`，
//!   并把 `host.*` 反向服务回插件。
//! - [`sdk`] + [`source`]：插件侧。实现 [`source::Source`]，调 [`sdk::serve_stdio`]。
//! - [`transport`]：两侧共用的双向 JSON-RPC 连接（读循环/写队列/请求匹配分离）。
//! - [`manifest`]：`source.json` 清单解析与路径安全校验。
//!
//! 两侧都在本进程内起真实线程，因此可以在单元测试里把「宿主 + 插件」
//! 用一对 `os_pipe` 直接连起来跑完整握手，而不需要编译子进程。

pub mod client;
pub mod manifest;
pub mod sdk;
pub mod source;
pub mod transport;

pub use client::{
    ClientError, HOST_VERSION, PluginClient, SESSION_KEYS, SESSION_TOTAL_BYTES, SESSION_VALUE_BYTES,
};
pub use manifest::{
    DESCRIPTOR_CACHE_NAME, MANIFEST_NAME, Manifest, ManifestError, ResolvedCommand,
};
pub use sdk::{PluginDispatcher, serve_stdio};
pub use source::{Call, HostServices, Source};
pub use transport::{CancellationToken, Connection, DEFAULT_TIMEOUT, Dispatcher, TransportError};
