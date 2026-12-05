use super::CLIP_MAX;
use super::account::{
    RenewLine, auth_display_name, auth_tag, countdown, expiry_note, renew_line, shows_menu,
};
use super::cover::{cover_ink, cover_mark, cover_tint};
use super::icons::{Glyph, Seg, parse_path, parse_svg, place, segs, span, tab_glyph};
use super::lyrics::{
    Follow, GLIDE_SECONDS, RESUME_AFTER, Rhythm, Run, SCALE_MAX, SCALE_MIN, SCALE_STEP, Strip,
    WORD_GAIN, WORD_GLOW_FROM, WORD_LIFE_MAX, WORD_LIFE_MIN, bump_scale, emphasis, focus_line,
    focus_runs, focus_span, follow_scroll, karaoke, line_slide, mix, row_alpha, row_tops,
    scroll_ceiling, second_line, strip_text, visible_rows, word_fill, word_lighten, word_progress,
};
use super::settings::{CLOSES, close_rows};
use super::signals::{clip_callback, member_note, notice_of, quality_gap, refresh_of};
use super::tint::{average_rgb, page_colors, rgb_to_hsl};
use super::tone::{
    Tone, access_label, album_line, artists_line, duration_label, eyebrow, index_label,
    played_label, quality_badge, source_badge, spaced, toast_items, tone_bg, tone_color, tone_of,
};
use super::{GEOMETRY_QUIET, Settled, font_factor, radius_factor};
use crate::appearance::{
    CloseAction, DEFAULT_FONT_SIZE, DEFAULT_RADIUS, FONT_STEPS, Radius, WindowFrame,
};
use crate::events::{Command, Event, NoticeLevel, Playing, Quality};
use crate::state::{Notice, Tab, ViewState, active_line_at};
use chrono::{DateTime, Local};
use gpui::{Hsla, point, px};
use gpui_widgets::TagColor;
use mingsi_proto::types::Artist;
use mingsi_proto::types::{Access, Album, AuthState, LyricLine, Track, Word};
use std::time::{Duration, Instant};

fn track(artists: &[&str], secs: Option<f64>) -> Track {
    Track {
        id: "t1".into(),
        title: "晴天".into(),
        artists: artists
            .iter()
            .map(|n| Artist {
                name: n.to_string(),
                ..Default::default()
            })
            .collect(),
        duration_seconds: secs,
        ..Default::default()
    }
}

fn connected(tab: Tab) -> ViewState {
    let mut st = ViewState::new();
    st.apply(Event::Connected {
        source: "huawei".into(),
        name: "华为音乐".into(),
        capabilities: vec![],
    });
    st.tab = tab;
    st
}

#[test]
fn severity_never_downgrades() {
    assert_eq!(tone_of(NoticeLevel::Error), Tone::Danger);
    assert_eq!(tone_of(NoticeLevel::Warn), Tone::Warning);
    assert_eq!(tone_of(NoticeLevel::Info), Tone::Info);
    // 三档必须能一眼分开。
    assert_ne!(tone_color(Tone::Info), tone_color(Tone::Danger));
    assert_ne!(tone_color(Tone::Warning), tone_color(Tone::Danger));
    // 底色同理,否则提示条等于没画。
    assert_ne!(tone_bg(Tone::Info), tone_bg(Tone::Danger));
}

#[test]
fn toasts_keep_order_and_message() {
    let items = toast_items(&[
        Notice {
            level: NoticeLevel::Error,
            message: "坏了".into(),
        },
        Notice {
            level: NoticeLevel::Info,
            message: "好了".into(),
        },
    ]);
    assert_eq!(items.len(), 2);
    // 空列表不该产出一个空 toast。
    assert!(toast_items(&[]).is_empty());
}

#[test]
fn artists_line_joins_and_falls_back() {
    assert_eq!(artists_line(&track(&["周", "李"], None)), "周 / 李");
    assert_eq!(artists_line(&track(&[], None)), "未知艺人");
}

#[test]
fn duration_label_never_invents_zero() {
    assert_eq!(duration_label(&track(&["周"], Some(65.0))), "1:05");
    assert_eq!(duration_label(&track(&["周"], None)), "未知");
    assert_eq!(duration_label(&track(&["周"], Some(0.0))), "未知");
    assert_eq!(duration_label(&track(&["周"], Some(f64::NAN))), "未知");
}

#[test]
fn album_line_falls_back_to_a_dash() {
    assert_eq!(album_line(&track(&["周"], None)), "—");
    let with_album = Track {
        album: Some(Album {
            title: " 叶惠美 ".into(),
            ..Default::default()
        }),
        ..track(&["周"], None)
    };
    assert_eq!(album_line(&with_album), "叶惠美");
    let blank = Track {
        album: Some(Album {
            title: "   ".into(),
            ..Default::default()
        }),
        ..track(&["周"], None)
    };
    // 全空白的专辑名不能占住一整列,否则那一列看上去像坏了。
    assert_eq!(album_line(&blank), "—");
}

#[test]
fn index_label_pads_to_two_digits_only() {
    assert_eq!(index_label(0), "01");
    assert_eq!(index_label(8), "09");
    assert_eq!(index_label(9), "10");
    // 三位数再自然展开:硬凑四位只会把序号列推宽。
    assert_eq!(index_label(149), "150");
}

#[test]
fn source_badge_is_one_letter_or_a_question() {
    assert_eq!(source_badge("huawei"), "H");
    assert_eq!(source_badge("  QQMusic "), "Q");
    assert_eq!(source_badge("网易"), "网");
    assert_eq!(source_badge(""), "?", "空来源也得有个东西顶着");
}

#[test]
fn eyebrow_gives_every_tab_a_latin_anchor() {
    // 六个页签六个错开的标签,两页不能共用一句。
    assert_eq!(eyebrow(Tab::Search), "SEARCH");
    assert_eq!(eyebrow(Tab::Discover), "DISCOVER");
    assert_eq!(eyebrow(Tab::Playlists), "PLAYLISTS");
    assert_eq!(eyebrow(Tab::Favorites), "LIBRARY");
    assert_eq!(eyebrow(Tab::History), "RECENT");
}

#[test]
fn played_label_steps_through_six_tiers() {
    // 相对时间只做一次减法,所以档位边界得各钉一侧:差一档就是
    // 「59 分钟前」与「1 小时前」,写反了没人看得出来。
    let now = 1_700_000_000_000;
    assert_eq!(played_label(now - 30_000, now), "刚刚");
    assert_eq!(played_label(now - 59 * 60_000, now), "59 分钟前");
    assert_eq!(played_label(now - 60 * 60_000, now), "1 小时前");
    assert_eq!(played_label(now - 23 * 3_600_000, now), "23 小时前");
    assert_eq!(played_label(now - 24 * 3_600_000, now), "1 天前");
    assert_eq!(played_label(now - 30 * 86_400_000, now), "1 个月前");
    assert_eq!(played_label(now - 365 * 86_400_000, now), "1 年前");
    // 时间戳跑到当下前面去了(存下的那行来自一台走得快的机器)也只能说「刚刚」,
    // 屏幕上不该出现「-3 天前」这种话。
    assert_eq!(played_label(now + 86_400_000, now), "刚刚");
}

#[test]
fn spaced_widens_letters_and_keeps_words_apart() {
    assert_eq!(spaced("search"), "S E A R C H");
    // 词与词之间多垫一个空格,才读得出那是两个词而不是一个长词。
    assert_eq!(spaced("run log"), "R U N  L O G");
    assert_eq!(spaced("  a  b "), "A  B");
    assert_eq!(spaced(""), "");
}

#[test]
fn second_line_prefers_translation_over_romanization() {
    let line = |text: &str, translation: Option<&str>, roman: Option<&str>| LyricLine {
        time: 0.0,
        text: text.into(),
        translation: translation.map(str::to_string),
        romanization: roman.map(str::to_string),
        ..Default::default()
    };
    assert_eq!(
        second_line(&line("原", Some("译"), Some("py"))).as_deref(),
        Some("译")
    );
    assert_eq!(
        second_line(&line("原", None, Some("py"))).as_deref(),
        Some("py")
    );
    assert!(second_line(&line("原", None, None)).is_none());
    // 全空白等于没有:拿它顶位只会多出一行看不见的东西。
    assert!(second_line(&line("原", Some("   "), None)).is_none());
}

#[test]
fn access_label_covers_all_three_states() {
    assert_eq!(access_label(Access::Full), "完整");
    assert_eq!(access_label(Access::Preview), "试听");
    assert_eq!(access_label(Access::Unknown), "未知");
}

#[test]
fn row_slots_skip_blank_lines_and_make_room_for_a_subline() {
    let line = |text: &str, translation: Option<&str>, time: f64| LyricLine {
        time,
        text: text.into(),
        translation: translation.map(str::to_string),
        ..Default::default()
    };
    let rhythm = Rhythm::stage();
    let lines = vec![
        line("第一句", None, 0.0),
        line("第二句", Some("two"), 4.0),
        line("   ", None, 8.0),
        line("第四句", None, 12.0),
    ];
    let tops = row_tops(&lines, rhythm);
    assert_eq!(tops.len(), 5, "多出来的一项就是总高");
    assert_eq!(tops[1], rhythm.row);
    // 有译文的那行多占一条副行槽。
    assert_eq!(tops[2] - tops[1], rhythm.row + rhythm.sub);
    // 空白行不占位:间奏里那一串空行会把整条词推着下滑,而屏幕上只是一段读不出信息的留白。
    assert_eq!(tops[3], tops[2]);
    assert_eq!(tops[4] - tops[3], rhythm.row);
    assert_eq!(*tops.last().unwrap(), rhythm.row * 3. + rhythm.sub);
    // 一行都没有也得有个总高可用。
    assert_eq!(row_tops(&[], rhythm), vec![0.0]);
}

