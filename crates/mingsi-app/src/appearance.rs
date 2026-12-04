//! 外观层:品牌主色、深浅两套形态、字号与圆角的档位、以及「下次打开还是这个」的落盘。
//!
//! 界面各处只读 gpui-widgets 的语义令牌(`theme::primary()`、`theme::bg_container()` …),
//! 一个具体色值都不写死。于是切深浅不是换一批常量,而是把「种子 + 明暗形态」交给控件库
//! 重新派生整套色板——包括主色的 hover / 染底 / 描边,以及所有中性色与阴影。
//!
//! 主色、圆角、字号、动效这四件事也都走那一颗种子,而不是在界面里各算各的:控件吃的
//! 是种子派生出的令牌,界面若自己另存一套数,改档位时就会出现「按钮变了、卡片没变」的
//! 两张皮。界面侧要用的换算一律从令牌回读,见 `ui::fs` 与 `ui::rad`。
//!
//! 这里只有纯 IO 与一次主题写入,不碰窗口,所以全部能离线测。

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use gpui_widgets::theme::{self, Color, Theme};
use serde_json::{Map, Value};

/// 品牌主色:偏暖的红。primary 族(hover / active / 染底 / 描边)都从它派生。
pub const BRAND: u32 = 0xc20c0c;

/// 应用名。窗口标题、自绘标题栏与侧栏品牌位共用这一个字符串,免得三处各写一遍然后慢慢跑偏。
pub const APP_NAME: &str = "明思音乐";

/// 首次启动的形态。音乐软件深色起步更耐看,也不会白屏一闪。
pub const DEFAULT_DARK: bool = true;
/// 桌面歌词字号的默认倍数。真正钳范围的地方是 `Rhythm::scaled`,这里只负责「没存过该是多少」。
pub const DEFAULT_LYRIC_SCALE: f32 = 1.0;
/// 正文默认字号。界面上写死的那些像素字号(`.text_size(px(14.))`)都是按这一档排的,
/// 所以它同时是换算的基准:改到 16 就等于把所有写死的 14 放大 16/14 倍。
pub const DEFAULT_FONT_SIZE: f32 = 14.0;
/// 字号那一栏给的四个档。多给就摆不下了,少给的话用户调到一半没得调。
pub const FONT_STEPS: [f32; 4] = [13.0, 14.0, 15.0, 16.0];
/// 圆角默认的基准值。与 [`Radius::Cozy`] 同一个数:控件库拿它派生整套圆角阶梯,
/// 界面拿它当换算的分母,所以 `Cozy` 这一档下画面上不该有任何变化。
pub const DEFAULT_RADIUS: f32 = 10.0;

// -- 设置文件里的键名。读写两侧都只能引用这几个常量,不能一处一个写法 ——
// 一个键在两边名字不一致,就是「设了但没记住」,那种问题最难查。
const KEY_DARK: &str = "dark";
const KEY_DESKTOP_LYRIC: &str = "desktopLyric";
const KEY_LYRIC_SCALE: &str = "lyricScale";
/// 主窗口上次的方框。存成一个对象而不是四个平铺的键:坏一半的方框比整个没存过更糟。
const KEY_WINDOW: &str = "window";
/// 桌面歌词窗上次摆在哪。一个点用数组就够,给两个数再包一层对象名是多此一举。
const KEY_LYRIC_SPOT: &str = "lyricSpot";
/// 关闭键那一问的答案。存 [`CloseAction::token`],不存界面那句中文。
const KEY_CLOSE: &str = "closeAction";
/// 主色。存 [`Accent::token`]。
const KEY_ACCENT: &str = "accent";
/// 圆角档位。存 [`Radius::token`]。
const KEY_RADIUS: &str = "radius";
/// 正文字号。存的是数字,不是档位下标:下标会随档位增减而错位,数字不会。
const KEY_FONT_SIZE: &str = "fontSize";
/// 控件过渡动画的开关。
const KEY_MOTION: &str = "motion";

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

