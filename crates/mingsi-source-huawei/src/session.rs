//! 音乐会话、宿主存储形态与 PKCE 原语。
//!
//! 凭据只在内存与「宿主会话存储」之间流动:
//! - [`Session`] 手写 `Debug`,任何 `{session:?}` 都只会打出 `[music session]`,
//!   防止 token 顺着日志漏出去(协议 §6.2);
//! - 落盘由宿主负责,插件只交出 base64 后的不透明字节([`Session::export`] /
//!   [`Session::import`]),宿主不理解也不该理解其内容;
//! - [`SessionStore`] 是进程内的当前会话快照,`resolve`/`lyrics` 每次请求前从这里取 token。

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use chrono::{DateTime, NaiveDateTime, Utc};
use mingsi_proto::error::SourceError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::sync::Mutex;
use uuid::Uuid;

/// 华为账号授权页。
pub const AUTHORIZE_ENDPOINT: &str = "https://oauth-login.platform.hicloud.com/oauth2/v3/authorize";
/// 华为账号 token 端点。
pub const TOKEN_ENDPOINT: &str = "https://oauth-login.cloud.huawei.com/oauth2/v3/token";
/// 音乐客户端 ID 与固定回调地址(参考实现 `auth.go`)。
pub const CLIENT_ID: &str = "101444301";
pub const REDIRECT_URI: &str = "hms://redirect_uri";
/// 宿主会话存储里唯一的键名。
pub const SESSION_KEY: &str = "session";

/// 一次登录尝试的有效期,与参考实现一致。
pub const ATTEMPT_LIFETIME_SECONDS: i64 = 600;

/// 平台 `expireTime` 的形态:UTC 紧凑串,无分隔符也无时区标记(实测 `20261208073421`)。
const EXPIRE_FORMAT: &str = "%Y%m%d%H%M%S";

/// 音乐票的续期提前量:离它自己声称的到期还剩一小时就去重铸。
/// 卡到最后一秒才动手,手上那一枪多半已经撞上 401 了。
pub const MUSIC_RENEW_AHEAD_SECONDS: i64 = 3600;
/// 账号票的续期提前量。这一张实测只活一小时,拿音乐票那一档去等它等于永远判「该续」,
/// 而 `loginEx` 又换不来更长的账号票——白敲。所以短票单独一档小的。
pub const ACCESS_RENEW_AHEAD_SECONDS: i64 = 600;

/// 登录窗口允许导航的域名(超出即拒绝,防跳出钓鱼页)。
pub const LOGIN_DOMAINS: &[&str] = &[
    "oauth-login.platform.hicloud.com",
    "oauth-login.cloud.huawei.com",
    "oauth-login1.cloud.huawei.com",
    "id1.cloud.huawei.com",
    "account.huawei.com",
    "consumer.huawei.com",
];

/// 音乐会话。`token` 是业务请求的凭据,`sns_user_id` 是账号内稳定标识,
/// 剩下三样是为「到期不用重新登录」留的后路:账号票还活着时拿它去 `loginEx` 重铸一张音乐票,
/// 账号票死了才轮到 `refresh_token`——可实测那一支平台硬要 `client_secret`,公开客户端没带着它,
/// 真到那一步就只能退回浏览器重登一次。
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub token: String,
    #[serde(rename = "snsUserID")]
    pub sns_user_id: String,
    /// 音乐 token 的到期时刻,平台原样给的那串。空 = 平台没给。
    #[serde(default)]
    pub expire_time: String,
    /// 账号 access_token,换音乐 token 的凭据。
    #[serde(default)]
    pub access_token: String,
    /// 账号 `refresh_token`,音乐 token 死掉后唯一还能自救的东西。
    #[serde(default)]
    pub refresh_token: String,
    /// 账号 `access_token` 自己的到期时刻(unix 秒)。0 = 当时平台没报,当作未知。
    ///
    /// 真正每小时走一次的是这一张:它一死,音乐会话 token 跟着作废,业务请求只返 990000,
    /// 而 `expireTime` 那串七天后的时刻照不出这件事。
    #[serde(default)]
    pub access_expire_at: i64,
    /// `refresh_token` 自己的到期时刻(unix 秒)。0 = 平台没报,当作「不知道,先用着」。
    #[serde(default)]
    pub refresh_expire_at: i64,
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[music session]")
    }
}

