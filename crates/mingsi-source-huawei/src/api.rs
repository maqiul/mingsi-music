//! 华为音乐生产接口访问层。
//!
//! 端点与请求形态对齐参考实现 `internal/huawei/{client,library,playback,collections}.go`:
//! 业务域 `https://api-drcn.music.dbankcloud.cn`,一律 `POST` + JSON(个别详情走 `GET`),带
//! `Authorization: Digest username=app-music-baseline, nonce=…, created=…[, token=…]`,
//! 成功要求 HTTP 2xx **且** `result.resultCode == "000000"`。
//!
//! [`Http`] 抽象网络访问:真实实现 [`MinreqHttp`] 走 minreq + 系统 TLS,测试用匿名样本夹具
//! 实现同一 trait,整条链路离线可验证。token 由调用方逐次传入(取自 [`SessionStore`]),
//! trait 本身不持有会话,便于测试与登录态切换。

use chrono::{DateTime, Utc};
use mingsi_proto::error::SourceError;
use mingsi_proto::types::{
    Album, DiscoverPage, DiscoverSection, LyricLine, Page, Playback, Playlist, Track,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

use crate::hmrc::parse_hmrc;
use crate::mapping;
use crate::session::{SESSION_KEY, Session, SessionStore};

/// 华为音乐业务域(生产)。可用环境变量 `HUAWEI_MUSIC_API_BASE` 覆盖以指向镜像/代理。
pub const API_BASE: &str = "https://api-drcn.music.dbankcloud.cn";

pub const SEARCH_PATH: &str = "/music-search-service/v10/service/fuzzysearch";
pub const FILE_PATH: &str = "/music-play-service/v3/service/file/bycontentcode";
/// access_token → 音乐会话 token。
pub const LOGIN_EX_PATH: &str = "/music-odpapp-service/v5/service/userinfo/loginex";
/// 收藏曲目与歌单列表共用同一端点,靠 `contentTypes` 区分。
pub const FAVORITE_ALL_PATH: &str = "/music-userbehavior-service/v3/service/favorite/simple/all";
/// 自建歌单详情(GET)。
pub const PLAYLIST_DETAIL_PATH: &str = "/music-userbehavior-service/v1/service/playlist/detail/all";
/// 收录歌单详情(POST,无需登录)。
pub const MUSICLIST_DETAIL_PATH: &str =
    "/music-operation-service/v2/service/musiclist/detail/bymusiclistid";
/// 最近收听。
pub const HISTORY_PATH: &str =
    "/music-userbehavior-service/v1/service/recentlyplayed/query?contentType=1";

// --- 匿名运营与元数据端点 ---
//
// 这一组都不需要会话(实测不带 token 返 HTTP 200 + 业务码 000000),所以必须走
// [`HuaweiApi::open_get`] 而不是 `music_get`:后者会先 `require_user()` 把未登录挡下来。

/// 首页栏目清单。`pageType` 7=推荐首页、4=最新/最热、6=榜单页;0/2/3 平台给空栏。
pub const PAGE_DETAIL_PATH: &str = "/music-operation-service/v1/service/page/detail/all";
/// 榜单清单。`chartType` 1=官方榜(日/周/月 × 四个分类),7=特辑铃声;2..6/8 给空。
pub const CHART_ALL_PATH: &str = "/music-operation-service/v1/service/chart/detail/all";
/// 榜单曲目。
pub const CHART_DETAIL_PATH: &str = "/music-operation-service/v1/service/chart/detail/bychartid";
/// 专辑详情。
pub const ALBUM_DETAIL_PATH: &str =
    "/music-metacontent-service/v1/service/album/detail/byalbumcode";
/// 艺人详情。一次给代表作与专辑。
pub const ARTIST_DETAIL_PATH: &str =
    "/music-metacontent-service/v1/service/artist/detail/byartistcode";
/// 艺人曲目分页。与搜索同构的 `songSimpleInfos`,带 `hasNextPage`,所以分页走这一条。
pub const ARTIST_SONGS_PATH: &str =
    "/music-metacontent-service/v1/service/song/simple/byartistcode";
/// 歌手榜。`categoryIDs` 必填(不给直接回 400),5 是平台首页在用的那个大类。
pub const ARTIST_TOP_PATH: &str = "/music-search-service/v1/service/artist/top";

/// 单响应体积上限,防止异常大响应把内存吃掉(参考实现同为 2 MiB)。
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
/// 请求超时秒数。
const TIMEOUT_SECONDS: u64 = 25;
/// 逐字歌词与普通歌词合并时的时间容差(秒)。
const TRANSLATION_TOLERANCE: f64 = 0.5;
/// 一次最多扫描多少条收藏/歌单记录,防止分页永不结束。
const SCAN_HARD_LIMIT: usize = 10_000;
/// 歌单拉取的大页尺寸(参考实现一次拉 999 条)。
const BULK_PAGE: usize = 999;
/// 大页被拒时的退回尺寸,与 maxPageSize 一致。
const FALLBACK_PAGE: usize = 50;
/// 吃下业务失败码后「强制续一张 token 再重发」的冷却秒数。记的是敲过的时刻,
/// 因此连败同样受它约束。
const FORCE_RENEW_COOLDOWN_SECONDS: i64 = 600;

/// 网络抽象。真实实现负责拼 Digest 头、发 TLS 请求;测试实现直接回预置 JSON。
pub trait Http: Send + Sync {
    /// 向绝对 URL 发 POST JSON,返回**原始**响应 JSON(resultCode 判定交给上层)。
    fn post_json(&self, url: &str, body: &Value, token: Option<&str>)
    -> Result<Value, SourceError>;

    /// 向绝对 URL 发 GET,响应是 JSON。
    fn get_json(&self, url: &str, token: Option<&str>) -> Result<Value, SourceError>;

    /// 发 `application/x-www-form-urlencoded` POST(账号 token 兑换用,不带 Digest)。
    fn post_form(&self, url: &str, form: &[(String, String)]) -> Result<Value, SourceError>;

    /// 下载一个绝对 URL 的文本(歌词地址等)。实现必须拒绝白名单外的域名。
    fn get_text(&self, url: &str) -> Result<String, SourceError>;
}

/// 基于 `minreq` 的真实实现(HTTPS via 系统 TLS,Windows 走 schannel)。
/// 无状态:业务域与会话分属 [`HuaweiApi`] 与 [`SessionStore`],token 逐次传入。
pub struct MinreqHttp;

impl MinreqHttp {
    pub fn new() -> Self {
        Self
    }

    /// 构造 `Digest` 鉴权头。nonce 每请求随机,created 为 UTC ISO8601(无毫秒、无时区偏移)。
    fn auth_header(token: Option<&str>) -> String {
        let nonce: String = Uuid::new_v4()
            .simple()
            .to_string()
            .chars()
            .take(24)
            .collect();
        let created = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        match token.filter(|t| !t.is_empty()) {
            Some(token) => format!(
                "Digest username=app-music-baseline, nonce={nonce}, created={created}, token={token}"
            ),
            None => format!("Digest username=app-music-baseline, nonce={nonce}, created={created}"),
        }
    }
}

impl Default for MinreqHttp {
    fn default() -> Self {
        Self::new()
    }
}

impl Http for MinreqHttp {
    fn post_json(
        &self,
        url: &str,
        body: &Value,
        token: Option<&str>,
    ) -> Result<Value, SourceError> {
        let payload =
            serde_json::to_string(body).map_err(|e| SourceError::Protocol(e.to_string()))?;
        let resp = minreq::post(url)
            .with_timeout(TIMEOUT_SECONDS)
            .with_header("Content-Type", "application/json")
            .with_header("Authorization", Self::auth_header(token))
            .with_body(payload)
            .send()
            .map_err(network_error)?;
        read_json(resp, url)
    }

    fn get_json(&self, url: &str, token: Option<&str>) -> Result<Value, SourceError> {
        let resp = minreq::get(url)
            .with_timeout(TIMEOUT_SECONDS)
            .with_header("Authorization", Self::auth_header(token))
            .send()
            .map_err(network_error)?;
        read_json(resp, url)
    }

    fn post_form(&self, url: &str, form: &[(String, String)]) -> Result<Value, SourceError> {
        let body = form
            .iter()
            .map(|(k, v)| {
                format!(
                    "{}={}",
                    crate::session::percent_encode(k),
                    crate::session::percent_encode(v)
                )
            })
            .collect::<Vec<_>>()
            .join("&");
        let resp = minreq::post(url)
            .with_timeout(TIMEOUT_SECONDS)
            .with_header("Content-Type", "application/x-www-form-urlencoded")
            .with_body(body)
            .send()
            .map_err(network_error)?;
        read_json(resp, url)
    }

    fn get_text(&self, url: &str) -> Result<String, SourceError> {
        if !mapping::safe_resource_url(url) {
            return Err(SourceError::Permission(
                "媒体域名不在白名单,拒绝下载".to_string(),
            ));
        }
        let resp = minreq::get(url)
            .with_timeout(TIMEOUT_SECONDS)
            .send()
            .map_err(network_error)?;
        match resp.status_code {
            401 | 403 => Err(SourceError::Login("媒体下载被拒(401/403)".to_string())),
            c if !(200..300).contains(&c) => Err(SourceError::Other(format!("媒体下载 HTTP {c}"))),
            _ => {
                let body = resp.as_bytes();
                if body.len() > MAX_RESPONSE_BYTES {
                    return Err(SourceError::Protocol("歌词响应超出体积上限".to_string()));
                }
                String::from_utf8(body.to_vec())
                    .map_err(|e| SourceError::Protocol(format!("歌词非 UTF-8: {e}")))
            }
        }
    }
}

/// 把底层网络错误收敛成可展示的分类,绝不回显 minreq 错误里的 URL、查询参数或凭据。
fn network_error(error: minreq::Error) -> SourceError {
    use minreq::Error;
    let message = match error {
        Error::IoError(ref inner) => match inner.kind() {
            std::io::ErrorKind::TimedOut => "请求超时",
            std::io::ErrorKind::ConnectionRefused => "连接被拒绝",
            std::io::ErrorKind::ConnectionReset => "连接被重置",
            std::io::ErrorKind::ConnectionAborted => "连接中断",
            std::io::ErrorKind::NotConnected => "连接未建立",
            std::io::ErrorKind::AddrNotAvailable => "本地地址不可用",
            std::io::ErrorKind::Interrupted => "请求被中断",
            _ => "网络连接失败",
        },
        Error::AddressNotFound => "域名解析失败",
        Error::RedirectLocationMissing
        | Error::InfiniteRedirectionLoop
        | Error::TooManyRedirections => "重定向响应异常",
        Error::HttpsFeatureNotEnabled => "TLS 支持未启用",
        Error::BadProxy | Error::BadProxyCreds | Error::ProxyConnect | Error::InvalidProxyCreds => {
            "代理配置或认证失败"
        }
        Error::MalformedChunkLength
        | Error::MalformedChunkEnd
        | Error::MalformedContentLength
        | Error::HeadersOverflow
        | Error::StatusLineOverflow => "HTTP 响应格式异常",
        Error::InvalidUtf8InBody(_) | Error::InvalidUtf8InResponse => "HTTP 响应编码异常",
        Error::PunycodeConversionFailed | Error::PunycodeFeatureNotEnabled => {
            "请求地址或 TLS 配置不受支持"
        }
        _ => "网络请求失败",
    };
    SourceError::Network(message.to_string())
}

/// 把响应按状态码归入领域错误,2xx 解析为 JSON。
///
/// 400 常无 body 且不代表登录失效,归 Protocol;只有 401/403 才提示需要登录。
fn read_json(resp: minreq::Response, url: &str) -> Result<Value, SourceError> {
    let code = resp.status_code;
    if matches!(code, 401 | 403) {
        return Err(SourceError::Login("华为音乐接口返回未授权".to_string()));
    }
    if code == 400 {
        return Err(SourceError::Protocol(
            "接口返回 400(参数不被接受)".to_string(),
        ));
    }
    let body = resp.as_bytes();
    if body.len() > MAX_RESPONSE_BYTES {
        return Err(SourceError::Protocol("接口响应超出体积上限".to_string()));
    }
    if !(200..300).contains(&code) {
        let brief: String = url
            .rsplit('/')
            .next()
            .unwrap_or(url)
            .chars()
            .take(40)
            .collect();
        return Err(SourceError::Other(format!("接口 {brief} 返回 HTTP {code}")));
    }
    let text = String::from_utf8_lossy(body);
    serde_json::from_str(&text)
        .map_err(|e| SourceError::Protocol(format!("响应不是合法 JSON: {e}")))
}

/// 只读核心 + 账号侧接口的封装。端点集中于此,契约变更只动这一层 + [`mapping`]。
pub struct HuaweiApi {
    http: Box<dyn Http>,
    base: String,
    store: Arc<SessionStore>,
    /// 续期串行闸:上一次真去敲 token 端点的时刻,以及它留下的判决。
    renewing: Mutex<RenewStamp>,
}

impl HuaweiApi {
    /// 用生产域装配,并共享一个会话仓库。
    pub fn new(http: impl Http + 'static, store: Arc<SessionStore>) -> Self {
        Self::with_base(http, API_BASE, store)
    }

    /// 指定业务域(测试与镜像场景)。
    pub fn with_base(http: impl Http + 'static, base: &str, store: Arc<SessionStore>) -> Self {
        Self {
            http: Box::new(http),
            base: base.trim_end_matches('/').to_string(),
            store,
            renewing: Mutex::new(RenewStamp::default()),
        }
    }

    fn url(&self, path: &str) -> String {
        if self.base.is_empty() {
            path.to_string()
        } else {
            format!("{}{}", self.base, path)
        }
    }

    /// 当前会话 token;无会话时音乐类请求会明确报「需要登录」。
    fn token(&self) -> Option<String> {
        self.store.token()
    }

    // --- 只读核心 ---

    /// `cursor` 是 `start` 的十进制字符串;首页传空串按 0。`limit` 缺省 50,上限 50。
    /// 搜索匿名可用,查询词按码点限长。
    pub fn search(
        &self,
        keyword: &str,
        cursor: &str,
        limit: u32,
    ) -> Result<Page<Track>, SourceError> {
        self.search_with_diagnostics(keyword, cursor, limit)
            .map(|(page, _)| page)
    }

    /// 搜索并附带脱敏字段 shape,供生产验收定位封面/时长等字段路径。
    pub fn search_with_diagnostics(
        &self,
        keyword: &str,
        cursor: &str,
        limit: u32,
    ) -> Result<(Page<Track>, mapping::SearchDiagnostics), SourceError> {
        let keyword = keyword.trim();
        if keyword.is_empty() {
            return Err(SourceError::Protocol("搜索词不能为空".to_string()));
        }
        if keyword.chars().count() > 80 {
            return Err(SourceError::Protocol("搜索词过长(上限 80 字)".to_string()));
        }
        let start: usize = cursor.trim().parse().unwrap_or(0);
        let limit = clamp_limit(limit);
        // start/limit 在真实请求里是字符串,contentType/correct 固定为 "1"。
        let body = json!({
            "contentType": "1",
            "correct": "1",
            "limit": limit.to_string(),
            "queryWord": keyword,
            "start": start.to_string(),
        });
        let resp = self.authed_ok(|| self.send_post(&self.url(SEARCH_PATH), &body))?;
        Ok(mapping::search_page_and_diagnostics(&resp, start))
    }

    /// 取流。`expected_seconds` 传曲库里的时长,用于判定拿到的是完整曲还是试听片段。
    pub fn song_url(
        &self,
        song_id: &str,
        quality: &str,
        expected_seconds: Option<f64>,
    ) -> Result<Playback, SourceError> {
        let body = json!({
            "contentCode": song_id,
            "contentType": "1",
            "qualityType": quality_type(quality),
        });
        let resp = self.authed_ok(|| self.send_post(&self.url(FILE_PATH), &body))?;
        mapping::to_playback(&resp, quality, song_id, expected_seconds)
    }

    /// 歌词:平台没有独立的取词端点,地址随**取流响应**下发。
    /// 逐字轴(`.hmrc`)优先,再用同响应里的普通 LRC 按时间贴译文。
    /// 确实没有词返回空数组(协议约定:不用错误表达「这首没词」)。
    pub fn lyric(&self, song_id: &str) -> Result<Vec<LyricLine>, SourceError> {
        let body = json!({
            "contentCode": song_id,
            "contentType": "1",
            "qualityType": "1",
        });
        let resp = self.authed_ok(|| self.send_post(&self.url(FILE_PATH), &body))?;
        let hit = mapping::lyric_hit(&resp);

        let mut failure: Option<SourceError> = None;
        let mut words: Vec<LyricLine> = Vec::new();
        if let Some(url) = hit.hmrc_url.as_deref() {
            match self.http.get_text(url) {
                Ok(raw) => words = parse_hmrc(&raw),
                Err(e) => failure = Some(e),
            }
        }
        let mut plain: Vec<LyricLine> = Vec::new();
        if let Some(url) = hit.lrc_url.as_deref() {
            match self.http.get_text(url) {
                Ok(raw) => plain = mingsi_lyrics::parse_lrc(&raw),
                Err(e) => failure = Some(e),
            }
        } else if let Some(text) = hit.text.as_deref() {
            plain = mingsi_lyrics::parse_lrc(text);
        }

        // 两种词轴都没拿到时,区分「平台确实没词」与「下载失败」:后者必须如实报错。
        if words.is_empty() && plain.is_empty() {
            return match failure {
                Some(e) => Err(e),
                None => Ok(Vec::new()),
            };
        }
        if words.is_empty() {
            return Ok(plain);
        }
        if plain.is_empty() {
            return Ok(words);
        }
        // 逐字行做主轴,普通词轴只贡献译文;逐字行自带的音译尾串不被动过。
        let (merged, _stats) =
            mingsi_lyrics::attach_translation(&words, &plain, TRANSLATION_TOLERANCE);
        Ok(merged)
    }

    // --- 账号侧 ---

    /// 收藏曲目分页。`contentTypes=[1]` 表示歌曲。
    pub fn favorites(&self, cursor: &str, limit: u32) -> Result<Page<Track>, SourceError> {
        let (start, limit) = paging(cursor, limit)?;
        let body = favorite_body(&self.require_user()?, start, limit, &[1]);
        let resp = self.music_post(FAVORITE_ALL_PATH, &body)?;
        Ok(mapping::to_page(&resp, "favoriteInfos", start))
    }

    /// 用户的歌单列表。与收藏同端点,`contentTypes=[4,5,7]` 只要歌单类条目。
    ///
    /// 参考实现用 999 的大页一次拉完;这里先按大页试,被拒(常见是 HTTP 400 → Protocol)
    /// 再退回小页重扫一次。登录/网络类错误不重试,得原样上报让宿主提示重新登录。
    pub fn playlists(&self) -> Result<Vec<Playlist>, SourceError> {
        let user_id = self.require_user()?;
        match self.scan_playlists(&user_id, BULK_PAGE) {
            Ok(list) => Ok(list),
            Err(SourceError::Protocol(_) | SourceError::Other(_)) => {
                self.scan_playlists(&user_id, FALLBACK_PAGE)
            }
            Err(e) => Err(e),
        }
    }

    fn scan_playlists(
        &self,
        user_id: &str,
        page_size: usize,
    ) -> Result<Vec<Playlist>, SourceError> {
        let mut out: Vec<Playlist> = Vec::new();
        // 跳页去重:平台会把同一歌单在多个 contentTypes 下重复投递。
        let mut seen: HashSet<String> = HashSet::new();
        let mut start = 0usize;
        loop {
            let body = favorite_body(user_id, start, page_size as u32, &[4, 5, 7]);
            let resp = self.music_post(FAVORITE_ALL_PATH, &body)?;
            let batch = mapping::raw_items(&resp, "favoriteInfos").len();
            let mut added = 0usize;
            for list in mapping::to_playlists(&resp) {
                if seen.insert(format!("{:?}:{}", list.kind, list.id)) {
                    added += 1;
                    out.push(list);
                }
            }
            start += batch;
            if batch < page_size {
                return Ok(out);
            }
            // 整页都是重复项 = 分页没在推进,继续下去只会死循环。
            if added == 0 {
                return Err(SourceError::Protocol("歌单分页没有推进".to_string()));
            }
            if start >= SCAN_HARD_LIMIT {
                return Err(SourceError::Protocol("歌单扫描超出上限".to_string()));
            }
        }
    }

    /// 歌单详情。`kind` 决定走哪条端点:自建歌单要登录,收录歌单与榜单匿名可读。
    /// 返回体里附带平台给的标题/封面/描述/总数(拿不到为 None)。
    pub fn playlist_tracks(
        &self,
        list_id: &str,
        kind: &str,
        cursor: &str,
        limit: u32,
    ) -> Result<PlaylistPage, SourceError> {
        let (start, limit) = paging(cursor, limit)?;
        if list_id.is_empty() || list_id.chars().count() > 200 {
            return Err(SourceError::Protocol("歌单 id 不合法".to_string()));
        }
        match kind {
            "owned" => {
                let query = format!(
                    "{PLAYLIST_DETAIL_PATH}?playListID={}&start={start}&limit={limit}",
                    crate::session::percent_encode(list_id)
                );
                let resp = self.music_get(&query)?;
                Ok(PlaylistPage {
                    name: mapping::playlist_detail_name(&resp, "playListInfoEx"),
                    cover_url: None,
                    description: None,
                    total: None,
                    page: mapping::to_playlist_detail_page(
                        &resp,
                        "playListInfoEx",
                        "playListSongInfoList",
                        start,
                    ),
                })
            }
            "collected" => {
                let body = json!({
                    "musicListID": list_id,
                    "copyrightSwitch": "1",
                    "start": start,
                    "limit": limit.to_string(),
                });
                // 收录歌单是公开内容,参考实现明确用无 token 的 Digest 头。
                let resp = self
                    .http
                    .post_json(&self.url(MUSICLIST_DETAIL_PATH), &body, None)?;
                mapping::ensure_ok(&resp)?;
                // 元信息块只取一次:三个字段同一层壳,取三遗就是多跳两次 JSON。
                let meta = mapping::detail_meta(&resp, "musicListInfoEx", "musicListDetail");
                Ok(PlaylistPage {
                    name: mapping::playlist_detail_name(&resp, "musicListInfoEx"),
                    cover_url: meta.cover_url,
                    description: meta.description,
                    total: meta.count,
                    page: mapping::to_playlist_detail_page(
                        &resp,
                        "musicListInfoEx",
                        "songSimpleInfos",
                        start,
                    ),
                })
            }
            // 榜单在协议里就是一个歌单档位,所以详情也归到这一条通路。
            // `chart_id` 两套码都收:运营位的纯数字(24926)与榜单自己的不透明串
            // (M36sAmvnXzaF9BxoD),实测都能读到。
            "chart" => {
                let resp = self.open_get(&format!(
                    "{CHART_DETAIL_PATH}?chartID={}&start={start}&limit={limit}",
                    crate::session::percent_encode(list_id)
                ))?;
                let meta = mapping::detail_meta(&resp, "chartInfoEx", "chartInfo");
                Ok(PlaylistPage {
                    name: meta.title,
                    cover_url: meta.cover_url,
                    description: meta.description,
                    total: meta.count,
                    page: mapping::to_detail_page(&resp, "chartInfoEx", "songSimpleInfos", start),
                })
            }
            other => Err(SourceError::Unsupported(format!(
                "该歌单类型暂不支持取曲目: {other}"
            ))),
        }
    }

    /// 最近收听(有限快照,平台不提供游标)。
    pub fn history(&self) -> Result<Page<Track>, SourceError> {
        let resp = self.music_get(HISTORY_PATH)?;
        Ok(mapping::to_page(&resp, "contentSimpleInfos", 0))
    }

    // --- 匿名只读:首页、榜单、专辑、艺人 ---

    /// 首页推荐栏目(pageType=7)。一次给完一切:卡片内容就装在栏目自己的
    /// `contentSimpleInfos` 里,不需要再逐栏发一次请求。
    pub fn discover(&self) -> Result<DiscoverPage, SourceError> {
        let resp = self.open_get(&format!("{PAGE_DETAIL_PATH}?pageType=7&hasRecommend=0"))?;
        Ok(mapping::to_discover(&resp))
    }

    /// 歌手榜。首页那 29 栏里没有艺人卡,而艺人详情页总得有个入口,所以单独拿这一枪。
    /// 条数收到 20 以内:卡片墙一排就能放下,拿多了界面也懒得滚。
    pub fn top_artists(&self, limit: u32) -> Result<DiscoverSection, SourceError> {
        let n = clamp_limit(limit).min(20);
        let resp = self.open_get(&format!(
            "{ARTIST_TOP_PATH}?start=0&limit={n}&categoryIDs=5"
        ))?;
        Ok(mapping::to_artist_section(&resp, "top-artists", "热门歌手"))
    }

    /// 榜单清单。官方榜只有十几个,一次就能拿完;游标仍按平台语义留着。
    /// 榜单曲目不在这里,见 [`HuaweiApi::playlist_tracks`] 的 `"chart"` 分支。
    pub fn chart_lists(
        &self,
        chart_type: u32,
        cursor: &str,
        limit: u32,
    ) -> Result<Page<Playlist>, SourceError> {
        let (start, limit) = paging(cursor, limit)?;
        let resp = self.open_get(&format!(
            "{CHART_ALL_PATH}?chartType={chart_type}&start={start}&limit={limit}"
        ))?;
        Ok(mapping::to_charts(&resp, start))
    }

    /// 专辑详情。曲目分页的游标同样是 `start`。
    pub fn album_detail(
        &self,
        album_code: &str,
        cursor: &str,
        limit: u32,
    ) -> Result<AlbumPage, SourceError> {
        let (start, limit) = paging(cursor, limit)?;
        check_id(album_code, "专辑")?;
        let resp = self.open_get(&format!(
            "{ALBUM_DETAIL_PATH}?albumCode={}&start={start}&limit={limit}",
            crate::session::percent_encode(album_code)
        ))?;
        Ok(AlbumPage {
            meta: mapping::detail_meta(&resp, "albumInfoEx", "albumInfo"),
            page: mapping::to_detail_page(&resp, "albumInfoEx", "songSimpleInfos", start),
        })
    }

    /// 艺人详情。两枪:元信息+专辑走 `artist/detail`,曲目走 `song/simple/byartistcode`。
    ///
    /// 为什么不拿 `artist/detail` 里那份 `songSimpleInfos`:它的条数由 `songNum` 定死、
    /// 没给分页游标,拿它当首页会导致第二页只能换端点、游标语义对不上。
    pub fn artist_detail(
        &self,
        artist_code: &str,
        cursor: &str,
        limit: u32,
    ) -> Result<ArtistPage, SourceError> {
        check_id(artist_code, "艺人")?;
        let encoded = crate::session::percent_encode(artist_code);
        let shell = self.open_get(&format!(
            "{ARTIST_DETAIL_PATH}?artistCode={encoded}&songNum=1&albumNum=20"
        ))?;
        let tracks = self.artist_songs(artist_code, cursor, limit)?;
        Ok(ArtistPage {
            meta: mapping::detail_meta(&shell, "artistInfoEx", "artistInfo"),
            tracks,
            albums: mapping::to_wrapper_albums(&shell, "artistInfoEx", "albumSimpleInfos"),
        })
    }

    /// 艺人曲目分页。与搜索同构,所以分页语义与 [`search`] 一致。
    pub fn artist_songs(
        &self,
        artist_code: &str,
        cursor: &str,
        limit: u32,
    ) -> Result<Page<Track>, SourceError> {
        let (start, limit) = paging(cursor, limit)?;
        check_id(artist_code, "艺人")?;
        let resp = self.open_get(&format!(
            "{ARTIST_SONGS_PATH}?artistCode={}&start={start}&limit={limit}&songOrderBy=0",
            crate::session::percent_encode(artist_code)
        ))?;
        Ok(mapping::to_page(&resp, "songSimpleInfos", start))
    }

    /// 授权码 → 账号令牌组。这一步不带 Digest,也不看业务码。
    pub fn exchange_access_token(
        &self,
        form: &[(String, String)],
    ) -> Result<AccountTokens, SourceError> {
        let resp = self
            .http
            .post_form(crate::session::TOKEN_ENDPOINT, form)
            .map_err(map_exchange_error)?;
        parse_account_tokens(&resp)
    }

    /// 旧的 `refresh_token` → 新的账号令牌。授权页带了 `access_type=offline`,这一枪才有得打。
    pub fn refresh_account_token(&self, refresh_token: &str) -> Result<AccountTokens, SourceError> {
        let form = [
            ("grant_type".to_string(), "refresh_token".to_string()),
            (
                "client_id".to_string(),
                crate::session::CLIENT_ID.to_string(),
            ),
            ("refresh_token".to_string(), refresh_token.to_string()),
        ];
        let resp = self
            .http
            .post_form(crate::session::TOKEN_ENDPOINT, &form)
            .map_err(map_exchange_error)?;
        parse_account_tokens(&resp)
    }

    /// 账号 access_token → 音乐会话 token。
    pub fn login_ex(&self, access_token: &str) -> Result<Session, SourceError> {
        self.login_ex_raw(access_token)
            .map(|(session, _shape)| session)
    }

    /// 同上,另把响应的字段形状交出去(只有键名与长度,不含值),给登录验收留一条证据。
    pub fn login_ex_raw(&self, access_token: &str) -> Result<(Session, String), SourceError> {
        let body = json!({ "accessToken": access_token });
        let resp = self
            .http
            .post_json(&self.url(LOGIN_EX_PATH), &body, None)
            .map_err(map_exchange_error)?;
        let shape = mapping::shape(&resp);
        mapping::ensure_ok(&resp)?;
        let token = mapping::text(&resp, "token");
        let user = mapping::text(&resp, "snsUserID");
        match (token, user) {
            (Some(token), Some(user)) => Ok((
                Session {
                    token,
                    sns_user_id: user,
                    expire_time: mapping::text(&resp, "expireTime").unwrap_or_default(),
                    ..Default::default()
                },
                shape,
            )),
            _ => Err(SourceError::Protocol("音乐会话响应字段不完整".to_string())),
        }
    }

    /// 自救的两级台阶,先便宜后昂贵:第一级拿账号 `access_token` 再走一次 `loginEx`(不碰
    /// OAuth),第二级拿 `refresh_token` 换一张新账号票。第二级在本客户端基本走不通:
    /// `grant_type=refresh_token` 那一支平台硬要 `client_secret`(实测 HTTP 400 +
    /// error 1101「missing required parameter: client_secret」),公开客户端没有它。
    pub fn renew_session(&self, current: &Session) -> Result<Session, SourceError> {
        // 平台把重铸拒了才值得再花下一级;真的只是网络抖一下,不能推成凭据死了。
        let mut why = String::new();
        if !current.access_token.is_empty() {
            match self.login_ex(&current.access_token) {
                // 只重铸了音乐票,账号那两张原样抄过来。
                Ok(mut next) => {
                    next.access_token = current.access_token.clone();
                    next.access_expire_at = current.access_expire_at;
                    next.refresh_token = current.refresh_token.clone();
                    next.refresh_expire_at = current.refresh_expire_at;
                    return Ok(next);
                }
                Err(e @ SourceError::Login(_)) => why = e.to_string(),
                // 死票未必要当面说 990006:万金油 990000,以及 token 那一路被
                // `map_exchange_error` 改写成 Transient 的 401,说的都是同一件事。
                Err(
                    e @ (SourceError::Other(_)
                    | SourceError::Protocol(_)
                    | SourceError::Transient(_)),
                ) => why = e.to_string(),
                Err(e) => return Err(e),
            }
        }
        if current.refresh_token.is_empty() {
            return Err(SourceError::Login("自动续期没成,请重新登录".to_string()));
        }
        let fresh = match self.refresh_account_token(&current.refresh_token) {
            Ok(fresh) => fresh,
            Err(e) => {
                let reason = if why.is_empty() { e.to_string() } else { why };
                return Err(SourceError::Login(format!(
                    "自动续期没成({reason}),请重新登录"
                )));
            }
        };
        let mut next = self.login_ex(&fresh.access_token)?;
        next.access_token = fresh.access_token.clone();
        next.access_expire_at = fresh.access_expire_at;
        // 平台轮换出了新的 `refresh_token` 就用新的,没给就沿用手上那枚,不能把它弄丢。
        next.refresh_token = if fresh.refresh_token.is_empty() {
            current.refresh_token.clone()
        } else {
            fresh.refresh_token
        };
        next.refresh_expire_at = if fresh.refresh_expire_at == 0 {
            current.refresh_expire_at
        } else {
            fresh.refresh_expire_at
        };
        Ok(next)
    }

    /// 业务请求前顺手看一眼:音乐 token 进了续期窗口而手上还有 `refresh_token`,就静默换一张。
    ///
    /// 换不成绝不拦这次请求——拿旧 token 再撞一次,平台说没授权再标过期,比在这里替它做主更准。
    fn ensure_fresh(&self) {
        if self.renewal_due(Utc::now()) {
            let _ = self.renew_now();
        }
    }

    /// 不管 token 自己声称的寿命,硬去换一张。四种下场见 [`Renew`]。
    ///
    /// 先占锁再复核:排队那一会儿可能已经有人换好了。
    fn renew_now(&self) -> Renew {
        let mut guard = self.renewing.lock().unwrap_or_else(|e| e.into_inner());
        let now = Utc::now();
        if guard.at != 0 && now.timestamp() - guard.at < FORCE_RENEW_COOLDOWN_SECONDS {
            // 冷却期内沿用上一次的判决:刚被当面判死的凭据,不能因为轮到下一首就改口成业务码。
            return match &guard.refusal {
                None => Renew::Busy,
                Some(reason) => Renew::Dead(SourceError::Login(reason.clone())),
            };
        }
        let Some(current) = self.store.session().filter(|s| s.usable()) else {
            return Renew::Unarmed;
        };
        if !current.can_renew(now) {
            return Renew::Unarmed;
        }
        *guard = RenewStamp {
            at: now.timestamp(),
            refusal: None,
        };
        match self.renew_session(&current) {
            // revision 归零是在如实说「内存这份宿主还没拿到」,等宿主下一次要状态时补写。
            Ok(fresh) => {
                self.store.set(Some(fresh), 0);
                Renew::Got
            }
            Err(e) => {
                // 只有平台当面判死那一句才留档:网络抖过一声不算凭据的下场。
                if let SourceError::Login(reason) = &e {
                    guard.refusal = Some(reason.clone());
                    // 续期被当面判死,登录态一并标过期。
                    self.store.mark_expired();
                }
                Renew::Dead(e)
            }
        }
    }

    /// 带凭据的一问,外加一次自救。
    ///
    /// 平台对一张已经作废的音乐 token 回的是业务码 990000「System error!」而不是 401
    /// (实测:同一问去掉 token 反倒 000000 出结果),所以业务失败码不能只当作
    /// 「这一问本身不合」:先换一张 token 原样重发一遍。
    ///
    /// 重发只有一次,且只在真换上了一张新 token 之后。
    fn authed_ok<F>(&self, mut send: F) -> Result<Value, SourceError>
    where
        F: FnMut() -> Result<Value, SourceError>,
    {
        self.ensure_fresh();
        let first = send()?;
        match mapping::ensure_ok(&first) {
            Ok(()) => Ok(first),
            // 匿名也能读的一问吃业务码,与凭据无关。
            Err(err @ SourceError::Other(_)) if self.token().is_some() => match self.renew_now() {
                Renew::Got => {
                    let second = send()?;
                    mapping::ensure_ok(&second)?;
                    Ok(second)
                }
                // 要么刚敲成过一轮,要么压根没得自救:不替平台猜原因,业务码原样留着。
                Renew::Busy | Renew::Unarmed => Err(err),
                // 授权端点说这张票不行:报成登录问题,引擎才会停下而不是逐首撞完队列。
                Renew::Dead(e) => Err(e),
            },
            Err(err) => Err(err),
        }
    }

    /// 发一次带当前 token 的 POST。401/403 一律盖过期戳。
    fn send_post(&self, url: &str, body: &Value) -> Result<Value, SourceError> {
        self.http
            .post_json(url, body, self.token().as_deref())
            .inspect_err(|e| self.flag_if_unauthorized(e))
    }

    /// 发一次带当前 token 的 GET。
    fn send_get(&self, url: &str) -> Result<Value, SourceError> {
        self.http
            .get_json(url, self.token().as_deref())
            .inspect_err(|e| self.flag_if_unauthorized(e))
    }

    /// 手上这份会话是不是既该续又续得动。无会话时当然不必说。
    fn renewal_due(&self, now: DateTime<Utc>) -> bool {
        self.store
            .session()
            .is_some_and(|s| s.needs_renewal(now) && s.can_renew(now))
    }

    /// 会话是否真能读到该账号的数据。
    ///
    /// 不另外自造请求形态,直接借界面上真要跑的两条:先歌单页,再收藏页。
    /// 自己拼的探针在实测里飘过:同一时刻歌单页读得出 12 条,探针却连着吃 990000。
    /// 拿常态请求当探针,探出来的「能不能用」才跟用户点开的页面对得上。
    /// 两问都失败才把第一个错交出去——业务码得留在日志里供人回溯。
    pub fn validate_session(&self) -> Result<(), SourceError> {
        let first = self.playlists().map(|_| ());
        if first.is_ok() {
            return first;
        }
        // 凭据当面被判死或压根没连上:再问一家也问不出新东西。
        if matches!(
            first,
            Err(SourceError::Login(_)) | Err(SourceError::Network(_))
        ) {
            return first;
        }
        let second = self.favorites("", FALLBACK_PAGE as u32).map(|_| ());
        if second.is_ok() {
            return second;
        }
        // 收藏页那一问要是把凭据问题抖出来了,以它为准。
        if matches!(second, Err(SourceError::Login(_))) {
            return second;
        }
        first
    }

    /// 会话仓库(登录流程与 `on_ready` 用它写回状态)。
    pub fn store(&self) -> &Arc<SessionStore> {
        &self.store
    }

    /// 宿主会话存储的键名。
    pub fn session_key(&self) -> &'static str {
        SESSION_KEY
    }

    // --- 内部助手 ---

    fn require_user(&self) -> Result<String, SourceError> {
        self.store
            .session()
            .map(|s| s.sns_user_id)
            .filter(|u| !u.is_empty())
            .ok_or_else(|| SourceError::Login("需要先在华为音乐登录".to_string()))
    }

    fn music_post(&self, path: &str, body: &Value) -> Result<Value, SourceError> {
        // 先确认账号态:无会话时根本不该发请求。
        self.require_user()?;
        self.authed_ok(|| self.send_post(&self.url(path), body))
    }

    fn music_get(&self, path_and_query: &str) -> Result<Value, SourceError> {
        self.require_user()?;
        self.authed_ok(|| self.send_get(&self.url(path_and_query)))
    }

    /// 匿名 GET。运营与元数据那一组端点公开可读,所以既不要求会话也不带 token。
    ///
    /// 故意不走 401 的「盖过期戳」那一步:手上根本没摊 token,401 只能说明这一枪不该匿名发,
    /// 拿它去把一个干净的未登录说成账号失效,比不标更糟。
    fn open_get(&self, path_and_query: &str) -> Result<Value, SourceError> {
        let resp = self.http.get_json(&self.url(path_and_query), None)?;
        mapping::ensure_ok(&resp)?;
        Ok(resp)
    }

    /// 平台直接回 401/403,就说明手上这份 token 已经死了:当场盖上过期戳,
    /// 本地推断的登录态从这一刻起就能说「已过期」,不必等用户再点一次校验。
    ///
    /// 只接 Http 层给的那一个变体:`require_user` 的「需要先登录」也走同一条通路,
    /// 拿它去标过期会把本来干净的未登录说成账号失效。
    fn flag_if_unauthorized(&self, e: &SourceError) {
        if matches!(e, SourceError::Login(_)) {
            self.store.mark_expired();
        }
    }
}

