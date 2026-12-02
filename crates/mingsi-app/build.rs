//! 构建期把应用图标编进可执行文件。
//!
//! Windows 上 gpui 注册窗口类时用 `LoadImageW(模块, 资源 id 1, IMAGE_ICON)` 取图标,
//! 也就是「exe 里第一个图标资源」。`rc.exe` 只吃 `.ico`,所以这里把标记缩放出各档尺寸、
//! 编成 `.ico`,再交给 `embed-resource` 调 `rc.exe` 链接进去。其他平台没有资源文件这回事,
//! 那一段跳过;但各档 PNG 仍然会落进 `OUT_DIR`,因为 Linux 的桌面图标与 macOS 的 `.icns`
//! 得从那里取。
//!
//! 图标不再来自一张位图素材,而是**照着侧栏那颗标记的几何画出来**:品牌红圆角方块 +
//! 三根不等高的白色圆头竖条。好处有两条 —— 应用内的小标记与任务栏的大图标是同一个造型,
//! 不会各画各的慢慢跑偏;产出也完全确定,同样的代码每次画出同一张图,不需要谁再手工处理底图。
//! 那组比例与 `src/ui/chrome.rs` 里的 `wave_bar` 一一对应,改一边得同步另一边。

use image::Rgba;
use std::path::{Path, PathBuf};

/// 资源管理器、任务栏、标题栏各自会从里头挑一档。给足中间尺寸,免得系统硬缩。
const SIZES: [u32; 10] = [16, 20, 24, 32, 40, 48, 64, 96, 128, 256];
/// 画稿分辨率。小尺寸全靠从这一张缩下去,所以取一个能把圆角喂饱的数。
const BASE: u32 = 1024;
/// 方块边长占画布的比例。留一圈透明边,贴到任务栏上才不会顶格。
const SIDE: f32 = 0.78;
/// 托盘那一档的边长。系统通知区的格子普遍是 16–24 物理像素,取 32 是给高分屏留余地;
/// 而图标外圈本来就有透明边,缩下去不会糊成一团。
const TRAY_PX: u32 = 32;
/// 方块圆角占边长的比例。
const CORNER: f32 = 0.22;
/// 三根竖条的高,占边长。中间那根最高,读出来是一段声波,而不是一排等高的栅栏。
const BAR_HEIGHTS: [f32; 3] = [0.32, 0.54, 0.39];
/// 竖条宽与相邻间隙,都占边长。三根加两个间隙 = 0.465 倍边长,在方块里松松地居中。
const BAR_W: f32 = 0.105;
const BAR_GAP: f32 = 0.075;
/// 品牌红,与 `appearance::BRAND`(0xc20c0c)同一个色。构建脚本是另一个编译单元,
/// 拿不到 crate 里的常量,所以这里手抄一份 —— 改了那边得同步这边。
const BRAND: [u8; 3] = [0xC2, 0x0C, 0x0C];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR 一定存在"));
    let base = render(BASE);

    // 各档 PNG 三平台都落盘:打包脚本拿它们去填 Linux 的桌面图标与 macOS 的 .icns,
    // 而这两处都不走 Windows 那套资源文件。
    let mut png_sizes: Vec<u32> = SIZES.to_vec();
    png_sizes.extend([512, BASE]);
    for size in png_sizes {
        scale(&base, size)
            .save(out.join(format!("mingsi-{size}.png")))
            .expect("写 PNG 失败");
    }

    // 托盘图标吃的是原始 RGBA(不是 PNG、也不是 .ico),而三平台都要它,
    // 所以同样写在 windows 分支之前。尺寸钉在文件名里,`src/tray.rs` 那边同步认它。
    let tray = scale(&base, TRAY_PX);
    std::fs::write(
        out.join(format!("mingsi-tray-{TRAY_PX}.rgba")),
        tray.as_raw(),
    )
    .expect("写托盘图标失败");

    // 非 Windows 没有资源文件这回事;交叉编译到别的平台时也不该硬要 rc.exe。
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let ico = out.join("mingsi.ico");
    write_ico(&base, &ico);

    let rc = out.join("mingsi.rc");
    // .rc 里的字符串按反斜杠转义,路径必须换成正斜杠,否则 `\U` 之类会被当成转义序列。
    let path = ico.display().to_string().replace('\\', "/");
    std::fs::write(&rc, format!("1 ICON \"{path}\"\n")).expect("写 .rc 失败");
    // 图标本身是装饰性的,但这里宁可硬失败:构建产物丢了图标在运行时很难发现,
    // 而 `NotAttempted` 意味着环境里根本没有 rc.exe,越早说越好。
    embed_resource::compile(&rc, embed_resource::NONE)
        .manifest_required()
        .expect("rc.exe 编译资源失败");
}

