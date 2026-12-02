//! 外观层:品牌主色、深浅两套形态、以及「下次打开还是这个」的落盘。
//!
//! 界面各处只读 gpui-widgets 的语义令牌(`theme::primary()`、`theme::bg_container()` …),
//! 一个具体色值都不写死。于是切深浅不是换一批常量,而是把「种子 + 明暗形态」交给控件库
//! 重新派生整套色板——包括主色的 hover / 染底 / 描边,以及所有中性色与阴影。
//!
//! 这里只有纯 IO 与一次主题写入,不碰窗口,所以全部能离线测。

use std::path::{Path, PathBuf};

use gpui::rgb;
use gpui_widgets::theme::{self, Theme};
use serde_json::{Map, Value};

/// 品牌主色:偏暖的红。primary 族(hover / active / 染底 / 描边)都从它派生。
pub const BRAND: u32 = 0xc20c0c;

/// 应用名。窗口标题、自绘标题栏与侧栏品牌位共用这一个字符串,免得三处各写一遍然后慢慢跑偏。
pub const APP_NAME: &str = "明思音乐";

/// 首次启动的形态。音乐软件深色起步更耐看,也不会白屏一闪。
pub const DEFAULT_DARK: bool = true;
/// 桌面歌词字号的默认倍数。真正钳范围的地方是 `Rhythm::scaled`,这里只负责「没存过该是多少」。
pub const DEFAULT_LYRIC_SCALE: f32 = 1.0;

// -- 设置文件里的键名。读写两侧都只能引用这几个常量,不能一处一个写法 ——
// 一个键在两边名字不一致,就是「设了但没记住」,那种问题最难查。
const KEY_DARK: &str = "dark";
const KEY_DESKTOP_LYRIC: &str = "desktopLyric";
const KEY_LYRIC_SCALE: &str = "lyricScale";
/// 主窗口上次的方框。存成一个对象而不是四个平铺的键:坏一半的方框比整个没存过更糟。
const KEY_WINDOW: &str = "window";
/// 桌面歌词窗上次摆在哪。一个点用数组就够,给两个数再包一层对象名是多此一举。
const KEY_LYRIC_SPOT: &str = "lyricSpot";

/// 设置文件路径。与曲库同目录,用户整体搬迁或删掉重来都只动一处。
pub fn settings_path(data_dir: &Path) -> PathBuf {
    data_dir.join("ui.json")
}

/// 窗口上次的方框。设备坐标,原点在主屏左上角 —— gpui 给什么就存什么,不做换算。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowFrame {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    /// 退出时是不是最大化。不存这一位的话,全屏用惯的人每次都要重新拖一遍边框。
    pub maximized: bool,
}

impl WindowFrame {
    /// 这一份方框能不能用。位置可以是负的(副屏在主屏左边),大小不行:
    /// 一个宽 0 的窗口在屏幕上根本点不到,等于把应用弄丢了一回。
    pub fn usable(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && (1.0..=20_000.0).contains(&self.width)
            && (1.0..=20_000.0).contains(&self.height)
    }
}

/// 桌面歌词窗摆的位置。只存左上角:那块窗的大小由歌词行数决定,存了也会在
/// 下一句长短变化时被覆盖 —— 存一个不会被当真的数字比不存更让人困惑。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LyricSpot {
    pub x: f32,
    pub y: f32,
}

impl LyricSpot {
    /// 这两个数是不是一个坐标。有限就行:副屏常常挂在主屏左边,负数是正常的。
    pub fn usable(&self) -> bool {
        self.x.is_finite() && self.y.is_finite()
    }
}

/// 界面偏好。每一项都有「文件里没这个键时该是多少」的默认值,所以加新项不会弄坏旧文件。
#[derive(Debug, Clone, PartialEq)]
pub struct Prefs {
    pub dark: bool,
    /// 桌面歌词窗上次是开着还是关着。开机照这个恢复,不必每天再点一次。
    pub desktop_lyric: bool,
    /// 桌面歌词的字号倍数。那块窗口是用户自己摆的,字号没法一刀切。
    pub lyric_scale: f32,
    /// 主窗口上次的方框。`None` = 没存过或存的样子不能用,由开窗口那一边退回居中。
    pub window: Option<WindowFrame>,
    /// 桌面歌词窗上次摆在哪。同上,`None` 走「底部居中」。
    pub lyric: Option<LyricSpot>,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            dark: DEFAULT_DARK,
            desktop_lyric: false,
            lyric_scale: DEFAULT_LYRIC_SCALE,
            window: None,
            lyric: None,
        }
    }
}