/// 歌单/榜单详情的返回:平台给的元信息 + 曲目分页。
#[derive(Debug, Clone)]
pub struct PlaylistPage {
    pub name: Option<String>,
    pub cover_url: Option<String>,
    pub description: Option<String>,
    /// 平台标的条目总数。榜单页靠它把「本帧只返了 50 条」说清。
    pub total: Option<u32>,
    pub page: Page<Track>,
}

/// 专辑详情:元信息 + 曲目分页。
#[derive(Debug, Clone)]
pub struct AlbumPage {
    pub meta: mapping::DetailMeta,
    pub page: Page<Track>,
}

/// 艺人详情:元信息 + 分页的代表作 + 专辑。
#[derive(Debug, Clone)]
pub struct ArtistPage {
    pub meta: mapping::DetailMeta,
    pub tracks: Page<Track>,
    pub albums: Vec<Album>,
}

/// 实体 id 的基本校验:空与超长都不该发出去 —— 平台只会回一句看不懂的 400。
fn check_id(raw: &str, what: &str) -> Result<(), SourceError> {
    if raw.is_empty() || raw.chars().count() > 200 {
        return Err(SourceError::Protocol(format!("{what} id 不合法")));
    }
    Ok(())
}

/// 收藏/歌单共用的请求体。start/limit 是数字(与搜索接口的字符串形式不同)。
fn favorite_body(user_id: &str, start: usize, limit: u32, types: &[i32]) -> Value {
    json!({
        "targetSnsUserID": user_id,
        "start": start,
        "limit": limit,
        "contentTypes": types,
    })
}