/// 按下关闭键时该怎么办。默认每次都问,那个弹窗见 `ui::close`。
///
/// 之所以存「动作」而不是存一个「记住」的开关:开关只说得清「别再问了」,
/// 说不清别再问之后该怎么办 —— 而那恰恰是用户真正在意的那一半。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseAction {
    /// 每次都弹一句「收进托盘还是退出」。
    Ask,
    /// 不问,直接收进托盘。
    Stow,
    /// 不问,直接退出程序。
    Quit,
}

impl CloseAction {
    /// 落盘写法。存的是这三个短词:界面文案随时会改,偏好不该跟着改一次就丢一次。
    pub fn token(self) -> &'static str {
        match self {
            CloseAction::Ask => "ask",
            CloseAction::Stow => "stow",
            CloseAction::Quit => "quit",
        }
    }

    /// 读回来。认不出的词一律退回 [`CloseAction::Ask`] —— 记住过一个错值,等于让人
    /// 从此点关闭就没商量;多问一句最多是烦,少问一句是丢事。
    pub fn from_token(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "stow" => CloseAction::Stow,
            "quit" => CloseAction::Quit,
            _ => CloseAction::Ask,
        }
    }
}

/// 界面偏好。每一项都有「文件里没这个键时该是多少」的默认值,所以加新项不会弄坏旧文件。
#[derive(Debug, Clone, PartialEq)]
pub struct Prefs {
    pub dark: bool,
    /// 主色那一档。默认就是品牌红:不设置过的人不该被换一个颜色。
    pub accent: Accent,
    /// 圆角档位。默认 [`Radius::Cozy`],它等于界面现有的那三个数。
    pub radius: Radius,
    /// 正文字号。存的是实际像素值而不是档位,所以将来多给一档不必改文件。
    pub font_size: f32,
    /// 控件的过渡动画。关掉之后 hover / 展开都是一帧到位,不再慢慢渗。
    pub motion: bool,
    /// 桌面歌词窗上次是开着还是关着。开机照这个恢复,不必每天再点一次。
    pub desktop_lyric: bool,
    /// 桌面歌词的字号倍数。那块窗口是用户自己摆的,字号没法一刀切。
    pub lyric_scale: f32,
    /// 主窗口上次的方框。`None` = 没存过或存的样子不能用,由开窗口那一边退回居中。
    pub window: Option<WindowFrame>,
    /// 桌面歌词窗上次摆在哪。同上,`None` 走「底部居中」。
    pub lyric: Option<LyricSpot>,
    /// 关闭键那一句要不要问。只有用户在弹窗里勾过「记住我的选择」才会不是 [`CloseAction::Ask`]。
    pub close_action: CloseAction,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            dark: DEFAULT_DARK,
            accent: Accent::Brand,
            radius: Radius::Cozy,
            font_size: DEFAULT_FONT_SIZE,
            motion: true,
            desktop_lyric: false,
            lyric_scale: DEFAULT_LYRIC_SCALE,
            window: None,
            lyric: None,
            close_action: CloseAction::Ask,
        }
    }
}

impl Prefs {
    /// 字号那一栏该亮哪一档。取最接近的一档:文件里的数是一个像素值,旧版本或手改过的
    /// 文件完全可能是 14.5 这种不在档上的数,面板上仍应指着一个说得通的格而不是一个没人选的空白。
    pub fn font_step(&self) -> usize {
        let current = self.font_size;
        if !current.is_finite() {
            return FONT_STEPS
                .iter()
                .position(|v| *v == DEFAULT_FONT_SIZE)
                .unwrap_or(1);
        }
        FONT_STEPS
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                // 比较器拿到的是双层引用,先剥成两个裸数再算差值。
                let (a, b) = (**a, **b);
                (a - current)
                    .abs()
                    .partial_cmp(&(b - current).abs())
                    .unwrap_or(Ordering::Equal)
            })
            .map(|(index, _)| index)
            .unwrap_or(1)
    }

    /// 按档位下标改字号。越界就钳到两端,不给「一个都不亮」的那种状态留入口。
    pub fn set_font_step(&mut self, index: usize) {
        self.font_size = FONT_STEPS[index.min(FONT_STEPS.len() - 1)];
    }
}