impl Session {
    /// 会话是否足以发业务请求:token 与账号 id 缺一不可。
    pub fn usable(&self) -> bool {
        !self.token.is_empty() && !self.sns_user_id.is_empty()
    }

    /// 稳定的非凭据账号标识:换账号才变,绝不使用 token。
    pub fn account_key(&self) -> String {
        format!("huawei:{}", self.sns_user_id)
    }

    /// 音乐 token 的到期时刻。读不出来就给 `None`——宁可不判,也不要拿一个猜的时刻把人踢下线。
    pub fn music_expires_at(&self) -> Option<DateTime<Utc>> {
        NaiveDateTime::parse_from_str(self.expire_time.trim(), EXPIRE_FORMAT)
            .ok()
            .map(|naive| naive.and_utc())
    }

    /// 手上这几张票有没有走到头。判的是最短的那一张:音乐票的 `expireTime` 写着七天,
    /// 实际寿命却跟着账号票走——账号票一过,业务端点一律回 990000(实测)。
    /// 只看音乐票那串会把人报成「已登录」,直到他按下播放键才发现听不动。
    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        self.earliest_expiry().is_some_and(|at| now >= at)
    }

    /// 离真正失效还剩几秒(可为负,表示已经过了多久)。算的是两张票里短的那一张,
    /// 都读不出期限给 `None`。
    pub fn seconds_left(&self, now: DateTime<Utc>) -> Option<i64> {
        self.earliest_expiry()
            .map(|at| at.timestamp() - now.timestamp())
    }

    /// 账号 `access_token` 的到期时刻。0 = 签发那次平台没报,当作未知。
    pub fn account_expires_at(&self) -> Option<DateTime<Utc>> {
        if self.access_expire_at == 0 {
            None
        } else {
            DateTime::from_timestamp(self.access_expire_at, 0)
        }
    }

    /// 手上这几张票最早到期的那一个时刻。账号 `access_token` 与音乐会话 token 谁短算谁,
    /// 读不出来的那一张不参与。
    pub fn earliest_expiry(&self) -> Option<DateTime<Utc>> {
        let music = self.music_expires_at();
        let account = self.account_expires_at();
        match (music, account) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// 该不该现在就去做一次静默续期:任一张票进了**它自己那一档**提前量。两张都读不出期限时
    /// 不续——拿猜出来的期限去消耗续期的本钱,比多等一次失败更糟。
    pub fn needs_renewal(&self, now: DateTime<Utc>) -> bool {
        let due = |expiry: Option<DateTime<Utc>>, ahead: i64| {
            expiry.is_some_and(|at| at.timestamp() - now.timestamp() < ahead)
        };
        due(self.music_expires_at(), MUSIC_RENEW_AHEAD_SECONDS)
            || due(self.account_expires_at(), ACCESS_RENEW_AHEAD_SECONDS)
    }

    /// 有没有续期的本钱:手里有 `refresh_token`,而且它自己还没到寿命。
    pub fn can_refresh(&self, now: DateTime<Utc>) -> bool {
        !self.refresh_token.is_empty()
            && (self.refresh_expire_at == 0 || now.timestamp() < self.refresh_expire_at)
    }

    /// 有没有自救的余地。比 `can_refresh` 宽:账号 `access_token` 还在手上时,再走一次
    /// `loginEx` 就能重铸音乐票,根本不必去碰刷新那一支(而那一支本平台要 client_secret)。
    pub fn can_renew(&self, now: DateTime<Utc>) -> bool {
        !self.access_token.is_empty() || self.can_refresh(now)
    }

    /// 导出成宿主存储用的 base64 串。失败只可能是序列化问题,不携带凭据信息。
    pub fn export(&self) -> Result<String, SourceError> {
        let json = serde_json::to_vec(self)
            .map_err(|e| SourceError::Other(format!("会话序列化失败: {e}")))?;
        Ok(BASE64_STANDARD.encode(json))
    }

    /// 从宿主存储恢复。任何畸形输入都当作「没有会话」,不 panic、不猜测。
    pub fn import(raw: &str) -> Option<Session> {
        let bytes = BASE64_STANDARD.decode(raw.trim()).ok()?;
        let session: Session = serde_json::from_slice(&bytes).ok()?;
        session.usable().then_some(session)
    }
}

