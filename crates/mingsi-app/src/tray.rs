//! 系统托盘:窗口收起来之后,进程还得留在桌面上。
//!
//! 播放器类应用的惯例是「关掉窗口不等于关掉程序」—— 歌还想放着,人只是想让桌面干净一点。
//! gpui 自己不管托盘,所以这一层挂在 `tray-icon` 上(菜单由它自带的 muda 画)。
//! 下面三条规矩都是平台层定的,绕不过去:
//!
//! - 图标必须建在 gpui 的主线程上。Windows 侧的消息泵是 `GetMessageW` + `DispatchMessageW`,
//!   它把本线程所有窗口的消息都派发掉,托盘那颗隐藏窗口于是跟着一起被喂,不必我们再转圈。
//! - 事件回调是进程级全局、而且要求 `Send`,里头碰不到 `App`。所以我们不注册 handler,
//!   只用 crate 自带的两条接收端(`TrayIconEvent::receiver` 与 `MenuEvent::receiver`),
//!   由一个定时器任务每 [`POLL`] 抽干一次 —— 与 [`crate::ui`] 里那条 pump 同一个套路。
//! - 退出之前先把图标摘掉。直接把进程掐了,通知区会留下一个要点一下才消失的幽灵图标。
//!
//! 「收进托盘」走的是**真的把窗口拆掉**,不是最小化:gpui 在 Windows 上既不实现
//! `App::hide` 也不实现 `App::activate`(都是空函数),而 `Window::minimize_window` 只会把
//! 一块还在的窗口塞回任务栏,托盘就成了摆设。拆掉再重开反而是三平台一致的写法,前提是
//! 根视图有人攥着 —— 见 [`TrayState`]。

use std::path::PathBuf;
use std::time::Duration;

use gpui::{App, BorrowAppContext, Entity, Global, Subscription, Task, WindowHandle};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::appearance;
use crate::events::Command;
use crate::ui::{self, Shell};

/// 抽托盘事件的间隔。与 [`crate::ui::PUMP`] 同档:从点一下托盘到窗口跳到眼前,
/// 一百多毫秒的延迟人挑不出来,再密就只是白转。
const POLL: Duration = Duration::from_millis(120);
/// 32 那一档的原始 RGBA,由 `build.rs` 照着侧栏那颗标记画出来。文件名里的尺寸与
/// [`TRAY_PX`] 是一对,改一边必须同步另一边 —— 下面有条单测专门盯这件事。
const TRAY_RGBA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/mingsi-tray-32.rgba"));
const TRAY_PX: u32 = 32;
/// Windows 用来认出「还是上次那颗图标」的稳定 GUID。少了它,每次重启都可能多留一个
/// 幽灵图标。这串数就是 `mingsiMusic_tray` 的 ASCII 字节,定了就别改:改了等于换了颗新图标。
const WINDOWS_GUID: u128 = u128::from_be_bytes(*b"mingsiMusic_tray");

/// 托盘能替用户做的一件事。菜单项与图标点击都翻译到这儿,「谁按了什么」只在这一处定义。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    /// 把主窗口叫到眼前:还活着就唤醒,已经收掉了就照上次的方框重开一扇。
    Show,
    /// 播放 / 暂停二选一。
    Play,
    Next,
    Prev,
    /// 把关闭键那一问还回来。只在用户勾过「记住我的选择」之后才有意义。
    AskAgain,
    /// 真的退出:摘图标 → 收引擎 → 让 gpui 收摊。
    Quit,
}

/// 菜单上那几项 `(id, 标题, 动作)`。建菜单与翻译事件都从这一张表走,于是「id 打错字」
/// 这类事故会在离线单测里露出来,而不是等用户点开托盘才发现某一项按下去没反应。
const ITEMS: [(&str, &str, TrayAction); 6] = [
    ("show", "显示主界面", TrayAction::Show),
    ("play", "播放 / 暂停", TrayAction::Play),
    ("next", "下一首", TrayAction::Next),
    ("prev", "上一首", TrayAction::Prev),
    // 这一项是唯一能把「记住的选择」改回来的地方,所以它得带个勾:不勾上就没人
    // 知道当前到底是「问」还是「不问」。收进托盘之后只有这里还能点得到。
    ("ask", "关闭时先问我", TrayAction::AskAgain),
    ("quit", "退出", TrayAction::Quit),
];
/// 在哪几项**之后**插一条分隔线:「叫回窗口」与「放歌」是两件事,那条偏好又另算一档,
/// 「退出」最末。
const SEPARATORS: [usize; 3] = [0, 3, 4];

