//! 华为音乐响应 JSON → 协议类型的纯映射层。
//!
//! 字段名与兜底链对齐参考实现 `internal/huawei/library.go`(`providerTrack`/`normalize`)、
//! `playback.go`(`ResolvePlayback`/`lyricFields`)。三处反复踩坑的地方在这里收口:
//!
//! - **负载位置**:业务字段可能在顶层也可能嵌在 `result` 下 → [`dig`] 两处都找。
//! - **松散类型**:时长/码率/分页常是字符串,`contentExInfo` 是**二次编码的 JSON 字符串**
//!   → 统一走 [`maybe_object`],解析失败当没有,绝不猜成有效的 0。
//! - **资源地址**:音频/封面/歌词地址必须过 [`safe_resource_url`] 才允许离开本 crate,
//!   免得平台响应把客户端指到任意主机。
//!
//! 测试用保持字段结构的人工匿名样本(契约 §8:真实响应是私有材料,禁止进单测)。

use mingsi_proto::error::SourceError;
use mingsi_proto::types::{
    Access, Album, Artist, DiscoverCard, DiscoverKind, DiscoverPage, DiscoverSection, EntityRef,
    Page, Playback, Playlist, PlaylistKind, Track, https_host,
};
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};

/// 媒体资源允许的域名后缀,与 descriptor 的 resourceDomains 同源。
const RESOURCE_SUFFIXES: &[&str] = &[".dbankcdn.cn", ".tingmall.com", ".kuke.com"];

/// 顶层或 `result` 下找同一个键。
fn dig<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.get(key)
        .or_else(|| v.get("result").and_then(|r| r.get(key)))
}

/// 业务成功码。HTTP 2xx 只是必要条件,`result.resultCode == "000000"` 才是成功。
pub fn ensure_ok(resp: &Value) -> Result<(), SourceError> {
    let code = resp
        .get("result")
        .and_then(|r| r.get("resultCode"))
        .or_else(|| resp.get("resultCode"));
    match code.map(code_str) {
        Some(s) if s == "000000" => Ok(()),
        Some(s) => {
            // 带上平台自己的那句话:光凭数字码分不出「凭据死了」还是「这一问本身不合」。
            let note = business_note(resp);
            // 凭据判决落成 `Login`:上层靠这个分类才能停下整条队列而不是逐首跳过。
            if CREDENTIAL_CODES.contains(&s.as_str()) {
                return Err(SourceError::Login(match note {
                    Some(note) => format!("华为音乐凭据被拒 {s}:{note}"),
                    None => format!("华为音乐凭据被拒 {s}"),
                }));
            }
            Err(SourceError::Other(match note {
                Some(note) => format!("华为音乐业务码 {s}:{note}"),
                None => format!("华为音乐业务码 {s}"),
            }))
        }
        None => Err(SourceError::Protocol(
            "响应缺少 result.resultCode".to_string(),
        )),
    }
}

/// 平台当面拒凭据的业务码。只收实测见过的:`990006` 直说 "User token expired!",本身就是一张
/// 凭据判决;`990000`「System error!」是万金油(会话有效时也吃过,去掉 token 同一问反倒
/// 成功),拿它反证「凭据死了」会把平台自己的报错说成用户未登录。
const CREDENTIAL_CODES: &[&str] = &["990006"];

/// 业务失败时平台给的一句话。没有就给 None,绝不编。截到 160 字,
/// 免得哪天这句里塞进个签名地址之类把日志搅脏。
///
/// 键名以实测为准:回包给的是 `resultMessage`(成功时 "Success!",token 作废时
/// "System error!"),其余三个是别的服务端形态的兜底。
fn business_note(resp: &Value) -> Option<String> {
    ["resultMessage", "resultMsg", "message", "msg"]
        .iter()
        .find_map(|key| dig(resp, key).and_then(Value::as_str))
        .and_then(nonempty)
        .map(|s| s.chars().take(160).collect())
}

fn code_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn nonempty(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

fn as_str(v: Option<&Value>) -> Option<String> {
    v.and_then(|x| x.as_str()).and_then(nonempty)
}

/// contentID 一类不透明标识:数字或字符串都转成字符串,空则 None。
fn opt_id(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) => nonempty(s),
        Some(Value::Number(n)) => nonempty(&n.to_string()),
        _ => None,
    }
}

/// 依次取第一个非空值(对齐参考实现的 `first(...)`)。
fn first(values: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    values.into_iter().flatten().next()
}

/// 秒数:数字或数字字符串都转 f64;负数、NaN、Inf 一律视为未知(不默认 0)。
fn seconds(v: Option<&Value>) -> Option<f64> {
    let raw = match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    }?;
    if raw.is_finite() && raw >= 0.0 {
        Some(raw)
    } else {
        None
    }
}

/// hasNextPage 可能是 bool、"true"/"1" 字符串或 1。
fn truthy(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => matches!(s.trim(), "true" | "1"),
        Some(Value::Number(n)) => n.as_i64().map(|i| i != 0).unwrap_or(false),
        _ => false,
    }
}

/// 二次编码宽容:把值当对象看。对象原样取,字符串形式的 JSON 解开再看,
/// 专门对付 `contentExInfo` 这类套了一层字符串的负载。
fn as_object(v: Option<&Value>) -> Option<Value> {
    match v? {
        obj @ Value::Object(_) => Some(obj.clone()),
        Value::String(s) => serde_json::from_str::<Value>(s)
            .ok()
            .filter(|p| p.is_object()),
        _ => None,
    }
}

/// 资源地址是否可信任:HTTPS + 无 userinfo + 默认端口 + 命中白名单**真子域**。
pub fn safe_resource_url(url: &str) -> bool {
    let Some(host) = https_host(url) else {
        return false;
    };
    RESOURCE_SUFFIXES
        .iter()
        .any(|sfx| host.ends_with(sfx) && host.len() > sfx.len())
}

/// 封面:picture.{big,middle,small}ImgURL > coverUrl > cover,且必须过白名单。
fn picture_url(song: &Value) -> Option<String> {
    let pic = song.get("picture");
    [
        pic.and_then(|p| p.get("bigImgURL")),
        pic.and_then(|p| p.get("middleImgURL")),
        pic.and_then(|p| p.get("smallImgURL")),
        song.get("coverUrl"),
        song.get("cover"),
    ]
    .into_iter()
    .flatten()
    .filter_map(|v| as_str(Some(v)))
    .find(|url| safe_resource_url(url))
}

/// 艺人:优先 artistNamePairs(每项 artistName/name、artistID/id 兜底),
/// 否则 artistName 数组配 artistID 数组,再否则 artistName/singerName 单串按 `/`、`,` 拆分。
fn map_artists(song: &Value) -> Vec<Artist> {
    if let Some(pairs) = song.get("artistNamePairs").and_then(|v| v.as_array()) {
        let out: Vec<Artist> = pairs
            .iter()
            .filter_map(|p| {
                let name = first([as_str(p.get("artistName")), as_str(p.get("name"))])?;
                Some(Artist {
                    id: first([opt_id(p.get("artistID")), opt_id(p.get("id"))]),
                    name,
                    cover_url: None,
                })
            })
            .collect();
        if !out.is_empty() {
            return out;
        }
    }
    let single_id = || {
        song.get("artistID")
            .and_then(|v| v.as_array())
            .filter(|a| a.len() == 1)
            .and_then(|a| opt_id(a.first()))
    };
    match song.get("artistName") {
        Some(Value::Array(names)) => {
            let ids = song.get("artistID").and_then(|v| v.as_array());
            names
                .iter()
                .enumerate()
                .filter_map(|(i, n)| {
                    let name = n.as_str().and_then(nonempty)?.to_string();
                    Some(Artist {
                        id: ids.and_then(|a| a.get(i)).and_then(|v| opt_id(Some(v))),
                        name,
                        cover_url: None,
                    })
                })
                .collect()
        }
        Some(Value::String(_)) | None => {
            let joined = first([
                as_str(song.get("artistName")),
                as_str(song.get("singerName")),
            ]);
            joined
                .map(|s| {
                    s.split(['/', ','])
                        .filter_map(nonempty)
                        .map(|name| Artist {
                            id: single_id(),
                            name,
                            cover_url: None,
                        })
                        .collect()
                })
                .unwrap_or_default()
        }
        _ => Vec::new(),
    }
}

/// 曲目时长:顶层 duration > contentExInfo.duration > contentExInfo.fileInfos[].duration。
/// fileInfos 常按清晰度重复,取第一个正时长;缺失与 0 都当未知,不伪造 0:00。
fn song_duration(song: &Value) -> Option<f64> {
    seconds(song.get("duration"))
        .filter(|seconds| *seconds > 0.0)
        .or_else(|| {
            let extra = as_object(song.get("contentExInfo"))?;
            seconds(extra.get("duration"))
                .filter(|seconds| *seconds > 0.0)
                .or_else(|| {
                    extra.get("fileInfos")?.as_array()?.iter().find_map(|info| {
                        seconds(info.get("duration")).filter(|seconds| *seconds > 0.0)
                    })
                })
        })
}