/// 进程内会话快照。所有方法都保证不跨持锁做 IO。
#[derive(Default)]
pub struct SessionStore {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    session: Option<Session>,
    revision: u64,
    loaded: bool,
    /// 上一次联网校验成功的时刻(RFC3339),只给宿主展示用。
    verified_at: Option<String>,
    /// 凭据被平台当面拒过的标记(401/403)。
    ///
    /// 存在理由:token 死掉最先察觉的时刻就是下一次请求,可那时候用户已经点了播放。
    /// 当场盖这个戳,本地推断的登录态才不必等一次联网就能说「已过期」。
    /// 重新登录、退出、或一次成功的联网校验都会抹掉它。
    expired: bool,
}

impl fmt::Debug for SessionStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("SessionStore")
            .field("signed_in", &inner.session.is_some())
            .field("revision", &inner.revision)
            .field("loaded", &inner.loaded)
            .field("expired", &inner.expired)
            .finish()
    }
}

impl SessionStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前会话克隆,供单次请求取 token。
    pub fn session(&self) -> Option<Session> {
        self.lock().session.clone()
    }

    pub fn token(&self) -> Option<String> {
        self.lock().session.as_ref().map(|s| s.token.clone())
    }

    pub fn revision(&self) -> u64 {
        self.lock().revision
    }

    /// 是否已从宿主读过一次会话(`on_ready` 的幂等标记)。
    pub fn loaded(&self) -> bool {
        self.lock().loaded
    }

    /// 装入一份新会话。换新凭据就是重新起算,过期戳跟着清掉。
    pub fn set(&self, session: Option<Session>, revision: u64) {
        let mut inner = self.lock();
        inner.session = session;
        inner.revision = revision;
        inner.loaded = true;
        inner.expired = false;
    }

    /// 记录一次成功的联网校验时刻,同时撤销过期戳:平台刚认了这份凭据,
    /// 先前那次 401 就不能再拿着说事。
    pub fn mark_verified(&self) {
        let mut inner = self.lock();
        inner.verified_at = Some(Utc::now().to_rfc3339());
        inner.expired = false;
    }

    pub fn verified_at(&self) -> Option<String> {
        self.lock().verified_at.clone()
    }

    /// 盖上过期戳。只由「平台当面拒绝」触发,不用来表达「没登录」。
    pub fn mark_expired(&self) {
        self.lock().expired = true;
    }

    /// 手上这份凭据有没有被平台回绝过。
    pub fn expired(&self) -> bool {
        self.lock().expired
    }

    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.session = None;
        inner.revision = 0;
        inner.loaded = true;
        inner.verified_at = None;
        inner.expired = false;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // 持锁方不会 panic(锁内无用户代码),中毒后继续使用比中断服务更安全。
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// 取 `n` 个密码学随机字节。`uuid` v4 由系统 CSPRNG 播种,这里按 16 字节拼。
pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        out.extend_from_slice(Uuid::new_v4().as_bytes());
    }
    out.truncate(n);
    out
}

