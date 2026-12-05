//! 账号:登录态角标、标题栏上的账号胶囊与菜单、登录弹窗。
//!
//! 登录弹窗里要复制地址,所以剪贴板那套「看到新东西才提示」的判断也住在这儿,
//! 具体的节流节奏由 [`crate::ui::shell`] 的轮询驱动。

use chrono::{DateTime, Local};
use gpui::{
    AnyElement, Context, CursorStyle, FontWeight, ImageCacheError, InteractiveElement, IntoElement,
    ParentElement, Styled, div, prelude::*, px,
};
use gpui_widgets::{Button, Modal, Popover, Tag, TagColor, theme};
use mingsi_proto::types::AuthState;

use crate::events::{Command, Event};

use super::Shell;
use super::cover::{cover_ink, cover_tint};
use super::icons::{Glyph, glyph};
use super::signals::member_note;
use super::tone::muted_text;
use super::{MONO, fs, rad};

/// 登录态标签该配什么颜色的角标。过期与未知都得跳出来,不能跟「已登录」同色。
pub fn auth_tag(state: AuthState) -> (&'static str, TagColor) {
    match state {
        AuthState::SignedIn => ("已登录", TagColor::Success),
        AuthState::SignedOut => ("未登录", TagColor::Default),
        AuthState::Expired => ("已过期", TagColor::Error),
        _ => ("状态未知", TagColor::Warning),
    }
}

/// 顶栏显示名:插件给了昵称就用昵称;已登录但没昵称时说「已登录」,绝不能误报未登录。
pub(super) fn auth_display_name(state: AuthState, display_name: Option<&str>) -> &str {
    display_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(match state {
            AuthState::SignedIn => "已登录",
            // 过期不等于没登过:说「未登录」会把「清掉重登」与「从头登录」混成一件事。
            AuthState::Expired => "已过期",
            _ => "未登录",
        })
}

/// 这枚胶囊值不值得展开二级菜单。
///
/// 已登录有「校验/退出」要点;已过期更得能展开——那正是用户最需要看清到期日、
/// 并把废掉的会话清出去的一刻。未登录与状态未知手上没有可操作的会话,点了直接去登录。
pub(super) fn shows_menu(state: AuthState) -> bool {
    matches!(state, AuthState::SignedIn | AuthState::Expired)
}

/// 有效期那一行:把插件给的到期时刻说成「还能用多久」。
///
/// 插件回的是 RFC3339(见音源 `status()`),读不出来就整行不占位——拿「未知」占一格
/// 不如不说,登录态本来就交给上面那颗角标说。够一天才按日历天算;不足一天必须换成小时,
/// 因为账号票实测只活一小时,把它说成「还剩 1 天」就是谎报。
pub(super) fn expiry_note(expires_at: Option<&str>, now: DateTime<Local>) -> Option<String> {
    let at = DateTime::parse_from_rfc3339(expires_at?).ok()?;
    // 先折到与 `now` 同一时区再取日期:平台给的是 UTC,直接拿两边的日历日相减,
    // 下午四点以后就会把还剩 7 天说成 6 天。
    let at = at.with_timezone(now.offset());
    let left = at.signed_duration_since(now);
    if left.num_seconds() <= 0 {
        return Some(format!("已于 {} 到期", at.format("%Y-%m-%d")));
    }
    if left.num_days() < 1 {
        // 只剩十几分钟也不能说「还剩 0 小时」:向上取到 1,那本来就是在说「快到了」。
        let hours = left.num_hours().max(1);
        return Some(format!("剩余有效期约 {hours} 小时"));
    }
    Some(format!(
        "有效期至 {},还剩 {} 天",
        at.format("%Y-%m-%d"),
        left.num_days()
    ))
}

