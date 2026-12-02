//! 登录尝试:PKCE 授权 URL 构造与回调校验。
//!
//! 一次尝试**只能用一个码**: [`Attempt::accept`] 一旦落地(无论成功还是被拒),后续回调一律
//! 视为无效,必须重新发起登录。这既挡住重复投递,也挡住攻击者拿旧 URL 抢先兑换。
//! state 比较走常量时间,避免计时侧信道。

use chrono::Utc;
use mingsi_proto::error::SourceError;
use std::sync::Mutex;

use crate::session::{
    ATTEMPT_LIFETIME_SECONDS, AUTHORIZE_ENDPOINT, CLIENT_ID, REDIRECT_URI, b64url, percent_encode,
    pkce_challenge, random_bytes,
};

/// 一次进行中的授权尝试。
pub struct Attempt {
    verifier: String,
    state: String,
    /// 创建时刻(UTC),用于 10 分钟有效期判定。
    created: chrono::DateTime<Utc>,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    code: Option<String>,
    consumed: bool,
    exchanged: bool,
}

impl Attempt {
    /// 生成新的 verifier + state。verifier 43 字符、state 22 字符,均 base64url 无填充。
    pub fn new() -> Self {
        Self {
            verifier: b64url(&random_bytes(32)),
            state: b64url(&random_bytes(16)),
            created: Utc::now(),
            inner: Mutex::default(),
        }
    }