/// base64url(无填充),PKCE 的 verifier/challenge 与 OAuth state 都用它。
pub fn b64url(bytes: &[u8]) -> String {
    base64::prelude::BASE64_URL_SAFE_NO_PAD.encode(bytes)
}

/// S256 challenge:`base64url(sha256(verifier))`。
pub fn pkce_challenge(verifier: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    b64url(&hasher.finalize())
}

/// 百分号编码,按 `application/x-www-form-urlencoded` 规则(空格转 `%20`)。
/// 保留字符集是 RFC3986 的 unreserved:字母数字与 `-_.~`。
pub fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Session {
        Session {
            token: "tok-secret".to_string(),
            sns_user_id: "user-1".to_string(),
            expire_time: String::new(),
            ..Default::default()
        }
    }

    #[test]
    fn debug_and_display_never_leak_token() {
        let s = sample();
        assert_eq!(format!("{s:?}"), "[music session]");
        assert!(!format!("{:?}", SessionStore::new()).contains("tok-secret"));
    }

    #[test]
    fn export_import_roundtrips() {
        let s = sample();
        let raw = s.export().unwrap();
        assert!(!raw.contains("tok-secret"), "导出串是 base64,不是明文");
        let back = Session::import(&raw).unwrap();
        assert_eq!(back.token, "tok-secret");
        assert_eq!(back.account_key(), "huawei:user-1");
    }

    #[test]
    fn import_rejects_garbage_and_unusable() {
        assert!(Session::import("not-base64!!").is_none());
        assert!(
            Session::import(&BASE64_STANDARD.encode(r#"{"token":"", "snsUserID":"u"}"#)).is_none()
        );
        assert!(Session::import(&BASE64_STANDARD.encode(r#"{"token":"t"}"#)).is_none());
    }

    #[test]
    fn expire_time_is_read_as_a_utc_compact_stamp() {
        // 真实样例:登录于 2026-12-01T07:34:25Z,平台给的到期串正好是加满七天。
        let login = NaiveDateTime::parse_from_str("20261201073425", EXPIRE_FORMAT)
            .unwrap()
            .and_utc();
        let s = Session {
            token: "t".into(),
            sns_user_id: "u".into(),
            expire_time: "20261208073421".into(),
            ..Default::default()
        };
        let at = s.music_expires_at().unwrap();
        assert_eq!(
            at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            "2026-12-08T07:34:21Z"
        );
        assert_eq!(s.seconds_left(login), Some(7 * 24 * 3600 - 4));
        assert!(!s.is_expired(login));
        assert!(!s.needs_renewal(login), "还剩六天多,不该多手");

        let almost = at - chrono::Duration::minutes(30);
        assert!(s.needs_renewal(almost), "进了提前量就该去续期");
        assert!(!s.is_expired(almost), "续期不是过期");
        assert!(s.is_expired(at), "到点即过期,不留一刻情面");
    }

    #[test]
    fn an_unreadable_expire_time_never_claims_expiry() {
        //  RFC3339 是旧夹具里的写法,不是平台给的形态:读不出来就当没有期限。
        for raw in ["", "   ", "later", "2030-01-01T00:00:00Z", "20300101"] {
            let s = Session {
                token: "t".into(),
                sns_user_id: "u".into(),
                expire_time: raw.into(),
                ..Default::default()
            };
            assert!(s.music_expires_at().is_none(), "{raw} 不该被读成时刻");
            assert!(!s.is_expired(Utc::now()), "{raw} 读不出来就不该判死");
            assert!(!s.needs_renewal(Utc::now()), "{raw} 没期限就不必续期");
        }
    }

    #[test]
    fn renewal_needs_a_live_refresh_token() {
        let now = Utc::now();
        let base = Session {
            token: "t".into(),
            sns_user_id: "u".into(),
            ..Default::default()
        };
        assert!(
            !base.can_refresh(now),
            "旧快照没拿到 refresh_token,只能重登"
        );

        let s = Session {
            refresh_token: "rt".into(),
            ..base
        };
        assert!(s.can_refresh(now));

        let aged = Session {
            refresh_expire_at: now.timestamp() - 1,
            ..s.clone()
        };
        assert!(!aged.can_refresh(now), "refresh_token 自己也熬死了");

        let fresh = Session {
            refresh_expire_at: now.timestamp() + 1,
            ..s.clone()
        };
        assert!(fresh.can_refresh(now));
        assert_eq!(
            s.can_refresh(now + chrono::Duration::days(365)),
            s.can_refresh(now),
            "平台没报寿命就当还能用,让平台自己去判"
        );
    }

    /// 两张票各算各的寿命,谁短算谁。
    #[test]
    fn the_shorter_of_the_two_tickets_drives_renewal() {
        let now = Utc::now();
        let music_far = Session {
            token: "t".into(),
            sns_user_id: "u".into(),
            expire_time: (now + chrono::Duration::days(6))
                .format(EXPIRE_FORMAT)
                .to_string(),
            ..Default::default()
        };
        assert!(
            !music_far.needs_renewal(now),
            "只有音乐票时六天后到期,不必动"
        );

        // 账号票只剩五分钟:音乐票那六天一概不算数。
        let account_soon = Session {
            access_expire_at: now.timestamp() + 300,
            ..music_far.clone()
        };
        assert!(
            account_soon.needs_renewal(now),
            "账号票进了它自己那一档就该续,哪怕音乐票还写着六天"
        );
        assert_eq!(
            account_soon.earliest_expiry().unwrap().timestamp(),
            now.timestamp() + 300,
            "取的是短那一张"
        );

        // 同一张账号票只剩二十分钟,却够不上音乐票那一档一小时:短票不该被长票的余量拖着白敲。
        let account_roomy = Session {
            access_expire_at: now.timestamp() + 1_200,
            ..music_far.clone()
        };
        assert!(
            !account_roomy.needs_renewal(now),
            "账号票的提前量只有 {ACCESS_RENEW_AHEAD_SECONDS} 秒,二十分钟后到还不算急"
        );

        // 反过来:账号票还长,音乐票先进窗。
        let music_soon = Session {
            expire_time: (now + chrono::Duration::minutes(30))
                .format(EXPIRE_FORMAT)
                .to_string(),
            access_expire_at: now.timestamp() + 86_400,
            ..music_far.clone()
        };
        assert!(music_soon.needs_renewal(now));
        assert_eq!(
            music_soon.earliest_expiry().unwrap().timestamp(),
            music_soon.music_expires_at().unwrap().timestamp(),
            "两张都在时仍取短的: {music_soon:?}"
        );

        // 两张票的期限都读不出来时,不拿猜出来的时刻去烧续期的本钱。
        let blind = Session {
            token: "t".into(),
            sns_user_id: "u".into(),
            ..Default::default()
        };
        assert_eq!(blind.earliest_expiry(), None);
        assert!(!blind.needs_renewal(now));
        assert!(!Session::default().needs_renewal(now));
    }

    /// 这一条要钉住:音乐票写着七天后到期,账号票却早就过了点。
    #[test]
    fn a_dead_account_ticket_expires_the_session_even_if_the_music_one_looks_fresh() {
        let now = Utc::now();
        let s = Session {
            token: "t".into(),
            sns_user_id: "u".into(),
            expire_time: (now + chrono::Duration::days(7))
                .format(EXPIRE_FORMAT)
                .to_string(),
            access_token: "at".into(),
            access_expire_at: now.timestamp() - 1,
            ..Default::default()
        };
        assert!(s.is_expired(now), "账号票过了点,音乐票那七天不算数");
        assert!(
            s.seconds_left(now).unwrap() < 0,
            "报给宿主的剩余时间也得是短的那一张"
        );
        assert!(s.needs_renewal(now), "死了更得去续一把");
    }

    /// `can_renew` 比 `can_refresh` 宽:手上只要有账号票,再走一次 loginEx 就能重铸音乐票。
    #[test]
    fn an_account_ticket_alone_is_enough_to_renew() {
        let now = Utc::now();
        let bare = Session {
            token: "t".into(),
            sns_user_id: "u".into(),
            ..Default::default()
        };
        assert!(!bare.can_renew(now), "三张票都没有,只能重登");

        let only_account = Session {
            access_token: "at".into(),
            ..bare.clone()
        };
        assert!(only_account.can_renew(now), "有账号票就能走 loginEx");
        assert!(
            !only_account.can_refresh(now),
            "但这一张不等于有 OAuth 的本钱"
        );

        let only_refresh = Session {
            refresh_token: "rt".into(),
            ..bare
        };
        assert!(only_refresh.can_renew(now));
        assert!(only_refresh.can_refresh(now));
    }

    #[test]
    fn old_payloads_import_without_the_refresh_fields() {
        // 已经躺在宿主里的那份只有三个字段,补上默认值就该照常读回来。
        let raw = BASE64_STANDARD
            .encode(r#"{"token":"t","snsUserID":"u","expireTime":"20261208073421"}"#);
        let s = Session::import(&raw).unwrap();
        assert_eq!(s.expire_time, "20261208073421");
        assert!(s.access_token.is_empty());
        assert!(s.refresh_token.is_empty());
        assert_eq!(s.refresh_expire_at, 0);
        assert!(
            !s.can_refresh(Utc::now()),
            "没有 refresh_token 就续不了,别硬撑"
        );
    }

    #[test]
    fn store_tracks_session_and_revision() {
        let store = SessionStore::new();
        assert!(!store.loaded());
        assert!(store.token().is_none());
        assert!(store.verified_at().is_none());
        store.set(Some(sample()), 7);
        assert_eq!(store.revision(), 7);
        assert!(store.loaded());
        assert_eq!(store.token().as_deref(), Some("tok-secret"));
        store.mark_verified();
        assert!(store.verified_at().is_some(), "校验时刻应可回读");
        store.clear();
        assert!(store.token().is_none());
        assert_eq!(store.revision(), 0);
        assert!(store.verified_at().is_none(), "退出后不得残留旧校验时刻");
    }

    #[test]
    fn expired_flag_survives_until_the_credential_changes() {
        let store = SessionStore::new();
        store.set(Some(sample()), 3);
        assert!(!store.expired(), "刚装入的凭据不该带着旧戳上场");

        store.mark_expired();
        assert!(store.expired());
        assert!(
            store.token().is_some(),
            "盖戳不等于丢掉凭据,宿主还要拿它重试"
        );

        // 一次成功的联网校验就能洗白。
        store.mark_verified();
        assert!(!store.expired());

        store.mark_expired();
        store.set(Some(sample()), 4);
        assert!(!store.expired(), "重新登录算重新开始");

        store.mark_expired();
        store.clear();
        assert!(!store.expired(), "退出后不得残留过期戳");
    }

    #[test]
    fn pkce_challenge_matches_rfc7636_vector() {
        // RFC 7636 附录 B 的固定样例,验证 S256 + base64url 无填充的实现正确。
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn random_bytes_length_and_variety() {
        let a = random_bytes(48);
        let b = random_bytes(48);
        assert_eq!(a.len(), 48);
        assert_ne!(a, b, "两次取值不应相同");
        assert_eq!(b64url(&[0xfb, 0xff]).len(), 3);
    }

    #[test]
    fn percent_encode_covers_query_dangerous_chars() {
        assert_eq!(percent_encode("a b&c=d"), "a%20b%26c%3Dd");
        assert_eq!(percent_encode("周杰伦"), "%E5%91%A8%E6%9D%B0%E4%BC%A6");
        assert_eq!(percent_encode("keep-_.~"), "keep-_.~");
    }
}