/// 可选的主色。除了本品牌的红,其余六个直接取控件库预置色的实色档 ——
/// 同一个数在派生 hover / 染底 / 描边时与库里那份色板完全一致,不会出现
/// 「按钮主色与预置色板对不上」那种碎屑。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accent {
    /// 本品牌的红。
    Brand,
    Blue,
    Green,
    Orange,
    Purple,
    Cyan,
    Pink,
}

impl Accent {
    /// 全部档位。设置弹窗那一排色块直接遍历它,顺序就是界面上的顺序。
    pub const ALL: [Accent; 7] = [
        Accent::Brand,
        Accent::Blue,
        Accent::Green,
        Accent::Orange,
        Accent::Purple,
        Accent::Cyan,
        Accent::Pink,
    ];

    /// 落盘写法与界面那一排的顺序同源。
    pub fn token(self) -> &'static str {
        match self {
            Accent::Brand => "brand",
            Accent::Blue => "blue",
            Accent::Green => "green",
            Accent::Orange => "orange",
            Accent::Purple => "purple",
            Accent::Cyan => "cyan",
            Accent::Pink => "pink",
        }
    }

    /// 读回来。认不出的一律退回品牌红:把主色搞成一个非法值,首帧就是默认浅蓝,
    /// 那比「没记住」更像程序坏了。
    pub fn from_token(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "blue" => Accent::Blue,
            "green" => Accent::Green,
            "orange" => Accent::Orange,
            "purple" => Accent::Purple,
            "cyan" => Accent::Cyan,
            "pink" => Accent::Pink,
            _ => Accent::Brand,
        }
    }

    /// 这一档的实色。
    pub fn hex(self) -> u32 {
        match self {
            Accent::Brand => BRAND,
            Accent::Blue => 0x1677ff,
            Accent::Green => 0x52c41a,
            Accent::Orange => 0xfa8c16,
            Accent::Purple => 0x722ed1,
            Accent::Cyan => 0x13c2c2,
            Accent::Pink => 0xeb2f96,
        }
    }

    /// 色块下面那一行的名字。
    pub fn label(self) -> &'static str {
        match self {
            Accent::Brand => "品牌红",
            Accent::Blue => "蓝",
            Accent::Green => "绿",
            Accent::Orange => "橙",
            Accent::Purple => "紫",
            Accent::Cyan => "青",
            Accent::Pink => "粉",
        }
    }
}

/// 圆角档位。存的是档位而不是三个数:卡片、控件、封面必须一起变,分开存早晚会对不上。
///
/// 默认 [`Radius::Cozy`] 的 10 就是界面现有的 `RAD_CTRL`:卡片 14、控件 10、封面 8
/// 都是拿它当基准乘出来的,所以这一档下画面与升级前一模一样。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Radius {
    /// 直角。窗口圆角与控件圆角全归 0。
    Square,
    /// 紧凑。
    Tight,
    /// 标准,也就是现状。
    Cozy,
    /// 柔和。
    Soft,
}

impl Radius {
    pub const ALL: [Radius; 4] = [Radius::Square, Radius::Tight, Radius::Cozy, Radius::Soft];