/// 把形态真正打到主题上。必须在开窗口之前调一次,否则首帧是控件库默认的浅蓝。
pub fn apply(dark: bool) {
    let base = if dark { Theme::dark() } else { Theme::light() };
    theme::set_theme(base.with_accent(rgb(BRAND)));
}

/// 读整份偏好。
pub fn load_prefs(data_dir: &Path) -> Prefs {
    prefs_from(&read_tree(&settings_path(data_dir)))
}

/// 从一棵 JSON 树里挑出自己的那几个键。
/// 与「文件从哪来」分开,便于离线断言坏输入。每一项都是单键失败单退,
/// 不整份作废 —— 一个写歪了的字号不该顺带把用户的深色偏好抹掉。
pub fn prefs_from(tree: &Map<String, Value>) -> Prefs {
    Prefs {
        dark: tree
            .get(KEY_DARK)
            .and_then(Value::as_bool)
            .unwrap_or(DEFAULT_DARK),
        desktop_lyric: tree
            .get(KEY_DESKTOP_LYRIC)
            .and_then(Value::as_bool)
            .unwrap_or(false),
        lyric_scale: tree
            .get(KEY_LYRIC_SCALE)
            .and_then(Value::as_f64)
            .map(|v| v as f32)
            .unwrap_or(DEFAULT_LYRIC_SCALE),
        window: tree.get(KEY_WINDOW).and_then(frame_from),
        lyric: tree.get(KEY_LYRIC_SPOT).and_then(spot_from),
    }
}

/// 主窗口的方框。任何一个数缺失或坏掉都整块退回 `None`:
/// 半张方框会把窗口开成一个看不见、也拖不出来的细条,比回到居中难查得多。
pub fn frame_from(value: &Value) -> Option<WindowFrame> {
    let map = value.as_object()?;
    let number = |key: &str| map.get(key).and_then(Value::as_f64).map(|v| v as f32);
    let frame = WindowFrame {
        x: number("x")?,
        y: number("y")?,
        width: number("width")?,
        height: number("height")?,
        maximized: map
            .get("maximized")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    };
    frame.usable().then_some(frame)
}

/// 歌词窗那个点。同样是一坏就整块退。两个数存成数组,写回与读出都是同一个形状。
pub fn spot_from(value: &Value) -> Option<LyricSpot> {
    let items = value.as_array()?;
    if items.len() != 2 {
        return None;
    }
    let x = items.first()?.as_f64()? as f32;
    let y = items.get(1)?.as_f64()? as f32;
    let spot = LyricSpot { x, y };
    spot.usable().then_some(spot)
}

/// 把文件读成一棵 JSON 树。读不到、不是对象都给空表 ——
/// 「没有设置」与「设置坏了」对用户是同一件事:用默认值,并且下次保存能重写回去。
fn read_tree(path: &Path) -> Map<String, Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default()
}

/// 落盘。**只并进自己那几个键**,文件里别的东西原样留着 —— 直接拿整份结构体覆盖写,
/// 会把别的模块(以及以后加的版本号、窗口位置)一起洗掉,而那种事故查起来最费时间。
/// 建目录这步不能省:首启时数据目录往往还不存在,而配置恰恰是首启就要写的。
pub fn save_prefs(data_dir: &Path, prefs: &Prefs) -> Result<(), String> {
    if let Err(e) = std::fs::create_dir_all(data_dir) {
        return Err(format!("数据目录建不出来({data_dir:?}): {e}"));
    }
    let path = settings_path(data_dir);
    let mut tree = read_tree(&path);
    // 走 `json!` 而不是 `Value::Number`:NaN 与无穷会被序列化成 `null`,
    // 读回来就是「没存过」——把一个坏值写进文件比写个默认值更坑。
    tree.insert(KEY_DARK.into(), serde_json::json!(prefs.dark));
    tree.insert(
        KEY_DESKTOP_LYRIC.into(),
        serde_json::json!(prefs.desktop_lyric),
    );
    tree.insert(KEY_LYRIC_SCALE.into(), serde_json::json!(prefs.lyric_scale));
    // 位置与大小两项只在读得到值时才写:本轮没量到窗口(或者存的数坏了)就留着上一版那一份,
    // 拿默认值去覆盖一个用户真摆过的位置,是能把东西弄丢的写法。
    if let Some(frame) = prefs.window {
        tree.insert(
            KEY_WINDOW.into(),
            serde_json::json!({
                "x": frame.x,
                "y": frame.y,
                "width": frame.width,
                "height": frame.height,
                "maximized": frame.maximized,
            }),
        );
    }
    if let Some(spot) = prefs.lyric {
        tree.insert(KEY_LYRIC_SPOT.into(), serde_json::json!([spot.x, spot.y]));
    }
    std::fs::write(&path, Value::Object(tree).to_string()).map_err(|e| format!("设置写不下去: {e}"))
}

