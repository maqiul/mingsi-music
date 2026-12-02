//! 音源协议的业务数据结构（协议文档 §8 线格式）。

use std::fmt;

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;
pub const DESCRIPTOR_SCHEMA_VERSION: u32 = 1;

/// 协议方法名。宿主与插件共用一份常量，避免两边各拼一遍字符串。
pub mod method {
    pub const INITIALIZE: &str = "initialize";
    pub const INITIALIZED: &str = "initialized";
    pub const SHUTDOWN: &str = "shutdown";
    pub const CANCEL_REQUEST: &str = "$/cancelRequest";
    pub const PROGRESS: &str = "$/progress";

    pub const AUTH_STATUS: &str = "source.auth.status";
    pub const AUTH_VERIFY: &str = "source.auth.verify";
    pub const AUTH_LOGIN: &str = "source.auth.login";
    pub const AUTH_LOGOUT: &str = "source.auth.logout";
    pub const AUTH_PERSIST_SESSION: &str = "source.auth.persistSession";

    pub const LIBRARY_IMPORT: &str = "source.library.import";
    pub const LIBRARY_RESOLVE: &str = "source.library.resolve";

    pub const CATALOG_SEARCH: &str = "source.catalog.search";
    pub const CATALOG_PLAYLISTS: &str = "source.catalog.playlists";
    pub const CATALOG_PLAYLIST_DETAIL: &str = "source.catalog.playlistDetail";
    pub const CATALOG_ALBUM_DETAIL: &str = "source.catalog.albumDetail";
    pub const CATALOG_ARTIST_DETAIL: &str = "source.catalog.artistDetail";
    pub const CATALOG_DISCOVER: &str = "source.catalog.discover";
    pub const CATALOG_HISTORY: &str = "source.catalog.history";

    pub const LYRICS_GET: &str = "source.lyrics.get";

    pub const MANAGE_REPORT_HISTORY: &str = "source.manage.reportHistory";
    pub const MANAGE_UPDATE_PLAYLIST_DESC: &str = "source.manage.updatePlaylistDescription";
    pub const MANAGE_DELETE_PLAYLIST: &str = "source.manage.deletePlaylist";

    pub const HOST_SESSION_GET: &str = "host.session.get";
    pub const HOST_SESSION_SET: &str = "host.session.set";
    pub const HOST_SESSION_DELETE: &str = "host.session.delete";
    pub const HOST_SESSION_LIST: &str = "host.session.list";
    pub const HOST_WEBVIEW_OPEN: &str = "host.webview.open";
    pub const HOST_WEBVIEW_CLOSE: &str = "host.webview.close";
    pub const HOST_LOG: &str = "host.log";
}

/// 宿主在 initialize 中宣告的服务组。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HostService {
    Session,
    Webview,
    Log,
}

// ---------------------------------------------------------------------------
// 曲目
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Artist {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_url: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Album {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_url: Option<String>,
}

/// 版本标记。协议文档明确没有 `remaster` 布尔字段，只有 `edition` 字符串承载重制信息。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackVersion {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remix: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acoustic: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instrumental: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub demo: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edition: Option<String>,
}

impl TrackVersion {
    /// 两个版本标记是否互斥。现场版与录音室版不该合并成同一行。
    pub fn conflicts_with(&self, other: &TrackVersion) -> bool {
        for (a, b) in [
            (self.live, other.live),
            (self.remix, other.remix),
            (self.acoustic, other.acoustic),
            (self.instrumental, other.instrumental),
            (self.cover, other.cover),
            (self.demo, other.demo),
        ] {
            if a.unwrap_or(false) != b.unwrap_or(false) {
                return true;
            }
        }
        match (&self.edition, &other.edition) {
            (Some(x), Some(y)) => !x.trim().eq_ignore_ascii_case(y.trim()),
            _ => false,
        }
    }
}

/// 平台侧曲目。`source` 由宿主按插件身份重写，插件仍应填对。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Track {
    #[serde(default)]
    pub source: String,
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artists: Vec<Artist>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<Album>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_url: Option<String>,
    /// 单位是秒（可带小数）。协议明确没有 durationMs 字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<TrackVersion>,
}

// ---------------------------------------------------------------------------
// 播放
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    #[default]
    Unknown,
    /// 完整可播
    Full,
    /// 试听片段
    Preview,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccessLevel {
    #[default]
    Anonymous,
    Login,
    Member,
}

/// 播放解析结果。
///
/// **`url` 是带签名的临时地址，只能在内存里传给播放器，绝不写进本地库、队列或日志。**
/// 因此这里手写 `Debug` 做脱敏，防止 `{playback:?}` 之类的写法把地址漏进 stderr。
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Playback {
    pub url: String,
    #[serde(default)]
    pub quality: String,
    #[serde(default)]
    pub access: Access,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lyric_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lyric_text: Option<String>,
}