    /// 拼授权页 URL。参数集与参考实现逐项一致(含 `access_type=offline`、`countryCode=cn`)。
    pub fn authorize_url(&self) -> String {
        let challenge = pkce_challenge(&self.verifier);
        let query = [
            ("client_id", CLIENT_ID),
            ("redirect_uri", REDIRECT_URI),
            ("response_type", "code"),
            ("access_type", "offline"),
            ("scope", "openid"),
            ("state", self.state.as_str()),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("countryCode", "cn"),
            ("ui_locales", "zh-cn"),
        ]
        .iter()
        .map(|(k, v)| format!("{k}={}", percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
        format!("{AUTHORIZE_ENDPOINT}?{query}")
    }

    /// 回调是否指向本插件期望的地址:`hms://redirect_uri`,无 userinfo、无 path、无 fragment。
    pub fn is_callback(raw: &str) -> bool {
        let Some(rest) = raw.strip_prefix("hms://") else {
            return false;
        };
        if rest.contains('#') {
            return false;
        }
        let (authority, remainder) = match rest.find(['/', '?']) {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        authority.eq_ignore_ascii_case("redirect_uri") && !remainder.starts_with('/')
    }

    /// 校验并消费回调,返回授权码。畸形/过期/不匹配一律拒绝。
    pub fn accept(&self, raw: &str) -> Result<String, SourceError> {
        if !Self::is_callback(raw) {
            return Err(SourceError::Protocol("回调地址不属于本次登录".to_string()));
        }
        let query = raw.split_once('?').map(|(_, q)| q).unwrap_or("");
        let params = parse_query(query);

        // 同名参数出现多次时不猜取哪一个,直接判负。
        for key in ["state", "code", "error"] {
            if params.iter().filter(|(k, _)| k == key).count() > 1 {
                return Err(SourceError::Protocol("回调参数重复".to_string()));
            }
        }

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.consumed {
            return Err(SourceError::Protocol("本次登录已经结算".to_string()));
        }
        // 无论后面判定如何,这次尝试都用掉了——与参考实现一致。
        guard.consumed = true;

        if Utc::now().signed_duration_since(self.created)
            > chrono::Duration::seconds(ATTEMPT_LIFETIME_SECONDS)
        {
            return Err(SourceError::Other("登录尝试已过期,请重新登录".to_string()));
        }

        let given = params
            .iter()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        if !constant_time_eq(given.as_bytes(), self.state.as_bytes()) {
            return Err(SourceError::Permission(
                "登录状态校验失败,已丢弃本次回调".to_string(),
            ));
        }
        if params.iter().any(|(k, _)| k == "error") {
            return Err(SourceError::Other("用户取消了授权".to_string()));
        }
        let code = params
            .iter()
            .find(|(k, _)| k == "code")
            .map(|(_, v)| v.clone())
            .filter(|c| !c.is_empty())
            .ok_or_else(|| SourceError::Protocol("回调缺少授权码".to_string()))?;
        guard.code = Some(code.clone());
        Ok(code)
    }

    /// 取兑换 access_token 的表单参数;同一尝试只能取一次,取完即销毁 verifier 与 code。
    pub fn exchange_form(&self) -> Result<Vec<(String, String)>, SourceError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let code = match guard.code.take() {
            Some(c) if !guard.exchanged => c,
            _ => return Err(SourceError::Protocol("授权码不可用".to_string())),
        };
        guard.exchanged = true;
        Ok(vec![
            ("grant_type".to_string(), "authorization_code".to_string()),
            ("client_id".to_string(), CLIENT_ID.to_string()),
            ("redirect_uri".to_string(), REDIRECT_URI.to_string()),
            ("code".to_string(), code),
            ("code_verifier".to_string(), self.verifier.clone()),
        ])
    }
}

impl Default for Attempt {
    fn default() -> Self {
        Self::new()
    }
}

/// 解析 `a=1&b=2` 并做百分号解码;键按原样保留(本平台参数名都是 ASCII)。
fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

/// 百分号解码。遇到非法转义序列按原样保留,不报错——回调不可信但要尽量读得出内容。
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(byte) => {
                        out.push(byte);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 常量时间比较,避免 state 逐字节短路泄漏信息。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorize_url_carries_all_required_params() {
        let a = Attempt::new();
        let url = a.authorize_url();
        assert!(url.starts_with("https://oauth-login.platform.hicloud.com/oauth2/v3/authorize?"));
        for frag in [
            "client_id=101444301",
            "redirect_uri=hms%3A%2F%2Fredirect_uri",
            "response_type=code",
            "access_type=offline",
            "scope=openid",
            "code_challenge_method=S256",
            "countryCode=cn",
            "ui_locales=zh-cn",
        ] {
            assert!(url.contains(frag), "缺少参数 {frag}: {url}");
        }
        assert!(url.contains(&format!("state={}", a.state)));
        // challenge 是 43 字符 base64url,不等于 verifier 本身。
        assert!(url.contains("code_challenge="));
        assert!(!url.contains(&a.verifier));
    }

    #[test]
    fn callback_shape_is_strict() {
        assert!(Attempt::is_callback("hms://redirect_uri?code=x&state=y"));
        assert!(Attempt::is_callback("hms://redirect_uri"));
        assert!(
            !Attempt::is_callback("https://redirect_uri?code=x"),
            "协议必须是 hms"
        );
        assert!(
            !Attempt::is_callback("hms://evil.com?code=x"),
            "host 必须精确"
        );
        assert!(
            !Attempt::is_callback("hms://redirect_uri/#x"),
            "不允许 fragment"
        );
        assert!(
            !Attempt::is_callback("hms://redirect_uri/path?code=x"),
            "不允许 path"
        );
    }

    #[test]
    fn accept_returns_code_and_single_use() {
        let a = Attempt::new();
        let url = format!("hms://redirect_uri?code=CODE&state={}", a.state);
        assert_eq!(a.accept(&url).unwrap(), "CODE");
        // 第二次即便带正确 state 也不再受理。
        assert!(matches!(a.accept(&url), Err(SourceError::Protocol(_))));

        let form = a.exchange_form().unwrap();
        assert!(form.iter().any(|(k, v)| k == "code" && v == "CODE"));
        assert!(
            form.iter()
                .any(|(k, v)| k == "code_verifier" && v == &a.verifier)
        );
        assert!(
            matches!(a.exchange_form(), Err(SourceError::Protocol(_))),
            "表单只能取一次"
        );
    }

    #[test]
    fn accept_rejects_state_error_and_duplicates() {
        let a = Attempt::new();
        assert!(matches!(
            a.accept("hms://redirect_uri?code=C&state=wrong"),
            Err(SourceError::Permission(_))
        ));

        let b = Attempt::new();
        assert!(matches!(
            b.accept(&format!(
                "hms://redirect_uri?error=access_denied&state={}",
                b.state
            )),
            Err(SourceError::Other(_))
        ));

        let c = Attempt::new();
        assert!(matches!(
            c.accept(&format!(
                "hms://redirect_uri?code=1&code=2&state={}",
                c.state
            )),
            Err(SourceError::Protocol(_))
        ));

        let d = Attempt::new();
        assert!(
            matches!(
                d.accept(&format!("hms://redirect_uri?state={}", d.state)),
                Err(SourceError::Protocol(_))
            ),
            "state 对得上但没有 code 也要明确失败"
        );
    }

    #[test]
    fn query_helpers_roundtrip_percent_and_plus() {
        assert_eq!(percent_decode("a%20b+c%3Dd"), "a b c=d");
        assert_eq!(percent_decode("100%zz"), "100%zz", "非法转义原样保留");
        let pairs = parse_query("k=%E5%91%A8&n=1");
        assert_eq!(pairs[0], ("k".to_string(), "周".to_string()));
        assert_eq!(pairs[1], ("n".to_string(), "1".to_string()));
    }

    #[test]
    fn constant_time_eq_basics() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }
}