/// 归一条目。缺 id 或缺标题直接丢弃——宁可少一行,不给宿主一条放不了的记录。
fn normalize_song(song: &Value) -> Option<Track> {
    let id = first([
        opt_id(song.get("contentID")),
        opt_id(song.get("contentId")),
        opt_id(song.get("songCode")),
    ])?;
    let title = first([
        as_str(song.get("contentName")),
        as_str(song.get("songName")),
    ])?;
    let cover = picture_url(song);
    let pair = as_object(song.get("albumNamePair"));
    let album_id = first([
        opt_id(song.get("albumID")),
        opt_id(song.get("albumId")),
        pair.as_ref().and_then(|p| opt_id(p.get("id"))),
        pair.as_ref().and_then(|p| opt_id(p.get("albumID"))),
    ]);
    let album_name = first([
        as_str(song.get("albumName")),
        pair.as_ref().and_then(|p| as_str(p.get("name"))),
        pair.as_ref().and_then(|p| as_str(p.get("albumName"))),
    ]);
    // 参考实现要求 id 与 name 同时成立才算有专辑。
    let album = match (album_id, album_name) {
        (Some(id), Some(title)) => Some(Album {
            id: Some(id),
            title,
            cover_url: cover.clone(),
        }),
        _ => None,
    };
    Some(Track {
        source: String::new(),
        id,
        title,
        artists: map_artists(song),
        album,
        cover_url: cover,
        duration_seconds: song_duration(song),
        version: None,
    })
}

/// 搜索响应 shape 的脱敏诊断。只收集键名与计数,绝不保存字段值。
#[derive(Debug, Clone, Default)]
pub struct SearchDiagnostics {
    pub raw_items: usize,
    pub mapped_items: usize,
    pub covers: usize,
    pub durations: usize,
    pub item_keys: BTreeSet<String>,
    pub nested_keys: BTreeSet<String>,
}

impl SearchDiagnostics {
    /// 给宿主日志用的一行。键名可能暴露接口 schema,但不会暴露 token、签名地址或用户数据。
    pub fn trace_line(&self) -> String {
        format!(
            "raw={} mapped={} covers={} durations={} item_keys={:?} nested_keys={:?}",
            self.raw_items,
            self.mapped_items,
            self.covers,
            self.durations,
            self.item_keys,
            self.nested_keys
        )
    }
}

/// 一份响应的字段形状:键名(嵌套的写作 `父.子`)+ 各自的类型,串只报长度。
///
/// 存在的理由是登录链路只能对着真机看:平台到底下发了哪些字段,直接决定了手里有没有
/// 没用上的本钱(`refresh_expires_in` 到底给没给、`expires_in` 是不是真的一小时)。
/// 串一律不落值——token、签名地址、用户数据都从这一层过。数字则原样报,因为要看的就是
/// `expires_in` 这一类期限字段。
///
/// 业务响应爱把负载挂在 `result` 底下,只看顶层会压成一行 `result=obj(4)`,一个字段名都读
/// 不到,所以往里钻一层。再深就只报条目数:形状是抄进日志用的,不能长成一篇文章。
pub fn shape(resp: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    match resp {
        Value::Object(map) => {
            for (key, child) in map {
                shape_entry(key, child, SHAPE_NESTED_DEPTH, &mut parts);
            }
        }
        other => parts.push(format!("value={}", shape_of_value(other))),
    }
    // 排过序,同一个响应两次成型完全一致,日志才对得上。
    parts.sort();
    parts.join(" ")
}

/// 对象还能往里钻几层。
const SHAPE_NESTED_DEPTH: usize = 1;

/// 把单个字段(含其下一层子字段)的形状并进 `parts`,`path` 是它到根的点号路径。
fn shape_entry(path: &str, value: &Value, depth: usize, parts: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            parts.push(format!("{path}=obj({})", map.len()));
            if depth == 0 {
                return;
            }
            for (key, child) in map {
                shape_entry(&format!("{path}.{key}"), child, depth - 1, parts);
            }
        }
        other => parts.push(format!("{path}={}", shape_of_value(other))),
    }
}

/// 单个值的形状:类型打头,串给字符数,数组与对象给条目数,数字给本身。
fn shape_of_value(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(flag) => format!("bool({flag})"),
        Value::Number(n) => n.to_string(),
        Value::String(s) => format!("str({})", s.chars().count()),
        Value::Array(list) => format!("arr({})", list.len()),
        Value::Object(map) => format!("obj({})", map.len()),
    }
}

/// 搜索分页:直接走通用的 [`to_page`]。
pub fn to_search_page(resp: &Value, start: usize) -> Page<Track> {
    search_page_and_diagnostics(resp, start).0
}