#[test]
fn follow_scroll_glides_between_rows() {
    let rhythm = Rhythm::stage();
    let line = |time: f64| LyricLine {
        time,
        text: "啊".into(),
        ..Default::default()
    };
    let lines: Vec<_> = (0..4).map(|ix| line(ix as f64 * 4.0)).collect();
    let tops = row_tops(&lines, rhythm);
    // 还没开口:第一行正好落在焦点线上。
    assert_eq!(follow_scroll(&tops, None, 0.0), 0.0);
    assert_eq!(follow_scroll(&tops, Some(0), 0.0), 0.0);
    // 比例走了一半就是槽高的一半 —— 像素这一头的映射是线性的,缓动全在 `line_slide` 那里。
    assert_eq!(follow_scroll(&tops, Some(0), 0.5), rhythm.row / 2.);
    assert_eq!(follow_scroll(&tops, Some(1), 1.0), rhythm.row * 2.);
    // 越界下标不能 panic,也只是「没得推」,不会推出个负数。
    assert_eq!(follow_scroll(&tops, Some(99), 0.5), 0.0);
    assert_eq!(follow_scroll(&[], Some(3), 0.5), 0.0);
    // 增量永远非负且不超过一个槽:歌词不会往回抽。
    let mut previous = 0.0;
    for step in 0..400 {
        let frac = step as f32 / 399.0;
        let here = follow_scroll(&tops, Some(1), frac);
        assert!(
            here >= previous && here - previous <= rhythm.row + 0.01,
            "{frac}: {here} vs {previous}"
        );
        previous = here;
    }
}

#[test]
fn line_slide_hops_then_parks() {
    let line = |time: f64| LyricLine {
        time,
        text: "啊".into(),
        ..Default::default()
    };
    let lines = vec![line(10.0), line(14.0), line(16.0)];
    // 刚到行首还停在原地,过半就是半数走完。
    assert_eq!(line_slide(&lines, 0, 10.0), 0.0, "还没起步");
    assert!(
        (line_slide(&lines, 0, 10.0 + GLIDE_SECONDS as f64 / 2.0) - 0.5).abs() < 0.01,
        "缓动的中点该落在半分处"
    );
    // 滑完就在下一行的行顶钉住 —— 剩下那五六秒不动,正是要的效果。
    // 以前把一段位移摊到整行上,屏幕上就是每秒八像素的慢爬,眼睛只看得见栅格阶梯。
    assert_eq!(line_slide(&lines, 0, 12.0), 1.0, "滑完就该钉在下一行行顶");
    assert_eq!(line_slide(&lines, 0, 99.0), 1.0, "过了就钳住");
    // 行太短就把窗口收到本行的一半:说唱半秒一句,滑行不许拖到下一句之后。
    let rap = vec![line(0.0), line(0.4), line(0.8)];
    assert_eq!(line_slide(&rap, 0, 0.2), 1.0, "0.2 秒就该滑完");
    // 最后一行没有下一行可算,给 0:让尾句停在焦点线上,而不是在结尾的长静音里飘出画面。
    assert_eq!(line_slide(&lines, 2, 20.0), 0.0);
    // 时间轴非递增(坏数据),也不能算出一个飞出去的位置。
    let broken = vec![line(10.0), line(10.0)];
    assert_eq!(line_slide(&broken, 0, 30.0), 0.0);
    assert_eq!(line_slide(&broken, 9, 30.0), 0.0);
}

#[test]
fn the_slide_meets_the_next_line_without_a_jump() {
    let line = |time: f64| LyricLine {
        time,
        text: "啊".into(),
        ..Default::default()
    };
    // 长行与说唱短行混排:每一种边界都得接得上。
    let lines = vec![
        line(0.0),
        line(6.0),
        line(12.0),
        line(12.4),
        line(12.8),
        line(18.0),
    ];
    let tops = row_tops(&lines, Rhythm::stage());
    let scroll = |position: f64| {
        let active = active_line_at(&lines, position);
        let slide = active.map_or(0.0, |ix| line_slide(&lines, ix, position));
        follow_scroll(&tops, active, slide)
    };
    for ix in 0..lines.len() - 1 {
        let edge = lines[ix + 1].time;
        // 边界前一帧与后一帧的像素位置几乎相同:换行不是硬跳。
        // 播放位置在边界上抖几十毫秒(采样换轨就是会抽这一下),抖掉的也只是不到一个像素。
        let (before, after) = (scroll(edge - 0.01), scroll(edge));
        assert!(
            (before - after).abs() < 0.05,
            "第 {ix} 行接不住下一行: {before} vs {after}"
        );
    }
    // 整条时间轴按一帧一跳扫过去:永不回退,单帧增幅不超过一个槽。
    let rhythm = Rhythm::stage();
    let mut previous = 0.0;
    let mut position = 0.0;
    while position <= 18.0 {
        let here = scroll(position);
        assert!(
            here >= previous && here - previous <= rhythm.row + 0.01,
            "{position}: {here} vs {previous}"
        );
        previous = here;
        position += 0.01;
    }
}

#[test]
fn visible_rows_cover_the_band_above_the_focus_line() {
    let rhythm = Rhythm::stage();
    let line = |time: f64| LyricLine {
        time,
        text: "啊".into(),
        ..Default::default()
    };
    let lines: Vec<_> = (0..40).map(|ix| line(ix as f64 * 4.0)).collect();
    let tops = row_tops(&lines, rhythm);
    let view_h = 700.;
    let focus = focus_line(view_h);
    // 还没开滚:从第一行画起,且一屏就该有十来行。
    let (start, end) = visible_rows(&tops, 0.0, view_h, focus);
    assert_eq!(start, 0);
    assert!((8..13).contains(&(end - start)), "一屏的行数不对: {end}");
    // 滚到中段:当前行仍在名单里。
    let scroll = rhythm.row * 20.;
    let (start, end) = visible_rows(&tops, scroll, view_h, focus);
    assert!(start <= 20 && 20 < end, "当前行掉出去了: {start}..{end}");
    // 焦点线那一段也是可视区:名单的第一行必须紧贴在可视带上沿之下,
    // 而不是从 `scroll` 起算 —— 漏了那几行,往上滚时它们就会从无到有地闪出来。
    let band_top = scroll - focus;
    assert!(band_top - tops[start] < rhythm.row, "上面漏行: {start}");
    assert!(band_top - tops[start] >= 0.0, "多画了一整行: {start}");
    let band_bottom = scroll + view_h - focus;
    assert!(tops[end - 1] < band_bottom, "下面漏行: {end}");
    assert!(
        tops[end] - band_bottom < rhythm.row,
        "下面多画了一屏: {end}"
    );
    // 空歌词、全空槽都得给出一个「什么都不画」的区间而不是越界。
    assert_eq!(visible_rows(&[], 0.0, view_h, focus), (0, 0));
    assert_eq!(visible_rows(&[0.0, 0.0], 0.0, view_h, focus), (0, 0));
}

#[test]
fn edge_rows_fade_out_and_the_active_line_stays_full() {
    let view_h = 700.;
    let focus = focus_line(view_h);
    let row = 56.;
    // 坐在焦点线上的当前行:满亮。
    assert!(row_alpha(0.0, row, 0.0, view_h, focus, true, false) > 0.99);
    // 同在视野内、但不是当前行:压暗,但仍然读得清。
    let near = row_alpha(row * 2., row, 0.0, view_h, focus, false, false);
    assert!((0.2..0.6).contains(&near), "非当前行的亮度不对: {near}");
    // 用户手动翻阅时旁边几行要抬起来 —— 他正是在读那几行。
    assert!(row_alpha(row * 2., row, 0.0, view_h, focus, false, true) > near);
    // 上沿之外:完全透明。
    assert!(row_alpha(-row * 5., row, 0.0, view_h, focus, false, false) < 0.011);
    // 中线以下越远越淡,一路单调不增。
    let mut previous = 1.0;
    for ix in 0..24 {
        let alpha = row_alpha(row * ix as f32, row, 0.0, view_h, focus, false, false);
        assert!(alpha <= previous + 1e-3, "下沿不是单调淡出: {ix}");
        previous = alpha;
    }
    assert!(previous < 0.011, "滚到最底下应该淡干净: {previous}");
    // 当前行被滚出画面时也得跟着淡 —— 否则一条亮词会硬生生卡在窗口边上。
    assert!(row_alpha(0.0, row, view_h, view_h, focus, true, true) < 0.011);
}

#[test]
fn karaoke_cut_follows_the_word_axis_and_degrades_to_the_whole_line() {
    let word = |text: &str| Word {
        text: text.into(),
        ..Default::default()
    };
    let line = LyricLine {
        time: 0.0,
        text: "乌云上的雪".into(),
        words: vec![word("乌云"), word("上"), word("的雪")],
        ..Default::default()
    };
    let (text, cut) = karaoke(&line, Some(0));
    assert_eq!(text, "乌云上的雪", "拼的是逐字轴自己的文本");
    assert_eq!(&text[..cut], "乌云");
    assert_eq!(
        karaoke(&line, Some(2)).1,
        text.len(),
        "最后一个字也算唱到了"
    );
    // 有逐字轴但第一个字还没起:整行都不亮。
    assert_eq!(karaoke(&line, None).1, 0);
    // 切点必须落在字符边界上 —— 这是 with_highlights 的硬要求。
    for at in 0..3 {
        let (body, at) = karaoke(&line, Some(at));
        assert!(body.is_char_boundary(at), "切点把字切坏了: {at}");
    }
    // 没有逐字轴:整行算已唱,界面退化成「当前行整行亮」而不是整行暗。
    let plain = LyricLine {
        time: 0.0,
        text: "乌云上的雪".into(),
        ..Default::default()
    };
    let (body, cut) = karaoke(&plain, None);
    assert_eq!(body, "乌云上的雪");
    assert_eq!(cut, body.len());
    // words 存在但全是空串:宁可亮过头,也不要画出一行看不见的东西。
    let ghost = LyricLine {
        time: 0.0,
        text: "有字".into(),
        words: vec![word(""), word("")],
        ..Default::default()
    };
    assert_eq!(karaoke(&ghost, Some(1)), ("有字".to_string(), 6));
}

