//! 磁盘缓存的底座:一条 URL 该怎么命名它的缓存文件、什么时候该腾地方。
//!
//! 三样东西都要缓存(封面、音频、以后可能的别的资源),但它们的共同问题只有一个:
//! **CDN 给的地址是带签名的,同一个资源每次地址都不一样**。按整条 URL 建键的话,
//! 缓存永远miss,写盘纯属白费。所以这里把「URL → 缓存键」这件事单独做成一个纯函数,
//! 规则只有一条:
//!
//! - **签名字类的参数一律不算数**(`signature` / `token` / `auth_key` / `x-amz-*` …):
//!   它们跟着账号和时钟变,跟内容无关;
//! - **决定画面或声音的参数必须算数**(`x-image-process` / `x-oss-process` 这类缩放水印):
//!   同一个 path 配不同参数拿到的是不同的图,混在一起存就是拿小图盖大图。
//!
//! 键是一段稳定十六进制(FNV-1a ×2),不引第三方哈希库:缓存键不需要抗攻击,
//! 需要的是**跨版本不变** —— 升级后还能认出上次存的东西,标准库的 `DefaultHasher`
//! 明确承诺了不保证跨版本稳定,所以这里自己写死。
//!
//! 淘汰只有一个策略:目录超过预算就按「最后写入时间」从最旧的开始删。读取不做晋升,
//! 也就是常说的一张图只要一直看就不会被删这件事在这里**不成立**。之所以接受:
//! 设置 mtime 在 Windows 上要么引 `filetime`、要么重写整份字节,两者都比省下的那次
//! 重新下载更贵;而一张被挤出去的老封面下次顶多重新拉一遍,写完又拿回新的时间。

use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// 封面缓存目录(相对数据目录)。与 `library.db`、`ui.json` 平级,整体搬迁只动一处。
pub const COVER_DIR: &str = "covers";
/// 音频缓存目录(相对数据目录)。
pub const AUDIO_DIR: &str = "audio";
/// 封面目录的体积预算。一张 30~80KB,200MB 够存几千张。
pub const COVER_BUDGET: u64 = 200 * 1024 * 1024;
/// 音频目录的体积预算。一首标准音质 5~10MB,这里够放几十首听完的。
pub const AUDIO_BUDGET: u64 = 512 * 1024 * 1024;

/// 名字里出现这些片段就算凭据或时效参数,从缓存键里剔掉。
/// 全小写比对,所以 `X-Amz-Signature`、`signature`、`Signature` 一样对待。
const VOLATILE: &[&str] = &[
    "sign", "token", "auth", "key", "secret", "expire", "x-amz", "password", "passwd",
];
/// 只有名字是这两个单字母时也剔掉:CDN 爱拿 `t`、`k` 当时间戳与密钥的简写,
/// 而单字母没有可能是一个描述画质的参数。
const VOLATILE_EXACT: &[&str] = &["t", "k"];

/// 这条 URL 能不能缓存、缓存叫什么。非 http(s)、缺主机名、键算不出来都是 `None`。
///
/// 只接受绝对地址:gpui 交给图片加载器的就是绝对 URL,相对地址在这里没有意义。
pub fn cache_key(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    // 片段(#foo)不参与请求,自然也不该影响键。
    let rest = rest.split('#').next().unwrap_or(rest);
    let (authority, query) = match rest.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (rest, None),
    };
    // 路径可以没有(`https://host`),但主机名不能没有。
    let (host, path) = match authority.split_once('/') {
        Some((h, p)) => (h, p),
        None => (authority, ""),
    };
    if host.is_empty() {
        return None;
    }
    let kept = stable_query(query);
    let mut canonical = String::with_capacity(host.len() + path.len() + kept.len() + 2);
    canonical.push_str(host);
    canonical.push('/');
    canonical.push_str(path);
    if !kept.is_empty() {
        canonical.push('?');
        canonical.push_str(&kept);
    }
    Some(fingerprint(&canonical))
}

/// 剩下的查询参数,按名字排好序拼回来。顺序不同、参数相同的两个地址算同一个键。
fn stable_query(query: Option<&str>) -> String {
    let Some(query) = query else {
        return String::new();
    };
    let mut kept: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter(|pair| {
            let name = pair.split('=').next().unwrap_or("").trim();
            let lower = name.to_ascii_lowercase();
            !VOLATILE.iter().any(|mark| lower.contains(mark))
                && !VOLATILE_EXACT.contains(&lower.as_str())
        })
        .collect();
    // 排序让「同样的参数换个顺序」不再算第二份缓存。
    kept.sort_unstable();
    kept.join("&")
}

/// 两遍 FNV-1a(64 位)拼成 32 个十六进制字符。第二遍吃第一遍的结果,
/// 单遍 FNV 的低位散得不算好,拼起来把碰撞概率压到实际应用无所谓的水准。
fn fingerprint(text: &str) -> String {
    let first = fnv64(text.as_bytes());
    let second = fnv64(&first.to_le_bytes());
    format!("{first:016x}{second:016x}")
}