/// 同时产出条目与脱敏 shape,供真实接口验收定位字段路径。
pub fn search_page_and_diagnostics(resp: &Value, start: usize) -> (Page<Track>, SearchDiagnostics) {
    let page = to_page(resp, "songSimpleInfos", start);
    let list = raw_items(resp, "songSimpleInfos");
    let mut diagnostics = SearchDiagnostics {
        raw_items: list.len(),
        mapped_items: page.items.len(),
        covers: page
            .items
            .iter()
            .filter(|track| track.cover_url.is_some())
            .count(),
        durations: page
            .items
            .iter()
            .filter(|track| track.duration_seconds.is_some())
            .count(),
        ..SearchDiagnostics::default()
    };
    for item in &list {
        if let Some(obj) = item.as_object() {
            diagnostics.item_keys.extend(obj.keys().cloned());
        }
        // 只再下钻一层已知包装对象,足够区分 picture / contentExInfo / songInfo 等路径。
        for wrapper in [
            "contentExInfo",
            "picture",
            "albumNamePair",
            "songInfo",
            "song",
            "contentInfo",
        ] {
            if let Some(inner) = as_object(item.get(wrapper))
                && let Some(obj) = inner.as_object()
            {
                for (key, value) in obj {
                    diagnostics.nested_keys.insert(format!("{wrapper}.{key}"));
                    if let Some(items) = value.as_array() {
                        for item in items.iter().take(8) {
                            if let Some(item_obj) = item.as_object() {
                                for child_key in item_obj.keys() {
                                    diagnostics
                                        .nested_keys
                                        .insert(format!("{wrapper}.{key}[].{child_key}"));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    (page, diagnostics)
}

/// 取业务负载里的数组字段(顶层或 `result` 下),键不存在时给空。
pub fn raw_items(resp: &Value, key: &str) -> Vec<Value> {
    dig(resp, key)
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
}

/// 通用曲目分页。`key` 是列表字段名,`start` 是本次请求的偏移。
///
/// `next` 游标是**已消费的原始行数**(start + 原始条数),不是 start + limit——被丢弃的
/// 畸形行也占位置,用 limit 会重复或跳过条目;空页时即便 hasNextPage 为真也不翻页。
pub fn to_page(resp: &Value, key: &str, start: usize) -> Page<Track> {
    let list = raw_items(resp, key);
    let raw_count = list.len();
    let items = list.iter().filter_map(normalize_song).collect();
    let has_more = truthy(dig(resp, "hasNextPage")) && raw_count > 0;
    Page {
        items,
        next_cursor: if has_more {
            (start + raw_count).to_string()
        } else {
            String::new()
        },
        has_more,
    }
}

/// 歌单详情分页:负载多套一层壳(`playListInfoEx` / `musicListInfoEx`),壳本身可能是
/// 二次编码的 JSON 串,因此统一走 [`as_object`]。
pub fn to_playlist_detail_page(
    resp: &Value,
    wrapper: &str,
    key: &str,
    start: usize,
) -> Page<Track> {
    let Some(inner) = as_object(dig(resp, wrapper)) else {
        return Page {
            items: Vec::new(),
            next_cursor: String::new(),
            has_more: false,
        };
    };
    let list = inner
        .get(key)
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let raw_count = list.len();
    // 收藏接口的条目直接把歌曲字段摊平,歌单详情则常把歌曲再套一层 songInfo/song。
    let items = list
        .iter()
        .filter_map(|item| normalize_song(item).or_else(|| normalize_song(&nested_song(item))))
        .collect();
    let has_more = truthy(inner.get("hasNextPage")) && raw_count > 0;
    Page {
        items,
        next_cursor: if has_more {
            (start + raw_count).to_string()
        } else {
            String::new()
        },
        has_more,
    }
}

/// 条目自身归一失败时,尝试它内嵌的歌曲对象。
fn nested_song(item: &Value) -> Value {
    for key in ["songSimpleInfos", "songInfo", "song", "contentInfo"] {
        match item.get(key) {
            Some(Value::Array(arr)) => {
                if let Some(first) = arr.first() {
                    return first.clone();
                }
            }
            Some(v @ (Value::Object(_) | Value::String(_))) => {
                if let Some(obj) = as_object(Some(v)) {
                    return obj;
                }
            }
            _ => {}
        }
    }
    item.clone()
}

/// 歌单详情壳里的标题字段(自建/收录两套命名)。
pub fn playlist_detail_name(resp: &Value, wrapper: &str) -> Option<String> {
    let inner = as_object(dig(resp, wrapper))?;
    let shallow = first([
        as_str(inner.get("playListName")),
        as_str(inner.get("musicListName")),
        as_str(inner.get("name")),
        as_str(inner.get("title")),
    ]);
    // 收录歌单把元信息又往下塞了一层 `musicListDetail`,而且字段名换成了 `contentName`:
    // 只读上面那四个键,标题就永远是 None。
    shallow.or_else(|| {
        for nested in [
            "musicListDetail",
            "playListInfo",
            "listInfo",
            "musicListInfo",
        ] {
            if let Some(name) = as_object(inner.get(nested)).and_then(|b| {
                first([
                    as_str(b.get("contentName")),
                    as_str(b.get("name")),
                    as_str(b.get("title")),
                ])
            }) {
                return Some(name);
            }
        }
        None
    })
}

/// 详情壳里的元信息块:榜单 `chartInfoEx.chartInfo`、专辑 `albumInfoEx.albumInfo`、
/// 艺人 `artistInfoEx.artistInfo` 是同一个形状(内容四件套 + 计数 + 描述)。
pub fn info_block(resp: &Value, wrapper: &str, info: &str) -> Option<Value> {
    as_object(dig(resp, wrapper))?
        .get(info)
        .and_then(|v| as_object(Some(v)))
}

/// 榜单 / 专辑 / 艺人详情的头部信息。三项详情共用一份,免得同一个字段名抄三遍。
#[derive(Debug, Clone, Default)]
pub struct DetailMeta {
    pub title: Option<String>,
    /// 副标题:专辑那一项通常是歌手名,艺人那一项是流派。
    pub subtitle: Option<String>,
    pub cover_url: Option<String>,
    pub description: Option<String>,
    /// 条目数:榜单/专辑看 `totalCount`,艺人只有 `songNum`。
    pub count: Option<u32>,
    /// `releaseDate` 原文,形如 `20030730160000`。拿不到为 None。
    pub release_date: Option<String>,
}

pub fn detail_meta(resp: &Value, wrapper: &str, info: &str) -> DetailMeta {
    let Some(block) = info_block(resp, wrapper, info) else {
        return DetailMeta::default();
    };
    DetailMeta {
        title: first([
            as_str(block.get("contentName")),
            as_str(block.get("name")),
            as_str(block.get("title")),
        ]),
        subtitle: first([
            as_str(block.get("subTitle")),
            as_str(block.get("artistName")),
        ]),
        cover_url: picture_url(&block),
        description: first([
            as_str(block.get("description")),
            as_str(block.get("introduction")),
        ]),
        count: count(block.get("totalCount")).or_else(|| count(block.get("songNum"))),
        release_date: block
            .get("releaseDate")
            .and_then(number_text)
            .filter(|s| s.chars().any(|c| c != '0')),
    }
}

/// `20030730160000` → `"2003"`。平台只给到日,但页头那一行灰字只要年份就够看了;
/// 前四位不是数字、或落在流行年代区间之外的一律当不知道,不拿半截数字冒充年份。
pub fn release_year(raw: Option<&str>) -> Option<String> {
    let head: String = raw?.chars().take(4).collect();
    let year: u32 = head.parse().ok()?;
    (1900..=2199).contains(&year).then_some(head)
}

/// 取「壳 → 数组」那一层:榜单/专辑/艺人的曲目与专辑都挂在壳里,壳本身可能是二次编码的串。
pub fn wrapper_items(resp: &Value, wrapper: &str, key: &str) -> Vec<Value> {
    as_object(dig(resp, wrapper))
        .and_then(|inner| inner.get(key).and_then(|v| v.as_array()).cloned())
        .unwrap_or_default()
}

/// 壳里的数组 → 已归一的曲目。详情之外还要拿它做补量判断,所以不收 `Page`。
pub fn wrapper_tracks(resp: &Value, wrapper: &str, key: &str) -> Vec<Track> {
    wrapper_items(resp, wrapper, key)
        .iter()
        .filter_map(|item| normalize_song(item).or_else(|| normalize_song(&nested_song(item))))
        .collect()
}

/// 榜单 / 专辑 / 艺人详情共用:套壳取曲目。
pub fn to_detail_page(resp: &Value, wrapper: &str, key: &str, start: usize) -> Page<Track> {
    to_playlist_detail_page(resp, wrapper, key, start)
}

/// 内容对象 → 专辑。缺 id 或缺名字就不要了,详情端点拿它只会回一句不存在。
fn to_album(item: &Value) -> Option<Album> {
    Some(Album {
        id: Some(first([
            opt_id(item.get("contentID")),
            opt_id(item.get("contentId")),
            opt_id(item.get("albumCode")),
        ])?),
        title: first([
            as_str(item.get("contentName")),
            as_str(item.get("albumName")),
            as_str(item.get("name")),
        ])?,
        cover_url: picture_url(item),
    })
}

/// 壳里的数组 → 专辑列表(艺人的 `albumSimpleInfos`)。
pub fn to_wrapper_albums(resp: &Value, wrapper: &str, key: &str) -> Vec<Album> {
    wrapper_items(resp, wrapper, key)
        .iter()
        .filter_map(to_album)
        .collect()
}

/// 发现页一栏里卡片的档位。同一栏只允许一种,混排的那几种在本端实测里没出现过。
fn card_slot(code: i32) -> Option<(DiscoverKind, &'static str)> {
    match code {
        1 => Some((DiscoverKind::Tracks, "track")),
        2 => Some((DiscoverKind::Albums, "album")),
        3 => Some((DiscoverKind::Artists, "artist")),
        4 => Some((DiscoverKind::Playlists, "playlist")),
        7 => Some((DiscoverKind::Charts, "playlist")),
        _ => None,
    }
}

/// 首页/歌手榜的一条内容 → 一张卡片。认不出的档位一律丢。
pub fn to_card(item: &Value) -> Option<(DiscoverKind, DiscoverCard)> {
    let code = item
        .get("contentType")
        .and_then(number_text)
        .and_then(|s| s.parse::<i32>().ok())?;
    let (kind, target) = card_slot(code)?;
    let id = first([opt_id(item.get("contentID")), opt_id(item.get("contentId"))])?;
    let title = as_str(item.get("contentName"))?;
    let cover_url = picture_url(item);
    let subtitle = as_str(item.get("subTitle"));
    let track_count = count(item.get("totalCount")).or_else(|| count(item.get("onlineCount")));
    // 歌曲档多一道关:`normalize_song` 还要验时长与专辑字段,通不过就不如不摆这张卡。
    let track = (kind == DiscoverKind::Tracks)
        .then(|| normalize_song(item))
        .flatten();
    if kind == DiscoverKind::Tracks && track.is_none() {
        return None;
    }
    // 「最新音乐」那一类运营入口也标成专辑(2),但 id 是 `a001` 这种假码、条目数写着 0:
    // 拿它去要详情只会回一句不存在,所以在这一层就拦掉。字段没给不能当 0,否则误杀真专辑。
    if kind == DiscoverKind::Albums && track_count == Some(0) {
        return None;
    }
    let mut target_ref = EntityRef {
        source: String::new(),
        kind: target.to_string(),
        id,
        playlist_kind: None,
    };
    // 榜单在协议里就是「一种歌单」,靠 `playlistKind` 让宿主走榜单端点。
    if kind == DiscoverKind::Charts {
        target_ref.playlist_kind = Some(PlaylistKind::Chart);
    }
    Some((
        kind,
        DiscoverCard {
            title,
            subtitle,
            cover_url,
            target: target_ref,
            track,
            track_count: (kind != DiscoverKind::Tracks)
                .then_some(track_count)
                .flatten(),
        },
    ))
}

/// 首页栏目 → 发现页。先只留能点开的内容(广告位、Banner、快捷入口这些没有对应的
/// 详情页,收进来只会画出一排点不动的卡片),再归成页面上固定的那几类。
///
/// 一栏取第一张卡的档位为准,同栏里其余档位的卡片丢掉 —— 排版是按档位选形状的,
/// 一栏里混两种形状看着比少几张卡更成问题。
pub fn to_discover(resp: &Value) -> DiscoverPage {
    let mut raw = Vec::new();
    for column in raw_items(resp, "columnInfoExs") {
        let Some(info) = as_object(column.get("columnInfo")) else {
            continue;
        };
        let Some(title) = first([
            as_str(info.get("contentName")),
            as_str(info.get("columnKey")),
        ]) else {
            continue;
        };
        let id = opt_id(info.get("contentID")).unwrap_or_else(|| title.clone());
        let mut cards: Vec<DiscoverCard> = Vec::new();
        let mut slot: Option<DiscoverKind> = None;
        for item in column
            .get("contentSimpleInfos")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let Some((kind, card)) = to_card(&item) else {
                continue;
            };
            match slot {
                None => slot = Some(kind),
                Some(want) if want != kind => continue,
                Some(_) => {}
            }
            cards.push(card);
        }
        if cards.is_empty() {
            continue;
        }
        raw.push(DiscoverSection {
            id,
            title,
            kind: slot.unwrap_or(DiscoverKind::Tracks),
            cards,
        });
    }
    DiscoverPage {
        sections: categorize(raw),
        next_cursor: String::new(),
        has_more: false,
    }
}

/// 发现页固定的四类。数组顺序就是页面上的顺序;第五类「热门歌手」不来自首页,
/// 见 [`crate::source`] 里补的那一栏。
const CATEGORIES: [(&str, &str); 4] = [
    ("reco", "推荐"),
    ("charts", "排行榜"),
    ("radar", "热点雷达"),
    ("film", "影视音乐"),
];

/// 一栏归到哪一类,拿栏名里的词对。先试更专门的词:栏名是运营随时改的,
/// 「热点雷达」这种专名哪天多带上「推荐」二字就会被泛词抢走,所以「推荐」排最后。
/// 「榜」排在「影视」之后:「影视热榜」这种复合名归影视更贴切。
fn category_of(title: &str) -> Option<usize> {
    let lower = title.to_lowercase();
    let hit = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    if hit(&["雷达", "热点"]) {
        return Some(2);
    }
    if hit(&["影视", "原声", "ost", "综艺", "电视", "电影"]) {
        return Some(3);
    }
    if hit(&["榜"]) {
        return Some(1);
    }
    if hit(&["推荐"]) {
        return Some(0);
    }
    None
}

/// 一类攒到一半的样子。档位先空着:哪一栏先落地就按它的形状算,后面的同栏得跟它一致。
struct Bucket {
    id: &'static str,
    title: &'static str,
    kind: Option<DiscoverKind>,
    /// 已经收过的目标实体,`kind` + `id`。平台会把同一个榜摆在两栏里。
    seen: HashSet<(String, String)>,
    cards: Vec<DiscoverCard>,
}

/// 首页那十几栏运营位 → 页面上固定的几类。归不上号的(VIP 专区、Hi-Res、Banner)整栏丢掉:
/// 栏位是运营随时换的,页面不能跟着抖 —— 分好类才谈得上「一眼找得到」。
///
/// 同类多栏合成一栏并按目标去重:实测里「热歌榜」同时出现在「排行榜」与
/// 「榜单:时下正流行」两栏,留两遍就是同一排卡片摆两次。
pub fn categorize(sections: Vec<DiscoverSection>) -> Vec<DiscoverSection> {
    let mut buckets: Vec<Bucket> = CATEGORIES
        .iter()
        .map(|(id, title)| Bucket {
            id,
            title,
            kind: None,
            seen: HashSet::new(),
            cards: Vec::new(),
        })
        .collect();
    for section in sections {
        let Some(ix) = category_of(&section.title) else {
            continue;
        };
        let bucket = &mut buckets[ix];
        match bucket.kind {
            None => bucket.kind = Some(section.kind),
            // 形状已经定了,对不上的整栏让位:一栏里一半方一半圆比少几张卡更糟。
            Some(want) if want != section.kind => continue,
            Some(_) => {}
        }
        for card in section.cards {
            // 曲目卡的图与信息挂在 `track` 上,`target` 也可能没给 id;那种没得比,直接留。
            let key = (card.target.kind.clone(), card.target.id.clone());
            if !card.target.id.is_empty() && !bucket.seen.insert(key) {
                continue;
            }
            bucket.cards.push(card);
        }
    }
    buckets
        .into_iter()
        .filter(|bucket| !bucket.cards.is_empty())
        .map(|bucket| DiscoverSection {
            id: bucket.id.to_string(),
            title: bucket.title.to_string(),
            kind: bucket.kind.unwrap_or_default(),
            cards: bucket.cards,
        })
        .collect()
}

/// 歌手榜 → 发现页的一栏。首页那 29 栏里没有艺人卡,而艺人页总得有个入口。
/// 这一栏的档位写死 Artists:响应里混进来的其他档位卡片没有对应的歌手页可进。
pub fn to_artist_section(resp: &Value, id: &str, title: &str) -> DiscoverSection {
    let cards = raw_items(resp, "contentSimpleInfos")
        .iter()
        .filter_map(to_card)
        .filter(|(kind, _)| *kind == DiscoverKind::Artists)
        .map(|(_, card)| card)
        .collect();
    DiscoverSection {
        id: id.to_string(),
        title: title.to_string(),
        kind: DiscoverKind::Artists,
        cards,
    }
}

/// 收藏端点 → 歌单列表。`contentType` 决定档位:5=自建、4=收录、7=榜单,其余(如 1=歌曲)丢弃。
///
/// 同一批次内按 (kind, id) 去重:平台会把同一个歌单在不同 contentTypes 下重复投递。
pub fn to_playlists(resp: &Value) -> Vec<Playlist> {
    let mut out = Vec::new();
    // PlaylistKind 没有 Hash,用稳定的文本键去重。
    let mut seen: HashSet<String> = HashSet::new();
    for item in raw_items(resp, "favoriteInfos") {
        let Some(kind) = item.get("contentType").and_then(content_type) else {
            continue;
        };
        let Some(id) = first([
            opt_id(item.get("contentID")),
            opt_id(item.get("contentId")),
            opt_id(item.get("id")),
        ]) else {
            continue;
        };
        // 没有名字的歌单在宿主侧无法展示,与参考实现一样直接丢弃。
        let Some(name) = first([
            as_str(item.get("contentName")),
            as_str(item.get("name")),
            as_str(item.get("title")),
        ]) else {
            continue;
        };
        // listDesc 是二次编码的歌单描述块,封面挂在其 picture 下。
        let desc = as_object(item.get("listDesc")).unwrap_or(Value::Null);
        if !seen.insert(format!("{kind:?}:{id}")) {
            continue;
        }
        out.push(Playlist {
            source: String::new(),
            id,
            kind,
            name,
            description: first([
                as_str(desc.get("desc")),
                as_str(desc.get("description")),
                as_str(item.get("description")),
            ]),
            cover_url: picture_url(&desc).or_else(|| picture_url(&item)),
            track_count: count(item.get("totalCount").or_else(|| desc.get("totalCount"))),
        });
    }
    out
}

/// 榜单清单 → 可分页的榜单列表。
///
/// 条目把字段装在 `chartSimpleInfo` 里一层(与 `favoriteInfos` 直接摊平不同),没有壳时
/// 也允许就读条目本身 —— 平台两套运营端点的包法不一样,不能只认一种。
pub fn to_charts(resp: &Value, start: usize) -> Page<Playlist> {
    let list = raw_items(resp, "chartSimpleInfos");
    let raw_count = list.len();
    let mut out: Vec<Playlist> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for item in &list {
        let inner = as_object(item.get("chartSimpleInfo")).unwrap_or_else(|| item.clone());
        let Some(id) = first([
            opt_id(inner.get("contentID")),
            opt_id(item.get("contentID")),
        ]) else {
            continue;
        };
        let Some(name) = first([
            as_str(inner.get("contentName")),
            as_str(item.get("contentName")),
        ]) else {
            continue;
        };
        if !seen.insert(id.clone()) {
            continue;
        }
        out.push(Playlist {
            source: String::new(),
            id,
            kind: PlaylistKind::Chart,
            name,
            description: as_str(inner.get("description")),
            cover_url: picture_url(&inner).or_else(|| picture_url(item)),
            track_count: count(inner.get("totalCount")),
        });
    }
    // 翻页游标同样是已消费的原始行数,理由与 [`to_page`] 一致。
    let has_more = truthy(dig(resp, "hasNextPage")) && raw_count > 0;
    Page {
        items: out,
        next_cursor: if has_more {
            (start + raw_count).to_string()
        } else {
            String::new()
        },
        has_more,
    }
}

/// contentType → 歌单档位。数字、数字字符串都认。
fn content_type(v: &Value) -> Option<PlaylistKind> {
    let code = number_text(v)?.parse::<i32>().ok()?;
    match code {
        5 => Some(PlaylistKind::Owned),
        4 => Some(PlaylistKind::Favorite),
        7 => Some(PlaylistKind::Chart),
        _ => None,
    }
}

/// 计数:数字与数字字符串都转 u32,负数/畸形视为未知。
fn count(v: Option<&Value>) -> Option<u32> {
    let raw = match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }?;
    if raw.is_finite() && raw >= 0.0 {
        Some(raw as u32)
    } else {
        None
    }
}

/// 取顶层(或 `result` 下)的非空字符串字段:登录响应的 token / snsUserID / expireTime。
pub fn text(resp: &Value, key: &str) -> Option<String> {
    as_str(dig(resp, key))
}

/// 取流响应 → [`Playback`]。
///
/// 与参考实现对齐的四条硬规则:
/// 1. 主音频只认顶层 `fileURL`,并且必须过白名单,否则按协议错误处理;
/// 2. 响应里的 `songInfo.contentID/contentCode` 若与请求 id 不符,判定身份错配(不返回别人的流);
/// 3. 完整度用「期望时长 vs 实际时长」判定:±2s 内算完整,短于 85% 且差 ≥10s 算试听,其余 Unknown;
///    URL 里出现 `/preview/` 是决定性试听证据(auditionTime 不算,完整资源上也会出现);
/// 4. 顺带把歌词地址/内联歌词取出,宿主可省一次请求。
pub fn to_playback(
    resp: &Value,
    requested_quality: &str,
    song_id: &str,
    expected_seconds: Option<f64>,
) -> Result<Playback, SourceError> {
    let url = as_str(dig(resp, "fileURL")).ok_or_else(|| {
        SourceError::NotFound("该曲目当前无可用播放链接(可能需要会员或地区限制)".to_string())
    })?;
    if !safe_resource_url(&url) {
        return Err(SourceError::Protocol(
            "播放地址未通过媒体域名白名单".to_string(),
        ));
    }
    let song = dig(resp, "songInfo").cloned().unwrap_or(Value::Null);
    for key in ["contentID", "contentCode"] {
        if let Some(returned) = as_str(song.get(key))
            && returned != song_id
        {
            return Err(SourceError::Protocol(
                "播放响应曲目身份与请求不符".to_string(),
            ));
        }
    }

    let resolved_seconds = song_duration(&song).or_else(|| seconds(dig(resp, "duration")));
    let (access, evidence) = access_from_durations(expected_seconds, resolved_seconds);
    let preview = url.to_ascii_lowercase().contains("/preview/");
    let (access, evidence) = if preview {
        (Access::Preview, "preview-stream")
    } else {
        (access, evidence)
    };

    // 实际编码档:qualityType 3 + flac 才算无损,1 + mp3 才算标准,判不出就沿用请求档位。
    let codec = as_str(dig(resp, "type"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let is_flac = codec.contains("flac");
    let quality_code = first([
        dig(resp, "playQuality").and_then(number_text),
        dig(resp, "qualityType").and_then(number_text),
    ]);
    let quality = match quality_code.as_deref() {
        Some("3") if is_flac => "lossless".to_string(),
        Some("1") if !is_flac && (codec.contains("mp3") || codec == "audio/mpeg") => {
            "standard".to_string()
        }
        _ => requested_quality.to_string(),
    };

    let hit = lyric_hit(resp);
    Ok(Playback {
        url,
        quality,
        access,
        duration_seconds: resolved_seconds,
        evidence: Some(Value::String(evidence.to_string())),
        lyric_url: hit.lrc_url.or(hit.hmrc_url),
        lyric_text: hit.text,
    })
}

/// 数字或数字字符串转成十进制文本,便于统一比较档位码。
fn number_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => nonempty(s),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// 按时长差判定完整度,返回 (access, evidence)。绝不使用 auditionTime。
fn access_from_durations(expected: Option<f64>, resolved: Option<f64>) -> (Access, &'static str) {
    let Some(expected) = expected.filter(|e| *e > 0.0) else {
        return (Access::Unknown, "no-reference-duration");
    };
    let Some(resolved) = resolved.filter(|r| *r > 0.0) else {
        return (Access::Unknown, "provider-no-duration");
    };
    let delta = (resolved - expected).abs();
    if delta <= 2.0 {
        (Access::Full, "duration-match")
    } else if resolved < expected * 0.85 && expected - resolved >= 10.0 {
        (Access::Preview, "duration-short")
    } else {
        (Access::Unknown, "duration-inconclusive")
    }
}

/// 播放响应里能拿到的歌词形态。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LyricHit {
    /// 普通逐行歌词(LRC)地址。
    pub lrc_url: Option<String>,
    /// 逐字歌词(`.hmrc`)地址,优先于 LRC。
    pub hmrc_url: Option<String>,
    /// 响应里直接内联的歌词文本。
    pub text: Option<String>,
}

/// 从取流响应里提取歌词地址/文本。优先级对齐参考实现 `ResolvePlayback`:
/// `lyrics` 块(顶层与 `songInfo` 下) → 顶层 `lyricAddress` → 递归找 `contentExInfo` 等嵌套。
pub fn lyric_hit(resp: &Value) -> LyricHit {
    let song = dig(resp, "songInfo").cloned().unwrap_or(Value::Null);
    let mut hit = LyricHit::default();

    for block in [
        dig(resp, "lyrics"),
        Some(&song)
            .filter(|s| !s.is_null())
            .and_then(|s| s.get("lyrics")),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(obj) = as_object(Some(block)) {
            let lrc = as_str(obj.get("lineByLineLyric")).filter(|u| safe_resource_url(u));
            let hmrc = as_str(obj.get("wordByWordLyric")).filter(|u| safe_resource_url(u));
            if hit.lrc_url.is_none() {
                hit.lrc_url = lrc;
            }
            if hit.hmrc_url.is_none() {
                hit.hmrc_url = hmrc;
            }
        }
    }

    if let Some(addr) = dig(resp, "lyricAddress")
        .and_then(|v| as_str(Some(v)))
        .filter(|u| safe_resource_url(u))
    {
        hit.lrc_url = Some(addr);
        return hit;
    }

    for raw in [
        dig(resp, "lyrics"),
        dig(resp, "contentExInfo"),
        dig(resp, "songInfo"),
    ]
    .into_iter()
    .flatten()
    {
        let (url, text) = lyric_fields(raw.clone(), 0);
        if url.is_some() || text.is_some() {
            if hit.lrc_url.is_none() {
                hit.lrc_url = url;
            }
            if hit.text.is_none() {
                hit.text = text;
            }
            break;
        }
    }
    hit
}

/// 递归找歌词:值可能是地址、可能是内联文本、也可能是套了层的 JSON 串。
/// 深度与体积都设限,防止畸形响应把解析拖死。
fn lyric_fields(raw: Value, depth: u32) -> (Option<String>, Option<String>) {
    if depth > 4 {
        return (None, None);
    }
    if let Value::String(text) = &raw {
        if text.len() > 512 * 1024 {
            return (None, None);
        }
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            if safe_resource_url(trimmed) {
                return (Some(trimmed.to_string()), None);
            }
            // LRC 行本身就以 '[' 开头,不能见括号就当结构:只有确实是合法 JSON 才继续往下挖,
            // 否则这段字符串就是内联歌词本体。
            let structured = trimmed.starts_with('{')
                || (trimmed.starts_with('[') && serde_json::from_str::<Value>(trimmed).is_ok());
            if !structured {
                return (None, Some(trimmed.to_string()));
            }
        }
    }
    let Some(obj) = as_object(Some(&raw)) else {
        return (None, None);
    };
    // lyricAddres 是上游历史拼写,保留兼容。
    for key in [
        "lyricAddress",
        "lyricAddres",
        "lineByLineLyric",
        "lyric",
        "lyrics",
        "contentExInfo",
    ] {
        if let Some(value) = obj.get(key) {
            let (url, text) = lyric_fields(value.clone(), depth + 1);
            if url.is_some() || text.is_some() {
                return (url, text);
            }
        }
    }
    (None, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ensure_ok_carries_the_platform_note() {
        // 平台的原话要透出来,否则一个 990000 无法定侧。
        let err = ensure_ok(
            &json!({ "result": { "resultCode": "990000", "resultMessage": "System error!" } }),
        )
        .unwrap_err();
        assert!(
            matches!(&err, SourceError::Other(msg) if msg == "华为音乐业务码 990000:System error!"),
            "业务码与原话都要在: {err:?}"
        );
        // 老键名仍然认,别把已经见过的形态改没了。
        let older =
            ensure_ok(&json!({ "result": { "resultCode": "100001", "resultMsg": "参数不合法" } }))
                .unwrap_err();
        assert!(matches!(
            &older,
            SourceError::Other(msg) if msg == "华为音乐业务码 100001:参数不合法"
        ));
        // 没给原话时不编,也不留多余分隔符。
        let bare = ensure_ok(&json!({ "result": { "resultCode": "990000" } })).unwrap_err();
        assert!(matches!(
            &bare,
            SourceError::Other(msg) if msg == "华为音乐业务码 990000"
        ));
    }

    #[test]
    fn ensure_ok_covers_three_cases() {
        assert!(ensure_ok(&json!({ "result": { "resultCode": "000000" } })).is_ok());
        assert!(matches!(
            ensure_ok(&json!({ "result": { "resultCode": "100001" } })),
            Err(SourceError::Other(_))
        ));
        assert!(matches!(
            ensure_ok(&json!({})),
            Err(SourceError::Protocol(_))
        ));
    }

    #[test]
    fn a_credential_verdict_is_not_a_plain_business_code() {
        // 实测:音乐票作废后业务端点回 990000,loginEx 却回 990006 并直说 token expired。
        // 前者不能拿去反证凭据死了,后者必须能。
        let dead = ensure_ok(&json!({
            "result": { "resultCode": "990006", "resultMessage": "User Authenticate failed : User token expired!" }
        }))
        .unwrap_err();
        assert!(
            matches!(&dead, SourceError::Login(msg) if msg.contains("990006") && msg.contains("expired")),
            "凭据判决要落成 Login: {dead:?}"
        );
        // 万金油仍算普通业务错,不把平台自己报的一次错说成用户未登录。
        let vague = ensure_ok(&json!({ "result": { "resultCode": "990000" } })).unwrap_err();
        assert!(
            matches!(&vague, SourceError::Other(_)),
            "990000 仍是普通业务错: {vague:?}"
        );
    }

    /// 形状只报键名与长度,串值一个都不许漏出去。
    #[test]
    fn shape_lists_keys_and_lengths_but_never_string_values() {
        let resp = json!({
            "access_token": "SECRET-VALUE",
            "expires_in": 3600,
            "scope": "openid profile",
            "songSimpleInfos": [1, 2],
            "result": { "resultCode": "000000" },
            "deep": { "mid": { "leaf": 1 } },
            "nil": null,
        });
        let line = shape(&resp);
        assert!(!line.contains("SECRET-VALUE"), "凭据不许进日志: {line}");
        assert!(!line.contains("000000"), "嵌套里的串也不算形状: {line}");
        assert!(line.contains("access_token=str(12)"), "{line}");
        assert!(
            line.contains("expires_in=3600"),
            "期限就是要看的那一个: {line}"
        );
        assert!(line.contains("songSimpleInfos=arr(2)"), "{line}");
        assert!(line.contains("result=obj(1)"), "{line}");
        assert!(line.contains("nil=null"), "{line}");
        // 负载挂在 result 里,键名不钻进去就等于一个字都没报。
        assert!(line.contains("result.resultCode=str(6)"), "{line}");
        // 只钻一层:第三层就只报条目数,不然形状能长成一篇文章。
        assert!(line.contains("deep.mid=obj(1)"), "{line}");
        assert!(!line.contains("deep.mid.leaf"), "钻过头了: {line}");
        // 键名排过序,同一个响应两次成型完全一致,日志才对得上。
        assert_eq!(line, shape(&resp));
    }

    #[test]
    fn safe_url_requires_https_and_real_subdomain() {
        assert!(safe_resource_url("https://p1.dbankcdn.cn/a.lrc"));
        assert!(
            !safe_resource_url("https://dbankcdn.cn/a.lrc"),
            "裸域不算命中"
        );
        assert!(!safe_resource_url("http://p1.kuke.com/a.mp3"), "必须 HTTPS");
        assert!(
            !safe_resource_url("https://p1.kuke.com:8443/a.mp3"),
            "非默认端口拒绝"
        );
        assert!(
            !safe_resource_url("https://dbankcdn.cn.evil.com/a.mp3"),
            "后缀伪装必须拒绝"
        );
    }

    #[test]
    fn search_maps_pairs_and_covers_with_fallbacks() {
        let resp = json!({
            "result": {
                "resultCode": "000000",
                "hasNextPage": true,
                "songSimpleInfos": [
                    {
                        "contentID": "10001",
                        "contentName": "示例曲名",
                        "artistNamePairs": [
                            {"artistID": "2001", "artistName": "歌手甲"},
                            {"id": "2002", "name": "歌手乙"}
                        ],
                        "albumId": "3001",
                        "albumNamePair": {"albumID": "3001", "albumName": "示例专辑"},
                        "picture": {"smallImgURL": "https://p.small.dbankcdn.cn/a.jpg", "bigImgURL": "https://p.big.dbankcdn.cn/a.jpg"},
                        "duration": "240"
                    },
                    { "contentName": "缺 id 应被丢弃" },
                    { "contentID": "10002", "songName": "只有 songName 兜底" }
                ]
            }
        });
        let page = to_search_page(&resp, 0);
        assert_eq!(page.items.len(), 2, "缺 id/缺标题的条目丢弃");
        let t = &page.items[0];
        assert_eq!(t.id, "10001");
        assert_eq!(
            t.artists[1].id.as_deref(),
            Some("2002"),
            "pairs 支持 id/name 兜底"
        );
        assert_eq!(
            t.cover_url.as_deref(),
            Some("https://p.big.dbankcdn.cn/a.jpg"),
            "优先大图"
        );
        assert_eq!(
            t.album.as_ref().unwrap().title,
            "示例专辑",
            "albumNamePair 兜底"
        );
        assert_eq!(t.duration_seconds, Some(240.0), "字符串秒应解析");
        assert_eq!(page.items[1].title, "只有 songName 兜底");
        assert!(page.has_more);
        assert_eq!(page.next_cursor, "3", "游标按原始行数推进");
    }

    #[test]
    fn search_diagnostics_reports_shape_without_values() {
        let secret = "https://p1.dbankcdn.cn/cover?signature=TOKEN-SECRET";
        let nested = json!({
            "picture": { "bigImgURL": secret },
            "duration": "123",
            "fileInfos": [{ "duration": "123", "quality": "1" }]
        })
        .to_string();
        let resp = json!({
            "result": {
                "resultCode": "000000",
                "songSimpleInfos": [{
                    "contentID": "1",
                    "contentName": "曲",
                    "contentExInfo": nested
                }]
            }
        });
        let (page, diagnostics) = search_page_and_diagnostics(&resp, 0);
        assert_eq!(page.items.len(), 1);
        assert_eq!(diagnostics.raw_items, 1);
        assert!(diagnostics.item_keys.contains("contentExInfo"));
        assert!(diagnostics.nested_keys.contains("contentExInfo.picture"));
        assert!(diagnostics.nested_keys.contains("contentExInfo.duration"));
        assert!(
            diagnostics
                .nested_keys
                .contains("contentExInfo.fileInfos[].duration")
        );
        let line = diagnostics.trace_line();
        assert!(!line.contains(secret));
        assert!(!line.contains("TOKEN-SECRET"));
        assert!(!line.contains("123"));
    }

    #[test]
    fn search_maps_duration_from_content_ex_file_infos() {
        let extra = json!({
            "fileInfos": [
                { "duration": "0" },
                { "duration": "203" }
            ]
        })
        .to_string();
        let resp = json!({
            "result": {
                "resultCode": "000000",
                "songSimpleInfos": [{
                    "contentID": "1",
                    "contentName": "曲",
                    "contentExInfo": extra
                }]
            }
        });
        let page = to_search_page(&resp, 0);
        assert_eq!(page.items[0].duration_seconds, Some(203.0));
    }

    #[test]
    fn search_cursor_is_empty_when_page_is_empty() {
        let resp = json!({ "songSimpleInfos": [], "hasNextPage": true });
        let page = to_search_page(&resp, 40);
        assert!(!page.has_more, "空页不许继续翻页");
        assert_eq!(page.next_cursor, "");
    }

    #[test]
    fn search_maps_arrays_and_joined_artist_string() {
        let resp = json!({
            "songSimpleInfos": [
                { "contentID": 1, "contentName": "A", "artistName": ["甲", "乙"], "artistID": ["10", "20"] },
                { "contentID": 2, "contentName": "B", "singerName": "丙/丁", "artistID": ["30"] }
            ],
            "hasNextPage": "false"
        });
        let page = to_search_page(&resp, 20);
        assert_eq!(page.items[0].artists[1].id.as_deref(), Some("20"));
        assert_eq!(page.items[1].artists.len(), 2, "斜杠分隔的艺人串应拆开");
        assert_eq!(
            page.items[1].artists[0].id.as_deref(),
            Some("30"),
            "单 id 才回填"
        );
        assert!(!page.has_more);
    }

    #[test]
    fn cover_outside_allowlist_is_dropped() {
        let resp = json!({ "songSimpleInfos": [
            { "contentID": "1", "contentName": "A", "picture": {"bigImgURL": "https://evil.com/a.jpg"} }
        ]});
        let page = to_search_page(&resp, 0);
        assert_eq!(page.items[0].cover_url, None, "白名单外封面不得外流");
    }

    #[test]
    fn playback_checks_identity_and_duration_access() {
        let resp = json!({
            "result": {
                "resultCode": "000000",
                "fileURL": "https://m.kuke.com/x.mp3",
                "playQuality": "1",
                "type": "audio/mpeg",
                "songInfo": { "contentID": "5", "duration": 203 }
            }
        });
        let pb = to_playback(&resp, "lossless", "5", Some(205.0)).unwrap();
        assert_eq!(pb.url, "https://m.kuke.com/x.mp3");
        assert_eq!(pb.quality, "standard", "响应说 1 + mpeg,不能按请求谎称无损");
        assert_eq!(pb.access, Access::Full);
        assert_eq!(pb.duration_seconds, Some(203.0));

        let mismatch = to_playback(
            &json!({ "fileURL": "https://m.kuke.com/x.mp3", "songInfo": { "contentID": "6" } }),
            "standard",
            "5",
            None,
        );
        assert!(
            matches!(mismatch, Err(SourceError::Protocol(_))),
            "身份错配必须拒绝"
        );
    }

    #[test]
    fn playback_rejects_unsafe_or_missing_url() {
        assert!(matches!(
            to_playback(
                &json!({ "fileURL": "https://evil.com/a.mp3" }),
                "standard",
                "5",
                None
            ),
            Err(SourceError::Protocol(_))
        ));
        assert!(matches!(
            to_playback(&json!({ "fileInfos": [] }), "standard", "5", None),
            Err(SourceError::NotFound(_))
        ));
    }

    #[test]
    fn playback_marks_preview_by_path_and_short_duration() {
        let resp = json!({
            "fileURL": "https://m.kuke.com/preview/a.mp3",
            "songInfo": { "duration": "60" }
        });
        let pb = to_playback(&resp, "standard", "5", Some(300.0)).unwrap();
        assert_eq!(pb.access, Access::Preview, "/preview/ 路径是决定性证据");
        assert_eq!(
            pb.evidence,
            Some(Value::String("preview-stream".to_string()))
        );

        let no_ref = to_playback(
            &json!({ "fileURL": "https://m.kuke.com/a.mp3" }),
            "standard",
            "5",
            None,
        )
        .unwrap();
        assert_eq!(no_ref.access, Access::Unknown, "没有参照时长时不猜完整");
        assert_eq!(
            no_ref.evidence,
            Some(Value::String("no-reference-duration".into()))
        );

        let short = access_from_durations(Some(300.0), Some(120.0));
        assert_eq!(short.0, Access::Preview);
        let close = access_from_durations(Some(300.0), Some(299.0));
        assert_eq!(close.0, Access::Full);
        let odd = access_from_durations(Some(300.0), Some(280.0));
        assert_eq!(odd.0, Access::Unknown, "差 20s 但没短到 85% 时不下结论");
    }

    #[test]
    fn lyric_hit_prefers_word_by_word_then_plain_address() {
        let resp = json!({
            "lyrics": {
                "lineByLineLyric": "https://p.dbankcdn.cn/lrc/1.lrc",
                "wordByWordLyric": "https://p.dbankcdn.cn/hmrc/1.hmrc"
            }
        });
        let hit = lyric_hit(&resp);
        assert_eq!(
            hit.lrc_url.as_deref(),
            Some("https://p.dbankcdn.cn/lrc/1.lrc")
        );
        assert_eq!(
            hit.hmrc_url.as_deref(),
            Some("https://p.dbankcdn.cn/hmrc/1.hmrc")
        );
    }

    #[test]
    fn lyric_hit_double_encoded_content_ex_info() {
        let resp = json!({
            "contentExInfo": "{\"lyricAddress\":\"https://p.dbankcdn.cn/lrc/1.lrc\",\"fileInfos\":[]}"
        });
        let hit = lyric_hit(&resp);
        assert_eq!(
            hit.lrc_url.as_deref(),
            Some("https://p.dbankcdn.cn/lrc/1.lrc")
        );
    }

    #[test]
    fn lyric_hit_handles_typo_history_and_inline_text() {
        let typo = json!({ "songInfo": { "lyricAddres": "https://c.tingmall.com/a.lrc" } });
        assert_eq!(
            lyric_hit(&typo).lrc_url.as_deref(),
            Some("https://c.tingmall.com/a.lrc")
        );

        let inline = json!({ "contentExInfo": "{\"lyrics\":\"[00:01.00]第一行\"}" });
        let hit = lyric_hit(&inline);
        assert_eq!(hit.text.as_deref(), Some("[00:01.00]第一行"));

        // 参考实现对非地址、非 JSON 的字符串一律当内联词处理;垃圾文本由 LRC 解析器自然产出空行。
        assert_eq!(
            lyric_hit(&json!({ "contentExInfo": "not-json" }))
                .text
                .as_deref(),
            Some("not-json")
        );
        assert_eq!(lyric_hit(&json!({})).lrc_url, None);
    }

    #[test]
    fn lyric_hit_ignores_off_allowlist_addresses() {
        let resp = json!({ "lyrics": { "lineByLineLyric": "https://evil.com/a.lrc" } });
        assert_eq!(lyric_hit(&resp).lrc_url, None, "白名单外地址不得交给下载器");
    }

    #[test]
    fn generic_page_handles_favorite_shape() {
        let resp = json!({ "result": { "resultCode": "000000", "hasNextPage": "1",
            "favoriteInfos": [ { "contentID": "9", "contentName": "收藏曲" }, { "contentName": "缺 id" } ] } });
        let page = to_page(&resp, "favoriteInfos", 50);
        assert_eq!(page.items.len(), 1);
        assert!(page.has_more, "hasNextPage 的字符串形式也要认");
        assert_eq!(page.next_cursor, "52", "游标按原始行数推进,丢弃行也算");
    }

    #[test]
    fn playlist_detail_unwraps_shell_and_nested_song() {
        let resp = json!({ "playListInfoEx": {
            "playListName": "我的自建",
            "playListSongInfoList": [
                { "songInfo": { "contentID": "1", "songName": "嵌套曲", "duration": 200 } },
                { "contentID": "2", "contentName": "摄平曲" }
            ],
            "hasNextPage": false
        }});
        let page = to_playlist_detail_page(&resp, "playListInfoEx", "playListSongInfoList", 0);
        assert_eq!(page.items.len(), 2);
        assert_eq!(
            page.items[0].title, "嵌套曲",
            "外层无 id 时从内层 songInfo 取"
        );
        assert_eq!(page.items[0].duration_seconds, Some(200.0));
        assert_eq!(page.items[1].id, "2");
        assert!(!page.has_more);
        assert_eq!(
            playlist_detail_name(&resp, "playListInfoEx").as_deref(),
            Some("我的自建")
        );
        assert_eq!(playlist_detail_name(&resp, "musicListInfoEx"), None);
    }

    #[test]
    fn playlist_detail_accepts_double_encoded_shell() {
        let resp = json!({ "musicListInfoEx":
            "{\"musicListName\":\"收录\",\"songSimpleInfos\":[{\"contentID\":\"7\",\"contentName\":\"收录曲\"}]}" });
        let page = to_playlist_detail_page(&resp, "musicListInfoEx", "songSimpleInfos", 3);
        assert_eq!(page.items.len(), 1);
        assert_eq!(
            playlist_detail_name(&resp, "musicListInfoEx").as_deref(),
            Some("收录")
        );

        // 壳完全不存时不能 panic,当成空列表。
        assert!(
            to_playlist_detail_page(&json!({}), "playListInfoEx", "x", 0)
                .items
                .is_empty()
        );
    }

    #[test]
    fn playlists_classify_dedupe_and_read_desc_block() {
        let resp = json!({ "favoriteInfos": [
            { "contentID": "a", "contentName": "自建", "contentType": 5, "totalCount": 3 },
            { "contentID": "a", "contentName": "重复项", "contentType": 5 },
            { "contentID": "b", "contentName": "收录", "contentType": "4",
              "listDesc": "{\"desc\":\"简介\",\"picture\":{\"bigImgURL\":\"https://p.dbankcdn.cn/c.jpg\"},\"totalCount\":\"88\"}" },
            { "contentID": "c", "contentName": "榜单", "contentType": 7 },
            { "contentID": "d", "contentName": "歌曲", "contentType": 1 },
            { "contentID": "e", "contentType": 5 }
        ]});
        let lists = to_playlists(&resp);
        assert_eq!(lists.len(), 3, "非歌单档位、重复项、无名字的都丢弃");
        assert_eq!(lists[0].kind, PlaylistKind::Owned);
        assert_eq!(lists[0].track_count, Some(3));
        assert_eq!(
            lists[1].kind,
            PlaylistKind::Favorite,
            "字符串 contentType 也要认"
        );
        assert_eq!(lists[1].description.as_deref(), Some("简介"));
        assert_eq!(
            lists[1].cover_url.as_deref(),
            Some("https://p.dbankcdn.cn/c.jpg")
        );
        assert_eq!(lists[1].track_count, Some(88), "totalCount 兜底到 listDesc");
        assert_eq!(lists[2].kind, PlaylistKind::Chart);
    }

    #[test]
    fn count_and_text_tolerate_loose_types() {
        assert_eq!(count(Some(&json!("12"))), Some(12));
        assert_eq!(count(Some(&json!(12.0))), Some(12));
        assert_eq!(count(Some(&json!(-1))), None, "负数不当 0");
        assert_eq!(count(Some(&json!("abc"))), None);
        assert_eq!(count(None), None);

        let resp = json!({ "result": { "token": "mt", "snsUserID": "u9", "blank": "  " } });
        assert_eq!(text(&resp, "token").as_deref(), Some("mt"));
        assert_eq!(text(&resp, "snsUserID").as_deref(), Some("u9"));
        assert_eq!(text(&resp, "blank"), None, "纯空白视为缺失");
        assert_eq!(text(&resp, "absent"), None);
    }

    #[test]
    fn detail_meta_reads_the_same_shape_from_three_wrappers() {
        // 专辑:壳在 `result` 下,副标题是歌手名。
        let album = json!({ "result": { "albumInfoEx": { "albumInfo": {
            "contentName": "同名专辑", "subTitle": "歌手甲", "description": "简介",
            "totalCount": "12", "releaseDate": "20030730160000",
            "picture": { "bigImgURL": "https://p1.dbankcdn.cn/a.jpg" }
        } } } });
        let meta = detail_meta(&album, "albumInfoEx", "albumInfo");
        assert_eq!(meta.title.as_deref(), Some("同名专辑"));
        assert_eq!(meta.subtitle.as_deref(), Some("歌手甲"));
        assert_eq!(meta.count, Some(12));
        assert_eq!(meta.release_date.as_deref(), Some("20030730160000"));
        assert_eq!(
            meta.cover_url.as_deref(),
            Some("https://p1.dbankcdn.cn/a.jpg")
        );

        // 艺人:壳是二次编码的串,而且只有 `songNum` 能当条目数。
        let artist = json!({ "artistInfoEx":
            "{\"artistInfo\":{\"contentName\":\"歌手乙\",\"subTitle\":\"流行\",\"songNum\":31}}" });
        let meta = detail_meta(&artist, "artistInfoEx", "artistInfo");
        assert_eq!(meta.title.as_deref(), Some("歌手乙"));
        assert_eq!(meta.count, Some(31), "totalCount 缺席时回落 songNum");
        assert_eq!(meta.release_date, None, "平台没给发行日就不编");

        // 壳不存时走默认值而不是报错:页头少几行字比详情打不开好。
        let meta = detail_meta(
            &json!({ "result": { "resultCode": "000000" } }),
            "chartInfoEx",
            "chartInfo",
        );
        assert_eq!(meta.title, None);
        assert_eq!(meta.count, None);
    }

    #[test]
    fn release_year_rejects_non_years() {
        assert_eq!(
            release_year(Some("20030730160000")).as_deref(),
            Some("2003")
        );
        assert_eq!(
            release_year(Some("0000123")).as_deref(),
            None,
            "全零不是年份"
        );
        assert_eq!(release_year(Some("19ab")).as_deref(), None);
        assert_eq!(
            release_year(Some("20")).as_deref(),
            None,
            "不够四位不当年份"
        );
        assert_eq!(release_year(None), None);
    }

    #[test]
    fn charts_unwrap_shell_and_dedupe_by_id() {
        let resp = json!({ "result": { "chartSimpleInfos": [
            { "chartSimpleInfo": { "contentID": "M1", "contentName": "热歌榜", "totalCount": "30",
                "description": "官方", "picture": { "middleImgURL": "https://p1.dbankcdn.cn/c.jpg" } } },
            { "chartSimpleInfo": "{\"contentID\":\"M2\",\"contentName\":\"新歌榜\"}" },
            { "chartSimpleInfo": { "contentID": "M1", "contentName": "重复项" } },
            { "contentID": "M3", "contentName": "无壳榜" },
            { "chartSimpleInfo": { "contentName": "没有 id" } }
        ], "hasNextPage": 1 } });
        let page = to_charts(&resp, 0);
        assert_eq!(page.items.len(), 3, "重复 id 与缺 id 的都丢弃");
        assert_eq!(page.items[0].kind, PlaylistKind::Chart);
        assert_eq!(page.items[0].track_count, Some(30));
        assert_eq!(
            page.items[0].cover_url.as_deref(),
            Some("https://p1.dbankcdn.cn/c.jpg")
        );
        assert_eq!(page.items[1].name, "新歌榜", "壳是二次编码字符串也要认");
        assert_eq!(page.items[2].name, "无壳榜", "没有壳时直接读条目自己");
        assert!(page.has_more);
        assert_eq!(page.next_cursor, "5", "游标按原始行数推进,不是按保留数");
    }

    #[test]
    fn card_maps_five_slots_and_drops_the_rest() {
        let (kind, card) = to_card(&json!({ "contentType": 1, "contentID": "s1",
            "contentName": "歌", "duration": 180 }))
        .expect("歌曲档要成卡");
        assert_eq!(kind, DiscoverKind::Tracks);
        assert_eq!(card.target.kind, "track");
        assert_eq!(card.track.as_ref().map(|t| t.id.as_str()), Some("s1"));
        assert_eq!(card.track_count, None, "歌曲卡不需要条目数");

        let (kind, card) = to_card(&json!({ "contentType": "3", "contentID": "ar1",
            "contentName": "歌手", "subTitle": "流派" }))
        .unwrap();
        assert_eq!(kind, DiscoverKind::Artists, "字符串 contentType 也要认");
        assert_eq!(card.target.kind, "artist");
        assert_eq!(card.subtitle.as_deref(), Some("流派"));

        let (kind, card) = to_card(&json!({ "contentType": 7, "contentID": "24926",
            "contentName": "榜单" }))
        .unwrap();
        assert_eq!(kind, DiscoverKind::Charts);
        assert_eq!(card.target.kind, "playlist", "榜单在协议里就是一个歌单");
        assert_eq!(card.target.playlist_kind, Some(PlaylistKind::Chart));

        // 假入口:标成专辑但条目数写着 0,拿它去要详情只会回一句不存在。
        assert!(
            to_card(&json!({ "contentType": 2, "contentID": "a001",
                "contentName": "最新音乐", "totalCount": 0 }))
            .is_none()
        );
        // 但字段没给不等于 0,不能误杀真专辑。
        assert!(
            to_card(&json!({ "contentType": 2, "contentID": "a2", "contentName": "真专辑" }))
                .is_some()
        );
        // 认不出的档位与缺关键字段的都丢。
        assert!(
            to_card(&json!({ "contentType": 6, "contentID": "x", "contentName": "FM" })).is_none()
        );
        assert!(
            to_card(&json!({ "contentType": 4, "contentID": "p1" })).is_none(),
            "缺卡片标题"
        );
        assert!(to_card(&json!({ "contentType": 4, "contentName": "缺 id" })).is_none());
    }

    #[test]
    fn discover_keeps_one_shape_per_column() {
        let resp = json!({ "columnInfoExs": [
            { "columnInfo": { "contentID": "c1", "contentName": "推荐歌单" }, "contentSimpleInfos": [
                { "contentType": 4, "contentID": "p1", "contentName": "歌单一" },
                { "contentType": 4, "contentID": "p2", "contentName": "歌单二" },
                { "contentType": 1, "contentID": "s1", "contentName": "混进来的歌" }
            ] },
            { "columnInfo": { "contentName": "专辑栏" }, "contentSimpleInfos": [
                { "contentType": 2, "contentID": "a1", "contentName": "专辑", "totalCount": 9 }
            ] },
            { "columnInfo": { "contentID": "c3", "contentName": "只有广告" }, "contentSimpleInfos": [
                { "contentType": 6, "contentID": "fm", "contentName": "电台" }
            ] },
            { "columnInfo": { "contentID": "c4", "contentName": "空栏" }, "contentSimpleInfos": [] }
        ] });
        let page = to_discover(&resp);
        // 专辑栏不带分类词,归不进四类就整栏丢掉;缺 contentID 也不影响——栏名就是 id。
        assert_eq!(page.sections.len(), 1, "归不进四类的栏目不该出现在页上");
        assert_eq!(page.sections[0].id, "reco");
        assert_eq!(page.sections[0].title, "推荐");
        assert_eq!(page.sections[0].kind, DiscoverKind::Playlists);
        assert_eq!(page.sections[0].cards.len(), 2, "同栏混档位时只留第一档");
        assert!(
            !page.has_more && page.next_cursor.is_empty(),
            "首页一次给完"
        );
    }

    /// 首页那十几栏归成固定四类:顺序与栏名由这里定,归不上号的整栏丢掉,
    /// 同一个目标摆在两栏里也只留一张。
    #[test]
    fn columns_fold_into_the_fixed_categories() {
        let resp = json!({ "columnInfoExs": [
            { "columnInfo": { "contentName": "VIP专区" }, "contentSimpleInfos": [
                { "contentType": 4, "contentID": "v1", "contentName": "付费歌单" }
            ] },
            { "columnInfo": { "contentName": "歌单推荐" }, "contentSimpleInfos": [
                { "contentType": 4, "contentID": "p1", "contentName": "歌单一" },
                { "contentType": 4, "contentID": "p2", "contentName": "歌单二" }
            ] },
            { "columnInfo": { "contentName": "今日为你推荐" }, "contentSimpleInfos": [
                { "contentType": 4, "contentID": "p2", "contentName": "歌单二" },
                { "contentType": 4, "contentID": "p3", "contentName": "歌单三" }
            ] },
            { "columnInfo": { "contentName": "排行榜" }, "contentSimpleInfos": [
                { "contentType": 7, "contentID": "c1", "contentName": "热歌榜" }
            ] },
            { "columnInfo": { "contentName": "榜单：时下正流行" }, "contentSimpleInfos": [
                { "contentType": 7, "contentID": "c1", "contentName": "热歌榜" },
                { "contentType": 7, "contentID": "c2", "contentName": "新歌榜" }
            ] },
            { "columnInfo": { "contentName": "热点雷达" }, "contentSimpleInfos": [
                { "contentType": 4, "contentID": "r1", "contentName": "雷达歌单" }
            ] },
            { "columnInfo": { "contentName": "影视音乐" }, "contentSimpleInfos": [
                { "contentType": 2, "contentID": "a1", "contentName": "某剧原声带", "totalCount": 8 }
            ] }
        ] });
        let got = to_discover(&resp).sections;
        let names: Vec<&str> = got.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(
            names,
            ["推荐", "排行榜", "热点雷达", "影视音乐"],
            "VIP 专区那一栏该整栏丢掉,而且页上只可能是这四类"
        );
        assert_eq!(got[0].cards.len(), 3, "两栏推荐合成一栏并按 id 去重");
        assert_eq!(got[1].cards.len(), 2, "同一个榜摆在两栏里只留一张");
        assert_eq!(got[1].kind, DiscoverKind::Charts);
        assert_eq!(
            got[1].cards[0].target.playlist_kind,
            Some(PlaylistKind::Chart)
        );
        assert_eq!(got[3].kind, DiscoverKind::Albums);
    }

    /// 归类只认栏名里的词,而且专门的词赢过泛词。
    #[test]
    fn the_specificest_keyword_wins() {
        assert_eq!(category_of("影视热榜"), Some(3));
        assert_eq!(category_of("热点推荐榜"), Some(2));
        assert_eq!(category_of("推荐榜"), Some(1));
        assert_eq!(category_of("官方推荐"), Some(0));
        assert_eq!(category_of("Hi-Res专区"), None);
        // 英文栏名同样认:OST 在平台就写作大写。
        assert_eq!(category_of("Popular OST"), Some(3));
    }

    /// 一个桶里只放一种形状:后落地那栏档位不同就整栏让位。
    #[test]
    fn a_bucket_keeps_the_shape_it_got_first() {
        let made = |title: &str, kind: DiscoverKind, ids: &[&str]| DiscoverSection {
            id: title.to_string(),
            title: title.to_string(),
            kind,
            cards: ids
                .iter()
                .map(|id| DiscoverCard {
                    title: id.to_string(),
                    target: EntityRef {
                        kind: "playlist".to_string(),
                        id: id.to_string(),
                        ..Default::default()
                    },
                    ..Default::default()
                })
                .collect(),
        };
        let got = categorize(vec![
            made("歌单推荐", DiscoverKind::Playlists, &["p1"]),
            made("推荐专辑", DiscoverKind::Albums, &["a1"]),
        ]);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].kind, DiscoverKind::Playlists);
        assert_eq!(got[0].cards.len(), 1, "档位对不上的那栏整栏让位");
    }

    #[test]
    fn artist_section_keeps_only_artist_cards() {
        let resp = json!({ "contentSimpleInfos": [
            { "contentType": 3, "contentID": "ar1", "contentName": "歌手一" },
            { "contentType": 3, "contentID": "ar2", "contentName": "歌手二",
              "picture": { "smallImgURL": "https://p1.dbankcdn.cn/a.jpg" } },
            { "contentType": 1, "contentID": "s1", "contentName": "混进来的歌" }
        ], "hasNextPage": 1 });
        let section = to_artist_section(&resp, "top-artists", "热门歌手");
        assert_eq!(section.id, "top-artists");
        assert_eq!(section.kind, DiscoverKind::Artists);
        assert_eq!(section.cards.len(), 2, "非歌手档位的卡片进不了这一栏");
        assert_eq!(
            section.cards[1].cover_url.as_deref(),
            Some("https://p1.dbankcdn.cn/a.jpg")
        );
    }

    #[test]
    fn playlist_detail_name_drills_into_the_nested_block() {
        // 实测形态:标题不在 `musicListInfoEx` 壳层,而在下一层 `musicListDetail`。
        let resp = json!({ "musicListInfoEx": {
            "musicListDetail": { "contentID": "20689", "contentName": "收录列表" },
            "songSimpleInfos": []
        } });
        assert_eq!(
            playlist_detail_name(&resp, "musicListInfoEx").as_deref(),
            Some("收录列表")
        );
    }
}