impl fmt::Debug for Playback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Playback")
            .field("url", &"<redacted>")
            .field("quality", &self.quality)
            .field("access", &self.access)
            .field("duration_seconds", &self.duration_seconds)
            .field("lyric_url", &self.lyric_url.as_ref().map(|_| "<redacted>"))
            .field("lyric_text", &self.lyric_text.as_ref().map(|_| "<omitted>"))
            .finish()
    }
}

impl Playback {
    /// 只保留可持久化字段，用于诊断日志。
    pub fn redacted_summary(&self) -> String {
        format!(
            "quality={} access={:?} duration={:?}",
            self.quality, self.access, self.duration_seconds
        )
    }
}

// ---------------------------------------------------------------------------
// 分页与引用
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Page<T> {
    pub items: Vec<T>,
    /// 有后续页必须给不同的非空 cursor；末页为空或省略。
    #[serde(default)]
    pub next_cursor: String,
    #[serde(default)]
    pub has_more: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlaylistKind {
    #[default]
    Owned,
    Favorite,
    Chart,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Playlist {
    #[serde(default)]
    pub source: String,
    pub id: String,
    #[serde(default)]
    pub kind: PlaylistKind,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_count: Option<u32>,
}

/// 指向平台实体的引用。`kind` 区分 playlist / album / artist / track。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntityRef {
    #[serde(default)]
    pub source: String,
    pub kind: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playlist_kind: Option<PlaylistKind>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistDetail {
    pub playlist: Playlist,
    #[serde(default)]
    pub tracks: Vec<Track>,
    #[serde(default)]
    pub next_cursor: String,
    #[serde(default)]
    pub has_more: bool,
    /// true 表示平台只给有限列表、无法翻页
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub access: AccessLevel,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumDetail {
    pub album: Album,
    #[serde(default)]
    pub tracks: Vec<Track>,
    /// 页头那一行灰字:平台上这里给的是歌手名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// 平台标的曲目总数。可能大于本页 `tracks.len()`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_count: Option<u32>,
    #[serde(default)]
    pub next_cursor: String,
    #[serde(default)]
    pub has_more: bool,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub access: AccessLevel,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistDetail {
    pub artist: Artist,
    #[serde(default)]
    pub tracks: Vec<Track>,
    /// 页头那一行灰字:平台上这里给的是流派。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// 平台标的代表作总数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_count: Option<u32>,
    #[serde(default)]
    pub albums: Vec<Album>,
    #[serde(default)]
    pub next_tracks_cursor: String,
    #[serde(default)]
    pub next_albums_cursor: String,
    #[serde(default)]
    pub has_more_tracks: bool,
    #[serde(default)]
    pub has_more_albums: bool,
    #[serde(default)]
    pub truncated: bool,
}

// ---------------------------------------------------------------------------
// 发现页
// ---------------------------------------------------------------------------

/// 一栏卡片的种类。宿主拿它选排版:方形封面还是圆形象征,点开是起播还是进详情。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiscoverKind {
    /// 曲目:点开直接建队起播。
    #[default]
    Tracks,
    Albums,
    Artists,
    /// 平台歌单。
    Playlists,
    /// 榜单。点开走 `playlist_detail` + `playlistKind = chart`。
    Charts,
}

/// 发现页里的一张卡片。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverCard {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_url: Option<String>,
    /// 点开指向的实体。`kind` 取 track / album / artist / playlist,榜单写 playlist 并带
    /// `playlistKind = chart` —— 宿主的路由只认档位,不为榜单再开一种实体。
    #[serde(default)]
    pub target: EntityRef,
    /// 曲目卡带上完整 Track,省一次反查才能当场起播。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<Track>,
    /// 歌单 / 榜单 / 专辑卡的条目数,卡片上那行「N 首」。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_count: Option<u32>,
}

/// 发现页的一栏:一个标题加一排同类卡片。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverSection {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub kind: DiscoverKind,
    #[serde(default)]
    pub cards: Vec<DiscoverCard>,
}

/// 发现页整页。平台一次给全栏,所以分页能力留着但不强求。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverPage {
    #[serde(default)]
    pub sections: Vec<DiscoverSection>,
    #[serde(default)]
    pub next_cursor: String,
    #[serde(default)]
    pub has_more: bool,
}