#[test]
fn only_the_word_being_sung_grows() {
    let word = |text: &str| Word {
        text: text.into(),
        ..Default::default()
    };
    let line = LyricLine {
        time: 0.0,
        text: "乌云上的雪".into(),
        words: vec![word("乌云"), word("上"), word("的雪")],
        ..Default::default()
    };
    let (body, sung) = karaoke(&line, Some(1));
    let span = focus_span(&line, Some(1)).unwrap();
    assert_eq!(&body[span.clone()], "上", "区间就是正在唱那一字的字节");
    assert_eq!(span.end, sung, "放大段的尾正好接在已唱切点上");
    let runs = focus_runs(&body, sung, &[(span.clone(), WORD_GAIN)], None, 20.);
    assert_eq!(
        runs,
        vec![
            Run {
                range: 0..6,
                size: 20.,
                lit: true,
                glow: None
            },
            Run {
                range: 6..9,
                size: 24.,
                lit: true,
                glow: None
            },
            Run {
                range: 9..15,
                size: 20.,
                lit: false,
                glow: None
            },
        ],
        "已唱过的其余字回到基础字号,只有正在唱的那一个大 4px"
    );
    // 每一段都得能直接拿去 `&text[range]`:切在 UTF-8 中间是 panic。
    for run in &runs {
        assert!(body.is_char_boundary(run.range.start), "段头切坏了");
        assert!(body.is_char_boundary(run.range.end), "段尾切坏了");
    }
    // 多字词的放大单位是「段」而不是单个字节:一个词整体长,不会只长半个词。
    assert_eq!(focus_span(&line, Some(2)).unwrap(), 9..15);
    // 还没开口与没有逐字轴一样:一个字都不该亮。
    assert_eq!(focus_span(&line, None), None);
    assert_eq!(focus_span(&line, Some(9)), None, "下标越界不给区间");
}

#[test]
fn a_line_without_a_word_axis_splits_only_by_color() {
    // 退化成只按颜色切两段,谁也不比谁大。
    assert_eq!(
        focus_runs("乌云上的雪", 6, &[], None, 20.),
        vec![
            Run {
                range: 0..6,
                size: 20.,
                lit: true,
                glow: None
            },
            Run {
                range: 6..15,
                size: 20.,
                lit: false,
                glow: None
            },
        ]
    );
    // 一个字都没唱:整行暗着,而不是消失。
    assert_eq!(
        focus_runs("乌云", 0, &[], None, 20.),
        vec![Run {
            range: 0..6,
            size: 20.,
            lit: false,
            glow: None
        }]
    );
}

#[test]
fn a_stale_or_ragged_span_cannot_grow_unsung_text() {
    // 换歌的那一两帧:文本已经换成新句,下标还是上一首算出来的。
    // 这时候宁可退回「只按颜色切」,也不能把放大顶到没唱到的字上去。
    assert_eq!(
        focus_runs("乌云上的雪", 3, &[(9..15, WORD_GAIN)], None, 20.),
        vec![
            Run {
                range: 0..3,
                size: 20.,
                lit: true,
                glow: None
            },
            Run {
                range: 3..15,
                size: 20.,
                lit: false,
                glow: None
            },
        ]
    );
    // 切在 UTF-8 中间的下标会往回退到边界:不 panic,也不丢字。
    let runs = focus_runs("乌云", 4, &[(1..4, WORD_GAIN)], None, 20.);
    let body: String = runs
        .iter()
        .map(|run| "乌云"[run.range.clone()].to_string())
        .collect();
    assert_eq!(body, "乌云", "拆完再拼回去必须还是整行");
    assert!(
        runs.iter().all(|run| run.size == 20. || run.lit),
        "没唱到的字不该被放大"
    );
}

#[test]
fn the_word_size_ramps_instead_of_popping() {
    let word = |time: f64, text: &str| Word {
        time,
        text: text.into(),
    };
    let line = LyricLine {
        time: 0.0,
        text: "乌云上的雪".into(),
        words: vec![word(0.0, "乌云"), word(1.0, "上"), word(2.0, "的雪")],
        ..Default::default()
    };
    // 一秒的字:接力只占前半秒,所以峰值正好落在字正中间。
    let ramp = 0.5;
    // 起唱那一瞬本字还没涨,只有上一字在退 —— 满档交接,不是空着弹起来。
    let hop = emphasis(&line, Some(1), 1.0, None);
    assert_eq!(hop.len(), 1, "本字增量为 0,不该占段");
    assert_eq!(hop[0].0, 0..6);
    assert!(
        (hop[0].1 - WORD_GAIN).abs() < 0.01,
        "刚交接时上一字该是满档"
    );
    // 接力走到一半就在半分处,而且只此一家:没有一个字会越过那一档。
    let mid = emphasis(&line, Some(1), 1.0 + ramp / 2.0, None);
    assert_eq!(mid.len(), 2, "接力正当中,两个字各挂一半");
    assert!(
        mid.iter()
            .all(|(_, gain)| (gain - WORD_GAIN / 2.0).abs() < 0.05),
        "两个字都该正好退/涨到半分: {mid:?}"
    );
    assert!(
        mid.iter().all(|(_, gain)| *gain <= WORD_GAIN + 0.01),
        "哪个字都不许大过那一档"
    );
    // 走到字中间就该整档接到手上:此后这个字一直是最大的那个,直到下一个字开口。
    let center = emphasis(&line, Some(1), 1.0 + ramp, None);
    assert_eq!(center.len(), 1, "到这一刻上一字该退干净");
    assert!(
        (center[0].1 - WORD_GAIN).abs() < 0.01,
        "峰值要落在字正中间,不是落在字界上"
    );
    // 后半段保持顶格:眼睛看到的就是眼下唱的那个字在最大,不是追在后面的那一格。
    assert!(
        (emphasis(&line, Some(1), 1.7, None)[0].1 - WORD_GAIN).abs() < 0.01,
        "唱到后半段它仍该是最大的那个"
    );
    // 涨与退同速:接力全程两个字加起来恒是一档。上一个字让出多少,下一个就拿走多少。
    for step in 0..=10 {
        let marks = emphasis(&line, Some(1), 1.0 + ramp * step as f64 / 10.0, None);
        let sum: f32 = marks.iter().map(|(_, gain)| *gain).sum();
        assert!(
            (sum - WORD_GAIN).abs() < 0.01,
            "第 {step} 档加起来是 {sum},不是 {WORD_GAIN}"
        );
    }
    // 边界两侧一模一样:换字不是「先掉回基础字号再弹回来」。
    assert_eq!(
        emphasis(&line, Some(0), 1.0, None),
        emphasis(&line, Some(1), 1.0, None),
        "跨过一个字界,段界与增量都不该同帧变两次"
    );
    // 字比接力还短时根本够不到顶,退场就从够着的地方退。
    let fast = LyricLine {
        time: 0.0,
        text: "一二三四".into(),
        words: vec![word(0.0, "一"), word(0.05, "二"), word(3.0, "三")],
        ..Default::default()
    };
    let short = emphasis(&fast, Some(1), 0.05, None);
    assert_eq!(
        short,
        emphasis(&fast, Some(0), 0.05, None),
        "一段接力都没走完的短字,退场也得接上"
    );
    assert!(short[0].1 < WORD_GAIN, "0.05 秒够不到顶");
    // 但也不许快过下限:字只唱 0.05 秒,那一档仍按下限的速度流完,而不是闪一下。
    let slow = emphasis(&fast, Some(0), 0.025, None);
    assert!(
        (slow[0].1 - WORD_GAIN * (0.025 / WORD_LIFE_MIN)).abs() < 0.01,
        "0.025 秒只该走完整段的零头: {:?}",
        slow[0].1
    );
    // 交完棒就停在顶格上:上一字已经退干净,不再逐帧变戏法。
    let done = emphasis(&fast, Some(1), 1.5, None);
    assert_eq!(done.len(), 1, "上一字早该退干净");
    assert!(
        (done[0].1 - WORD_GAIN).abs() < 0.01,
        "本字这一段该顶格: {}",
        done[0].1
    );
    // 没开口、没有逐字轴、下标越界:一段都不给,视图退回「只按颜色切」。
    assert!(emphasis(&line, None, 1.0, None).is_empty());
    assert!(emphasis(&line, Some(9), 1.0, None).is_empty());
    let plain = LyricLine {
        time: 0.0,
        text: "乌云".into(),
        ..Default::default()
    };
    assert!(emphasis(&plain, Some(0), 1.0, None).is_empty());
}

#[test]
fn a_line_is_never_fully_still_while_it_is_sung() {
    // 用户说的「一顿一顿」就是涨到位就死住。这一条钉的是眼下真正想要的东西:
    // 相邻两帧里至少有一件事在变 —— 尺寸流完了还有填色接着走,整行不许突然静下来。
    let word = |time: f64, text: &str| Word {
        time,
        text: text.into(),
    };
    let line = LyricLine {
        time: 0.0,
        text: "乌云上的雪".into(),
        words: vec![word(0.0, "乌云"), word(1.0, "上"), word(3.0, "的雪")],
        ..Default::default()
    };
    let ends = Some(5.0);
    let shot = |position: f64| {
        (
            emphasis(&line, Some(1), position, ends),
            word_fill(&line, Some(1), position, ends),
        )
    };
    // 「上」这一字要唱两秒:字号 0.6 秒就流完了,余下的 1.4 秒全靠填色在动。
    let mut previous = shot(1.0);
    let mut position = 1.0 + 1.0 / 60.0;
    let mut still = 0usize;
    while position < 2.99 {
        let here = shot(position);
        still += usize::from(here == previous);
        previous = here;
        position += 1.0 / 60.0;
    }
    assert_eq!(still, 0, "两秒的长音里一帧都不该完全静止");
    // 填色确实是逐帧递进的:起唱时那点底,让位时才整亮。
    assert!(word_lighten(word_fill(&line, Some(1), 1.0, ends)) < 1.0);
    assert!((word_lighten(word_fill(&line, Some(1), 3.0, ends)) - 1.0).abs() < 1e-6);
}

