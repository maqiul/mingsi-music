//! 封面:首字、底色、占位块与图片块。
//!
//! 没有专辑图就拿标题第一个字顶着色块,列表、抽屉、播放页三处共用同一套画法,
//! 所以同首歌在不同地方看上去一定是同一张脸。小封面的圆角走 [`super::RAD_COVER`]
//! 那个统一刻度,不再按尺寸比例现算 —— 否则一大一小两处会各自圆成不同的样子。
//! 递进来的都是基准值,画之前一律过一道 `rad()`,圆角那一档才能连封面一起管到。

use gpui::{
    AnyElement, App, FontWeight, Hsla, ImgResourceLoader, IntoElement, ObjectFit, ParentElement,
    Resource, Styled, StyledImage, Window, div, img, px,
};
use gpui_widgets::theme;

use super::Shell;
use super::account::image_error_kind;
use super::{RAD_COVER, rad};

/// 封面上的首字。没有专辑图,就拿标题第一个字当图 —— 中文标题这样最认得出。
/// 空标题也要有东西撑着色块,不至于是一块纯色。
pub fn cover_mark(title: &str) -> String {
    title
        .trim()
        .chars()
        .next()
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_else(|| "曲".to_string())
}

/// 封面色块的底色:按序号取分类板的一色,压到两成不透明度。
/// 用色板而不是随机数,同一列表每次打开长得一样;色板本身明暗自适应,切深浅不用另写一套。
pub fn cover_tint(index: usize) -> Hsla {
    Hsla {
        a: 0.18,
        ..theme::chart_color(index)
    }
}

/// 封面色块上的字色:同一个色的实心版。
pub fn cover_ink(index: usize) -> Hsla {
    theme::chart_color(index)
}

/// 没有图片时的占位块。远程图片加载失败也回到这里,不能留一个空洞。
/// 圆角由调用方给:播放页那块要的是卡片档的大圆角,列表里那种小方块可撑不起一张图。
pub(super) fn cover_placeholder(index: usize, size: f32, radius: f32, mark: String) -> AnyElement {
    div()
        .w(px(size))
        .h(px(size))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(rad(radius))
        .bg(cover_tint(index))
        .text_color(cover_ink(index))
        .text_size(px(size * 0.38))
        .font_weight(FontWeight::SEMIBOLD)
        .child(mark)
        .into_any_element()
}
impl Shell {
    /// 封面:有远端地址就交给 GPUI 图片缓存加载,加载中或失败都回退到首字占位块。
    /// 半径统一取 [`RAD_COVER`]:四十几像素的方块,圆 8 和圆「尺寸的 16%」看不出差别,
    /// 但一个写在刻度里、一个藏在算式里,后者会跟着尺寸各处长歪。
    pub(super) fn cover(
        &self,
        index: usize,
        size: f32,
        mark: String,
        url: Option<&str>,
        key: &str,
    ) -> AnyElement {
        self.cover_shape(index, size, RAD_COVER, mark, url, key)
    }

    /// 同上,但圆角半径自己给。播放页的大封面要的是卡片那一档的圆角,列表那枚 8 的
    /// 半径放大到三百多像素就成了一个方块的四个尖角。
    pub(super) fn cover_shape(
        &self,
        index: usize,
        size: f32,
        radius: f32,
        mark: String,
        url: Option<&str>,
        key: &str,
    ) -> AnyElement {
        let Some(url) = url.map(str::trim).filter(|url| !url.is_empty()) else {
            return cover_placeholder(index, size, radius, mark);
        };
        let resource = Resource::Uri(url.to_string().into());
        let seen_errors = self.cover_errors.clone();
        let host = self.host.clone();
        let source_id = self.state.source.clone();
        let key = key.to_string();
        let loading_mark = mark.clone();
        let fallback_mark = mark;
        let image = img(move |window: &mut Window, cx: &mut App| {
            let result = window.use_asset::<ImgResourceLoader>(&resource, cx);
            if let Some(Err(error)) = &result {
                let kind = image_error_kind(error);
                let fresh = seen_errors
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert((source_id.clone(), key.clone(), kind.clone()));
                if fresh {
                    host.record_cover_error(&source_id, &key, &kind);
                }
            }
            result
        })
        .object_fit(ObjectFit::Cover)
        .size_full()
        .rounded(rad(radius))
        .with_loading(move || cover_placeholder(index, size, radius, loading_mark.clone()))
        .with_fallback(move || cover_placeholder(index, size, radius, fallback_mark.clone()));
        div()
            .w(px(size))
            .h(px(size))
            .flex_none()
            .rounded(rad(radius))
            .overflow_hidden()
            .child(image)
            .into_any_element()
    }
}