// ---------------------------------------------------------------------------
// 导入
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CollectionKind {
    #[default]
    Favorites,
    Playlist,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionRef {
    #[serde(default)]
    pub kind: CollectionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playlist_kind: Option<PlaylistKind>,
}

/// 导入分页结果。
///
/// 两份上游文档给的字段名不一致：`PLUGIN_GUIDE.md` §6.6 写 camelCase，
/// 而 `SOURCE_PLUGIN_PROTOCOL.md` §8 记录 Go SDK 实际序列化出的是大写开头的
/// `{"Tracks":[],"Next":"","Partial":false,"RemoteDeleted":false}`（Go 默认字段名）。
/// 这里出包用 camelCase、入包两种都收，避免和真实插件对接时静默丢字段。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportPage {
    #[serde(alias = "Tracks", default)]
    pub tracks: Vec<Track>,
    /// 非空表示还有下一页；空表示遍历结束。
    #[serde(alias = "Next", rename = "nextCursor", default)]
    pub next_cursor: String,
    /// 这页可用但平台还有数据没给到。
    #[serde(alias = "Partial", default)]
    pub partial: bool,
    /// 只允许在正常结束的末页、且确认远端真的删除了集合时置位。
    #[serde(alias = "RemoteDeleted", default)]
    pub remote_deleted: bool,
}

// ---------------------------------------------------------------------------
// 歌词
// ---------------------------------------------------------------------------

/// 逐字时间轴的一个字/词。`time` 是**绝对秒数**，不是行内偏移。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Word {
    pub time: f64,
    pub text: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LyricLine {
    /// 行开始时间，秒，相对音频开头。
    pub time: f64,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub translation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub romanization: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<Word>,
}

// ---------------------------------------------------------------------------
// 描述符与鉴权
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    #[serde(default)]
    pub search: bool,
    /// 注意是单数 `playlist`，没有独立的 albumDetail/artistDetail/history 能力位。
    #[serde(default)]
    pub playlist: bool,
    #[serde(default)]
    pub import: bool,
    #[serde(default)]
    pub resolve: bool,
    #[serde(default)]
    pub lyrics: bool,
    /// 发现页(首页推荐)。没有这一位,宿主就不该在侧栏摆出「发现」。
    #[serde(default)]
    pub discover: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collections: Vec<CollectionKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_page_size: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub login_kinds: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub login_required: Vec<String>,
}