/// 画一帧:透明底上一块品牌红圆角方块,上面三根白色圆头竖条。
///
/// 每个像素取 4x4 次采样算覆盖率,所以斜边与圆角都是渐变的半透明边缘,而不是一刀切的
/// 锯齿 —— 缩到 16 那一档时,形状全靠这些边缘撑住。
fn render(size: u32) -> image::RgbaImage {
    let s = size as f32;
    let side = s * SIDE;
    let square = Rect::new((s - side) / 2.0, (s - side) / 2.0, side, side);
    let bar_w = side * BAR_W;
    let gap = side * BAR_GAP;
    let left = (s - (bar_w * 3.0 + gap * 2.0)) / 2.0;
    let mid = s / 2.0;

    let mut out = image::RgbaImage::from_pixel(size, size, Rgba([0, 0, 0, 0]));
    for y in 0..size {
        for x in 0..size {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let cover = coverage(px, py, square, side * CORNER);
            if cover == 0.0 {
                continue;
            }
            let mut rgb = BRAND;
            for (ix, ratio) in BAR_HEIGHTS.iter().enumerate() {
                let h = side * ratio;
                let bar = Rect::new(left + ix as f32 * (bar_w + gap), mid - h / 2.0, bar_w, h);
                let hit = coverage(px, py, bar, bar_w / 2.0);
                if hit > 0.0 {
                    // 白条压在红底上:按覆盖率混色,条自己的边缘也就跟着软了。
                    for v in &mut rgb {
                        *v = mix(*v, 0xFF, hit);
                    }
                }
            }
            out.put_pixel(
                x,
                y,
                Rgba([rgb[0], rgb[1], rgb[2], (cover * 255.0 + 0.5) as u8]),
            );
        }
    }
    out
}

/// 一个轴对齐矩形,用左上角与尺寸表示。
#[derive(Clone, Copy)]
struct Rect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Rect {
    fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
}

/// 一个像素落在圆角矩形里的比例。四个子采样点算一次,边缘就软了。
fn coverage(px: f32, py: f32, rect: Rect, radius: f32) -> f32 {
    const STEPS: f32 = 4.0;
    let mut hits = 0u32;
    for i in 0..STEPS as u32 {
        for j in 0..STEPS as u32 {
            let sx = px + (i as f32 + 0.5) / STEPS - 0.5;
            let sy = py + (j as f32 + 0.5) / STEPS - 0.5;
            if inside(sx, sy, rect, radius) {
                hits += 1;
            }
        }
    }
    hits as f32 / (STEPS * STEPS)
}

/// 点在不不在圆角矩形里。四角那一圈按一个圆来判,剩下的就是直边。
fn inside(x: f32, y: f32, rect: Rect, radius: f32) -> bool {
    let (hw, hh) = (rect.w / 2.0, rect.h / 2.0);
    let r = radius.min(hw).min(hh);
    let dx = (x - (rect.x + hw)).abs() - hw + r;
    let dy = (y - (rect.y + hh)).abs() - hh + r;
    dx.max(0.0).hypot(dy.max(0.0)) <= r
}

/// 按覆盖率把两个通道值混一下,四舍五入而不是截断 —— 截断会让边缘整体暗一档。
fn mix(from: u8, to: u8, t: f32) -> u8 {
    (from as f32 * (1.0 - t) + to as f32 * t + 0.5) as u8
}

fn write_ico(base: &image::RgbaImage, path: &Path) {
    let mut frames = Vec::with_capacity(SIZES.len());
    for size in SIZES {
        let scaled = scale(base, size);
        frames.push(
            image::codecs::ico::IcoFrame::as_png(
                scaled.as_raw(),
                size,
                size,
                image::ExtendedColorType::Rgba8,
            )
            .expect("ico 帧编码失败"),
        );
    }
    let file = std::io::BufWriter::new(std::fs::File::create(path).expect("建 .ico 失败"));
    image::codecs::ico::IcoEncoder::new(file)
        .encode_images(&frames)
        .expect("写 .ico 失败");
}

/// 缩一档。`image` 的缩放是逐通道插值、不看 alpha,而透明像素的 rgb 是 0,
/// 直接缩会在边缘拉出一圈黑边 —— 先按 alpha 预乘,缩完再还原。
fn scale(src: &image::RgbaImage, size: u32) -> image::RgbaImage {
    let mut premul = src.clone();
    for p in premul.pixels_mut() {
        let a = u32::from(p[3]);
        for c in 0..3 {
            p[c] = ((u32::from(p[c]) * a + 127) / 255) as u8;
        }
    }
    let mut scaled =
        image::imageops::resize(&premul, size, size, image::imageops::FilterType::Triangle);
    for p in scaled.pixels_mut() {
        let a = u32::from(p[3]);
        if a == 0 {
            continue;
        }
        for c in 0..3 {
            p[c] = ((u32::from(p[c]) * 255 + a / 2) / a).min(255) as u8;
        }
    }
    scaled
}