#[test]
fn the_fill_walks_the_whole_word_while_the_size_clamps() {
    let word = |time: f64, text: &str| Word {
        time,
        text: text.into(),
    };
    let line = LyricLine {
        time: 0.0,
        text: "乌云上的雪".into(),
        words: vec![word(0.0, "乌云"), word(1.0, "上"), word(3.0, "的雪")],
        ..Default::default()
    };
    // 同一个 1.6 秒:字号那一头的接力封顶在 WORD_LIFE_MAX,填色却要走满整整两秒。
    assert!(
        (word_progress(&line, Some(1), 1.0 + WORD_LIFE_MAX as f64, None) - 1.0).abs() < 1e-6,
        "两秒的长音也只拿 {WORD_LIFE_MAX} 秒接档,再多就不跟了"
    );
    assert!(
        (word_fill(&line, Some(1), 1.0 + WORD_LIFE_MAX as f64, None) - 0.3).abs() < 1e-6,
        "填色这才走了三成"
    );
    assert!((word_fill(&line, Some(1), 3.0, None) - 1.0).abs() < 1e-6);
    // 起唱不是从零亮:留个底才看得出「有新字开口」,让位时才整亮。越界与坏数据都钳住。
    assert!((word_lighten(0.0) - WORD_GLOW_FROM).abs() < 1e-6);
    assert!((word_lighten(1.0) - 1.0).abs() < 1e-6);
    assert!((word_lighten(9.0) - 1.0).abs() < 1e-6);
    assert_eq!(word_lighten(f32::NAN), WORD_GLOW_FROM);
    // 没开口 / 下标越界 / 没有逐字轴:进度一律是 0,视图退回「只按颜色切」。
    assert_eq!(word_fill(&line, None, 2.0, None), 0.0);
    assert_eq!(word_fill(&line, Some(9), 2.0, None), 0.0);
    let plain = LyricLine {
        time: 0.0,
        text: "乌云".into(),
        ..Default::default()
    };
    assert_eq!(word_fill(&plain, Some(0), 1.0, None), 0.0);
    assert_eq!(word_progress(&plain, Some(0), 1.0, None), 0.0);
}

#[test]
fn the_word_being_filled_is_always_its_own_segment() {
    // 填色那一段必须单独成段,否则它会被并进「已经唱完」那一整块,进度就白算了。
    let body = "乌云上的雪";
    assert_eq!(
        focus_runs(body, 9, &[], Some((6..9, 0.4)), 20.),
        vec![
            Run {
                range: 0..6,
                size: 20.,
                lit: true,
                glow: None
            },
            Run {
                range: 6..9,
                size: 20.,
                lit: true,
                glow: Some(0.4)
            },
            Run {
                range: 9..15,
                size: 20.,
                lit: false,
                glow: None
            },
        ],
        "一档尺寸都没涨,也照样要单独切出来"
    );
    // 空区间当作没有:不许把整行吞成一段。
    assert_eq!(focus_runs(body, 9, &[], Some((9..9, 0.5)), 20.).len(), 2);
    // 尺寸与填色落在同一个字上时,那一段既大又带着进度。
    let runs = focus_runs(body, 9, &[(6..9, WORD_GAIN)], Some((6..9, 1.0)), 20.);
    assert_eq!(
        runs[1],
        Run {
            range: 6..9,
            size: 24.,
            lit: true,
            glow: Some(1.0)
        }
    );
}

#[test]
fn mixing_colors_walks_a_straight_line() {
    let ink = Hsla {
        h: 0.2,
        s: 0.1,
        l: 0.2,
        a: 1.0,
    };
    let lit = Hsla {
        h: 0.5,
        s: 0.4,
        l: 0.9,
        a: 0.5,
    };
    let near = |got: Hsla, want: Hsla| {
        (got.h - want.h).abs() < 1e-5
            && (got.s - want.s).abs() < 1e-5
            && (got.l - want.l).abs() < 1e-5
            && (got.a - want.a).abs() < 1e-5
    };
    assert!(near(mix(ink, lit, 0.0), ink), "0 就是原来那个色");
    assert!(near(mix(ink, lit, 1.0), lit), "1 就是目标那个色");
    assert!(
        near(
            mix(ink, lit, 0.5),
            Hsla {
                h: 0.35,
                s: 0.25,
                l: 0.55,
                a: 0.75,
            }
        ),
        "中点该在正中间"
    );
    // 坏数据一律当「还没开始」,不许把颜色甩出范围(甩出去就是整行发白)。
    assert!(near(mix(ink, lit, f32::NAN), ink));
    assert!(near(mix(ink, lit, -2.0), ink));
    assert!(near(mix(ink, lit, 7.0), lit));
}

#[test]
fn the_last_word_of_a_line_gives_up_before_the_hop() {
    let word = |time: f64, text: &str| Word {
        time,
        text: text.into(),
    };
    let line = LyricLine {
        time: 0.0,
        text: "乌云上的雪".into(),
        words: vec![word(0.0, "乌云"), word(1.0, "上"), word(2.0, "的雪")],
        ..Default::default()
    };
    // 下一行 3.0 秒才起:行末那个字只有 2.0~3.0 这一秒可活,而涨与退各占一半 ——
    // 于是它是个对称鼓包,正好在字中间顶格,又在换行那一帧归零。
    let ends = Some(3.0);
    let mid = emphasis(&line, Some(2), 2.5, ends);
    assert!(
        (mid[0].1 - WORD_GAIN).abs() < 0.01,
        "鼓包该正正落在字中间: {}",
        mid[0].1
    );
    let easing = emphasis(&line, Some(2), 2.9, ends);
    assert!(
        easing[0].1 < 1.0,
        "离换行只剩 0.1 秒,该退到零头: {}",
        easing[0].1
    );
    let last = emphasis(&line, Some(2), 2.99, ends);
    assert!(last[0].1 < 0.2, "换行前最后一帧就该几乎是零: {}", last[0].1);
    // 换行那一帧正好退干净:旧行整行落到基础字号,不该有从顶格直落的那一下。
    assert!(
        emphasis(&line, Some(2), 3.0, ends).is_empty(),
        "换行时必须已经归零"
    );
    // 整秒扫到换行:每帧的变化量有限,不许出现跳格。
    // 要盯的是行末那一字自己的增量:交接那一帧排第一的是「上一字在退」,取第一段会量错人。
    let tail = focus_span(&line, Some(2)).unwrap();
    let gain_of = |position: f64| -> f32 {
        emphasis(&line, Some(2), position, ends)
            .into_iter()
            .find(|(span, _)| *span == tail)
            .map_or(0.0, |(_, gain)| gain)
    };
    let mut previous = 0.0f32;
    let mut secs = 2.0;
    let mut peak = 0.0f32;
    while secs <= 3.0 {
        let gain = gain_of(secs);
        assert!(gain <= WORD_GAIN + 0.01, "{secs:.2} 越过了那一档: {gain}");
        assert!(
            (gain - previous).abs() < 0.5,
            "{secs:.2} 这一帧跳了 {previous} -> {gain}"
        );
        peak = peak.max(gain);
        previous = gain;
        secs += 0.01;
    }
    assert!(
        (peak - WORD_GAIN).abs() < 0.01,
        "一秒的行不多不少,正中间顶格: {peak}"
    );
    // 最后一行没有下一行可参照:不猜止点,那个字就一直顶格到歌曲结束。
    assert!(
        (emphasis(&line, Some(2), 2.9, None)[0].1 - WORD_GAIN).abs() < 0.01,
        "不知道行什么时候结束,就别提前收"
    );
}

#[test]
fn manual_browsing_holds_the_stage_then_gives_it_back() {
    let base = Instant::now();
    let span = RESUME_AFTER;
    // 五秒是参考稿的数:再短就会在人刚停下来读词时把歌词抢走。
    assert_eq!(span, Duration::from_secs(5));
    let mut follow = Follow::default();
    // 没推过就永远是「跟着播放走」。
    assert_eq!(follow.offset(base), None);
    assert!(!follow.expire(base));
    // 第一次抓起来是从眼下那个位置开始,而不是从 0 开始 —— 否则手一搭上去就跳一格。
    follow.nudge(180., 40., 1000., base);
    assert_eq!(follow.offset(base), Some(220.));
    // 接着推就在已有偏移上累。
    follow.nudge(180., 40., 1000., base + span / 2);
    assert_eq!(follow.offset(base + span / 2), Some(260.));
    // 上限钳住:再滚也只是空白。下限同理,往上滚过界就停在开头。
    follow.nudge(180., 9000., 300., base + span);
    assert_eq!(follow.offset(base + span), Some(300.));
    follow.nudge(180., -9000., 300., base + span);
    assert_eq!(follow.offset(base + span), Some(0.));
    // 交还时刻算的是「最后一次动手」,不是第一次:滚一下定五分钟是不对的。
    // 这一下推在 base+span,那就是 base+2*span 才交还 —— 中途仍在接管。
    assert_eq!(follow.offset(base + span * 3 / 2), Some(0.));
    assert!(!follow.expire(base + span * 3 / 2));
    // 过了就交还给播放时钟,并且必须报「变了」:暂停时再没别的东西会催一次重绘。
    assert!(follow.expire(base + span * 3));
    assert_eq!(follow.offset(base + span * 3), None);
    // 交还之后再 expire 就是空操,不会一遍遍地报重绘。
    assert!(!follow.expire(base + span * 4));
    // 换歌作废。
    follow.nudge(500., 10., 1000., base);
    follow.reset();
    assert_eq!(follow.offset(base), None);
}