/// 菜单项 id → 动作。认不出来给 `None`:那两条通道是进程级全局的,别处冒出来的事件
/// 不该被我们当成一次托盘点击。
pub fn menu_action(id: &str) -> Option<TrayAction> {
    ITEMS
        .iter()
        .find(|(key, _, _)| *key == id)
        .map(|(_, _, action)| *action)
}

/// 一次图标点击该做什么。只认左键抬起:Windows 上按下与抬起各送一条事件,认按下就会
/// 让人觉得「手还没松开窗口就跳出来了」。右键一律不认 —— 菜单是平台自己弹的,
/// 我们再动一次就是跟用户的鼠标抢。
pub fn click_action(button: MouseButton, state: MouseButtonState) -> Option<TrayAction> {
    matches!((button, state), (MouseButton::Left, MouseButtonState::Up)).then_some(TrayAction::Show)
}

/// 托盘的常驻状态,挂在一个 gpui 全局上。
///
/// 这里最要紧的是那个强引用 `Entity<Shell>`:窗口一被拆掉,根视图本来会跟着窗口一起释放,
/// 于是引擎、事件通道、两条 pump 全散了,歌就停在那一刻。攥住它,Shell 就一直活着,
/// 而 pump 是 App 级任务、与窗口在不在无关,心跳与落盘照旧往下走。
pub struct TrayState {
    shell: Entity<Shell>,
    /// 主窗口。收进托盘之后它指的是一个已经不存在的窗口,所以每次唤醒前都先试一次。
    main: Option<WindowHandle<Shell>>,
    /// 那颗图标。`None` = 没建起来(桌面环境不提供通知区),或者已经为了退出摘掉了。
    icon: Option<TrayIcon>,
    /// 「关闭时先问我」那一项。留着它是为了能把勾画准:弹窗里勾了「记住」之后
    /// 菜单上那一行不能还停在旧事实上。`Clone` 出来的是同一个原生项的另一个把手。
    ask_item: Option<CheckMenuItem>,
    /// 重开窗口时那个方框从哪儿读。Shell 一直在把位置量回这个文件,见 `Shell::note_frame`。
    data_dir: PathBuf,
    /// 驱动任务与关窗观察都得有人持有:句柄被丢时 gpui 会取消任务、摘掉观察。
    _driver: Option<Task<()>>,
    _watch: Option<Subscription>,
}

impl Global for TrayState {}

/// 托盘在不在。没建起来时「收进托盘」是句空话,关闭键该直接退,见 `Shell::ask_close`。
pub fn available(cx: &App) -> bool {
    cx.try_global::<TrayState>()
        .is_some_and(|state| state.icon.is_some())
}

/// 把主窗口交给托盘:建图标、起驱动、挂上「窗口没了该怎么办」那条观察。
///
/// 返回图标到底建起来没有。没建起来时只往 stderr 说一句就继续跑:少一颗托盘图标
/// 不该让应用起不来,那种情况下关闭键退回「直接退出」,用户至少不会把一个找不着的
/// 进程留在后台 —— 调用方据此才把退出方式改成「最后一扇窗口关了不算数」,见 `main`。
pub fn attach(
    cx: &mut App,
    shell: Entity<Shell>,
    main: WindowHandle<Shell>,
    data_dir: PathBuf,
) -> bool {
    // 菜单上那个勾得从真实偏好起步,否则第一眼的就是假的。
    let ask = appearance::load_prefs(&data_dir).close_action == appearance::CloseAction::Ask;
    let (icon, ask_item) = match build(ask) {
        Ok((tray, item)) => (Some(tray), item),
        Err(e) => {
            eprintln!("托盘建不起来: {e}");
            (None, None)
        }
    };
    let ready = icon.is_some();
    // 没有图标就没人可按:菜单与点击都不会发生,不必留一条空转的定时器。
    let driver = icon.as_ref().map(|_| drive(cx));
    let watch = cx.on_window_closed(|cx, _| on_window_closed(cx));
    cx.set_global(TrayState {
        shell,
        main: Some(main),
        icon,
        ask_item,
        data_dir,
        _driver: driver,
        _watch: Some(watch),
    });
    ready
}