/// 账号 token 端点的返回。只抄 `access_token` 的话,七天一过就只能把用户赶回浏览器;
/// 留住 `refresh_token`,音乐 token 到期时才谈得上静默续期。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct AccountTokens {
    pub access_token: String,
    pub refresh_token: String,
    /// 账号 `access_token` 自己的到期时刻(unix 秒)。0 = 响应没给,当作未知。
    pub access_expire_at: i64,
    /// `refresh_token` 的到期时刻(unix 秒)。0 = 响应没给,当作未知。
    pub refresh_expire_at: i64,
    /// 响应里出现了哪些字段(键名 + 长度,不含值)。只为验收而留,不跟着会话落盘。
    pub shape: String,
}

/// 两份都是真凭据,`{:?}` 一律闭嘴——协议 §6.2 不准 token 顺着日志漏出去。
impl std::fmt::Debug for AccountTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[account tokens]")
    }
}

/// 读 token 端点的 JSON。这一路返的是 OAuth 原形字段,没有 `result.resultCode` 可看。
/// 两个 `*_expires_in` 平台既可能给数字也可能给字符串,两种都接。
fn parse_account_tokens(resp: &Value) -> Result<AccountTokens, SourceError> {
    let seconds = |key: &str| -> Option<i64> {
        match resp.get(key) {
            Some(Value::Number(n)) => n.as_i64(),
            Some(Value::String(s)) => s.trim().parse().ok(),
            _ => None,
        }
    };
    let access_token = resp
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| SourceError::Protocol("账号令牌响应缺少 access_token".to_string()))?;
    Ok(AccountTokens {
        access_token,
        refresh_token: resp
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        access_expire_at: seconds("expires_in")
            .map(|left| Utc::now().timestamp() + left)
            .unwrap_or(0),
        refresh_expire_at: seconds("refresh_expires_in")
            .map(|left| Utc::now().timestamp() + left)
            .unwrap_or(0),
        // 顺手记下响应里出现了哪些字段,具体为什么看 [`mapping::shape`] 那段。
        shape: mapping::shape(resp),
    })
}

