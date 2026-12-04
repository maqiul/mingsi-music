//! 华为音乐音源插件。
//!
//! 这个 crate 把上游交付的 huawei 插件身份(`descriptor.json` + `source.json`)移植成
//! 一个可独立运行的 Rust 音源插件二进制:实现 [`mingsi_plugin::source::Source`] 的
//! 搜索 / 取流 / 歌词 + 登录 / 收藏 / 歌单 / 历史,直连华为音乐生产接口,
//! 插件身份由宿主在握手时分配的 `assignedId` 确定。
//!
//! 接口形态取自 `docs/API_CONTRACT.md`,并逐项对齐了参考实现的真实解析逻辑
//! (`internal/huawei/{client,library,playback,collections,auth,source_adapter,hmrc}.go`):
//! - 业务域 `https://api-drcn.music.dbankcloud.cn`,`POST` + JSON(个别详情走 `GET`),成功要求
//!   HTTP 2xx 且 `result.resultCode == "000000"`;顶层出现非空 `error` 亦按失败处理。
//! - 请求带 `Authorization: Digest username=app-music-baseline, nonce, created[, token]`。
//!   搜索与收录歌单详情匿名可用;**取流不强制带票**——实测不带 token 照样 `000000`,
//!   却只下发 `auditionTime=30000` 那 30 秒试听,`qualityType=3` 则回 `142400`(只让 VIP 取)。
//!   收藏、歌单列表、历史要音乐会话 token;token 来自 [`HuaweiSource::auth_login`]
//!   的 OAuth/PKCE 流程,由宿主会话存储持久化。
//! - 登录链路:`hms://redirect_uri` 回调 → 授权码换账号 `access_token` →
//!   `userinfo/loginex` 换音乐会话 → 一次收藏读请求验证会话可用。
//! - **票的真实寿命是账号票那一小时,不是 loginEx 报的七天**:账号票一过,业务端点
//!   一律回 `990000`,`loginEx` 回 `990006`。拿 `refresh_token` 换新账号票那一路平台
//!   硬要 `client_secret`(实测 400 + error 1101),公开客户端没带着它——到点只能重登。
//! - 字段归一:`contentID|contentId|songCode`、`contentName|songName`、`artistNamePairs`、
//!   `albumNamePair`、`picture.{big,middle,small}ImgURL`、`duration`(秒,常为字符串);
//!   `contentExInfo` 是二次编码 JSON 字符串,数字多为字符串,缺失/畸形一律视为未知不默认 0。
//! - **歌词没有独立端点**:地址随取流响应下发(`lyrics.wordByWordLyric` 逐字 `.hmrc` /
//!   `lineByLineLyric` 普通 LRC / 顶层 `lyricAddress` / 内联文本),因此 [`api::HuaweiApi::lyric`]
//!   内部会先发一次取流请求。
//! - 音频/封面/歌词地址必须通过 HTTPS + 域名白名单校验才允许离开本 crate。
//!
//! 与上游 descriptor 的对应关系:
//! - `name` / `shortName` / `accent` / `resourceDomains` / `maxPageSize` / `loginKinds` /
//!   能力位逐项忠实复刻,`requiredHostServices` 是 `session + webview + log`。
//! - 上游 `collections` 是 `{kind,name}` 对象数组;本协议的 [`Capabilities`](mingsi_proto::types::Capabilities)
//!   把 collections 简化成 `Vec<CollectionKind>`(只留 kind),因此这里不携带逐集合中文名。
//!
//! 设计分层:
//! - [`api::Http`] 抽象网络访问;真实实现 [`api::MinreqHttp`] 走 minreq + 系统 TLS,测试用匿名样本
//!   夹具实现同一 trait,整条链路可离线验证(契约 §8:真实响应是私有材料,禁止进单测)。
//! - [`mapping`] 是纯函数层,把响应 JSON 映射成协议类型;字段缺失容忍、多余字段忽略,单独可测。
//! - [`session`] 收音乐会话与宿主存储形态(导出/导入 + 脱敏 Debug),[`auth`] 是一次登录尝试的
//!   PKCE 状态机(授权 URL、回调校验、一次性兑换)。
//! - [`hmrc`] 解析华为自成的逐字时间轴格式,产出协议统一的 [`LyricLine`](mingsi_proto::types::LyricLine)。
//! - LRC 解析与译文对齐复用 `mingsi-lyrics`,不在本 crate 重造时间轴。
//!
//! ⚠️ 字段与流程已对齐参考实现;取流与登录的**失败码**已拿只读探针对着生产服务实测过
//! (就是上面那两条),但完整播放链路到底下发了哪些字段、免登录能取到哪些曲目,
//! 仍需在联网环境用真实响应回归。
//!
//! 播放地址(`resolve` 的返回)与音乐 token 只在线传给宿主,绝不落库、不进日志(协议 §6.2)。

pub mod api;
pub mod auth;
pub mod hmrc;
pub mod mapping;
pub mod session;
pub mod source;

pub use api::{API_BASE, Http, HuaweiApi, MinreqHttp};
pub use auth::Attempt;
pub use hmrc::parse_hmrc;
pub use session::{Session, SessionStore};
pub use source::HuaweiSource;

use std::sync::Arc;

/// 便捷构造:用业务域 base URL 起一个 [`HuaweiSource`],交给
/// [`serve_stdio`](mingsi_plugin::sdk::serve_stdio) 即可作为插件进程运行。
///
/// 会话不来自环境变量:进程起来后由 `on_ready` 从宿主会话存储读回。
///
/// ```no_run
/// use mingsi_source_huawei::{build, API_BASE};
///
/// let source = build(API_BASE);
/// mingsi_plugin::sdk::serve_stdio(std::sync::Arc::new(source)).unwrap();
/// ```
pub fn build(base_url: &str) -> HuaweiSource {
    HuaweiSource::with_base_store(MinreqHttp::new(), base_url, Arc::new(SessionStore::new()))
}

/// 从环境变量装配:`HUAWEI_MUSIC_API_BASE` 可把业务域指向镜像/代理,缺省生产域。
/// 音乐会话不再来自环境变量——进程起来后由 `on_ready` 从宿主读回。
pub fn build_from_env() -> HuaweiSource {
    let base = std::env::var("HUAWEI_MUSIC_API_BASE").unwrap_or_else(|_| API_BASE.to_string());
    let acceptance = std::env::var("MINGSI_HUAWEI_ACCEPTANCE").as_deref() == Ok("1");
    build(&base)
        .with_acceptance(acceptance)
        .with_await_ready(true)
}
