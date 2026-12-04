//! 播放会话的落盘形状:音量、播放模式、想听的音质,外加「上次听到哪一首的第几秒」。
//!
//! 为什么写在 library.db 而不是 `ui.json`:上次那个队列本来就存在库的 `meta` 表里
//! (`queue_current` 那一条)。会话若住在另一个文件,两份真相迟早会各说一套 ——
//! 「队列说在播第 3 首,设置说在播第 5 首」这种状态既没法自证,也没法修。
//! `ui.json` 只留界面自己的事:深浅色、歌词字号、窗口摆在哪儿、关闭键那一句还问不问。
//!
//! 键名集中在这一处定义。库那边只提供一对自由的 KV,拼错一个字母它不会报错,
//! 只会安静地读不到值 —— 防这件事的唯一办法是让键名只有一个出处。

use mingsi_library::Library;

use crate::events::{PlayMode, Quality};

/// 音量。0.0~1.0 的十进制小数。
pub const KEY_VOLUME: &str = "play.volume";
/// 播放模式。存 [`PlayMode::token`],不存给人看的那句中文。
pub const KEY_MODE: &str = "play.mode";
/// 想听的音质。存 [`Quality::token`]。
pub const KEY_QUALITY: &str = "play.quality";
/// 退出时的位置,形如 `录音ID:秒`。
pub const KEY_RESUME: &str = "play.resume";

/// 上次退出时正在听的那一首,以及听到第几秒。
///
/// 记的是本地录音行 ID 而不是平台曲目 ID:队列恢复后靠前者找歌,存后者就得多一次
/// 反查,而且同一首歌在两个音源下会被归一到同一行,那个行 ID 才是稳定的身份。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Resume {
    pub recording_id: i64,
    pub secs: f64,
}

impl Resume {
    /// 落盘写法。秒数只留一位小数:进度条本身按整秒走,多写的位数是噪声。
    pub fn encode(&self) -> String {
        format!("{}:{:.1}", self.recording_id, self.secs)
    }

    /// 从存下的字符串还原。解不开一律当「没存过」—— 那个键可能被别的版本写过,
    /// 也可能只是个断在半截的数字,为它弹一条错误提示不值当。
    pub fn decode(raw: &str) -> Option<Resume> {
        let (id, secs) = raw.trim().split_once(':')?;
        let recording_id = id.trim().parse::<i64>().ok()?;
        let secs = secs.trim().parse::<f64>().ok()?;
        // 负数秒在界面上会画成「-12 秒」这种话,负数 ID 则根本找不到歌:都不如当没存过。
        if recording_id <= 0 || secs < 0.0 || !secs.is_finite() {
            return None;
        }
        Some(Resume { recording_id, secs })
    }
}

/// 一次会话要记住的事。每一项的 `None` 都是「这台机器上没存过」。
///
/// 之所以不用 `Default` 直接把默认值填进来:那样第一次启动也会把四项写回库,
/// 用户从没动过音量,库里却凭空多出一行。`None` 让引擎能分清「照旧」和「新设定」。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Session {
    pub volume: Option<f32>,
    pub mode: Option<PlayMode>,
    pub quality: Option<Quality>,
    pub resume: Option<Resume>,
}

impl Session {
    /// 读全一份会话。任何一项读失败都留 `None`:偏好丢了重设一次就是,
    /// 把程序启动搞死才是大问题。
    pub fn read(library: &Library) -> Self {
        Session {
            volume: lookup(library, KEY_VOLUME).and_then(|raw| parse_volume(&raw)),
            mode: lookup(library, KEY_MODE).map(|raw| PlayMode::from_token(&raw)),
            quality: lookup(library, KEY_QUALITY).map(|raw| Quality::from_token(&raw)),
            resume: lookup(library, KEY_RESUME).and_then(|raw| Resume::decode(&raw)),
        }
    }
}

/// 取一个键。读不动就当没存过。
fn lookup(library: &Library, key: &str) -> Option<String> {
    library.pref(key).ok().flatten()
}