#[test]
fn rhythm_scaling_keeps_its_proportions() {
    let stage = Rhythm::stage();
    let bigger = stage.scaled(1.5);
    // 字号与槽高一起乘,比例才不会跟着用户拧的档位跑偏。
    assert_eq!(bigger.row, stage.row * 1.5);
    assert_eq!(bigger.base, stage.base * 1.5);
    assert_eq!(bigger.sub / bigger.row, stage.sub / stage.row);
    // 两头钳住:再小只是把字揉成一团,再大则一屏只剩两行。
    assert_eq!(stage.scaled(0.1).row, stage.row * 0.5);
    assert_eq!(stage.scaled(9.0).row, stage.row * 2.5);
    // 脏数据当没发生,不把 NaN 传进排版。
    assert_eq!(stage.scaled(f32::NAN), stage);
    // 桌面歌词那一档必须比舞台紧:窗口只有两三条行高。
    let strip = Rhythm::strip();
    assert!(strip.row < stage.row && strip.base < stage.base);
}

#[test]
fn strip_prefers_the_word_axis_and_falls_back_to_the_title() {
    let word = |text: &str| Word {
        text: text.into(),
        ..Default::default()
    };
    let line = LyricLine {
        time: 0.0,
        text: "乌云上的雪".into(),
        words: vec![word("乌云"), word("上"), word("的雪")],
        translation: Some("  Snow on the cloud ".into()),
        ..Default::default()
    };
    let lines = [line.clone()];
    // 有逐字轴:切点跟播放页共用同一个函数,两块屏不会在同一句上切出不一样。
    let got = strip_text(&lines, Some(0), Some(1), "晴天", "周杰伦");
    assert_eq!(got.main, "乌云上的雪");
    assert_eq!(&got.main[..got.sung], "乌云上");
    // 副行取的是去了首尾空白的译文。
    assert_eq!(got.sub.as_deref(), Some("Snow on the cloud"));
    assert!(got.live, "有歌在报就不是水印");
    assert!(got.main.is_char_boundary(got.sung), "切点把字切坏了");
    // 还没唱到第一句:拿歌名顶上去,整行算已唱 —— 一半标题不亮看着像渲染挂了。
    let idle = strip_text(&lines, None, None, "晴天", "周杰伦");
    assert_eq!(idle.main, "晴天");
    assert_eq!(idle.sung, idle.main.len());
    assert_eq!(idle.sub.as_deref(), Some("周杰伦"));
    // 行号越界(列表刚换歌、时钟还留着上一首的句号)同样走退路,不返空。
    assert_eq!(strip_text(&lines, Some(9), None, "晴天", "周杰伦"), idle);
    // 空白行不算一行词:间奏里顶上去的标题比一块空白有用。
    let blank = LyricLine {
        text: "   ".into(),
        ..Default::default()
    };
    assert_eq!(strip_text(&[blank], Some(0), None, "晴天", "周杰伦"), idle);
    // 没艺人就把副行整个收掉,不画一条只占位的空缝。
    let solo = strip_text(&lines, None, None, "晴天", "  ");
    assert_eq!(solo.sub, None);
    // 退成水印这条路不靠这里制造:它属于「无在播曲目」那一支,见 [`Shell::strip_snapshot`]。
    // strip_text 本身只会被有歌那一侧调到,两支出口都是 live。
    assert!(!Strip::default().live);
}

#[test]
fn bump_scale_clamps_both_ends_and_shrugs_off_dirty_numbers() {
    // 二十档正好走完一整程:从下限连加到上限,中途不漂尾数。
    let mut at = SCALE_MIN;
    for _ in 0..20 {
        at = bump_scale(at, true);
    }
    assert_eq!(at, SCALE_MAX, "连加二十次 {SCALE_STEP} 不该漂成 2.4999998");
    assert_eq!(bump_scale(1.0, true), 1.1, "一步就是一个干净的 0.1");
    // 两头钳住:到顶再按仍是那个数,否则一次多按就把偏好推到一个没人能改回来的值上。
    assert_eq!(bump_scale(SCALE_MAX, true), SCALE_MAX);
    assert_eq!(bump_scale(SCALE_MIN, false), SCALE_MIN);
    // 文件里存进来的脏值先钳回区间再谈加减。
    assert_eq!(bump_scale(9.0, false), 2.4);
    assert_eq!(bump_scale(0.1, true), 0.6);
    // 非有限值当没存过:从默认的 1.0 走一档,而不是把 NaN 传回排版。
    assert_eq!(bump_scale(f32::NAN, true), 1.1);
    assert_eq!(bump_scale(f32::INFINITY, false), 0.9);
}

#[test]
fn scroll_ceiling_ends_on_the_last_line_with_words() {
    let rhythm = Rhythm::stage();
    let line = |text: &str| LyricLine {
        time: 0.0,
        text: text.into(),
        ..Default::default()
    };
    let view_h = 700.;
    let focus = focus_line(view_h);
    // 一屏装得下:没得滚。
    let short = vec![line("一"), line("二")];
    let tops = row_tops(&short, rhythm);
    assert_eq!(scroll_ceiling(&tops, view_h, focus), 0.0);
    // 够长时上限就是「最后一行推到焦点线」,再多滚就是在滚空白。
    let long: Vec<_> = (0..40).map(|_| line("一")).collect();
    let tops = row_tops(&long, rhythm);
    let len = tops.len() - 1;
    assert_eq!(scroll_ceiling(&tops, view_h, focus), tops[len - 1]);
    // 末尾那些空白行(间奏)不算数:拿它们定上限等于允许把整首词滚出画面。
    let mut trailing = long.clone();
    let tail = tops[len - 1];
    trailing.push(line("   "));
    trailing.push(line("   "));
    let tops = row_tops(&trailing, rhythm);
    assert_eq!(scroll_ceiling(&tops, view_h, focus), tail);
    // 空列表不能 panic,也不能给出负数。
    assert_eq!(scroll_ceiling(&[], view_h, focus), 0.0);
    assert_eq!(scroll_ceiling(&[0.0], view_h, focus), 0.0);
}

#[test]
fn cover_mark_survives_empty_and_padded_titles() {
    assert_eq!(cover_mark("晴天"), "晴");
    assert_eq!(cover_mark(" 稻香 "), "稻");
    assert_eq!(cover_mark("hello"), "H");
    // 空标题也得有个字撑着,不然封面就是一块纯色。
    assert_eq!(cover_mark("   "), "曲");
    assert_eq!(cover_mark(""), "曲");
}

#[test]
fn cover_tint_is_a_faded_copy_of_the_ink() {
    let tint = cover_tint(3);
    let ink = cover_ink(3);
    // 同色系才看得出「这块底就是那个字」;只把不透明度压下去。
    assert_eq!(tint.h, ink.h);
    assert_eq!(tint.s, ink.s);
    assert!(tint.a < 0.3 && tint.a > 0.0, "底色该是压淡的:{tint:?}");
    // 序号循环取板,不会越界 panic。
    for ix in 0..20 {
        let _ = cover_tint(ix);
    }
}

#[test]
fn signed_in_without_nickname_never_says_logged_out() {
    assert_eq!(auth_display_name(AuthState::SignedIn, None), "已登录");
    assert_eq!(auth_display_name(AuthState::SignedIn, Some("  ")), "已登录");
    assert_eq!(auth_display_name(AuthState::SignedOut, None), "未登录");
    // 过期得说「已过期」:说「未登录」会把该清掉的旧会话说得像从来没登过。
    assert_eq!(auth_display_name(AuthState::Expired, None), "已过期");
    assert_eq!(
        auth_display_name(AuthState::SignedIn, Some("  小明  ")),
        "小明"
    );
}

#[test]
fn expired_session_still_gets_an_account_menu() {
    // 过期正是最需要看清到期日、并能一键清掉旧会话的时候。
    assert!(shows_menu(AuthState::SignedIn));
    assert!(shows_menu(AuthState::Expired));
    assert!(!shows_menu(AuthState::SignedOut));
    assert!(!shows_menu(AuthState::Unknown));
}

/// 把「某天正午 UTC」折成本机时区的时刻。两边都取正午,断言就不会因为跑测试的机器
/// 处在哪个时区而差出一天。
fn local_noon(ymd: &str) -> DateTime<Local> {
    DateTime::parse_from_rfc3339(&format!("{ymd}T12:00:00+00:00"))
        .unwrap()
        .with_timezone(&Local)
}

#[test]
fn expiry_note_counts_days_above_a_day_and_hours_below() {
    let now = local_noon("2026-12-01");
    assert_eq!(
        expiry_note(Some("2026-12-08T12:00:00+00:00"), now).as_deref(),
        Some("有效期至 2026-12-08,还剩 7 天")
    );
    assert_eq!(
        expiry_note(Some("2026-12-02T12:00:00+00:00"), now).as_deref(),
        Some("有效期至 2026-12-02,还剩 1 天")
    );
    // 不足一天必须换成小时:账号票实测只活一小时,按日历天报就成了「还剩 1 天」的谎。
    assert_eq!(
        expiry_note(Some("2026-12-01T15:00:00+00:00"), now).as_deref(),
        Some("剩余有效期约 3 小时")
    );
    // 只剩二十分钟:小时数向上取到 1,不说「0 小时」。
    assert_eq!(
        expiry_note(Some("2026-12-01T12:20:00+00:00"), now).as_deref(),
        Some("剩余有效期约 1 小时")
    );
    assert_eq!(
        expiry_note(Some("2026-12-01T12:00:00+00:00"), now).as_deref(),
        Some("已于 2026-12-01 到期")
    );
    assert_eq!(
        expiry_note(Some("2026-11-28T12:00:00+00:00"), now).as_deref(),
        Some("已于 2026-11-28 到期")
    );
    // 读不出来就整行不说:说不准的日期不如不说,归一本来就是音源该做的事。
    assert_eq!(expiry_note(None, now), None);
    assert_eq!(expiry_note(Some(""), now), None);
    assert_eq!(expiry_note(Some("20261208073421"), now), None);
}