    pub fn token(self) -> &'static str {
        match self {
            Radius::Square => "square",
            Radius::Tight => "tight",
            Radius::Cozy => "cozy",
            Radius::Soft => "soft",
        }
    }

    /// 读回来。认不出退回 [`Radius::Cozy`]:它等于没改过。
    pub fn from_token(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "square" => Radius::Square,
            "tight" => Radius::Tight,
            "soft" => Radius::Soft,
            _ => Radius::Cozy,
        }
    }

    /// 交给种子的基准值。控件库拿它派生一整套圆角阶梯。
    pub fn base(self) -> f32 {
        match self {
            Radius::Square => 0.,
            Radius::Tight => 6.,
            Radius::Cozy => DEFAULT_RADIUS,
            Radius::Soft => 14.,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Radius::Square => "直角",
            Radius::Tight => "紧凑",
            Radius::Cozy => "标准",
            Radius::Soft => "柔和",
        }
    }

    /// 那一排该亮哪一档。
    pub fn index(self) -> usize {
        Radius::ALL.iter().position(|r| *r == self).unwrap_or(2)
    }
}

/// 把形态与四组主题真正打到主题上。必须在开窗口之前调一次,否则首帧是控件库默认的浅蓝。
///
/// 明暗与主色不能分两步设:那样做中间会留一个「旧的色板配新的主色」的瞬间,
/// 而 `set_theme` 是一次整个换掉,所以全部写完只交一次。
pub fn apply(prefs: &Prefs) {
    let base = if prefs.dark {
        Theme::dark()
    } else {
        Theme::light()
    };
    let primary = Color::from_hex(prefs.accent.hex());
    let radius = prefs.radius.base();
    let font_size = if prefs.font_size.is_finite() {
        prefs.font_size
    } else {
        DEFAULT_FONT_SIZE
    };
    let motion = prefs.motion;
    theme::set_theme(base.with_functional(move |seed| {
        seed.color_primary = primary;
        seed.border_radius = radius;
        seed.font_size = font_size;
        seed.motion = motion;
    }));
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
        accent: tree
            .get(KEY_ACCENT)
            .and_then(Value::as_str)
            .map(Accent::from_token)
            .unwrap_or(Accent::Brand),
        radius: tree
            .get(KEY_RADIUS)
            .and_then(Value::as_str)
            .map(Radius::from_token)
            .unwrap_or(Radius::Cozy),
        // 字号不钳到某一档,只查范围:一个离谱的 200 会把整屏文字撑爆,
        // 而 14.5 这种不在档上的数得能读回来,否则未来多一个档位就是在丢数据。
        font_size: tree
            .get(KEY_FONT_SIZE)
            .and_then(Value::as_f64)
            .map(|v| v as f32)
            .filter(|v| v.is_finite() && (10.0..=24.0).contains(v))
            .unwrap_or(DEFAULT_FONT_SIZE),
        motion: tree
            .get(KEY_MOTION)
            .and_then(Value::as_bool)
            .unwrap_or(true),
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
        close_action: tree
            .get(KEY_CLOSE)
            .and_then(Value::as_str)
            .map(CloseAction::from_token)
            .unwrap_or(CloseAction::Ask),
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
    tree.insert(KEY_ACCENT.into(), serde_json::json!(prefs.accent.token()));
    tree.insert(KEY_RADIUS.into(), serde_json::json!(prefs.radius.token()));
    tree.insert(KEY_FONT_SIZE.into(), serde_json::json!(prefs.font_size));
    tree.insert(KEY_MOTION.into(), serde_json::json!(prefs.motion));
    tree.insert(
        KEY_DESKTOP_LYRIC.into(),
        serde_json::json!(prefs.desktop_lyric),
    );
    tree.insert(KEY_LYRIC_SCALE.into(), serde_json::json!(prefs.lyric_scale));
    // 这一项与字号同理:没读到新值也照样写。它不存在时的含义就是「每次都问」,
    // 不像窗口方框那样有「留着上一版」的价值 —— 半截的方框会弄丢窗口,半截的答案不会。
    tree.insert(
        KEY_CLOSE.into(),
        serde_json::json!(prefs.close_action.token()),
    );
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
        apply(&Prefs {
            dark: false,
            ..Prefs::default()
        });
        assert!(!theme::current().is_dark());
        let light = theme::primary();
        apply(&Prefs {
            dark: true,
            ..Prefs::default()
        });
        assert!(theme::current().is_dark());
        let dark = theme::primary();
        // 换明暗不该顺手把品牌色换掉:色相同源,饱和度还撑得住。
        assert!(
            (light.h - dark.h).abs() < 0.02,
            "主色色相漂了:{light:?} vs {dark:?}"
        );
        assert!(dark.s > 0.3, "品牌色被洗成灰色了:{dark:?}");
    }

    /// 四组主题配置都要真的打到令牌上:只存盘不改令牌,就是一个看着能调、调了没反应的开关。
    #[test]
    fn the_four_theme_knobs_land_on_the_tokens() {
        // 主色:换一档,主色的色相就跟着走。品牌红偏暖,蓝偏冷,两者差得远,不会靠噪声误判。
        apply(&Prefs {
            accent: Accent::Brand,
            ..Prefs::default()
        });
        let brand_hue = theme::primary().h;
        apply(&Prefs {
            accent: Accent::Blue,
            ..Prefs::default()
        });
        let blue_hue = theme::primary().h;
        assert!(
            (brand_hue - blue_hue).abs() > 0.2,
            "换主色没打到令牌上:{brand_hue} vs {blue_hue}"
        );
        // 圆角:种子上那个数就是令牌上那个数,控件与界面吃同一个。
        apply(&Prefs {
            radius: Radius::Square,
            ..Prefs::default()
        });
        assert_eq!(
            theme::with(|t| t.border_radius),
            0.,
            "直角档该把基准圆角归 0"
        );
        apply(&Prefs {
            radius: Radius::Cozy,
            ..Prefs::default()
        });
        assert_eq!(theme::with(|t| t.border_radius), DEFAULT_RADIUS);
        // 字号:控件库的正文字号就是那一档的像素值。
        apply(&Prefs {
            font_size: 16.0,
            ..Prefs::default()
        });
        assert_eq!(theme::with(|t| t.font_size), 16.0);
        // 动效:关掉之后三档时长全归 0,开着就仍是那三个非零值。
        apply(&Prefs {
            motion: false,
            ..Prefs::default()
        });
        assert_eq!(theme::with(|t| t.motion_duration_fast), 0.0);
        apply(&Prefs {
            motion: true,
            ..Prefs::default()
        });
        assert!(theme::with(|t| t.motion_duration_fast) > 0.0);
        // 收尾回到默认形态,免得并行用例拿到一个意外的主题。
        apply(&Prefs::default());
    }

    /// 字号那一栏只给四档,但存的是数字:亮哪一档取最接近的一个,越界写回则钳住两端。
    #[test]
    fn the_font_row_lights_the_nearest_step_and_refuses_to_slip_off_it() {
        for (index, size) in FONT_STEPS.iter().enumerate() {
            let prefs = Prefs {
                font_size: *size,
                ..Prefs::default()
            };
            assert_eq!(prefs.font_step(), index, "{size} 该亮第 {index} 档");
        }
        // 不在档上的数也指一个格:13.6 离 14 近,15.4 离 15 近。
        assert_eq!(
            Prefs {
                font_size: 13.6,
                ..Prefs::default()
            }
            .font_step(),
            1
        );
        assert_eq!(
            Prefs {
                font_size: 99.0,
                ..Prefs::default()
            }
            .font_step(),
            FONT_STEPS.len() - 1,
            "一个偏大的数也该指着最后一档,而不是一个都没亮"
        );
        // 写回:越界的下标钳到两端,不会把字号推成一个没人能读回来的怪值。
        let mut prefs = Prefs::default();
        prefs.set_font_step(0);
        assert_eq!(prefs.font_size, 13.0);
        prefs.set_font_step(99);
        assert_eq!(prefs.font_size, 16.0);
        // 默认那一档就是现状的 14,也是唯一能保证升级后画面不动的一档。
        assert_eq!(Prefs::default().font_size, DEFAULT_FONT_SIZE);
        assert_eq!(Prefs::default().font_step(), 1);
    }

    /// 四组新偏好都存得下去也读得回来,坏值退默认而不连累别人。
    #[test]
    fn the_theme_choices_round_trip_and_refuse_junk() {
        for accent in [Accent::Brand, Accent::Cyan, Accent::Pink] {
            assert_eq!(Accent::from_token(accent.token()), accent);
        }
        for junk in ["", "redd", "#ff0000", "true"] {
            assert_eq!(Accent::from_token(junk), Accent::Brand, "{junk} 不该被当真");
        }
        for radius in [Radius::Square, Radius::Tight, Radius::Cozy, Radius::Soft] {
            assert_eq!(Radius::from_token(radius.token()), radius);
            assert_eq!(
                radius.index(),
                Radius::ALL.iter().position(|r| *r == radius).unwrap(),
                "那一排的下标必须与 ALL 的顺序对上"
            );
        }
        assert_eq!(Radius::from_token("圆"), Radius::Cozy);
        let dir = temp_dir("theme");
        let prefs = Prefs {
            accent: Accent::Purple,
            radius: Radius::Soft,
            font_size: 15.0,
            motion: false,
            ..Prefs::default()
        };
        save_prefs(&dir, &prefs).unwrap();
        assert_eq!(load_prefs(&dir), prefs);
        // 同一个键被别的版本写成了非字符串:这一项退默认,其余照读。
        std::fs::write(
            settings_path(&dir),
            r#"{"accent":7,"radius":[],"dark":false,"fontSize":"大"}"#,
        )
        .unwrap();
        let read = load_prefs(&dir);
        assert_eq!(read.accent, Accent::Brand);
        assert_eq!(read.radius, Radius::Cozy);
        assert_eq!(read.font_size, DEFAULT_FONT_SIZE);
        assert!(!read.dark, "另一项不该被连带抹掉");
        // 一个不在四档上的数也得能存能读:那一档将来会多,文件不该先把数据洗掉。
        std::fs::write(settings_path(&dir), r#"{"fontSize":14.5}"#).unwrap();
        assert_eq!(load_prefs(&dir).font_size, 14.5);
        // 离谱到 200 的不认:那会把整屏文字撑爆,而读回来没人能改。
        std::fs::write(settings_path(&dir), r#"{"fontSize":200}"#).unwrap();
        assert_eq!(load_prefs(&dir).font_size, DEFAULT_FONT_SIZE);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 关闭键那一档:三个词都认得回,坏值退回「每次都问」,而且写得下去也读得回来。
    #[test]
    fn the_remembered_close_choice_round_trips_and_refuses_junk() {
        for action in [CloseAction::Ask, CloseAction::Stow, CloseAction::Quit] {
            assert_eq!(CloseAction::from_token(action.token()), action);
        }
        // 大小写与多出来的空白都认:手改过这个文件的人不该被一个空格惩罚。
        assert_eq!(CloseAction::from_token(" STOW "), CloseAction::Stow);
        // 这些形态全都当「没记过」:少问一句会把人从此没商量地退出。
        for junk in ["", "stoww", "收进托盘", "true"] {
            assert_eq!(
                CloseAction::from_token(junk),
                CloseAction::Ask,
                "{junk} 不该被当真"
            );
        }
        let dir = temp_dir("close");
        let prefs = Prefs {
            close_action: CloseAction::Quit,
            ..Prefs::default()
        };
        save_prefs(&dir, &prefs).unwrap();
        assert_eq!(load_prefs(&dir), prefs);
        // 同一个键被别的版本写成了非字符串:这一项退默认,其余照读。
        std::fs::write(settings_path(&dir), r#"{"closeAction":true,"dark":false}"#).unwrap();
        let read = load_prefs(&dir);
        assert_eq!(read.close_action, CloseAction::Ask);
        assert!(!read.dark, "另一项不该被连带抹掉");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn toggle_label_promises_the_other_state() {
        assert_eq!(toggle_label(true), "切到浅色");
        assert_eq!(toggle_label(false), "切到深色");
    }
}