/// 切换按钮上的字:说「点下去会变成什么」,而不是当前状态——后者已经画在界面上了。
pub fn toggle_label(dark: bool) -> &'static str {
    if dark { "切到浅色" } else { "切到深色" }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每个用例一个唯一临时目录,免得并行跑时互相踩文件。
    fn temp_dir(tag: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("mingsi-appearance-{tag}-{stamp}"));
        std::fs::remove_dir_all(&dir).ok();
        dir
    }

    #[test]
    fn broken_input_falls_back_to_the_defaults() {
        // 缺文件、不是 JSON、是 JSON 但没这些键、根子不是对象:四种都不该把用户挡在门外。
        let empty = Map::new();
        assert_eq!(prefs_from(&empty), Prefs::default());
        let parsed = |raw: &str| {
            serde_json::from_str::<Value>(raw)
                .ok()
                .and_then(|v| match v {
                    Value::Object(map) => Some(prefs_from(&map)),
                    _ => None,
                })
        };
        assert_eq!(parsed("").unwrap_or_default(), Prefs::default());
        assert_eq!(parsed("dark = true").unwrap_or_default(), Prefs::default());
        assert_eq!(parsed("[1,2]").unwrap_or_default(), Prefs::default());
        // 只挑认得的键;多余的键不碍事,坏掉的那一项也不连带别人。
        assert!(!parsed(r#"{"dark":false}"#).unwrap().dark);
        let dir = temp_dir("fallback");
        assert_eq!(load_prefs(&dir), Prefs::default());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(settings_path(&dir), "半截的 {").unwrap();
        assert_eq!(load_prefs(&dir), Prefs::default());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn one_bad_field_does_not_sink_the_others() {
        // 字号被写坏了(dark 那一项仍然有效):整份作废会把用户深色偏好顺带抹掉。
        let tree = serde_json::from_str::<Value>(r#"{"dark":false,"lyricScale":"胖"}"#)
            .unwrap()
            .as_object()
            .cloned()
            .unwrap();
        let prefs = prefs_from(&tree);
        assert!(!prefs.dark, "另一项该照常读到");
        assert_eq!(prefs.lyric_scale, DEFAULT_LYRIC_SCALE);
        // 数字写成字符串也不炸,退默认。
        let tree = serde_json::from_str::<Value>(r#"{"desktopLyric":"yes"}"#)
            .unwrap()
            .as_object()
            .cloned()
            .unwrap();
        assert!(!prefs_from(&tree).desktop_lyric);
    }

    #[test]
    fn saving_keeps_every_key_it_does_not_own() {
        let dir = temp_dir("keep");
        // 先拿一份「别的模块写下的东西」占位:覆盖写会把它们洗掉,那种事故最难查。
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            settings_path(&dir),
            r#"{"volume":0.5,"windowPos":{"x":120,"y":80},"dark":true}"#,
        )
        .unwrap();
        let mut prefs = load_prefs(&dir);
        prefs.dark = false;
        prefs.desktop_lyric = true;
        save_prefs(&dir, &prefs).unwrap();
        let raw = std::fs::read_to_string(settings_path(&dir)).unwrap();
        let tree: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            tree["volume"],
            serde_json::json!(0.5),
            "别人的键被洗掉了: {raw}"
        );
        assert_eq!(tree["windowPos"]["x"], serde_json::json!(120));
        assert_eq!(tree["dark"], serde_json::json!(false));
        assert_eq!(tree["desktopLyric"], serde_json::json!(true));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unknown_fields_are_tolerated_on_disk() {
        let dir = temp_dir("extra");
        let prefs = Prefs {
            dark: false,
            ..Prefs::default()
        };
        save_prefs(&dir, &prefs).unwrap();
        // 旧版本写下的多余键不该让读取失败。
        std::fs::write(settings_path(&dir), r#"{"dark":true,"volume":0.5}"#).unwrap();
        assert!(load_prefs(&dir).dark);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn saving_creates_the_missing_dir_and_round_trips() {
        // 目录不存在是首启的常态:先建再写,写完必须读得回来。
        // 注意临时根目录只能算一次——`temp_dir` 每次给出不同的名字,重算就把清理目标弄丢了。
        let base = temp_dir("round");
        let dir = base.join("nested");
        assert!(!dir.exists());
        let mut prefs = Prefs {
            dark: true,
            desktop_lyric: true,
            lyric_scale: 1.4,
            ..Prefs::default()
        };
        save_prefs(&dir, &prefs).unwrap();
        assert!(settings_path(&dir).exists());
        assert_eq!(load_prefs(&dir), prefs);
        prefs.dark = false;
        prefs.lyric_scale = 0.8;
        save_prefs(&dir, &prefs).unwrap();
        assert_eq!(load_prefs(&dir), prefs);
        // 非有限的字号写下去是 `null`,读回来是默认值 —— 不把 NaN 留在文件里。
        prefs.lyric_scale = f32::NAN;
        save_prefs(&dir, &prefs).unwrap();
        assert_eq!(load_prefs(&dir).lyric_scale, DEFAULT_LYRIC_SCALE);
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn a_broken_window_frame_is_dropped_whole() {
        let parsed = |raw: &str| frame_from(&serde_json::from_str::<Value>(raw).unwrap());
        assert_eq!(
            parsed(r#"{"x":120,"y":80,"width":1180,"height":760,"maximized":true}"#),
            Some(WindowFrame {
                x: 120.,
                y: 80.,
                width: 1180.,
                height: 760.,
                maximized: true,
            })
        );
        // 少了高度、高度是个字符串、宽 0、坐标是 null:四种都整块退回,不留半张方框。
        assert_eq!(parsed(r#"{"x":1,"y":2,"width":3}"#), None);
        assert_eq!(parsed(r#"{"x":1,"y":2,"width":"3","height":4}"#), None);
        assert_eq!(parsed(r#"{"x":1,"y":2,"width":0,"height":400}"#), None);
        assert_eq!(parsed(r#"{"x":null,"y":2,"width":300,"height":400}"#), None);
        assert_eq!(parsed("[]"), None);
        // 负坐标合法:副屏常常挂在主屏左边。
        assert!(parsed(r#"{"x":-1920,"y":0,"width":1280,"height":720}"#).is_some());
        // 歌词窗那一个点同理:形状不对就是没存过。
        assert_eq!(
            spot_from(&serde_json::json!([100., 540.])),
            Some(LyricSpot { x: 100., y: 540. })
        );
        assert_eq!(spot_from(&serde_json::json!([100.])), None);
        assert_eq!(spot_from(&serde_json::json!({ "x": 1, "y": 2 })), None);
    }

    #[test]
    fn geometry_survives_a_pass_that_measured_nothing() {
        let dir = temp_dir("geometry");
        let prefs = Prefs {
            window: Some(WindowFrame {
                x: 40.,
                y: 60.,
                width: 1200.,
                height: 800.,
                maximized: false,
            }),
            lyric: Some(LyricSpot { x: 30., y: 900. }),
            ..Prefs::default()
        };
        save_prefs(&dir, &prefs).unwrap();
        assert_eq!(load_prefs(&dir), prefs);
        // 这一轮压根没量到窗口:不能把上一版记下的位置洗回默认。
        save_prefs(&dir, &Prefs::default()).unwrap();
        let kept = load_prefs(&dir);
        assert_eq!(kept.window, prefs.window, "没存到新值就该留着旧值");
        assert_eq!(kept.lyric, prefs.lyric);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn toggling_flips_appearance_but_keeps_the_brand() {
        apply(false);
        assert!(!theme::current().is_dark());
        let light = theme::primary();
        apply(true);
        assert!(theme::current().is_dark());
        let dark = theme::primary();
        // 换明暗不该顺手把品牌色换掉:色相同源,饱和度还撑得住。
        assert!(
            (light.h - dark.h).abs() < 0.02,
            "主色色相漂了:{light:?} vs {dark:?}"
        );
        assert!(dark.s > 0.3, "品牌色被洗成灰色了:{dark:?}");
        // 收尾回到默认形态,免得并行用例拿到一个意外的主题。
        apply(DEFAULT_DARK);
    }

    #[test]
    fn toggle_label_promises_the_other_state() {
        assert_eq!(toggle_label(true), "切到浅色");
        assert_eq!(toggle_label(false), "切到深色");
    }
}