/// 把存下的音量收成 0.0~1.0。越界与非法值当没存过:一个 -3 的音量既不该出声,
/// 也不该在滑块上画出一个不存在的刻度。
pub fn parse_volume(raw: &str) -> Option<f32> {
    let value = raw.trim().parse::<f32>().ok()?;
    if value.is_finite() && (0.0..=1.0).contains(&value) {
        Some(value)
    } else {
        None
    }
}

/// 音量的落盘写法。三位小数够用了,而且像 0.1 这种二进制里存不准的数,
/// 原样打印会拖出一长串 `0.100000001`,写进库里不好看,读出来也一样能用。
pub fn format_volume(value: f32) -> String {
    format!("{:.3}", value.clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_encoding_round_trips_and_refuses_junk() {
        let saved = Resume {
            recording_id: 42,
            secs: 87.0,
        };
        assert_eq!(Resume::decode(&saved.encode()).unwrap(), saved);
        // 小数秒留一位:恢复出来的位置和存下的位置差在半秒内,听不出来。
        let exact = Resume {
            recording_id: 42,
            secs: 87.456,
        };
        assert_eq!(Resume::decode(&exact.encode()).unwrap().secs, 87.5);
        // 这些形态全都当没存过,而不是恢复到一个不可能的秒数上。
        for junk in [
            "", "42", "abc:10", "0:10", "-1:10", "42:-3", "42:nan", "42:inf",
        ] {
            assert_eq!(Resume::decode(junk), None, "{junk} 不该被接受");
        }
    }

    #[test]
    fn volume_keeps_three_digits_and_drops_ridiculous_values() {
        assert_eq!(parse_volume("0.400"), Some(0.4));
        assert_eq!(parse_volume(" 1 "), Some(1.0));
        assert_eq!(parse_volume("0"), Some(0.0));
        for junk in ["", "abc", "1.5", "-0.2", "nan"] {
            assert_eq!(parse_volume(junk), None, "{junk} 不该被接受");
        }
        // 写出来再读回去必须一模一样,否则每次启动都会把音量磨掉一点点。
        for value in [0.0f32, 0.1, 0.25, 0.5, 0.8, 1.0] {
            assert_eq!(parse_volume(&format_volume(value)), Some(value));
        }
    }

    #[test]
    fn session_reads_absent_keys_as_none() {
        let library = Library::open_in_memory().expect("内存库不该失败");
        assert_eq!(Session::read(&library), Session::default());
        // 只存了模式:其余三项仍是 None,引擎就知道别去动播放器的音量与音质。
        library.set_pref(KEY_MODE, "list-loop").unwrap();
        library.set_pref(KEY_VOLUME, "0.400").unwrap();
        let session = Session::read(&library);
        assert_eq!(session.mode, Some(PlayMode::ListLoop));
        assert_eq!(session.volume, Some(0.4));
        assert_eq!(session.quality, None);
        assert_eq!(session.resume, None);
        // 一个没听过的词不能凭空造出第五种模式,只能回落到默认那档。
        library.set_pref(KEY_MODE, "从未来过的模式").unwrap();
        assert_eq!(
            Session::read(&library).mode,
            Some(PlayMode::Sequential),
            "读不懂的档位该回默认,不该回 None 让上层各猜各的"
        );
    }

    #[test]
    fn mode_tokens_round_trip() {
        for mode in [
            PlayMode::Sequential,
            PlayMode::ListLoop,
            PlayMode::OneLoop,
            PlayMode::Shuffle,
        ] {
            assert_eq!(PlayMode::from_token(mode.token()), mode);
        }
        // 下划线与大小写都认:手改过库的人不该被一个分隔符惩罚。
        assert_eq!(PlayMode::from_token("LIST_LOOP"), PlayMode::ListLoop);
        assert_eq!(PlayMode::from_token(""), PlayMode::Sequential);
    }
}