/// 建图标并挂上菜单。菜单与每一项都要留在返回值里活着(图标持有菜单),
/// 所以这里只把图标与「关闭时先问我」那个把手交出去,失败就说清是哪一步。
/// 勾的初始状态由调用方从偏好里读出来:菜单上那一行不能第一眼看就是假的。
/// 那个把手只是多留的一份引用 —— 项本体已经交给原生菜单,留着它只为改得动勾。
fn build(ask: bool) -> Result<(TrayIcon, Option<CheckMenuItem>), String> {
    let icon = Icon::from_rgba(TRAY_RGBA.to_vec(), TRAY_PX, TRAY_PX)
        .map_err(|e| format!("内置图标不对({e})"))?;
    let menu = Menu::new();
    // 这个向量只是为了让逐项 `append` 的返回值落得住:项本体在 append 时已经交给原生菜单持有。
    let mut items = Vec::with_capacity(ITEMS.len());
    let mut ask_item = None;
    for (index, (id, title, action)) in ITEMS.into_iter().enumerate() {
        // 只有这一项需要带勾,其余仍是普通项:把两种把手统一到一张表里会把简单的事写复杂。
        match action {
            TrayAction::AskAgain => {
                let item = CheckMenuItem::with_id(id, title, true, ask, None);
                menu.append(&item).map_err(|e| e.to_string())?;
                ask_item = Some(item);
            }
            _ => {
                let item = MenuItem::with_id(id, title, true, None);
                menu.append(&item).map_err(|e| e.to_string())?;
                items.push(item);
            }
        }
        if SEPARATORS.contains(&index) {
            menu.append(&PredefinedMenuItem::separator())
                .map_err(|e| e.to_string())?;
        }
    }
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_icon(icon)
        .with_tooltip(appearance::APP_NAME)
        .with_guid(WINDOWS_GUID)
        // 左键叫回窗口,右键出菜单:菜单占住左键的话,单击就再也做不了别的事了。
        .with_menu_on_left_click(false)
        .build()
        .map_err(|e| e.to_string())?;
    // `items` 在此刻被丢弃:每一项已经由 `menu` 持有,而 `menu` 已经交给图标。
    Ok((tray, ask_item))
}

/// 每一跳抽干两条进程级通道,把认得出的动作落到应用上。
///
/// 用轮询而不是注册回调,是因为回调要求 `Send` 且拿不到 `App`,而我们每一件动作
/// 都要 `App`。这与 [`crate::ui`] 抽引擎事件是同一个理由。
fn drive(cx: &App) -> Task<()> {
    let executor = cx.background_executor().clone();
    cx.spawn(async move |cx| {
        let clicks = TrayIconEvent::receiver();
        let picks = MenuEvent::receiver();
        loop {
            executor.timer(POLL).await;
            let mut wants = Vec::new();
            for event in clicks.try_iter() {
                match event {
                    TrayIconEvent::Click {
                        button,
                        button_state,
                        ..
                    } => wants.extend(click_action(button, button_state)),
                    // 双击之前必然先送过单击,而唤醒窗口是幂等的:多叫一次不会多开一扇。
                    TrayIconEvent::DoubleClick { .. } => wants.push(TrayAction::Show),
                    _ => {}
                }
            }
            for event in picks.try_iter() {
                wants.extend(menu_action(event.id.as_ref()));
            }
            if wants.is_empty() {
                continue;
            }
            cx.update(|cx| {
                for action in wants {
                    apply(cx, action);
                }
            });
        }
    })
}