/// token 兑换阶段的网络失败不值得冒充「未授权」,统一降级为临时故障。
fn map_exchange_error(e: SourceError) -> SourceError {
    match e {
        SourceError::Login(_) => SourceError::Transient("账号令牌交换失败".to_string()),
        other => other,
    }
}

/// 游标 + 页大小校验,与参考实现同界:cursor 0..=1_000_000,limit 1..=50。
fn paging(cursor: &str, limit: u32) -> Result<(usize, u32), SourceError> {
    let start: usize = if cursor.trim().is_empty() {
        0
    } else {
        cursor
            .trim()
            .parse()
            .map_err(|_| SourceError::Protocol("分页游标不合法".to_string()))?
    };
    if start > 1_000_000 {
        return Err(SourceError::Protocol("分页游标越界".to_string()));
    }
    Ok((start, clamp_limit(limit)))
}

/// 搜索分页大小:0 或越界都收敛到 [1, 50],缺省 50(对齐 maxPageSize)。
fn clamp_limit(limit: u32) -> u32 {
    match limit {
        0 => 50,
        n if n > 50 => 50,
        n => n,
    }
}

/// 上一次真去敲授权端点的时刻与下场。光记时刻只能挡住连败,挡不住分类:
/// 冷却期里撞进来的下一首,得知道上一次是换到了新票还是被当面判死。
#[derive(Default)]
struct RenewStamp {
    /// 敲的时刻(unix 秒)。0 = 从没敲过。
    at: i64,
    /// 平台当面说的那句话。`None` = 敲成了,或者压根没敲过。
    refusal: Option<String>,
}