/// 自动续期那一行拆成两段给。数字与话术不能挤在同一只 `div` 里:只有纯数字该走
/// 等宽(见 [`MONO`]),中文塞进去只会回退成另一套字形,字距反而更乱。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RenewLine {
    /// 前半句,不带数字。
    pub words: String,
    /// 逐秒递减的剩余时间。远到不必数秒、或者已经在谈的时候都是 `None`。
    pub clock: Option<String>,
}

/// 自动续期那一行:引擎会在到期前 `lead` 秒自己再去谈一次授权,把那一刻数给人看。
///
/// 这一行存在的理由:账号票实测只活一小时,若界面只说「已于某时刻到期」,用户读到的就是
/// 「这东西每小时都会坏」。实际上那一次续期根本不需要他动手,所以得把**还有多久去谈**
/// 摆在人前面。而且那必须是个真在走的秒数——「约 14 分钟」这种话隔十分钟再看还是同一句,
/// 等于没说。到期时刻读不出来就整行不说,编一个时刻比不说更坏。
pub(super) fn renew_line(
    expires_at: Option<&str>,
    now: DateTime<Local>,
    lead: i64,
) -> Option<RenewLine> {
    let at = DateTime::parse_from_rfc3339(expires_at?).ok()?;
    // 先折到与 `now` 同一时区再做减法:算的是本机钟表上的几点,拿 UTC 串接出来就错了。
    let local = at.with_timezone(now.offset());
    if local.signed_duration_since(now).num_seconds() <= 0 {
        // 票已经死透了:这时候该说的是「已于何时到期」,再数一个续期倒计时就是谎话。
        return None;
    }
    let renew = local - chrono::Duration::seconds(lead);
    let left = renew.signed_duration_since(now);
    if left.num_seconds() <= 0 {
        // 已经进了提前量:那一刻正有人在谈,报具体秒数只是下一个心跳的事。
        return Some(RenewLine {
            words: "正在自动续期,通常不用你动手".to_string(),
            clock: None,
        });
    }
    if left.num_days() >= 1 {
        // 够一天就不数秒了:那种票离「马上要谈」还远,报个日期比一个跳到天亮的数字有用。
        return Some(RenewLine {
            words: format!("将于 {} 自动续期", renew.format("%m-%d %H:%M")),
            clock: None,
        });
    }
    Some(RenewLine {
        words: "自动续期还剩".to_string(),
        clock: Some(countdown(left.num_seconds())),
    })
}