impl Capabilities {
    pub fn supports(&self, capability: &str) -> bool {
        match capability {
            "search" => self.search,
            "playlist" => self.playlist,
            "import" => self.import,
            "resolve" => self.resolve,
            "lyrics" => self.lyrics,
            "discover" => self.discover,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Descriptor {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent: Option<String>,
    #[serde(default)]
    pub capabilities: Capabilities,
    /// 宿主媒体请求的域名后缀策略：`.media.example.org` 允许子域、不允许裸域。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resource_domains: Vec<String>,
}

fn default_schema_version() -> u32 {
    DESCRIPTOR_SCHEMA_VERSION
}

impl Descriptor {
    /// 徽标文字：shortName 为空时取 name 前两字（与宿主现状一致）。
    pub fn badge(&self) -> String {
        if let Some(s) = self.short_name.as_ref().filter(|s| !s.trim().is_empty()) {
            return s.trim().chars().take(2).collect();
        }
        self.name.trim().chars().take(2).collect()
    }

    /// 媒体域名匹配：逐次校验重定向用。HTTPS-only、默认端口或 443。
    ///
    /// 语义按协议文档 §10 的后缀规则：
    /// - 以 `.` 开头（如 `.media.example.org`）→ 只允许**真子域**，裸域本身不算命中；
    /// - 不带前导点（如 `example.org`）→ 裸域与任意子域都命中。
    ///
    /// 上游不用 `*.` 语法，出现时按前导点等价处理。
    pub fn allows_media_url(&self, url: &str) -> bool {
        let Some(host) = https_host(url) else {
            return false;
        };
        self.resource_domains.iter().any(|domain| {
            let raw = domain.trim();
            let subdomains_only = raw.starts_with('.');
            let d = raw
                .trim_start_matches('.')
                .trim_start_matches("*.")
                .to_ascii_lowercase();
            if d.is_empty() {
                return false;
            }
            if subdomains_only {
                host.ends_with(&format!(".{d}"))
            } else {
                host == d || host.ends_with(&format!(".{d}"))
            }
        })
    }
}

/// 解析出通过 HTTPS 与端口校验的主机名，否则返回 None。
pub fn https_host(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if authority.contains('@') {
        return None; // 禁止 userinfo
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => (h, Some(p)),
        _ => (authority, None),
    };
    if host.is_empty() {
        return None;
    }
    match port {
        None | Some("443") => Some(host.to_ascii_lowercase()),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AuthState {
    #[default]
    SignedOut,
    SignedIn,
    Expired,
    /// 拿不准就用这个，不要猜 expired
    Unknown,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthStatus {
    #[serde(default)]
    pub state: AuthState,
    /// 稳定且非凭据的账号标识：换账号才变，绝不能是 token。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    /// 只在内存有、尚未保存成功
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ephemeral: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthResult {
    pub succeeded: bool,
    pub persisted: bool,
    pub status: AuthStatus,
    /// succeeded=false 时给分类，宿主据此决定提示还是重试
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

// ---------------------------------------------------------------------------
// initialize 握手
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionRange {
    pub min: u32,
    pub max: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionLimits {
    #[serde(default)]
    pub session_value_bytes: u64,
    #[serde(default)]
    pub session_total_bytes: u64,
    #[serde(default)]
    pub session_keys: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    pub protocol_version: VersionRange,
    /// 等于 source.json 的 id；探测与正式启用传同一个值。
    pub assigned_id: String,
    pub host_services: Vec<HostService>,
    pub limits: SessionLimits,
    pub host_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub protocol_version: u32,
    pub descriptor: Descriptor,
    /// 必须是宿主 hostServices 的子集
    #[serde(default)]
    pub required_host_services: Vec<HostService>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_wire_shape_matches_protocol_doc() {
        let json = r#"{
            "source":"huawei","id":"track-1","title":"示例歌",
            "artists":[{"id":"artist-1","name":"示例艺人","coverUrl":"https://img.example.org/a.jpg"}],
            "album":{"id":"album-1","title":"示例专辑"},
            "coverUrl":"https://img.example.org/cover.jpg","durationSeconds":183.5,
            "version":{"live":true,"edition":"现场版"}
        }"#;
        let t: Track = serde_json::from_str(json).unwrap();
        assert_eq!(t.duration_seconds, Some(183.5));
        assert_eq!(t.album.as_ref().unwrap().title, "示例专辑");
        assert_eq!(t.version.as_ref().unwrap().live, Some(true));

        let back = serde_json::to_string(&t).unwrap();
        assert!(back.contains("\"durationSeconds\":183.5"));
        assert!(!back.contains("durationMs"));
    }

    #[test]
    fn import_page_accepts_go_sdk_capitalized_form() {
        let upper: ImportPage =
            serde_json::from_str(r#"{"Tracks":[],"Next":"","Partial":false,"RemoteDeleted":true}"#)
                .unwrap();
        assert!(upper.remote_deleted);
        let lower: ImportPage =
            serde_json::from_str(r#"{"tracks":[],"nextCursor":"2","partial":true}"#).unwrap();
        assert_eq!(lower.next_cursor, "2");
        assert!(lower.partial);
    }

    #[test]
    fn playback_debug_redacts_signed_url() {
        let p = Playback {
            url: "https://cdn.example.org/a.mp3?sign=SECRET".into(),
            quality: "standard".into(),
            access: Access::Full,
            ..Default::default()
        };
        let dbg = format!("{p:?}");
        assert!(!dbg.contains("SECRET"));
        assert!(!dbg.contains("cdn.example.org"));
        assert_eq!(
            p.redacted_summary(),
            "quality=standard access=Full duration=None"
        );
    }

    #[test]
    fn media_domain_matches_subdomain_not_bare_domain() {
        let d = Descriptor {
            resource_domains: vec![".media.example.org".into()],
            ..Default::default()
        };
        assert!(d.allows_media_url("https://audio.media.example.org/x.mp3"));
        assert!(!d.allows_media_url("https://media.example.org/x.mp3"));
        assert!(!d.allows_media_url("http://audio.media.example.org/x.mp3"));
        assert!(!d.allows_media_url("https://audio.media.example.org:8443/x.mp3"));
        assert!(!d.allows_media_url("https://evil.com/x.mp3"));
        assert!(!d.allows_media_url("https://audio.media.example.org@evil.com/x.mp3"));

        // 不带前导点是宽松写法：裸域也算命中
        let apex = Descriptor {
            resource_domains: vec!["example.org".into()],
            ..Default::default()
        };
        assert!(apex.allows_media_url("https://example.org/x.mp3"));
        assert!(apex.allows_media_url("https://img.example.org/x.jpg"));
        assert!(!apex.allows_media_url("https://notexample.org/x.mp3"));
    }

    #[test]
    fn badge_falls_back_to_name_prefix() {
        let mut d = Descriptor {
            name: "华为音乐".into(),
            ..Default::default()
        };
        assert_eq!(d.badge(), "华为");
        d.short_name = Some("华".into());
        assert_eq!(d.badge(), "华");
        d.short_name = Some("  ".into());
        assert_eq!(d.badge(), "华为");
    }

    #[test]
    fn version_markers_prevent_bad_merge() {
        let live = TrackVersion {
            live: Some(true),
            ..Default::default()
        };
        let studio = TrackVersion::default();
        assert!(live.conflicts_with(&studio));
        assert!(!live.conflicts_with(&TrackVersion {
            live: Some(true),
            ..Default::default()
        }));
    }
}