#[test]
fn the_renew_line_counts_down_to_the_auto_login_moment() {
    let now = local_noon("2026-12-01");
    let lead = crate::engine::PREEMPTIVE_RELOGIN_SECONDS;
    // 还剩 45 分钟到期,而引擎提前 15 分钟就会自己去谈:数的该是那一段。
    assert_eq!(
        renew_line(Some("2026-12-01T12:45:00+00:00"), now, lead),
        Some(RenewLine {
            words: "自动续期还剩".to_string(),
            clock: Some("30:00".to_string()),
        })
    );
    // 只剩一分钟也给得出秒数,不再退回「约 1 分钟」那种隔十分钟再看还是同一句的话。
    // 拿 `now` 推一个时刻出来,免得断言里的钟表时刻随本机时区漂。
    let nearly = (now + chrono::Duration::seconds(16 * 60)).to_rfc3339();
    assert_eq!(
        renew_line(Some(&nearly), now, lead)
            .unwrap()
            .clock
            .as_deref(),
        Some("01:00"),
        "只剩一分钟也要把秒数数下去"
    );
    // 进了提前量就不数了:那一刻正有人在谈。
    assert_eq!(
        renew_line(Some("2026-12-01T12:10:00+00:00"), now, lead),
        Some(RenewLine {
            words: "正在自动续期,通常不用你动手".to_string(),
            clock: None,
        })
    );
    // 已经到期:不说倒计时,那一行的说法交给 expiry_note。
    assert_eq!(
        renew_line(Some("2026-12-01T11:00:00+00:00"), now, lead),
        None
    );
    // 满一小时也照数,只是多开一格小时;档位前缀不变。三点十分到期,提前十五分钟去谈。
    let hours = renew_line(Some("2026-12-01T15:10:00+00:00"), now, lead).unwrap();
    assert_eq!(hours.words, "自动续期还剩");
    assert_eq!(hours.clock.as_deref(), Some("2:55:00"));
    // 整一天以上不数秒:报个日期。具体的钟表时刻随本机时区变,所以只钉头尾。
    let days = renew_line(Some("2026-12-04T15:10:00+00:00"), now, lead).unwrap();
    assert!(
        days.words.starts_with("将于 "),
        "不该跳回倒计时那一档: {:?}",
        days.words
    );
    assert!(days.words.ends_with("自动续期"), "{}", days.words);
    assert!(days.words.contains('-'), "该把日历日带进来");
    assert_eq!(days.clock, None, "一天以外不给人一只跳到天亮的钟");
    // 读不出来的到期时刻宁可整行不说。
    assert_eq!(renew_line(None, now, lead), None);
    assert_eq!(renew_line(Some("20261208073421"), now, lead), None);
}

#[test]
fn the_countdown_pads_minutes_and_opens_an_hour_slot() {
    assert_eq!(countdown(0), "00:00");
    assert_eq!(countdown(9), "00:09");
    assert_eq!(countdown(65), "01:05");
    assert_eq!(countdown(600), "10:00");
    assert_eq!(countdown(3599), "59:59");
    // 满一小时才多开一格,而且分钟与秒仍然补零——宽度不能一跳一变。
    assert_eq!(countdown(3600), "1:00:00");
    assert_eq!(countdown(3661), "1:01:01");
    // 负数当 0:倒计时不该倒数出「-1:-1」这种东西。
    assert_eq!(countdown(-7), "00:00");
}

#[test]
fn auth_badges_are_three_way_distinct() {
    let (signed, signed_color) = auth_tag(AuthState::SignedIn);
    let (out, out_color) = auth_tag(AuthState::SignedOut);
    let (expired, expired_color) = auth_tag(AuthState::Expired);
    assert_eq!((signed, out, expired), ("已登录", "未登录", "已过期"));
    // 过期与已登录同色就是在骗人。
    assert_ne!(signed_color, expired_color);
    assert_ne!(out_color, expired_color);
}

#[test]
fn clipboard_only_yields_a_fresh_callback() {
    let cb = "hms://redirect_uri?code=C&state=S";
    // 新复制 + scheme 对得上:直接交回去。
    assert_eq!(clip_callback(Some(cb), None, "hms").as_deref(), Some(cb));
    // 从地址栏复制下来常常带着首尾空白,不能因此认不出来。
    assert_eq!(
        clip_callback(Some(&format!("  {cb}\n")), None, "hms").as_deref(),
        Some(cb),
        "复制下来总带点空白"
    );
    // scheme 大小写不敏感:Windows 的地址栏与剪贴板都可能把协议名写成大写。
    assert_eq!(
        clip_callback(Some("HMS://redirect_uri?code=C"), None, "hms").as_deref(),
        Some("HMS://redirect_uri?code=C")
    );
    // 同一条内容第二次不得再算新东西 —— 弹窗打开前躺着的就是这种。
    assert_eq!(
        clip_callback(Some(cb), Some(cb), "hms"),
        None,
        "旧残留不能自动消费"
    );
    assert_eq!(
        clip_callback(Some(&format!(" {cb} ")), Some(cb), "hms"),
        None
    );
    // 不像回调的一律不认:用户剪贴板里随便一段文字、或另一个协议的链接。
    assert_eq!(
        clip_callback(Some("https://music.huawei.com"), None, "hms"),
        None
    );
    assert_eq!(clip_callback(Some("周杰伦 晴天"), None, "hms"), None);
    assert_eq!(
        clip_callback(Some("hms:redirect_uri?code=C"), None, "hms"),
        None
    );
    // 空与没内容。
    assert_eq!(clip_callback(None, None, "hms"), None);
    assert_eq!(clip_callback(Some("   "), None, "hms"), None);
    // 超长不认(一整篇文档不该被当成回调)。
    let huge = format!("hms://redirect_uri?p={}", "x".repeat(CLIP_MAX));
    assert_eq!(clip_callback(Some(&huge), None, "hms"), None);
    // 没拿到 scheme 时不猜:前缀成了 "://",什么正常地址都命中不了。
    assert_eq!(clip_callback(Some(cb), None, ""), None);
}

#[test]
fn refresh_key_follows_the_visible_page() {
    let mut st = connected(Tab::Search);
    assert!(refresh_of(&st).is_none(), "没搜过就没得重新搜");
    st.query = "周杰伦".into();
    let (label, cmd) = refresh_of(&st).unwrap();
    assert_eq!(label, "重新搜索");
    assert!(matches!(cmd, Command::Search { ref query } if query == "周杰伦"));

    for (tab, want) in [
        (Tab::Discover, "刷新发现"),
        (Tab::Playlists, "刷新歌单"),
        (Tab::Favorites, "刷新收藏"),
        (Tab::History, "刷新最近播放"),
    ] {
        let (label, _) = refresh_of(&connected(tab)).unwrap();
        assert_eq!(label, want);
    }
}

#[test]
fn quality_gap_only_speaks_when_lossless_came_back_short() {
    let got = |quality: &str, access: Access| Playing {
        title: "晴".into(),
        quality: quality.into(),
        access,
        duration_seconds: Some(200.0),
        ..Default::default()
    };
    // 要无损拿到了无损:没话说。
    assert!(quality_gap(Quality::Lossless, &got("lossless", Access::Full)).is_none());
    // 要无损只拿到标准档:那一半差额就是会员的钱,该说一句。
    let text = quality_gap(Quality::Lossless, &got("standard", Access::Full)).unwrap();
    assert!(text.contains("Hi-Res"), "得把原因指向会员: {text}");
    // 本来就只要标准档的人,拿到标准档不算落差 —— 没缺东西就不要吓他。
    assert!(quality_gap(Quality::Standard, &got("standard", Access::Full)).is_none());
}

#[test]
fn member_note_only_speaks_about_what_is_certain() {
    // 平台不报等级,所以已登录时闭嘴;能确定的只有「匿名读不到会员内容」。
    assert!(
        member_note(AuthState::SignedIn).is_none(),
        "等级问不到就不要装作知道"
    );
    let anon = member_note(AuthState::SignedOut).unwrap();
    assert!(anon.contains("Hi-Res"), "要把缺的栏目点名: {anon}");
    assert!(member_note(AuthState::Expired).is_some());
}

#[test]
fn banner_only_shows_when_something_is_blocking() {
    // 刚连上、没有在播:没话找话的那条已经被删掉了。
    assert!(notice_of(&connected(Tab::Search)).is_none());
    let mut offline = ViewState::new();
    let (tone, _) = notice_of(&offline).unwrap();
    assert_eq!(tone, Tone::Danger, "音源没起来是最严重的一件事");
    offline = connected(Tab::Search);
    offline.login_url = Some("https://example/authorize".into());
    assert_eq!(notice_of(&offline).unwrap().0, Tone::Info);
    offline.login_url = None;
    offline.playing = Some(Playing {
        title: "晴".into(),
        access: Access::Preview,
        duration_seconds: Some(30.0),
        ..Default::default()
    });
    assert_eq!(
        notice_of(&offline).unwrap().0,
        Tone::Warning,
        "试听片段该提醒"
    );
    // 没被截断、只是降了码率:换档位那一条接上去。
    let mut short = connected(Tab::Search);
    short.quality = Quality::Lossless;
    short.playing = Some(Playing {
        title: "晴".into(),
        quality: "standard".into(),
        access: Access::Full,
        duration_seconds: Some(200.0),
        ..Default::default()
    });
    let (tone, text) = notice_of(&short).unwrap();
    assert_eq!(tone, Tone::Warning);
    assert!(text.contains("Hi-Res"), "降档要说清原因: {text}");
    // 同一首,只要标准档就一句不说:别把正常状态报成缺东西。
    short.quality = Quality::Standard;
    assert!(notice_of(&short).is_none());
    offline.playing = Some(Playing {
        title: "晴".into(),
        access: Access::Full,
        duration_seconds: None,
        ..Default::default()
    });
    assert_eq!(notice_of(&offline).unwrap().0, Tone::Info);
    offline.playing.as_mut().unwrap().duration_seconds = Some(200.0);
    assert!(notice_of(&offline).is_none(), "一切正常就该闭嘴");
}