/// 一次强制续期的下场。只给内部用,所以不进任何公开类型。
enum Renew {
    /// 换上了一张新 token,值得把刚才那一问原样重发。
    Got,
    /// 冷却期内刚敲过,不重复敲。
    Busy,
    /// 没有续期的余地(无会话,账号票与 `refresh_token` 两样都没拿着)。只说明救不了,
    /// 不反证凭据死了,所以不改动原错。
    Unarmed,
    /// 真去敲了而被拒:交出去的错误应当是「要登录」那一类。
    Dead(SourceError),
}

/// 把宿主传来的清晰度字符串映射到验证过的 qualityType。只认无损关键词,否则 standard。
fn quality_type(quality: &str) -> &'static str {
    let q = quality.to_ascii_lowercase();
    if q.contains("lossless") || q.contains("flac") || q.contains("hires") || q == "3" || q == "sq"
    {
        "3"
    } else {
        "1"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// 按 url 回预置 JSON、按 url 回预置文本的假网络;同时记录用过的 token。
    struct FixtureHttp {
        posts: HashMap<String, Value>,
        texts: HashMap<String, String>,
        /// 包一层 Arc:std 的 Mutex 不可 Clone,测试要拿快照得共享指针。
        seen_token: Arc<Mutex<Option<String>>>,
    }

    impl FixtureHttp {
        fn new(posts: Vec<(&str, Value)>, texts: Vec<(&str, &str)>) -> Self {
            Self {
                posts: posts.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
                texts: texts
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                seen_token: Arc::new(Mutex::new(None)),
            }
        }
        fn record(&self, token: Option<&str>) {
            *self.seen_token.lock().unwrap() = token.map(str::to_string);
        }
    }

    impl Http for FixtureHttp {
        fn post_json(
            &self,
            url: &str,
            _body: &Value,
            token: Option<&str>,
        ) -> Result<Value, SourceError> {
            self.record(token);
            self.posts
                .get(url)
                .cloned()
                .ok_or_else(|| SourceError::NotFound(format!("夹具无 {url}")))
        }
        fn get_json(&self, url: &str, token: Option<&str>) -> Result<Value, SourceError> {
            self.record(token);
            // 详情类 GET 带 query,按路径前缀匹配。
            self.posts
                .iter()
                .find(|(k, _)| url.starts_with(k.as_str()))
                .map(|(_, v)| v.clone())
                .ok_or_else(|| SourceError::NotFound(format!("夹具无 {url}")))
        }
        fn post_form(&self, url: &str, _form: &[(String, String)]) -> Result<Value, SourceError> {
            self.posts
                .get(url)
                .cloned()
                .ok_or_else(|| SourceError::NotFound(format!("夹具无表单 {url}")))
        }
        fn get_text(&self, url: &str) -> Result<String, SourceError> {
            if !mapping::safe_resource_url(url) {
                return Err(SourceError::Permission(format!("非白名单: {url}")));
            }
            self.texts
                .get(url)
                .cloned()
                .ok_or_else(|| SourceError::NotFound(format!("夹具无文本 {url}")))
        }
    }

    fn ok_envelope(payload: Value) -> Value {
        // 把业务负载挂在 result 下并带上成功码,贴近真实响应形态。
        let mut obj = payload.as_object().cloned().unwrap_or_default();
        obj.insert("resultCode".into(), json!("000000"));
        json!({ "result": obj })
    }

    /// base 传空的 api,夹具按路径常量直接命中。
    fn api_with(posts: Vec<(&str, Value)>, texts: Vec<(&str, &str)>) -> HuaweiApi {
        HuaweiApi::with_base(
            FixtureHttp::new(posts, texts),
            "",
            Arc::new(SessionStore::new()),
        )
    }

    fn signed_api(posts: Vec<(&str, Value)>) -> HuaweiApi {
        let store = Arc::new(SessionStore::new());
        store.set(
            Some(Session {
                token: "tok".to_string(),
                sns_user_id: "u1".to_string(),
                expire_time: String::new(),
                ..Default::default()
            }),
            1,
        );
        HuaweiApi::with_base(FixtureHttp::new(posts, vec![]), "", store)
    }

    /// 把「从现在起 N 秒后」写成平台那种 UTC 紧凑串(负数即已经过了 N 秒)。
    fn stamp_from_now(secs: i64) -> String {
        (Utc::now() + chrono::Duration::seconds(secs))
            .format("%Y%m%d%H%M%S")
            .to_string()
    }

    #[test]
    fn search_success_maps_and_paginates() {
        let payload = json!({
            "hasNextPage": true,
            "songSimpleInfos": [ { "contentID": "1", "contentName": "曲" } ]
        });
        let api = api_with(vec![(SEARCH_PATH, ok_envelope(payload))], vec![]);
        let page = api.search("周杰伦", "", 0).unwrap();
        assert_eq!(page.items.len(), 1);
        assert!(page.has_more);
        assert_eq!(page.next_cursor, "1", "游标按本页条数推进");
    }

    #[test]
    fn search_rejects_empty_and_overlong_query() {
        let api = api_with(vec![], vec![]);
        assert!(matches!(
            api.search("  ", "", 10),
            Err(SourceError::Protocol(_))
        ));
        let long = "周".repeat(81);
        assert!(matches!(
            api.search(&long, "", 10),
            Err(SourceError::Protocol(_))
        ));
    }

    #[test]
    fn business_code_not_zero_is_error() {
        let api = api_with(
            vec![(SEARCH_PATH, json!({ "result": { "resultCode": "100001" } }))],
            vec![],
        );
        let err = api.search("x", "", 10).unwrap_err();
        assert!(
            matches!(err, SourceError::Other(_)),
            "非 000000 应归业务错误: {err:?}"
        );
    }

    #[test]
    fn song_url_uses_top_level_file_url() {
        let payload = json!({
            "fileURL": "https://www.kuke.com/a.mp3",
            "playQuality": "1",
            "type": "audio/mpeg",
            "songInfo": { "contentID": "1", "duration": "203" }
        });
        let api = api_with(vec![(FILE_PATH, ok_envelope(payload))], vec![]);
        let pb = api.song_url("1", "standard", Some(203.0)).unwrap();
        assert_eq!(pb.url, "https://www.kuke.com/a.mp3");
        assert_eq!(pb.duration_seconds, Some(203.0));
        assert_eq!(pb.quality, "standard");
    }

    #[test]
    fn lyric_downloads_word_and_plain_then_merges() {
        let hmrc = "https://p1.dbankcdn.cn/w/1.hmrc";
        let lrc = "https://p1.dbankcdn.cn/l/1.lrc";
        let payload = json!({
            "lyrics": { "wordByWordLyric": hmrc, "lineByLineLyric": lrc }
        });
        let api = api_with(
            vec![(FILE_PATH, ok_envelope(payload))],
            vec![
                (hmrc, "[12000,4000]<0,300>晴<300,500>空"),
                (lrc, "[00:12.10]晴天"),
            ],
        );
        let lines = api.lyric("1").unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].time, 12.0, "主轴取逐字行时间");
        assert_eq!(lines[0].text, "晴空");
        assert_eq!(lines[0].words.len(), 2);
        assert_eq!(
            lines[0].translation.as_deref(),
            Some("晴天"),
            "普通词轴贴成译文槽位"
        );
    }

    #[test]
    fn lyric_falls_back_to_inline_text_and_empty_when_absent() {
        let payload = json!({ "contentExInfo": "{\"lyrics\":\"[00:01.00]第一行\"}" });
        let api = api_with(vec![(FILE_PATH, ok_envelope(payload))], vec![]);
        let lines = api.lyric("1").unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "第一行");

        let api = api_with(vec![(FILE_PATH, ok_envelope(json!({})))], vec![]);
        assert!(
            api.lyric("1").unwrap().is_empty(),
            "没词返回空数组,不用错误表达"
        );
    }

    #[test]
    fn account_endpoints_require_login() {
        let api = api_with(vec![], vec![]);
        let outcomes: Vec<Result<(), SourceError>> = vec![
            api.favorites("", 20).map(|_| ()),
            api.playlist_tracks("p1", "owned", "", 20).map(|_| ()),
            api.history().map(|_| ()),
            api.playlists().map(|_| ()),
            api.validate_session(),
        ];
        for outcome in outcomes {
            assert!(
                matches!(outcome, Err(SourceError::Login(_))),
                "未登录必须明确报 Login: {outcome:?}"
            );
        }
    }

    #[derive(Clone, Copy)]
    enum Reply {
        Ok,
        Refused,
        Login,
    }

    /// 按 `contentTypes` 决定怎么回话的假网络:专门用来验探针的补枪逻辑。
    struct TypesAware {
        songs: Reply,
        lists: Reply,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl Http for TypesAware {
        fn post_json(
            &self,
            _url: &str,
            body: &Value,
            _token: Option<&str>,
        ) -> Result<Value, SourceError> {
            let types = body
                .get("contentTypes")
                .map(|v| v.to_string())
                .unwrap_or_default();
            let limit = body.get("limit").map(|v| v.to_string()).unwrap_or_default();
            // 页大小一并记下:探针吃过 limit=1 的亏,得有人把门。
            self.calls
                .lock()
                .unwrap()
                .push(format!("{types}|limit={limit}"));
            let reply = if types == "[1]" {
                self.songs
            } else {
                self.lists
            };
            match reply {
                Reply::Ok => Ok(ok_envelope(json!({ "favoriteInfos": [] }))),
                Reply::Refused => Ok(json!({ "result": { "resultCode": "990000" } })),
                Reply::Login => Err(SourceError::Login("401".to_string())),
            }
        }
        fn get_json(&self, url: &str, _token: Option<&str>) -> Result<Value, SourceError> {
            Err(SourceError::NotFound(format!("探针不发 GET: {url}")))
        }
        fn post_form(&self, url: &str, _form: &[(String, String)]) -> Result<Value, SourceError> {
            Err(SourceError::NotFound(format!("探针不发表单: {url}")))
        }
        fn get_text(&self, url: &str) -> Result<String, SourceError> {
            Err(SourceError::NotFound(format!("探针不下文本: {url}")))
        }
    }

    /// 带一份可用会话、自选网络实现的 api。
    fn signed_api_with(http: impl Http + 'static) -> HuaweiApi {
        let store = Arc::new(SessionStore::new());
        store.set(
            Some(Session {
                token: "tok".to_string(),
                sns_user_id: "u1".to_string(),
                expire_time: String::new(),
                ..Default::default()
            }),
            1,
        );
        HuaweiApi::with_base(http, "", store)
    }

    /// 歌单页读得出来就算会话可用,不必再去问收藏——收藏那一问在实测里靠不住。
    #[test]
    fn validate_session_trusts_the_playlist_page() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let api = signed_api_with(TypesAware {
            lists: Reply::Ok,
            // 收藏页故意设成一问就翻车的形态:真去问了一定能看出来。
            songs: Reply::Login,
            calls: calls.clone(),
        });
        assert!(api.validate_session().is_ok(), "歌单页能读就该判会话可用");
        assert_eq!(
            *calls.lock().unwrap(),
            vec!["[4,5,7]|limit=999".to_string()],
            "第一问就过了,不该再多花一次请求"
        );
    }

    /// 歌单页两档页大小都被挡回时,再问一次收藏页:单页报错不算数。
    #[test]
    fn validate_session_falls_back_to_the_favorite_page() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let api = signed_api_with(TypesAware {
            lists: Reply::Refused,
            songs: Reply::Ok,
            calls: calls.clone(),
        });
        assert!(api.validate_session().is_ok(), "收藏页能读就得认这个会话");
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                "[4,5,7]|limit=999".to_string(),
                "[4,5,7]|limit=50".to_string(),
                "[1]|limit=50".to_string(),
            ],
            "先走歌单页自带的大页退小页,再退到收藏页"
        );
    }

    /// 两页都被挡回:交回第一个错,业务码得留给上层写进日志。
    #[test]
    fn validate_session_keeps_first_code_when_both_refused() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let api = signed_api_with(TypesAware {
            songs: Reply::Refused,
            lists: Reply::Refused,
            calls: calls.clone(),
        });
        let err = api.validate_session().unwrap_err();
        assert!(
            matches!(&err, SourceError::Other(msg) if msg.contains("990000")),
            "要的是先问那一页的业务码: {err:?}"
        );
        assert_eq!(calls.lock().unwrap().len(), 3, "歌单两页加收藏一页");
    }

    /// 平台当面说凭据不行:立刻收工,别拿补问去洗白一个死 token。
    #[test]
    fn validate_session_stops_when_platform_rejects_credentials() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let api = signed_api_with(TypesAware {
            songs: Reply::Ok,
            lists: Reply::Login,
            calls: calls.clone(),
        });
        assert!(matches!(api.validate_session(), Err(SourceError::Login(_))));
        assert_eq!(calls.lock().unwrap().len(), 1, "凭据被判死就不该再问收藏页");
    }

    #[test]
    fn favorites_and_history_map_items() {
        let posts = vec![
            (
                FAVORITE_ALL_PATH,
                ok_envelope(
                    json!({ "favoriteInfos": [ { "contentID": "9", "contentName": "收藏曲" } ] }),
                ),
            ),
            (
                HISTORY_PATH,
                ok_envelope(
                    json!({ "contentSimpleInfos": [ { "contentID": "8", "contentName": "历史曲" } ] }),
                ),
            ),
        ];
        let api = signed_api(posts);
        assert_eq!(api.favorites("", 20).unwrap().items[0].title, "收藏曲");
        let history = api.history().unwrap();
        assert_eq!(history.items[0].title, "历史曲");
        assert!(!history.has_more, "历史是有限快照,不翻页");
    }

    #[test]
    fn playlists_dedupes_and_classifies_kind() {
        let payload = ok_envelope(json!({
            "favoriteInfos": [
                { "contentID": "a", "contentName": "我的自建", "contentType": 5 },
                { "contentID": "a", "contentName": "重复项", "contentType": 5 },
                { "contentID": "b", "contentName": "收录列表", "contentType": 4, "totalCount": "12" },
                { "contentID": "c", "contentName": "榜单", "contentType": 7 },
                { "contentID": "d", "contentName": "歌曲条目", "contentType": 1 }
            ]
        }));
        let api = signed_api(vec![(FAVORITE_ALL_PATH, payload)]);
        let lists = api.playlists().unwrap();
        assert_eq!(lists.len(), 3, "同 kind+id 去重,非歌单类型丢弃");
        assert_eq!(lists[0].kind, mingsi_proto::types::PlaylistKind::Owned);
        assert_eq!(lists[1].kind, mingsi_proto::types::PlaylistKind::Favorite);
        assert_eq!(lists[1].track_count, Some(12));
        assert_eq!(lists[2].kind, mingsi_proto::types::PlaylistKind::Chart);
    }

    #[test]
    fn playlist_detail_routes_by_kind() {
        let owned = ok_envelope(json!({
            "playListInfoEx": { "playListName": "我的", "playListSongInfoList": [ { "contentID": "1", "contentName": "自建曲" } ] }
        }));
        let api = signed_api(vec![(PLAYLIST_DETAIL_PATH, owned)]);
        let got = api.playlist_tracks("p1", "owned", "", 20).unwrap();
        assert_eq!(got.name.as_deref(), Some("我的"));
        assert_eq!(got.page.items[0].title, "自建曲");

        let collected = ok_envelope(json!({
            "musicListInfoEx": { "musicListName": "收录", "songSimpleInfos": [ { "contentID": "2", "contentName": "收录曲" } ] }
        }));
        let api = api_with(vec![(MUSICLIST_DETAIL_PATH, collected)], vec![]);
        let got = api.playlist_tracks("l2", "collected", "", 20).unwrap();
        assert_eq!(got.page.items[0].title, "收录曲", "收录歌单匿名可读");
        assert_eq!(got.name.as_deref(), Some("收录"));

        // 榜单现在是公开可读的一档,不再报不支持。
        let chart = ok_envelope(json!({
            "chartInfoEx": { "chartInfo": { "contentID": "M1", "contentName": "热歌榜", "totalCount": "30" },
                "songSimpleInfos": [ { "contentID": "3", "contentName": "榜首曲" } ] }
        }));
        let api = api_with(vec![(CHART_DETAIL_PATH, chart)], vec![]);
        let got = api.playlist_tracks("24926", "chart", "", 20).unwrap();
        assert_eq!(got.name.as_deref(), Some("热歌榜"), "标题取自 chartInfo 壳");
        assert_eq!(got.total, Some(30));
        assert_eq!(got.page.items[0].title, "榜首曲");

        let api = api_with(vec![], vec![]);
        assert!(matches!(
            api.playlist_tracks("", "collected", "", 20),
            Err(SourceError::Protocol(_))
        ));
        assert!(matches!(
            api.playlist_tracks("p1", "nonsense", "", 20),
            Err(SourceError::Unsupported(_))
        ));
    }

    #[test]
    fn playlist_bulk_page_falls_back_on_rejection() {
        // 大页被拒(典型是 HTTP 400)时,应当退回小页重扫而不是直接把错误丢给宿主。
        struct FlakyHttp {
            left_to_fail: Mutex<usize>,
            payload: Value,
        }
        impl Http for FlakyHttp {
            fn post_json(
                &self,
                _url: &str,
                _body: &Value,
                _token: Option<&str>,
            ) -> Result<Value, SourceError> {
                let mut left = self.left_to_fail.lock().unwrap();
                if *left > 0 {
                    *left -= 1;
                    return Err(SourceError::Protocol(
                        "接口返回 400(参数不被接受)".to_string(),
                    ));
                }
                Ok(self.payload.clone())
            }
            fn get_json(&self, _url: &str, _token: Option<&str>) -> Result<Value, SourceError> {
                unreachable!("歌单扫描不走 GET")
            }
            fn post_form(
                &self,
                _url: &str,
                _form: &[(String, String)],
            ) -> Result<Value, SourceError> {
                unreachable!("歌单扫描不走表单")
            }
            fn get_text(&self, _url: &str) -> Result<String, SourceError> {
                unreachable!("歌单扫描不下载文本")
            }
        }
        let store = Arc::new(SessionStore::new());
        store.set(
            Some(Session {
                token: "t".to_string(),
                sns_user_id: "u".to_string(),
                expire_time: String::new(),
                ..Default::default()
            }),
            1,
        );
        let api = HuaweiApi::with_base(
            FlakyHttp {
                left_to_fail: Mutex::new(1),
                payload: ok_envelope(json!({ "favoriteInfos": [
                    { "contentID": "a", "contentName": "甲", "contentType": 5 }
                ] })),
            },
            "",
            store,
        );
        let lists = api.playlists().unwrap();
        assert_eq!(lists.len(), 1, "退回重扫后拿到同一个歌单");
        assert_eq!(lists[0].kind, mingsi_proto::types::PlaylistKind::Owned);
    }

    #[test]
    fn login_exchange_needs_no_digest_and_reads_token_fields() {
        let api = api_with(
            vec![
                (
                    crate::session::TOKEN_ENDPOINT,
                    json!({ "access_token": "at-1" }),
                ),
                (
                    LOGIN_EX_PATH,
                    ok_envelope(json!({ "token": "mt", "snsUserID": "u9", "expireTime": "later" })),
                ),
            ],
            vec![],
        );
        let at = api
            .exchange_access_token(&[("grant_type".to_string(), "authorization_code".to_string())])
            .unwrap();
        assert_eq!(at.access_token, "at-1");
        // 平台没回 refresh_token 也接得住,只是下次到期就没得续了。
        assert_eq!(
            at,
            AccountTokens {
                access_token: "at-1".into(),
                shape: "access_token=str(4)".into(),
                ..Default::default()
            }
        );
        let session = api.login_ex(&at.access_token).unwrap();
        assert_eq!(session.sns_user_id, "u9");
        assert_eq!(session.account_key(), "huawei:u9");
        // 形状那一栏只给键名与长度,凭据本身一个字符都不许进去。
        let (_, music_shape) = api.login_ex_raw(&at.access_token).unwrap();
        assert!(
            !music_shape.contains("\"mt\""),
            "token 值不得出现在形状里: {music_shape}"
        );
        // 负载挂在 `result` 底下,形状就得把嵌套的键名一并报出来,不然这一眼观测什么都没看到。
        assert!(music_shape.contains("result.token=str(2)"), "{music_shape}");

        // 授权页带了 access_type=offline,这一路就该能拿到续期的本钱。
        let offline = api_with(
            vec![(
                crate::session::TOKEN_ENDPOINT,
                json!({ "access_token": "at-2", "refresh_token": "rt-2", "refresh_expires_in": "86400" }),
            )],
            vec![],
        );
        let kept = offline.exchange_access_token(&[]).unwrap();
        assert_eq!(kept.refresh_token, "rt-2");
        assert!(
            kept.refresh_expire_at > Utc::now().timestamp() + 86_300,
            "寿命得换算成绝对时刻: {}",
            kept.refresh_expire_at
        );

        // 响应缺字段 / token 交换失败都不能当成需要登录。
        let bad = api_with(vec![(crate::session::TOKEN_ENDPOINT, json!({}))], vec![]);
        assert!(matches!(
            bad.exchange_access_token(&[]),
            Err(SourceError::Protocol(_))
        ));
        let net = api_with(vec![], vec![]);
        assert!(matches!(
            net.exchange_access_token(&[]),
            Err(SourceError::NotFound(_))
        ));
    }

    #[test]
    fn signed_requests_carry_token() {
        let store = Arc::new(SessionStore::new());
        store.set(
            Some(Session {
                token: "music-token".to_string(),
                sns_user_id: "u".to_string(),
                expire_time: String::new(),
                ..Default::default()
            }),
            3,
        );
        let fixture = FixtureHttp::new(
            vec![(
                FILE_PATH,
                ok_envelope(json!({ "fileURL": "https://m.kuke.com/a.mp3" })),
            )],
            vec![],
        );
        let seen = fixture.seen_token.clone();
        let api = HuaweiApi::with_base(fixture, "", store);
        api.song_url("1", "standard", None).unwrap();
        assert_eq!(seen.lock().unwrap().as_deref(), Some("music-token"));
    }

    /// 运营/元数据那一组匿名端点:没会话也要能读,而且一个 token 都不准带。
    #[test]
    fn anonymous_catalog_group_needs_no_session_and_sends_no_token() {
        let fixture = FixtureHttp::new(
            vec![
                (
                    PAGE_DETAIL_PATH,
                    ok_envelope(json!({ "columnInfoExs": [
                        { "columnInfo": { "contentID": "c1", "contentName": "推荐歌单" },
                          "contentSimpleInfos": [ { "contentType": 4, "contentID": "p1", "contentName": "歌单" } ] }
                    ] })),
                ),
                (
                    ARTIST_TOP_PATH,
                    ok_envelope(json!({ "contentSimpleInfos": [
                        { "contentType": 3, "contentID": "ar1", "contentName": "歌手" } ] })),
                ),
                (
                    CHART_ALL_PATH,
                    ok_envelope(json!({ "chartSimpleInfos": [
                        { "chartSimpleInfo": { "contentID": "M1", "contentName": "热歌榜" } } ] })),
                ),
                (
                    CHART_DETAIL_PATH,
                    ok_envelope(json!({ "chartInfoEx": {
                        "chartInfo": { "contentID": "M1", "contentName": "热歌榜", "totalCount": 30 },
                        "songSimpleInfos": [ { "contentID": "s1", "contentName": "榜首" } ] } })),
                ),
                (
                    ALBUM_DETAIL_PATH,
                    ok_envelope(json!({ "albumInfoEx": {
                        "albumInfo": { "contentID": "a1", "contentName": "专辑", "releaseDate": "20030730160000" },
                        "songSimpleInfos": [ { "contentID": "s2", "contentName": "曲" } ] } })),
                ),
                (
                    ARTIST_DETAIL_PATH,
                    ok_envelope(json!({ "artistInfoEx": {
                        "artistInfo": { "contentID": "ar1", "contentName": "歌手" },
                        "albumSimpleInfos": [ { "contentID": "a2", "albumName": "专辑二" } ] } })),
                ),
                (
                    ARTIST_SONGS_PATH,
                    ok_envelope(json!({ "songSimpleInfos": [
                        { "contentID": "s3", "contentName": "代表作" } ] })),
                ),
            ],
            vec![],
        );
        let seen = fixture.seen_token.clone();
        let api = HuaweiApi::with_base(fixture, "", Arc::new(SessionStore::new()));
        assert_eq!(api.discover().unwrap().sections.len(), 1);
        assert_eq!(api.top_artists(50).unwrap().cards.len(), 1);
        assert_eq!(api.chart_lists(1, "", 20).unwrap().items.len(), 1);
        assert_eq!(
            api.playlist_tracks("M1", "chart", "", 20).unwrap().total,
            Some(30)
        );
        let album = api.album_detail("a1", "", 20).unwrap();
        assert_eq!(album.meta.release_date.as_deref(), Some("20030730160000"));
        assert_eq!(album.page.items.len(), 1);
        let artist = api.artist_detail("ar1", "", 20).unwrap();
        assert_eq!(artist.albums.len(), 1);
        assert_eq!(
            artist.tracks.items[0].title, "代表作",
            "曲目走 song/simple,不是 detail 里那份定长快照"
        );
        assert_eq!(*seen.lock().unwrap(), None, "匿名组一律不带 token");
    }

    #[test]
    fn network_errors_never_echo_urls_or_credentials() {
        let secret = "https://media.example/a.mp3?signature=TOKEN-SECRET";
        let error = network_error(minreq::Error::IoError(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            secret,
        )));
        let text = error.to_string();
        assert!(!text.contains(secret));
        assert!(!text.contains("TOKEN-SECRET"));
        assert!(text.contains("连接被重置"));
    }

    #[test]
    fn unsafe_media_url_error_omits_signed_query() {
        let secret = "https://evil.example/a.lrc?signature=TOKEN-SECRET";
        let error = MinreqHttp::new().get_text(secret).unwrap_err();
        let text = error.to_string();
        assert!(!text.contains(secret));
        assert!(!text.contains("TOKEN-SECRET"));
        assert!(text.contains("媒体域名不在白名单"));
    }

    #[test]
    fn paging_bounds_are_enforced() {
        assert_eq!(paging("", 0).unwrap(), (0, 50));
        assert_eq!(paging("40", 999).unwrap(), (40, 50));
        assert!(matches!(paging("x", 20), Err(SourceError::Protocol(_))));
        assert!(matches!(
            paging("2000000", 20),
            Err(SourceError::Protocol(_))
        ));
    }

    #[test]
    fn quality_type_and_limit_maps() {
        assert_eq!(quality_type("Lossless"), "3");
        assert_eq!(quality_type("standard"), "1");
        assert_eq!(quality_type(""), "1");
        assert_eq!(clamp_limit(0), 50);
        assert_eq!(clamp_limit(999), 50);
        assert_eq!(clamp_limit(10), 10);
    }

    /// 续期整条链路:该换的时候换,不该换的时候一下都不多敲。
    #[test]
    fn an_expiring_session_is_renewed_before_the_request_goes_out() {
        let store = Arc::new(SessionStore::new());
        store.set(
            Some(Session {
                token: "old".into(),
                sns_user_id: "u1".into(),
                expire_time: stamp_from_now(1800),
                refresh_token: "rt-old".into(),
                refresh_expire_at: Utc::now().timestamp() + 86_400,
                ..Default::default()
            }),
            4,
        );
        let fixture = FixtureHttp::new(
            vec![
                (
                    crate::session::TOKEN_ENDPOINT,
                    json!({
                        "access_token": "at-new",
                        "refresh_token": "rt-new",
                        "refresh_expires_in": 604_800,
                    }),
                ),
                (
                    LOGIN_EX_PATH,
                    ok_envelope(json!({
                        "token": "new",
                        "snsUserID": "u1",
                        "expireTime": stamp_from_now(7 * 24 * 3600),
                    })),
                ),
                (
                    FAVORITE_ALL_PATH,
                    ok_envelope(json!({ "favoriteInfos": [] })),
                ),
            ],
            vec![],
        );
        let seen = fixture.seen_token.clone();
        let api = HuaweiApi::with_base(fixture, "", store.clone());

        api.favorites("", 10).unwrap();

        assert_eq!(
            store.token().as_deref(),
            Some("new"),
            "业务请求前就该换成新 token"
        );
        let fresh = store.session().unwrap();
        assert_eq!(fresh.access_token, "at-new");
        assert_eq!(
            fresh.refresh_token, "rt-new",
            "轮换出来的 refresh_token 得留下"
        );
        assert_eq!(
            seen.lock().unwrap().as_deref(),
            Some("new"),
            "那一枪带出去的必须是新 token"
        );
        assert_eq!(
            store.revision(),
            0,
            "宿主那份还是旧的,ephemeral 得如实翻成脏"
        );
    }

    #[test]
    fn a_session_with_plenty_of_time_is_left_alone() {
        let store = Arc::new(SessionStore::new());
        store.set(
            Some(Session {
                token: "old".into(),
                sns_user_id: "u1".into(),
                expire_time: stamp_from_now(6 * 24 * 3600),
                refresh_token: "rt".into(),
                ..Default::default()
            }),
            4,
        );
        // 夹具里压根没挂 token 端点:真去续期就会以错误暴露出来。
        let api = HuaweiApi::with_base(
            FixtureHttp::new(
                vec![(
                    FAVORITE_ALL_PATH,
                    ok_envelope(json!({ "favoriteInfos": [] })),
                )],
                vec![],
            ),
            "",
            store.clone(),
        );
        api.favorites("", 10).unwrap();
        assert_eq!(store.token().as_deref(), Some("old"));
        assert_eq!(store.revision(), 4, "没续期就不该把落盘状态说成脏");
    }

    #[test]
    fn a_dead_token_without_a_refresh_token_is_not_resurrected() {
        // 老快照只有三个字段:到期了也续不动,原样发出去让平台的 401 定案。
        let store = Arc::new(SessionStore::new());
        store.set(
            Some(Session {
                token: "old".into(),
                sns_user_id: "u1".into(),
                expire_time: stamp_from_now(-60),
                ..Default::default()
            }),
            2,
        );
        let api = HuaweiApi::with_base(
            FixtureHttp::new(
                vec![(
                    FAVORITE_ALL_PATH,
                    ok_envelope(json!({ "favoriteInfos": [] })),
                )],
                vec![],
            ),
            "",
            store.clone(),
        );
        api.favorites("", 10).unwrap();
        assert_eq!(
            store.token().as_deref(),
            Some("old"),
            "续不动就别替平台做主"
        );
        assert_eq!(store.revision(), 2);

        let err = api.renew_session(&store.session().unwrap()).unwrap_err();
        assert!(matches!(err, SourceError::Login(_)), "{err:?}");
    }

    /// 按「送出去的是哪一张音乐 token」决定成败的假网络。
    ///
    /// 照的是实测形态:作废的音乐 token 请求 `file` 回的是业务码 990000 而不是 401;账号
    /// `access_token` 死了时 `loginEx` 会当面拒掉,说法可能是 990006 也可能只是万金油 990000。
    /// `post_form` 一律挂不上:有人去敲 OAuth 刷新那一支就当场暴露。
    struct TicketAware {
        /// `Some` = 账号票也死了,`loginEx` 拿 (业务码,原话) 当面拒掉这张票。
        account_refusal: Option<(&'static str, &'static str)>,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl Http for TicketAware {
        fn post_json(
            &self,
            url: &str,
            _body: &Value,
            token: Option<&str>,
        ) -> Result<Value, SourceError> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("{url}|{}", token.unwrap_or("-")));
            match url {
                FILE_PATH => {
                    if token == Some("new") {
                        return Ok(ok_envelope(json!({
                            "fileURL": "https://p1.dbankcdn.cn/a.m4a",
                            "duration": "200",
                        })));
                    }
                    Ok(json!({ "result": {
                        "resultCode": "990000",
                        "resultMessage": "System error!",
                    } }))
                }
                LOGIN_EX_PATH => {
                    if let Some((code, message)) = self.account_refusal {
                        return Ok(json!({ "result": {
                            "resultCode": code,
                            "resultMessage": message,
                        } }));
                    }
                    Ok(ok_envelope(json!({
                        "token": "new",
                        "snsUserID": "u1",
                        "expireTime": stamp_from_now(7 * 24 * 3600),
                    })))
                }
                _ => Err(SourceError::NotFound(format!("夹具无 {url}"))),
            }
        }
        fn get_json(&self, url: &str, _token: Option<&str>) -> Result<Value, SourceError> {
            Err(SourceError::NotFound(format!("夹具不接 GET {url}")))
        }
        fn post_form(&self, _url: &str, _form: &[(String, String)]) -> Result<Value, SourceError> {
            Err(SourceError::NotFound("夹具不接 OAuth 刷新".to_string()))
        }
        fn get_text(&self, _url: &str) -> Result<String, SourceError> {
            Err(SourceError::NotFound("夹具不下载文本".to_string()))
        }
    }

    /// 会话:音乐票写着六天后,账号票写着刚领不久。
    fn ticket_store(account_left: i64) -> Arc<SessionStore> {
        let store = Arc::new(SessionStore::new());
        store.set(
            Some(Session {
                token: "old".into(),
                sns_user_id: "u1".into(),
                expire_time: stamp_from_now(6 * 24 * 3600),
                access_token: "at-1".into(),
                access_expire_at: Utc::now().timestamp() + account_left,
                // 留着 `refresh_token` 才能验「第一级不行会去试第二级」。
                refresh_token: "rt-1".into(),
                ..Default::default()
            }),
            4,
        );
        store
    }

    /// 吃下一次业务码 → 换一张票 → 原样重发,三件事必须连成一圈。
    #[test]
    fn a_business_code_buys_one_renewal_and_a_replay() {
        let store = ticket_store(86_400);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let api = HuaweiApi::with_base(
            TicketAware {
                account_refusal: None,
                calls: calls.clone(),
            },
            "",
            store.clone(),
        );

        let playback = api.song_url("C001", "standard", None).unwrap();
        assert!(playback.url.contains("dbankcdn.cn"), "重发之后得真取出流");
        assert_eq!(store.token().as_deref(), Some("new"), "重发之前先把票换掉");
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                format!("{FILE_PATH}|old"),
                format!("{LOGIN_EX_PATH}|-"),
                format!("{FILE_PATH}|new"),
            ],
            "顺序得是「先吃一次拒绝,再换票,再重发」,而且换票只走 loginEx"
        );
    }

    /// 账号票的钟一响就该提前换票,一次拒绝都不必让用户吃到。
    #[test]
    fn the_account_token_clock_is_the_one_that_drives_renewal() {
        // 音乐票还剩六天,账号票只剩五分钟:该动身的是后一张。
        let store = ticket_store(300);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let api = HuaweiApi::with_base(
            TicketAware {
                account_refusal: None,
                calls: calls.clone(),
            },
            "",
            store.clone(),
        );

        api.song_url("C001", "standard", None).unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            vec![format!("{LOGIN_EX_PATH}|-"), format!("{FILE_PATH}|new")],
            "提前续上了就不该先吃一发 990000"
        );
    }

    /// 授权端点说这张账号票不行:报出来的该是「整条队列一起坏」,而且只敲一次。
    #[test]
    fn a_dead_account_token_is_reported_as_a_login_problem() {
        let store = ticket_store(86_400);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let api = HuaweiApi::with_base(
            TicketAware {
                account_refusal: Some(("990006", "User Authenticate failed : User token expired!")),
                calls: calls.clone(),
            },
            "",
            store.clone(),
        );

        let first = api.song_url("C001", "standard", None).unwrap_err();
        let text = first.to_string();
        assert!(matches!(first, SourceError::Login(_)), "{text}");
        assert!(text.contains("请重新登录"), "刷不动就得如实指路: {text}");
        // 带上 990006 才能证明两级都真走过了:先被 loginEx 当面拒,再才去碰刷新那一支。
        assert!(text.contains("990006"), "得把平台的判决一并带出来: {text}");
        assert_eq!(
            store.token().as_deref(),
            Some("old"),
            "换不成别把旧票弄丢了"
        );

        // 第二首:冷却没到,不该再敲授权端点;上一次那句判决还作数,不能改口报业务码。
        let second = api.song_url("C002", "standard", None).unwrap_err();
        assert!(
            matches!(second, SourceError::Login(_)),
            "刚被判死的票不能到第二首就改口成坏歌: {second}"
        );
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                format!("{FILE_PATH}|old"),
                format!("{LOGIN_EX_PATH}|-"),
                format!("{FILE_PATH}|old"),
            ],
            "第二轮只许多打一枪业务请求,不许再敲 loginEx"
        );
    }

    /// 平台不认账时只回一句万金油 990000 的那一种死法:一样得说成「要登录」。
    ///
    /// 实测碰上的就是这个形态:校验过得,票面写着七天,取流却全被 990000 挡住。
    #[test]
    fn a_generic_refusal_from_login_ex_is_still_a_login_problem() {
        let store = ticket_store(86_400);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let api = HuaweiApi::with_base(
            TicketAware {
                account_refusal: Some(("990000", "System error!")),
                calls: calls.clone(),
            },
            "",
            store.clone(),
        );

        let err = api.song_url("C001", "standard", None).unwrap_err();
        let text = err.to_string();
        assert!(matches!(err, SourceError::Login(_)), "{text}");
        assert!(text.contains("990000"), "重铸被拒那句得带出来: {text}");
        assert!(text.contains("请重新登录"), "得给用户一条出路: {text}");
        assert!(store.expired(), "取流与重铸一起被拒,登录态就该标上过期");
        assert_eq!(
            *calls.lock().unwrap(),
            vec![format!("{FILE_PATH}|old"), format!("{LOGIN_EX_PATH}|-")],
            "自救认输了就不该再拿同一张废票重发一次"
        );

        // 下一首:冷却期内不再敲授权端点,判决也不改口。
        let second = api.song_url("C002", "standard", None).unwrap_err();
        assert!(
            matches!(second, SourceError::Login(_)),
            "上一首刚被判死,这一首跟着一起停: {second}"
        );
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                format!("{FILE_PATH}|old"),
                format!("{LOGIN_EX_PATH}|-"),
                format!("{FILE_PATH}|old"),
            ],
            "第二轮只许重发一次取流"
        );
    }

    /// 没有自救本钱的老快照:业务码就是业务码,不替平台改判成登录问题。
    #[test]
    fn a_refusal_with_no_way_to_renew_stays_a_business_code() {
        let api = signed_api(vec![(
            FILE_PATH,
            json!({ "result": { "resultCode": "990000", "resultMessage": "System error!" } }),
        )]);
        let err = api.song_url("C001", "standard", None).unwrap_err();
        match err {
            SourceError::Other(text) => {
                assert!(text.contains("990000"), "{text}");
                assert!(text.contains("System error!"), "平台原话得带上: {text}");
            }
            other => panic!("救不了不等于凭据死了: {other:?}"),
        }
    }
}
