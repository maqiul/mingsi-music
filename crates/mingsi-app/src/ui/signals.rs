//! 从 [`crate::state::ViewState`] 推出界面该说的话:刷新按钮刷什么、顶部横条说什么。
//!
//! 这些函数是「状态 → 文案」的唯一出入水口。页面不自己判断该不该提醒,
//! 只把这里的结果画出来,于是要改一条提示只需要动一处。

use mingsi_proto::types::{Access, AuthState};

use crate::events::{Command, Playing, Quality};
use crate::state::{Tab, ViewState};

use super::CLIP_MAX;
use super::tone::Tone;

/// 当前页的「刷新」该说什么、发什么。只有没搜过的搜索页没有可刷新的东西,
/// 那里返回 None 就不画这颗键。
pub fn refresh_of(state: &ViewState) -> Option<(&'static str, Command)> {
    match state.tab {
        // 搜索页的刷新是「拿同一个词再搜一次」,没搜过就没得刷。
        Tab::Search if !state.query.is_empty() => Some((
            "重新搜索",
            Command::Search {
                query: state.query.clone(),
            },
        )),
        Tab::Search => None,
        Tab::Playlists => Some(("刷新歌单", Command::LoadPlaylists)),
        Tab::Discover => Some(("刷新发现", Command::LoadDiscover)),
        Tab::Favorites => Some(("刷新收藏", Command::LoadFavorites)),
        Tab::History => Some(("刷新最近播放", Command::LoadHistory)),
    }
}

/// 剪贴板里这条文本能不能当成回调交回去。三条门槛:
/// - **变过**:与上一次看到的相同就说明用户没有新复制 —— 弹窗打开前躺着的那条旧回调
///   不能自动消费,它带的是上一次尝试的 state,交出去只会把这一次白白烧掉;
/// - **像回调**:必须以 `{scheme}://` 开头(大小写不敏感、允许首尾空白),否则用户剪贴板里
///   随便一段文字都会被当成回调递出去;
/// - **不太长**:超过 [`CLIP_MAX`] 不认。
///
/// 这里只做粗筛。state 与 code 得不对仍由插件判死,而一次尝试只认一条 ——
/// 认错的最坏结果是这次登录失败,而不是拿到别人的凭据。
pub fn clip_callback(raw: Option<&str>, seen: Option<&str>, scheme: &str) -> Option<String> {
    let text = raw?.trim();
    if text.is_empty() || text.len() > CLIP_MAX || Some(text) == seen.map(str::trim) {
        return None;
    }
    let prefix = format!("{scheme}://").to_lowercase();
    if text.to_lowercase().starts_with(&prefix) {
        Some(text.to_string())
    } else {
        None
    }
}

/// 想要的那一档和实际拿到的那一档差了多少。
///
/// 会员等级问不出来(匿名接口里一个会员字段都没有,登录后平台也不报等级),
/// 那就只说看得见的:请求了无损,音源却回落到标准码率,差的那一半基本就是钱。
/// 界面照常把这一首播下去,提示只负责把原因写在明处。
pub fn quality_gap(want: Quality, playing: &Playing) -> Option<&'static str> {
    if want == Quality::Standard {
        return None; // 本来就只要标准档,拿到什么都不算落差
    }
    (Quality::from_token(&playing.quality) != Quality::Lossless)
        .then_some("想听无损,这一首只给到了标准档:高码率要 Hi-Res 会员,登录后再试一次。")
}

/// 账号菜单里那句身份说明。
///
/// 平台不对外报会员等级(匿名接口里一个会员字段都没有,登录后也只给 token 与昵称),
/// 所以这里不装作能「查出你是几级会员」,只把能确定的那一半说准:没登录就是匿名,
/// 匿名就读不到会员向的内容 —— Hi-Res 一类的榜单与无损曲目都会缺。已登录返回 `None`:
/// 那一档到底开没开,取一次流就知道,不该由界面替平台吹。
pub fn member_note(state: AuthState) -> Option<&'static str> {
    match state {
        AuthState::SignedOut => Some("当前是匿名身份:Hi-Res 榜单与无损曲目都读不到。"),
        AuthState::Expired => Some("登录已过期:能读的档位会退回匿名那一份。"),
        _ => None,
    }
}

/// 现在卡在哪一步,值不值得占一条横幅。
///
/// 没事可说时返回 `None`:常驻一条「点列表任意一行起播」只会变成界面噪音,
/// 用户三秒后就再也不看了。真正要说的只有这几件事。
pub fn notice_of(state: &ViewState) -> Option<(Tone, String)> {
    if !state.connected {
        return Some((
            Tone::Danger,
            "音源没起来,搜索与播放都不可用。确认插件目录后重启。".to_string(),
        ));
    }
    if state.login_url.is_some() {
        return Some((
            Tone::Info,
            "登录还没收尾:在浏览器里授权完,把跳转地址粘回弹窗就能继续。".to_string(),
        ));
    }
    let playing = state.playing.as_ref()?;
    // 先报试听,再报档位:截了一段和降了码率往往同时发生,而「只播了 30 秒」更让人困惑。
    if playing.access == Access::Preview {
        return Some((
            Tone::Warning,
            "当前是试听片段,完整曲目需要登录,无损还要 Hi-Res 会员。".to_string(),
        ));
    }
    if let Some(text) = quality_gap(state.quality, playing) {
        return Some((Tone::Warning, text.to_string()));
    }
    if playing.duration_seconds.unwrap_or(0.0) <= 0.0 {
        return Some((
            Tone::Info,
            "这个流没有时长信息,进度条只能空着。".to_string(),
        ));
    }
    None
}