/// 落一件动作。播放那三条要转一手交给 Shell —— 指令队列塞不进去时那句「引擎正忙」的提示
/// 住在 Shell 发指令的那条路上,托盘不该自己另写一套兜底。
fn apply(cx: &mut App, action: TrayAction) {
    let cmd = match action {
        TrayAction::Show => return show(cx),
        TrayAction::Quit => return quit(cx),
        TrayAction::AskAgain => return ask_again(cx),
        TrayAction::Play => Command::TogglePlay,
        TrayAction::Next => Command::Next,
        TrayAction::Prev => Command::Prev,
    };
    let Some(shell) = shell(cx) else { return };
    shell.update(cx, |this, cx| this.tray_command(cmd, cx));
}

/// 菜单上那项「关闭时先问我」被点了。本身只是一句偏好,得让根视图去改去写 ——
/// `Prefs` 的正主只有一个,托盘自己写一份,下一轮窗体量回位置时就会被整份盖掉。
fn ask_again(cx: &mut App) {
    let Some(shell) = shell(cx) else { return };
    shell.update(cx, |this, cx| this.ask_close_again(cx));
}

/// 把菜单上那个勾画成当前答案。关闭弹窗落下新选择时叫一次,托盘那一行就不会
/// 停在旧事实上。没建起图标就没有菜单,此时是空操作。
pub fn set_ask(cx: &mut App, ask: bool) {
    let item = cx
        .try_global::<TrayState>()
        .and_then(|state| state.ask_item.clone());
    if let Some(item) = item {
        item.set_checked(ask);
    }
}

/// 把主窗口叫到眼前。还活着就唤醒它(可能只是被最小化了);已经被收进托盘了,
/// 就照设置里那个方框重开一扇,并把**原来那份根视图**接上去 —— 列表、进度、抽屉
/// 都还是走之前的样子,这才对得起「只是收起来」这句话。
fn show(cx: &mut App) {
    // 先把要用的三样抄出来:下面的 `update` 与 `open_window` 都要 `&mut App`,
    // 而全局正是挂在 `App` 上的,攥着引用就过不去借用检查。
    let Some(state) = cx.try_global::<TrayState>() else {
        return;
    };
    let main = state.main;
    let shell = state.shell.clone();
    let data_dir = state.data_dir.clone();
    if let Some(win) = main {
        // `update` 失败就是窗口已经没了,这在 Windows 上正是我们预期的那条路。
        if win
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
        {
            cx.activate(true);
            return;
        }
    }
    let frame = appearance::load_prefs(&data_dir).window;
    // 方框先算再交出去:`main_window_options` 还要读一次 `cx` 里的屏幕列表。
    let options = ui::main_window_options(frame, cx);
    match cx.open_window(options, |_, _| shell.clone()) {
        Ok(win) => {
            cx.update_global::<TrayState, _>(|state, _| state.main = Some(win));
            // 新开的那扇也要被叫醒一次:真正把窗口提到前台靠的是窗口自己那一次
            // `activate`(它还会顺带把最小化的窗口拉回来)。下面那句平台级的在
            // Windows 上是个空函数,留着只为 mac。
            let _ = win.update(cx, |_, window, _| window.activate_window());
            cx.activate(true);
        }
        Err(e) => eprintln!("主窗口开不回来了: {e}"),
    }
}

/// 攥住根视图的那个强引用。窗口可以被收掉,实体不能跟着散。
fn shell(cx: &App) -> Option<Entity<Shell>> {
    cx.try_global::<TrayState>().map(TrayState::borrowed)
}

impl TrayState {
    /// 强引用一次一抄:借用不能攥到下一次 `&mut App` 的调用上。
    fn borrowed(&self) -> Entity<Shell> {
        self.shell.clone()
    }
}

/// 退出。顺序是死的:先摘图标,再收引擎(它要把插件子进程一起带走),最后才让 gpui 收摊。
/// 反过来走,通知区会留下一个点一下才消失的幽灵图标,或者桌面上多一个没人认领的子进程。
pub fn quit(cx: &mut App) {
    hide_icon(cx);
    if let Some(shell) = shell(cx) {
        shell.update(cx, |this, _| this.prepare_exit());
    }
    cx.quit();
}