#[test]
fn quality_badge_keeps_preview_loud() {
    let (text, color) = quality_badge(&Playing {
        quality: "128kbps".into(),
        access: Access::Full,
        ..Default::default()
    });
    assert_eq!(text, "128kbps · 完整");
    assert_eq!(color, TagColor::Default);
    let (text, color) = quality_badge(&Playing {
        quality: " ".into(),
        access: Access::Preview,
        ..Default::default()
    });
    // 没有音质信息也不能空着:权限才是用户更该知道的那半。
    assert_eq!(text, "试听");
    assert_eq!(color, TagColor::Warning);
}

#[test]
fn tab_glyphs_never_repeat() {
    // 四个页签四个形。撞了就等于把「歌单」和「收藏」画成同一个东西,图标白加。
    let mut seen = Vec::new();
    for tab in Tab::ALL {
        let kind = tab_glyph(tab);
        assert!(!seen.contains(&kind), "{tab:?} 的图形与前面的页签撞了");
        seen.push(kind);
        // 图形必须真的画得出来,否则导航项上就是一个空白块。
        assert!(!segs(kind).is_empty(), "{tab:?} 配的 {kind:?} 没有笔画");
    }
}

#[test]
fn every_glyph_parses_and_stays_in_the_box() {
    // 图标原文是抄来的字符串,抄漏一段、把 24 抄成 2.4,屏幕上只会「有点不对」,
    // 谁都说不清是哪枚。这里按变体逐条钉住:有登记、有笔画、坐标不出格。
    // 缓存按下标存放,所以「登记了两次」与「漏登记」都必须在这里暴露。
    let mut seen = vec![false; Glyph::ALL.len()];
    for kind in Glyph::ALL {
        let index = kind as usize;
        assert!(index < seen.len(), "{kind:?} 超出登记表范围");
        assert!(!seen[index], "{kind:?} 在 ALL_GLYPHS 里登记了两次");
        seen[index] = true;
        let strokes = segs(kind);
        assert!(!strokes.is_empty(), "{kind:?} 没解析出笔画:原文抄漏了?");
        for (x, y) in seg_points(strokes) {
            // 容 1 格:描边本身有粗细,端点贴边画是 Lucide 的常态。
            assert!(
                (-1.0..=25.0).contains(&x) && (-1.0..=25.0).contains(&y),
                "{kind:?} 出格了:({x}, {y})"
            );
        }
    }
    assert!(
        seen.iter().all(|&hit| hit),
        "有变体没进 ALL_GLYPHS,它会画成空白"
    );
}

/// 一节笔画占到的点。弧线只报端点 —— 圆心是隐式的,凸出去多少算不出来。
fn seg_points(strokes: &[Seg]) -> Vec<(f32, f32)> {
    strokes
        .iter()
        .flat_map(|seg| match *seg {
            Seg::Move(p) | Seg::Line(p) => vec![p],
            Seg::Quad { ctrl, to } => vec![ctrl, to],
            Seg::Cubic { c1, c2, to } => vec![c1, c2, to],
            Seg::Arc { to, .. } => vec![to],
            Seg::Close => Vec::new(),
        })
        .collect()
}

#[test]
fn implicit_lines_and_compact_numbers_split_right() {
    // Lucide 的原文大量使用两种省写:命令字母只写一次、后面的坐标对接着读;数字之间
    // 不加分隔符,靠负号和第二个小数点断词。这两条读错,整枚图标就会错位。
    // 「m18 14 4 4-4 4」取自 shuffle:起点之后两对都是相对直线。
    let mut out = Vec::new();
    parse_path("m18 14 4 4-4 4", &mut out);
    assert_eq!(
        out,
        vec![
            Seg::Move((18., 14.)),
            Seg::Line((22., 18.)),
            Seg::Line((18., 22.))
        ],
        "`m` 之后接着写的坐标对应当成相对直线,不是再来一次抬笔"
    );

    // 「M3 5h.01」取自 list:那三个点就是靠圆头把 0.01 长的线段渲染出来的。
    out.clear();
    parse_path("M3 5h.01", &mut out);
    assert_eq!(out, vec![Seg::Move((3., 5.)), Seg::Line((3.01, 5.))]);

    // 「z」要落成闭合,且它不消耗参数。
    out.clear();
    parse_path("M5 5l10 7z", &mut out);
    assert_eq!(
        out,
        vec![Seg::Move((5., 5.)), Seg::Line((15., 12.)), Seg::Close]
    );
}

#[test]
fn relative_arcs_and_flags_land_on_the_right_spot() {
    // 弧线的两个标志位只能写 0/1,常常紧贴着下一个数字,所以不能按普通数字读。
    // 这一串取自 repeat:绝对起点、相对竖线、相对弧、相对横线,四步的落点都得接着算对。
    let mut out = Vec::new();
    parse_path("M3 11v-1a4 4 0 0 1 4-4h14", &mut out);
    assert_eq!(
        out,
        vec![
            Seg::Move((3., 11.)),
            Seg::Line((3., 10.)),
            Seg::Arc {
                r: (4., 4.),
                rot: 0.,
                large: false,
                sweep: true,
                to: (7., 6.)
            },
            Seg::Line((21., 6.)),
        ],
        "弧线的参数读歪了,后面的横线就会从错误的地方起笔"
    );

    // 「a9 9 0 1 1-9.473-9.472」取自 moon:大弧 + 两个负数连着写。
    out.clear();
    parse_path("M20.985 12.486a9 9 0 1 1-9.473-9.472", &mut out);
    assert_eq!(out.len(), 2);
    let Seg::Arc {
        r,
        rot,
        large,
        sweep,
        to,
    } = out[1]
    else {
        panic!("第二笔该是一段弧: {out:?}")
    };
    assert_eq!((r, rot, large, sweep), ((9., 9.), 0., true, true));
    // 落点是相对位移加出来的,单精度下 20.985-9.473 就是不等于 11.512,只能容差比。
    assert!(
        (to.0 - 11.512).abs() < 0.001 && (to.1 - 3.014).abs() < 0.001,
        "{to:?}"
    );
}