/// 把剩余秒数说成一只会走的钟:不足一小时是 `mm:ss`,过了才加一格小时。
/// 分钟补零是必要的——不补的话「5 分」与「55 分」宽度不同,数字每跳一秒整句就左右抖一次。
pub(super) fn countdown(left: i64) -> String {
    let left = left.max(0);
    let (hours, mins, secs) = (left / 3600, (left % 3600) / 60, left % 60);
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

/// 图片错误只分类,不把 GPUI 错误里的 URL、查询参数或响应正文带进日志。
pub(super) fn image_error_kind(error: &ImageCacheError) -> String {
    match error {
        ImageCacheError::BadStatus { status, .. } => format!("http-{}", status.as_u16()),
        ImageCacheError::Io(_) => "io".to_string(),
        ImageCacheError::Image(_) => "decode".to_string(),
        ImageCacheError::Usvg(_) => "svg".to_string(),
        ImageCacheError::Asset(_) => "asset".to_string(),
        ImageCacheError::Other(_) => "other".to_string(),
    }
}
impl Shell {
    /// 昵称兜底:插件没给显示名时按登录态说话,别让界面出现空白、None 或错误的「未登录」。
    pub(super) fn display_name(&self) -> &str {
        auth_display_name(
            self.state.auth.state,
            self.state.auth.display_name.as_deref(),
        )
    }

    /// 顶栏右侧的账号胶囊。登录这件事从侧栏底部搬到这里:它是「进系统」的动作,
    /// 和搜索、窗口控制同属全局层,埋在导航栏最底下没人看得见。
    pub(super) fn account_chip(&self, cx: &mut Context<Self>) -> AnyElement {
        let signed_in = self.state.auth.state == AuthState::SignedIn;
        let name = self.display_name();
        let named = self
            .state
            .auth
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        // 头像:已登录且有昵称用昵称首字;没昵称就继续用通用人形,不拿「已登录」的「已」凑头像。
        let face = match (signed_in, named) {
            (true, Some(named)) => div()
                .text_size(fs(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(named.chars().next().unwrap_or('?').to_string())
                .into_any_element(),
            _ => glyph(Glyph::User, 14., theme::text_secondary()).into_any_element(),
        };
        let chip = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_1()
            .py_0p5()
            .rounded(px(16.))
            .flex_1()
            .min_w_0()
            .text_sm()
            .text_color(theme::text_secondary())
            .whitespace_nowrap()
            .child(
                div()
                    .w(px(24.))
                    .h(px(24.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(12.))
                    .bg(cover_tint(0))
                    .text_color(cover_ink(0))
                    .child(face),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_ellipsis()
                    .child(name.to_string()),
            );
        if !shows_menu(self.state.auth.state) {
            // 手上没有会话可操作时不展开二级菜单:点胶囊本身就是「去登录」,不必再多展开一层。
            return chip
                .id("account-login")
                .cursor(CursorStyle::PointingHand)
                .hover(|style| style.bg(theme::control_item_bg_hover()))
                .on_click(cx.listener(|this, _, _, cx| this.send(Command::Login, cx)))
                .into_any_element();
        }
        // 已登录才挂上小菜单。`Popover` 的回调只拿得到 `App`,碰不到 `Context<Shell>`,
        // 所以把实体句柄克隆进闭包自己 update;触发键的展开状态由 `account_open` 受控。
        let shell = cx.entity().clone();
        let open = self.account_open;
        let trigger = chip
            .child(glyph(Glyph::ChevronDown, 10., muted_text()))
            .id("account-toggle")
            .cursor(CursorStyle::PointingHand)
            .hover(|style| style.bg(theme::control_item_bg_hover()))
            .on_click(cx.listener(|this, _, _, cx| {
                this.account_open = !this.account_open;
                cx.notify();
            }));
        Popover::new("account", trigger, self.account_menu(cx))
            .open(open)
            .width(px(184.))
            .on_open_change(move |open, _, cx| {
                shell.update(cx, |this, _| this.account_open = *open);
            })
            .into_any_element()
    }

    /// 账号气泡的内容:先把登录态说清楚,再给「校验」与「退出」两颗低频键。
    /// 收菜单的动作写在每颗键里:点完就合上,而不是留一个半开的浮层挡着主区。
    pub(super) fn account_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let offline = !self.state.connected;
        let (label, color) = auth_tag(self.state.auth.state);
        let mut menu = div().w(px(168.)).flex().flex_col().gap_2().child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme::text_heading())
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(self.display_name().to_string()),
                )
                .child(Tag::new(label).color(color).bordered(false)),
        );
        // 有效期:登录这件事不能再只给一个状态——「这次能用多久」得看得见。
        // 插件已经把到期时刻归一成 RFC3339,这里只负责翻成人话;读不出来就整行不占位。
        if let Some(note) = expiry_note(self.state.auth.expires_at.as_deref(), Local::now()) {
            menu = menu.child(div().text_xs().text_color(muted_text()).child(note));
        }
        // 自动续期:一小时一张的账号票不该让人以为「每小时都得重新登录」。
        // 提前量用的就是引擎那个常量,界面与引擎不能各说一套。
        // 数字单独一只 `div`:它在走,等宽才撑得住不跳字。
        if let Some(line) = renew_line(
            self.state.auth.expires_at.as_deref(),
            Local::now(),
            crate::engine::PREEMPTIVE_RELOGIN_SECONDS,
        ) {
            let mut row = div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .text_xs()
                .text_color(muted_text())
                .child(line.words);
            if let Some(clock) = line.clock {
                row = row.child(
                    div()
                        .font_family(MONO)
                        .flex_none()
                        .whitespace_nowrap()
                        .child(clock),
                );
            }
            menu = menu.child(row);
        }
        // 会员等级这个数平台不报,所以只能说身份:匿名下缺了哪些内容,摊开讲一句。
        // 已登录时这一行整个不占位 —— 编不出等级还要硬说,就成了谎话。
        if let Some(note) = member_note(self.state.auth.state) {
            menu = menu.child(
                div()
                    .text_xs()
                    .text_color(muted_text())
                    .child(note.to_string()),
            );
        }
        menu.child(
            Button::new("校验登录态")
                .id("verify")
                .small()
                .block()
                .disabled(offline)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.account_open = false;
                    this.send(Command::Verify, cx);
                })),
        )
        .child(
            Button::new("退出登录")
                .id("logout")
                .small()
                .block()
                .disabled(offline)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.account_open = false;
                    this.send(Command::Logout, cx);
                })),
        )
        .into_any_element()
    }

    pub(super) fn login_modal(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(url) = self.state.login_url.clone() else {
            return div().into_any_element();
        };
        let scheme = if self.state.login_scheme.is_empty() {
            "回调".to_string()
        } else {
            self.state.login_scheme.clone()
        };
        // Modal.on_close 是 2 参回调,用不上 cx.listener,走实体句柄回写。
        let on_close = cx.entity();
        let on_cancel = cx.entity();
        let on_submit = cx.entity();
        let on_reopen = cx.entity();
        let host = self.host.clone();
        let callback = self.callback.clone();
        Modal::new("完成登录")
            .width(px(560.))
            .on_close(move |_, cx| {
                on_close.update(cx, |this, cx| this.submit_login(String::new(), cx));
            })
            .child(
                div()
                    .flex().flex_col()
                    .gap_3()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme::text_secondary())
                            .child(format!(
                                "已经用系统浏览器打开授权页。{scheme} 跳转完成后,把地址栏里整条地址复制下来 —— \
                                 复制就行,这里会自动认出来;也可以手动粘在下面。"
                            )),
                    )
                    // 把「什么时候会碰剪贴板」写在脸上。读剪贴板是个侵入性动作,不能默默做。
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::text_tertiary())
                            .child("只有这个弹窗开着的时候才会看一眼剪贴板,弹窗一关就停。"),
                    )
                    .child(
                        div()
                            .p_3()
                            .rounded(rad(8.))
                            .bg(theme::bg_layout())
                            .border_1()
                            .border_color(theme::border_secondary())
                            .text_xs()
                            .text_color(theme::text_tertiary())
                            .child(url),
                    )
                    .child(self.callback.clone()),
            )
            .footer(
                div()
                    .flex().flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    // 浏览器被默认应用拦了、或者用户手滑关了:给个重开的入口,
                    // 而不是让人只能关掉弹窗从头登录。
                    .child(
                        Button::new("在浏览器里打开")
                            .id("reopen-browser")
                            .small()
                            .on_click(move |_, _, cx| {
                                let message = host.reopen_login_page();
                                on_reopen.update(cx, |this, cx| {
                                    this.say(Event::info(message), cx);
                                });
                            }),
                    )
                    .child(
                        div()
                            .flex().flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("取消")
                                    .id("cancel-login")
                                    .small()
                                    .on_click(move |_, _, cx| {
                                        on_cancel.update(cx, |this, cx| {
                                            this.submit_login(String::new(), cx)
                                        });
                                    }),
                            )
                            .child(
                                Button::new("我已授权")
                                    .id("submit-login")
                                    .primary()
                                    .small()
                                    .on_click(move |_, _, cx| {
                                        let text = callback.read(cx).text().to_string();
                                        on_submit.update(cx, |this, cx| this.submit_login(text, cx));
                                    }),
                            ),
                    ),
            )
            .into_any_element()
    }
}