/// 只摘图标,不碰根视图。给那些**已经在 `Shell` 的借用里**的调用方用(关闭弹窗里那颗
/// 「退出」就是):再回头 `update` 一次同一个实体,gpui 会当场报双重借用。
/// 退出本身由调用方接着推:收引擎 → 拆窗口 → `App::quit`。
pub fn hide_icon(cx: &mut App) {
    if cx.try_global::<TrayState>().is_none() {
        return;
    }
    cx.update_global::<TrayState, _>(|state, _| {
        state.icon = None;
        // 窗口马上会被拆。这一格先清空,免得关闭观察把它当成一次意外,又补一刀 quit。
        state.main = None;
    });
}

/// 窗口被收掉了。我们自己那条路(收进托盘)会走到这里,系统那条路(Alt+F4、任务管理器里
/// 的「结束任务」之外能拦下的部分)也只能走到这里 —— 后者拦不住,于是规矩定成:
/// 托盘还在就让程序留在通知区继续放歌,托盘不在就退。一个既看不见窗口、又点不着图标
/// 的后台进程,比一次「没问我就关了」糟得多。
fn on_window_closed(cx: &mut App) {
    let Some(main) = cx.try_global::<TrayState>().and_then(|state| state.main) else {
        return;
    };
    // 关的可能是桌面歌词那一块:主窗口还活着就别动它那一格。
    if main.update(cx, |_, _, _| ()).is_ok() {
        return;
    }
    let tray = cx.update_global::<TrayState, _>(|state, _| {
        state.main = None;
        state.icon.is_some()
    });
    if !tray {
        cx.quit();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 内置字节必须正好是 [`TRAY_PX`] 见方的一份 RGBA。这两处一头在 `build.rs`,
    /// 一头在这里,对不上的话 `Icon::from_rgba` 会在运行时才报错,而那时已经没人看得见托盘了。
    #[test]
    fn the_bundled_bytes_are_one_tray_square() {
        let expect = TRAY_PX * TRAY_PX * 4;
        assert_eq!(TRAY_RGBA.len() as u32, expect);
    }

    /// 表里每一项都得能被自己的 id 认回来,而且六项动作一把不差。
    /// 少了哪一项,托盘上就会有一颗按下去毫无反应的键。
    #[test]
    fn every_menu_item_leads_somewhere() {
        let mut seen = Vec::new();
        for (id, _, action) in ITEMS {
            assert_eq!(menu_action(id), Some(action), "{id} 认不回来");
            seen.push(action);
        }
        // 同一条动作挂两项也是坏事:按下「下一首」结果跳了两回。
        for action in [
            TrayAction::Show,
            TrayAction::Play,
            TrayAction::Next,
            TrayAction::Prev,
            TrayAction::AskAgain,
            TrayAction::Quit,
        ] {
            assert_eq!(
                seen.iter().filter(|got| **got == action).count(),
                1,
                "{action:?} 不是刚好一项"
            );
        }
    }

    /// 分隔线插在表里的第几项之后,那一行必须真的存在 —— 写错一个下标,
    /// 菜单就会在没人注意时少一道分隔。
    #[test]
    fn separators_land_inside_the_list() {
        for index in SEPARATORS {
            assert!(index < ITEMS.len(), "第 {index} 项之后没东西可分隔");
        }
    }

    /// 别处冒出来的 id 一律不认。
    #[test]
    fn an_unknown_menu_id_is_ignored() {
        assert_eq!(menu_action(""), None);
        assert_eq!(menu_action("Show"), None);
        assert_eq!(menu_action("关机"), None);
    }

    /// 只认左键抬起:按下不动、右键不动、中键不动。
    #[test]
    fn only_a_left_release_wakes_the_window() {
        let show = Some(TrayAction::Show);
        assert_eq!(click_action(MouseButton::Left, MouseButtonState::Up), show);
        assert_eq!(
            click_action(MouseButton::Left, MouseButtonState::Down),
            None
        );
        assert_eq!(click_action(MouseButton::Right, MouseButtonState::Up), None);
        assert_eq!(
            click_action(MouseButton::Middle, MouseButtonState::Up),
            None
        );
    }
}