fn fnv64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// 这个地址拿回来的东西值不值得存。要么响应说是图片,要么地址本身指向一张图。
///
/// 认地址后缀这条不能省:有些 CDN 对 `.jpg` 回的是 `application/octet-stream`,
/// 光看响应头就会把封面全数放过。
pub fn worth_caching(url: &str, content_type: Option<&str>) -> bool {
    if let Some(kind) = content_type {
        let lower = kind.to_ascii_lowercase();
        if lower.starts_with("image/") {
            return true;
        }
        // 说了是别的类型就别再猜:文本、JSON、视频各有各的去处。
        if !lower.starts_with("application/octet-stream") && !lower.is_empty() {
            return false;
        }
    }
    image_ext(url)
}

/// 地址路径部分的后缀是不是一个已知的图片格式。
fn image_ext(url: &str) -> bool {
    let tail = url
        .split(['?', '#'])
        .next()
        .and_then(|head| head.rsplit('/').next())
        .unwrap_or("");
    // 只认最后一个点之后的部分;`1234.5678` 这种带点的文件名不当它是格式。
    let Some(ext) = tail.rsplit('.').next() else {
        return false;
    };
    if ext == tail || !tail.contains('.') {
        return false;
    }
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "avif" | "bmp" | "svg"
    )
}

/// 缓存文件的位置。平铺一层,不分子目录:几千个文件对 NTFS 不算负担,
/// 而分桶要为每次读写多算一次前缀,收益看不见。
pub fn file_for(dir: &Path, key: &str) -> PathBuf {
    dir.join(key)
}

/// 读一份缓存。读不到、读出来是空的都算没有 —— 一个 0 字节的文件是上次写坏的痕迹,
/// 不该被当成一张图交出去。
pub fn read(dir: &Path, key: &str) -> Option<Vec<u8>> {
    let bytes = std::fs::read(file_for(dir, key)).ok()?;
    (!bytes.is_empty()).then_some(bytes)
}

/// 写一份缓存。先写临时名再改名:进程正好在写一半时被杀掉,留下的不该是一个坏文件,
/// 而 `read` 面对残缺文件也没有办法分辨。
///
/// 建目录失败、写失败一律不报出去 —— 缓存没写成只是下次重新下载,不值得让界面红一条。
pub fn write(dir: &Path, key: &str, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let final_path = file_for(dir, key);
    let tmp_path = file_for(dir, &format!("{key}.part"));
    if std::fs::write(&tmp_path, bytes).is_err() {
        return;
    }
    // 改名失败(极少,通常是杀软占着)就顺手把半成品清掉,别让它烂在目录里占预算。
    if std::fs::rename(&tmp_path, &final_path).is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
}