#[test]
fn shorthand_elements_become_paths() {
    // 圆与圆角矩形是 Lucide 的简写元素:圆拆两瓣半弧,矩形四角各一段弧。
    // 读错的后果是「放大镜没有圈」「暂停键变成两根实心条」,屏幕上很显眼但很难倒查。
    let round = parse_svg(r#"<circle cx="12" cy="12" r="4"/>"#);
    assert_eq!(round.len(), 4, "抬笔 + 两瓣半弧 + 闭合");
    assert_eq!(round.first(), Some(&Seg::Move((16., 12.))));
    assert_eq!(round.last(), Some(&Seg::Close));

    let bar = parse_svg(r#"<rect x="5" y="3" width="5" height="18" rx="1"/>"#);
    assert_eq!(bar.len(), 10, "一个起点、四段直线、四段圆弧、收口");
    assert_eq!(
        bar.iter()
            .filter(|seg| matches!(seg, Seg::Arc { .. }))
            .count(),
        4
    );
    assert_eq!(bar.first(), Some(&Seg::Move((6., 3.))));
    // 属性名要按整词匹配:`width` 里含着 `x=`是假象,别把 18 当成 x 读进来。
    let sharp = parse_svg(r#"<rect x="8" y="8" width="14" height="14"/>"#);
    assert_eq!(sharp.first(), Some(&Seg::Move((8., 8.))));
    assert_eq!(sharp.len(), 5, "没写 rx 就是四条直线的矩形");
}

#[test]
fn pause_and_search_have_their_geometry() {
    // 这两枚一个靠 `<rect>` 一个靠 `<circle>`,是简写元素在界面上的实际落点。
    // 数量钉死:暂停是两根条,放大镜是一笔手柄加一个圈。
    let pause = segs(Glyph::Pause);
    assert_eq!(pause.iter().filter(|s| **s == Seg::Close).count(), 2);
    assert_eq!(
        pause.iter().filter(|s| matches!(s, Seg::Move(_))).count(),
        2,
        "暂停键应该是两个独立的圆角矩形"
    );

    let search = segs(Glyph::Search);
    assert!(
        search
            .iter()
            .any(|s| matches!(s, Seg::Arc { r, .. } if *r == (8., 8.))),
        "放大镜该有一个半径 8 的圈"
    );
    assert_eq!(search.first(), Some(&Seg::Move((21., 21.))));
}

#[test]
fn arc_radii_scale_without_the_box_origin() {
    // 两条换算必须分开:坐标得补盒子原点,半径这类长度不补。
    // 把它们混成一个换算的下场是:16px 的图标拿着几百像素的半径画弧,一笔甩满整屏。
    let origin = point(px(320.), px(180.));
    assert_eq!(place(origin, 2., (3., 4.)), point(px(326.), px(188.)));
    assert_eq!(span(2., (3., 4.)), point(px(6.), px(8.)));

    // 逐枚校实:半径换算完不该超出图标盒子,而坐标换算完就该落在盒子那里。
    let unit = 16. / 24.;
    for kind in Glyph::ALL {
        for seg in segs(kind) {
            if let Seg::Arc { r, .. } = *seg {
                let radius = span(unit, r);
                assert!(
                    radius.x.as_f32() <= 16. + 0.01 && radius.y.as_f32() <= 16. + 0.01,
                    "{kind:?} 的弧线半径缩放后成了 {:?},长过了盒子",
                    (radius.x.as_f32(), radius.y.as_f32()),
                );
            }
        }
    }
    assert!(
        place(origin, unit, (0., 0.)).x.as_f32() > 300.,
        "坐标不能丢了原点"
    );
}

#[test]
fn average_rgb_skips_transparent_pixels() {
    // 2x1:一个不透明的红 + 一个全透明。透明的不能进平均,否则一张黑底 alpha=0
    // 的图会把底色算成黑,渐变就成了「没取到色」的样子。
    let bytes = [255u8, 0, 0, 255, 0, 0, 0, 0];
    let (r, g, b) = average_rgb(&bytes, 2, 1).expect("有不透明像素就该报出颜色");
    assert!(r > 0.99 && g < 0.01 && b < 0.01, "{r}, {g}, {b}");
    assert!(
        average_rgb(&[0, 0, 0, 0, 0, 0, 0, 0], 2, 1).is_none(),
        "全透明报不出色"
    );
}

#[test]
fn average_rgb_never_reads_past_the_buffer() {
    // 尺寸与字节数对不上就 None,既不越界读到隔壁,也不凑出一个怪色。
    assert!(average_rgb(&[0u8; 3], 1, 1).is_none());
    assert!(average_rgb(&[0u8; 4], 0, 1).is_none());
    assert!(average_rgb(&[], 0, 0).is_none());
}

#[test]
fn average_rgb_stays_on_color_when_it_downsamples() {
    // 300x300 纯色图:取样点数被 `TINT_SAMPLES` 封顶,步长跳得再野也不该读到别的颜色。
    let bytes: Vec<u8> = [0u8, 180, 12, 255]
        .iter()
        .copied()
        .cycle()
        .take(300 * 300 * 4)
        .collect();
    let (r, g, b) = average_rgb(&bytes, 300, 300).expect("满画布不透明");
    assert!(r < 0.01, "r={r}");
    assert!((g - 180.0 / 255.0).abs() < 1e-3, "g={g}");
    assert!((b - 12.0 / 255.0).abs() < 1e-3, "b={b}");
}

#[test]
fn rgb_to_hsl_keeps_the_unit_gpui_wants() {
    // 色相归在 0..=1而不是 0..360:纯红 0、纯绿 1/3、纯蓝 2/3。当成角度直存会整页变灰。
    let (h, s, l) = rgb_to_hsl(1.0, 0.0, 0.0);
    assert!(h.abs() < 1e-4 && (s - 1.0).abs() < 1e-4 && (l - 0.5).abs() < 1e-4);
    let (h, ..) = rgb_to_hsl(0.0, 1.0, 0.0);
    assert!((h - 1.0 / 3.0).abs() < 1e-4, "h={h}");
    let (h, ..) = rgb_to_hsl(0.0, 0.0, 1.0);
    assert!((h - 2.0 / 3.0).abs() < 1e-4, "h={h}");
    // 三通道齐高就是灰:色相没有定义,饱和度必须归零,否则渐变会带出不存在的彩度。
    let (h, s, l) = rgb_to_hsl(0.5, 0.5, 0.5);
    assert!(h.abs() < 1e-6 && s.abs() < 1e-6 && (l - 0.5).abs() < 1e-4);
    // 红里偏品红(蓝高于绿)那段会算出负角,得加满一圈而不是留在数轴左边。
    let (h, ..) = rgb_to_hsl(1.0, 0.0, 0.5);
    assert!(h > 0.8 && h <= 1.0, "h={h}");
}

#[test]
fn page_colors_stay_readable_in_both_themes() {
    // 再艳的封面也得钉到能读白字 / 黑字的区间,并且上下真的分得出深浅。
    for rgb in [(1.0, 0.1, 0.1), (0.0, 0.0, 0.0), (0.9, 0.95, 0.2)] {
        let (top, bottom) = page_colors(rgb, true);
        assert!(
            top.l <= 0.28 && bottom.l < top.l && top.s <= 0.45,
            "深色不够暗: {rgb:?}"
        );
        assert!(top.l - bottom.l > 0.05, "深色没渐变: {rgb:?}");
        let (top, bottom) = page_colors(rgb, false);
        assert!(
            top.l >= 0.86 && bottom.l < top.l && top.s <= 0.30,
            "浅色不够亮: {rgb:?}"
        );
        assert!(top.l - bottom.l > 0.05, "浅色没渐变: {rgb:?}");
    }
}

fn frame(x: f32) -> WindowFrame {
    WindowFrame {
        x,
        y: 60.,
        width: 1180.,
        height: 760.,
        maximized: false,
    }
}

#[test]
fn geometry_waits_until_the_window_stops_moving() {
    let t0 = Instant::now();
    let mut settled = Settled::loaded(None);
    // 一路拖动:坐标每拍都在改,一次都不该写 —— 设置文件是整份重写的。
    for step in 0..20i64 {
        let at = t0 + Duration::from_millis(16 * step as u64);
        let seen = settled.note(frame(100. + 12. * step as f32), at, GEOMETRY_QUIET);
        assert_eq!(seen, None, "还在动就写盘: {at:?}");
    }
    // 手停了,但静期还没过:继续等。
    let last = frame(100. + 12. * 19.);
    let early = t0 + Duration::from_millis(1000);
    assert_eq!(settled.note(last, early, GEOMETRY_QUIET), None);
    // 静够了才落一次。
    let late = t0 + Duration::from_millis(1900);
    assert_eq!(settled.note(last, late, GEOMETRY_QUIET), Some(last));
    // 写完之后窗口没再动,就不该有第二回 —— 否则每 120ms 重贴一次同一个值。
    let later = t0 + Duration::from_millis(4000);
    assert_eq!(settled.note(last, later, GEOMETRY_QUIET), None);
}

#[test]
fn geometry_read_from_the_file_is_not_written_back() {
    let t0 = Instant::now();
    let saved = frame(320.);
    // 开场量到的就是文件里那一个方框:这一份不必重写一遍。
    let mut settled = Settled::loaded(Some(saved));
    for step in 0..6i64 {
        let at = t0 + Duration::from_millis(2000 * step as u64);
        assert_eq!(
            settled.note(saved, at, GEOMETRY_QUIET),
            None,
            "没改过也写: {at:?}"
        );
    }
    // 真挪了窝才认账:第一拍仍在静期内,第二拍才落。
    let moved = frame(900.);
    let first = t0 + Duration::from_millis(12000);
    assert_eq!(settled.note(moved, first, GEOMETRY_QUIET), None);
    let second = first + GEOMETRY_QUIET;
    assert_eq!(settled.note(moved, second, GEOMETRY_QUIET), Some(moved));
}

/// 字号与圆角的换算系数。默认档必须恰好是 1 —— 那是「没设置过的人画面不该挪」
/// 唯一的保证;而拿不到一个合理的令牌值时也只能退回 1,不能把整屏算成 NaN。
#[test]
fn the_two_factors_default_to_one_and_refuse_a_broken_token() {
    assert_eq!(
        font_factor(DEFAULT_FONT_SIZE),
        1.0,
        "默认档上不该有任何缩放"
    );
    assert_eq!(radius_factor(DEFAULT_RADIUS), 1.0, "标准档上不该有任何缩放");
    // 四档字号单调递增,系数也得单调递增:亮着哪一档,画面就该是那一档的大小。
    let mut last = 0.0;
    for size in FONT_STEPS {
        let factor = font_factor(size);
        assert!(factor > last, "{size} 的系数没超过上一档");
        last = factor;
    }
    // 直角档是真直角:系数归 0,界面上每一个圆角都会被压成 0。
    assert_eq!(radius_factor(Radius::Square.base()), 0.0);
    // 而最柔和那一档确实比标准档大,否则四档只是四个名字。
    assert!(radius_factor(Radius::Soft.base()) > 1.0);
    // 字号那边 0 算坏值:一个 0 号字的界面等于没有界面,该退回默认档。
    assert_eq!(font_factor(0.0), 1.0);
    for junk in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert_eq!(font_factor(junk), 1.0);
        assert_eq!(radius_factor(junk), 1.0);
    }
}

/// 关闭那一排:三档各出现一次,第一格永远是「每次都问」,没托盘时只掉「收进托盘」那一格。
/// 下标是 `Segmented` 直接拿来用的,顺序错了就会把「退出」办成「收起」。
#[test]
fn the_close_row_list_keeps_ask_first_and_drops_the_unreachable_one() {
    assert_eq!(CLOSES.len(), 3);
    assert_eq!(CLOSES[0].0, CloseAction::Ask, "兜底亮的必须是「每次都问」");
    for action in [CloseAction::Ask, CloseAction::Stow, CloseAction::Quit] {
        let hits = CLOSES.iter().filter(|(got, _)| *got == action).count();
        assert_eq!(hits, 1, "{action:?} 在那一排里出现了 {hits} 次");
    }
    // 文案不能是空的:空串会在 `Segmented` 上画出一格按得动却看不见的空白。
    assert!(CLOSES.iter().all(|(_, label)| !label.is_empty()));
    // 没有托盘:那一档不给,剩下两档顺序不变。
    let no_tray = close_rows(false);
    assert_eq!(no_tray.len(), 2);
    assert!(
        !no_tray
            .iter()
            .any(|(action, _)| *action == CloseAction::Stow)
    );
    assert_eq!(no_tray[0].0, CloseAction::Ask);
    assert_eq!(no_tray[1].0, CloseAction::Quit);
    // 有托盘:三档全给,与 CLOSES 同序。
    let with_tray = close_rows(true);
    assert_eq!(with_tray.len(), 3);
    assert_eq!(with_tray[1].0, CloseAction::Stow);
}