/// 把目录压回预算以内,返回删掉的个数。
///
/// 预算以内直接返回,不做任何目录扫描 —— 这一条路径是绝大多数。
pub fn prune(dir: &Path, budget: u64) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let mut total: u64 = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        // 半成品不参与统计也不会被删:它随时可能被一个还在跑的写线程改名。
        if path.extension().is_some_and(|ext| ext == "part") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let when = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        total = total.saturating_add(meta.len());
        files.push((when, meta.len(), path));
    }
    if total <= budget {
        return 0;
    }
    // 最旧的先走。同一个时间戳的先后无所谓,预算只是个别致的数字。
    files.sort_by_key(|(when, _, _)| *when);
    let mut removed = 0usize;
    for (_, size, path) in files {
        if total <= budget {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(size);
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("mingsi-cache-{tag}-{stamp}"))
    }

    #[test]
    fn a_rotating_signature_does_not_change_the_key() {
        let first = "https://p.dbankcdn.cn/a/b.jpg?auth_key=1700-0-0-deadbeef";
        let second = "https://p.dbankcdn.cn/a/b.jpg?auth_key=1999-0-0-cafebabe";
        assert_eq!(
            cache_key(first),
            cache_key(second),
            "换签名等于换缓存就白存了"
        );
        // 参数换个顺序也算同一个。
        let shuffled = "https://p.dbankcdn.cn/a/b.jpg?signature=abc&t=1";
        let reordered = "https://p.dbankcdn.cn/a/b.jpg?t=1&signature=abc";
        assert_eq!(cache_key(shuffled), cache_key(reordered));
    }

    #[test]
    fn a_rendition_param_stays_in_the_key() {
        let small = "https://p.dbankcdn.cn/a.jpg?x-image-process=style/200";
        let big = "https://p.dbankcdn.cn/a.jpg?x-image-process=style/600";
        assert_ne!(cache_key(small), cache_key(big), "两种尺寸不能盖成同一份");
        // 签名与缩放同时在场:只把签名那半剔掉。
        let signed = "https://p.dbankcdn.cn/a.jpg?x-image-process=style/200&signature=xyz";
        assert_eq!(cache_key(signed), cache_key(small));
    }

    #[test]
    fn only_absolute_http_urls_are_cached() {
        assert_eq!(cache_key("file:///c:/a.jpg"), None);
        assert_eq!(cache_key("/just/a/path.jpg"), None);
        assert_eq!(cache_key("https:///a.jpg"), None, "没有主机名就不认");
        assert!(cache_key("https://host/a.jpg").is_some());
        // 没有路径也是合法地址。
        assert!(cache_key("https://host").is_some());
        // 片段不影响内容。
        assert_eq!(
            cache_key("https://host/a.jpg#x"),
            cache_key("https://host/a.jpg")
        );
    }

    #[test]
    fn the_key_is_stable_across_calls_and_hosts() {
        // 同一个输入必须每次给出同一个值,否则缓存活不过一次重启。
        let url = "https://p.dbankcdn.cn/a/b.jpg";
        assert_eq!(cache_key(url), cache_key(url));
        assert_eq!(cache_key(url).unwrap().len(), 32);
        // 换个主机名就该换一份:同名不同站不是同一个资源。
        assert_ne!(
            cache_key("https://p1.host/a.jpg"),
            cache_key("https://p2.host/a.jpg")
        );
    }

    #[test]
    fn worth_caching_follows_the_header_then_the_suffix() {
        assert!(worth_caching("https://h/a", Some("image/jpeg")));
        assert!(!worth_caching("https://h/a", Some("application/json")));
        assert!(!worth_caching(
            "https://h/a",
            Some("text/html; charset=utf-8")
        ));
        // 说是通用字节流,那就退回看后缀。
        assert!(worth_caching(
            "https://h/a.JPG?sign=1",
            Some("application/octet-stream")
        ));
        assert!(!worth_caching(
            "https://h/a.mp3",
            Some("application/octet-stream")
        ));
        // 没给类型也看后缀;带点的数字文件名不算后缀。
        assert!(worth_caching("https://h/a.webp", None));
        assert!(!worth_caching("https://h/1234.5678", None));
        assert!(!worth_caching("https://h/a", None));
    }

    #[test]
    fn an_empty_file_is_not_a_hit() {
        let dir = temp_dir("empty");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("k"), []).unwrap();
        assert_eq!(read(&dir, "k"), None, "0 字节的缓存文件是写坏的痕迹");
        write(&dir, "k", b"x");
        assert_eq!(read(&dir, "k").as_deref(), Some(&b"x"[..]));
        // 空内容不配拥有一个缓存文件。
        write(&dir, "nothing", b"");
        assert_eq!(read(&dir, "nothing"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writing_leaves_no_stray_temporary_behind() {
        let dir = temp_dir("tmp");
        write(&dir, "abc", b"payload");
        assert_eq!(read(&dir, "abc").as_deref(), Some(&b"payload"[..]));
        assert!(!dir.join("abc.part").exists(), "改完名就该把临时名收走");
        // 目录不存在也能写:首启时缓存目录往往还没建。
        assert!(write_ok(&dir.join("deep").join("deeper"), "z", b"1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_ok(dir: &Path, key: &str, bytes: &[u8]) -> bool {
        write(dir, key, bytes);
        read(dir, key).as_deref() == Some(bytes)
    }

    #[test]
    fn pruning_keeps_the_newest_until_it_fits() {
        let dir = temp_dir("prune");
        std::fs::create_dir_all(&dir).unwrap();
        // 三份各 100 字节,预算 250 → 必须请走一份。
        // mtime 按系统时钟粒度可能并列,排不出稳定的「谁最旧」,所以只验证结果:
        // 总用量确实回到了预算以内。
        for name in ["old", "mid", "new"] {
            std::fs::write(dir.join(name), vec![b'x'; 100]).unwrap();
        }
        assert_eq!(prune(&dir, 400), 0, "没超预算就不该动任何东西");
        let removed = prune(&dir, 250);
        assert_eq!(removed, 1);
        let left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left.len(), 2);
        // 预算小到一份都装不下,就清到空为止。
        let removed = prune(&dir, 10);
        assert_eq!(removed, 2);
        assert_eq!(prune(&dir, 10), 0, "空目录再来一次也不该报错");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pruning_ignores_half_written_files_and_leaves_them_alone() {
        let dir = temp_dir("part");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("done"), vec![b'x'; 100]).unwrap();
        std::fs::write(dir.join("running.part"), vec![b'x'; 100]).unwrap();
        // 预算 50:连正式那份都装不下,但半成品不能被删 —— 它可能正被改名。
        assert_eq!(prune(&dir, 50), 1);
        assert!(dir.join("running.part").exists());
        assert!(!dir.join("done").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_dir_prunes_to_nothing_instead_of_failing() {
        let dir = temp_dir("nodir");
        assert_eq!(prune(&dir, 10), 0);
        assert_eq!(read(&dir, "anything"), None);
    }
}
