//! 真实音频后端:rodio 出声 + 边下边播。
//!
//! 分层照搬成熟播放器的做法,核心是**一条铁律:输出回调里绝不做网络**。
//! rodio 是在 cpal 的输出回调里直接拉样本的,那里阻塞多久,声音就卡多久、爆音就来多久。
//! 所以样本不从网络来,而从一个内存环 [`Ring`] 来:
//!
//! - [`ChunkReader`] —— 按需取字节的 `Read + Seek`。`seek` 只挪一个游标,**不发请求、不重连**;
//!   真正的 `Range` 请求推迟到下一次 `read` 落到缓存块之外,而那只发生在解码线程上,阻塞无害。
//! - [`run_track`] —— 每首一条解码线程:建解码器 → 造 [`RingSource`] 交给 rodio → 循环「取一帧、
//!   灌进环、顺手收 seek 指令」。网络慢最多让环见底,不会把回调拖下水。
//! - [`RingSource`] —— 交给 rodio 的那个 source。环里有帧就发真帧,没有就发一帧静音**并且不推进
//!   播放位置** —— 位置跟着真正听见的样本走,这是进度条不胡跳的前提。
//! - [`RodioSink`] —— 把上面收成 [`AudioSink`] 的形状。内部仍持一个 [`ClockSink`] 当影子时钟:
//!   设备开不出、格式解不了、下载彻底断流时退回墙钟,「有进度没声音」这个降级行为与接 rodio
//!   之前一模一样,不会把界面冻在 0:00。
//!
//! 拖动进度条因此变成一件便宜事:[`Shared::request_seek`] 往一个容量为 1 的槽里投目标,
//! 投不进就说明后面还有更新的会盖上来,直接丢掉。一百帧拖动最多落地一两次 seek,
//! 引擎工作线程一次都不会被阻塞。
//!
//! 带签名的播放地址只在这条链路里内存传递,既不落库也不打进日志。落盘的音频文件按
//! 「去掉签名参数后的指纹」命名,地址本身不留痕。

use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::num::NonZero;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded};
use mingsi_player::{AudioSink, SinkState, StreamTarget};
use rodio::Sample;
use rodio::source::Source;
use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Player, SampleRate};

use crate::cache;
use crate::sink::ClockSink;

/// 一次 `Range` 拉多少字节。512KB ≈ 320kbps mp3 的 13 秒,足够解码线程慢吞吞地回源。
const CHUNK: u64 = 512 * 1024;
/// 样本环容量(帧)。65536 帧 ≈ 44.1kHz 下 1.5 秒:解码线程哪怕回源卡了一秒也不至于见底。
const RING_FRAMES: usize = 65536;
/// 一轮最多往环里灌多少帧。分小批是为了及时响应 seek 与取消 —— 一批的耗时约等于几十次网络读。
const FILL_BATCH: usize = 2048;
/// 解码循环的轮询步长:环满时靠它等出空间,同时保证 seek 与取消最多等这么久而已。
const FILL_TICK: Duration = Duration::from_millis(5);
/// 最多能容忍的声道数。静音补齐用的定长数组按它开,真实音频没有超过 8 的。
const MAX_CH: usize = 8;
/// 单次 HTTP 读的 socket 超时(毫秒):健康流永远撞不到,专门用来兜住挂死的 CDN。
const SOCKET_TIMEOUT_MS: u64 = 20_000;
/// 服务端不认 `Range` 时能兜住的整曲上限。再大就说明这不是首歌,直接放弃。
const MAX_BODY: u64 = 96 * 1024 * 1024;
/// 拉一块失败允许重试几次。CDN 偶发 5xx 与连接重置靠它兜。
const MAX_FETCH_RETRY: usize = 2;
/// 一首歌从派单到音频真的开始吐样本,超过这个点就当它没起来(退回墙钟)。
const START_DEADLINE: Duration = Duration::from_secs(30);
/// 解码已经收尾、样本环却迟迟排不空时,多给的宽限。环那头不再来取样本(设备被抢、
/// 流被系统掐掉)就会撞到这个僵局:环里永远压着最后一秒半,「放完了」这件事就死锁在
/// 那儿,于是这一首之后整条队列都不再往下走。真在出声的音频走不到这个点。
const DRAIN_GRACE: Duration = Duration::from_secs(3);

/// 取一段字节。抽成 trait 是为了让分块逻辑能离线单测 —— 否则每个断言都得连一次网。
/// `Sync + 'static` 都是解码器要的:rodio 在建 seekable 解码器时会把 reader 往跨线程的界上提。
trait Fetch: Send + Sync + 'static {
    /// 取 `[start, start + len)`。返回 (字节, 服务端报的总长, 服务端是否认 Range)。
    /// 不认 Range 时实现方应把整包读完(上限 [`MAX_BODY`]),此时总长即字节数。
    fn get(&mut self, url: &str, start: u64, len: u64) -> io::Result<(Vec<u8>, Option<u64>, bool)>;
}

/// `Range` 拉一块 —— 一次拉完就退化成整包缓冲,这正是 CDN 不认分段时的兜法。
struct HttpFetch {
    cancel: Arc<AtomicBool>,
}

impl Fetch for HttpFetch {
    fn get(&mut self, url: &str, start: u64, len: u64) -> io::Result<(Vec<u8>, Option<u64>, bool)> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "这一单已作废"));
        }
        let request = minreq::Request::new(minreq::Method::Get, url)
            .with_timeout(SOCKET_TIMEOUT_MS)
            .with_header("Range", format!("bytes={start}-{}", start + len - 1));
        let mut response = request
            .send_lazy()
            .map_err(|e| io::Error::other(format!("取流失败:{e}")))?;
        let status = response.status_code;
        if !(200..300).contains(&status) {
            return Err(io::Error::other(format!("服务端返回 {status}")));
        }
        let length = response
            .headers
            .get("content-length")
            .and_then(|v| v.trim().parse::<u64>().ok());
        if status != 206 {
            // 不认分段:整包读回来,后续 seek 就全在内存里做,一样不用重连。
            if let Some(given) = length
                && given > MAX_BODY
            {
                return Err(io::Error::other("服务端不认分段,且整包过大"));
            }
            let mut body = Vec::with_capacity((length.unwrap_or(0) as usize).min(1 << 22));
            let mut buf = [0u8; 64 * 1024];
            loop {
                if self.cancel.load(Ordering::Relaxed) {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "这一单已作废"));
                }
                match response.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        body.extend_from_slice(&buf[..n]);
                        if body.len() as u64 > MAX_BODY {
                            return Err(io::Error::other("服务端不认分段,且整包过大"));
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
            let total = body.len() as u64;
            return Ok((body, Some(total), false));
        }
        // 206:Content-Range 形如 `bytes 0-524287/8388608`,斜杠后面才是总长。
        let total = response
            .headers
            .get("content-range")
            .and_then(|v| v.rsplit('/').next())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .or_else(|| length.map(|given| start + given));
        let mut body = Vec::with_capacity(len.min(CHUNK) as usize);
        let mut buf = [0u8; 64 * 1024];
        while (body.len() as u64) < len {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "这一单已作废"));
            }
            let want = buf.len().min((len - body.len() as u64) as usize);
            match response.read(&mut buf[..want]) {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&buf[..n]),
                Err(e) => return Err(e),
            }
        }
        Ok((body, total, true))
    }
}

/// 音频缓存的文件布局:16 字节头 + 从 0 起连续的数据。
/// `[0..8]` 是整曲字节数(0 = 服务端没说),`[8..12]` 是魔数,后 4 字节留空。
/// 要头只有一个理由:半截文件和整曲得能分辨,否则下次会把残缺当完整交出去。
const AUDIO_HEADER: u64 = 16;
/// 认文件用。数据目录被手工挪动过、或者这个键的位置上原来放了别的东西,靠它挡掉。
const AUDIO_MAGIC: &[u8; 4] = b"msac";
/// 单曲最多存多大。目录预算之外再设一道闸:一首母带音质不该把整个目录挤空。
const AUDIO_FILE_CAP: u64 = 128 * 1024 * 1024;

/// 给 [`Fetch`] 套一层磁盘缓存:落过盘的那一段直接从文件读,没落过的回源并接在末尾。
///
/// 只认「连续前缀」这一种形状。播放的取块顺序天然是从 0 往后走,一旦用户拖到没下过
/// 的地方就出现洞 —— 补洞要么随机写、要么在文件里留零字节,两者都会让「文件多大就是
/// 下了多少」这个前提失效,而那正是命中判定的全部依据。所以洞里的段照常回源,
/// 只是从此不再落盘:一首来回拖着的歌缓存下来的仍是它顺序听过的那一截。
struct CachedFetch<F: Fetch> {
    net: F,
    /// 缓存目录。`None` = 没地方存,整个退化成透传。
    dir: Option<PathBuf>,
    /// 这条 URL 的缓存键。带签名的地址每次不同,键只认去掉签名后的那半截。
    key: Option<String>,
    /// 已落盘的数据字节数,不含头。
    have: u64,
    /// 头里记的整曲字节数,0 = 还不知道。
    total: u64,
    /// 还能不能往下追加。断过一次档就关掉,免得后面每一块都白算一遍再白试一次写。
    appending: bool,
    /// 这一轮真写过东西。收工时只有写过才值得扫一遍目录腾地方。
    wrote: bool,
}

impl<F: Fetch> CachedFetch<F> {
    /// 包一层。`dir` 为空或这条 URL 算不出键(比如不是 http)就只是转发。
    fn new(net: F, dir: Option<PathBuf>, url: &str) -> Self {
        let key = dir.as_ref().and_then(|_| cache::cache_key(url));
        let (have, total) = match (dir.as_deref(), key.as_deref()) {
            (Some(dir), Some(key)) => {
                let path = cache::file_for(dir, key);
                match read_header(&path) {
                    Some(known) => known,
                    None => {
                        // 文件在、头认不出:要么被谁挪去了别用,要么上次写到一半被打断。
                        // 留着它下次还是认不出,这首就永远存不上,不如清掉重开一份。
                        if path.exists() {
                            let _ = std::fs::remove_file(&path);
                        }
                        (0, 0)
                    }
                }
            }
            _ => (0, 0),
        };
        Self {
            net,
            dir,
            key,
            have,
            total,
            appending: true,
            wrote: false,
        }
    }

    /// 这首的缓存文件在哪。没目录或没键就没有路径。
    fn path(&self) -> Option<PathBuf> {
        let dir = self.dir.as_deref()?;
        let key = self.key.as_deref()?;
        Some(cache::file_for(dir, key))
    }

    /// 落盘里已经有从 `start` 起的一段就给它。返回 `None` = 这块得走网络。
    ///
    /// 给得比要得少是允许的:[`ChunkReader`] 按实际拿到的字节数记账,下一轮会从
    /// 衔接处再来要,而那里正好是 `have` —— 于是「读盘 → 回源」的交接不需要任何额外协商。
    fn prefetch(&self, start: u64, len: u64) -> Option<(Vec<u8>, Option<u64>, bool)> {
        let span = len.min(self.have.saturating_sub(start));
        if span == 0 {
            return None;
        }
        let bytes = read_slice(&self.path()?, start, span)?;
        Some((bytes, (self.total > 0).then_some(self.total), true))
    }

    /// 把刚回源的一段接在文件末尾。对不上位置、超出上限、写失败,都从此不再尝试。
    fn keep(&mut self, start: u64, body: &[u8], total: Option<u64>) {
        if !self.appending || body.is_empty() {
            return;
        }
        if start != self.have {
            self.appending = false;
            return;
        }
        // 总长只认更大的那个:服务端一次报全一次报漏是常事,报漏的那次不该把已知的抹掉。
        let settled = self.total.max(total.unwrap_or(0));
        let room = if settled > 0 {
            AUDIO_FILE_CAP.min(settled)
        } else {
            AUDIO_FILE_CAP
        };
        let next = self.have.saturating_add(body.len() as u64);
        if next > room {
            self.appending = false;
            return;
        }
        let Some(path) = self.path() else {
            self.appending = false;
            return;
        };
        if !append_bytes(&path, self.have, settled, body) {
            self.appending = false;
            return;
        }
        self.total = settled;
        self.have = next;
        self.wrote = true;
    }
}

impl<F: Fetch> Fetch for CachedFetch<F> {
    fn get(&mut self, url: &str, start: u64, len: u64) -> io::Result<(Vec<u8>, Option<u64>, bool)> {
        if let Some(hit) = self.prefetch(start, len) {
            return Ok(hit);
        }
        let (body, total, ranged) = self.net.get(url, start, len)?;
        self.keep(start, &body, total);
        Ok((body, total, ranged))
    }
}

impl<F: Fetch> Drop for CachedFetch<F> {
    /// 一首歌的取块结束就腾一次地方。放在每块之后太浪费(要扫目录),放着不做的代价
    /// 是下一次启动前目录超着预算 —— 听歌这件事本来也不会一秒内写满 512MB。
    fn drop(&mut self) {
        if !self.wrote {
            return;
        }
        let Some(dir) = self.dir.as_ref() else { return };
        cache::prune(dir, cache::AUDIO_BUDGET);
    }
}

/// 读出缓存文件的「已落盘长度」与头里记的整曲长度。
/// 文件不存在、短于一个头、魔数不对,都是 `None`:那个位置上的东西不该被当成这首的一部分。
fn read_header(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let size = meta.len();
    if size < AUDIO_HEADER {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let mut head = [0u8; AUDIO_HEADER as usize];
    if file.read_exact(&mut head).is_err() || &head[8..12] != AUDIO_MAGIC {
        return None;
    }
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&head[..8]);
    Some((size - AUDIO_HEADER, u64::from_le_bytes(raw)))
}

/// 从缓存里切一段。读不满就当没命中 —— 回源顶多多花一次请求,把零字节当数据交出去
/// 会让 [`ChunkReader`] 误判成整曲到头。
fn read_slice(path: &Path, start: u64, len: u64) -> Option<Vec<u8>> {
    let len = usize::try_from(len).ok()?;
    let mut file = File::open(path).ok()?;
    file.seek(SeekFrom::Start(AUDIO_HEADER + start)).ok()?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// 把头与一段数据接在文件末尾。`create` + 自己摆位置,不用 `append` 模式:
/// 头在开头,写头与写数据得共用一个句柄。
fn append_bytes(path: &Path, have: u64, total: u64, body: &[u8]) -> bool {
    if let Some(dir) = path.parent()
        && std::fs::create_dir_all(dir).is_err()
    {
        return false;
    }
    // `truncate(false)`:要的就是「保留已落盘的前缀,只把新的一段接上去」。
    let Ok(mut file) = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
    else {
        return false;
    };
    // 先确认自己确实站在末尾:上一首的解码线程可能还挂在同一个键上写,错位比不存更糟。
    // 长度为 0 是刚建好的空文件,也算就位 —— 下一行就给它写头。
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if meta.len() != 0 && meta.len() != AUDIO_HEADER.saturating_add(have) {
        return false;
    }
    let mut head = [0u8; AUDIO_HEADER as usize];
    head[..8].copy_from_slice(&total.to_le_bytes());
    head[8..12].copy_from_slice(AUDIO_MAGIC);
    let wrote = file
        .seek(SeekFrom::Start(0))
        .and_then(|_| file.write_all(&head))
        .and_then(|_| file.seek(SeekFrom::Start(AUDIO_HEADER + have)))
        .and_then(|_| file.write_all(body))
        .and_then(|_| file.flush());
    wrote.is_ok()
}

/// 按需取字节的 `Read + Seek`。同一时刻只缓存一块,`seek` 纯改游标。
struct ChunkReader<F: Fetch> {
    fetch: F,
    url: String,
    cancel: Arc<AtomicBool>,
    /// 整曲字节数;0 = 服务端没说,只能靠读到 0 字节收尾。
    total: u64,
    /// 服务端是否认 `Range`。不认时 `chunk` 就是整包,永不回源。
    ranged: bool,
    pos: u64,
    base: u64,
    chunk: Vec<u8>,
}

impl<F: Fetch> ChunkReader<F> {
    /// 开场拉第一块:顺带问出总长与服务端认不认分段。
    fn open(mut fetch: F, url: &str, cancel: Arc<AtomicBool>) -> io::Result<Self> {
        let (chunk, total, ranged) = Self::grab(&mut fetch, url, &cancel, 0, CHUNK)?;
        Ok(Self {
            fetch,
            url: url.to_string(),
            cancel,
            total: total.unwrap_or(0),
            ranged,
            pos: 0,
            base: 0,
            chunk,
        })
    }

    /// 回源一块,失败重试。取消与「服务端给不出这块」不重试。
    fn grab(
        fetch: &mut F,
        url: &str,
        cancel: &AtomicBool,
        start: u64,
        len: u64,
    ) -> io::Result<(Vec<u8>, Option<u64>, bool)> {
        let mut last = None;
        for _ in 0..=MAX_FETCH_RETRY {
            if cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "这一单已作废"));
            }
            match fetch.get(url, start, len) {
                Ok(got) => return Ok(got),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(e),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| io::Error::other("取块失败")))
    }

    fn total(&self) -> u64 {
        self.total
    }

    /// 让 `fetch` 就位:游标落在缓存外就换一块。返回 `false` 表示已到末尾。
    fn ensure(&mut self) -> io::Result<bool> {
        if self.inside() {
            return Ok(true);
        }
        if !self.ranged {
            // 整包都在内存里,游标却在它外面 —— 那就是读到末尾了。
            return Ok(false);
        }
        let want = if self.total == 0 {
            CHUNK
        } else {
            CHUNK.min(self.total - self.pos)
        };
        if want == 0 {
            return Ok(false);
        }
        let (bytes, total, _) =
            Self::grab(&mut self.fetch, &self.url, &self.cancel, self.pos, want)?;
        if let Some(total) = total {
            self.total = total;
        }
        if bytes.is_empty() {
            return Ok(false);
        }
        // 服务端从哪儿开始给不重要,游标对得上就行:缓存一律按 `pos` 记账。
        self.base = self.pos;
        self.chunk = bytes;
        Ok(true)
    }

    fn inside(&self) -> bool {
        self.pos >= self.base && self.pos < self.base.saturating_add(self.chunk.len() as u64)
    }
}

impl<F: Fetch> Read for ChunkReader<F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.total > 0 && self.pos >= self.total {
            return Ok(0);
        }
        if !self.ensure()? {
            return Ok(0);
        }
        let off = (self.pos - self.base) as usize;
        let n = buf.len().min(self.chunk.len() - off);
        buf[..n].copy_from_slice(&self.chunk[off..off + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl<F: Fetch> Seek for ChunkReader<F> {
    fn seek(&mut self, whence: SeekFrom) -> io::Result<u64> {
        let base = match whence {
            SeekFrom::Start(at) => at as i64,
            SeekFrom::Current(by) => self.pos as i64 + by,
            SeekFrom::End(by) => self.total as i64 + by,
        };
        if base < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "定位到文件开头之前",
            ));
        }
        let next = base as u64;
        if self.total > 0 && next > self.total {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "定位超出了资源范围",
            ));
        }
        // 关键:这里只挪游标。回源留给下一次 read,而那次 read 在解码线程上,等得起。
        self.pos = next;
        Ok(next)
    }
}

/// 已解码但还没交给输出的样本环。解码线程只往里灌(不持锁做网络读),回调只从里取。
struct Ring {
    buf: Vec<Sample>,
    /// 容量,单位帧。
    cap: usize,
    /// 下一帧起点(帧下标)。
    head: usize,
    /// 可用帧数。
    frames: usize,
    ch: usize,
}

impl Ring {
    /// 按声道数开环。至少 1 声道 —— 0 声道的环会把所有样本静悄悄吞掉。
    fn new(ch: usize) -> Self {
        let ch = ch.max(1);
        Self {
            buf: vec![0.0; RING_FRAMES * ch],
            cap: RING_FRAMES,
            head: 0,
            frames: 0,
            ch,
        }
    }

    /// 还能塞几帧。
    fn room(&self) -> usize {
        self.cap - self.frames
    }

    fn push_frame(&mut self, frame: &[Sample]) {
        let at = (self.head + self.frames) % self.cap * self.ch;
        // 两边声道数对不上时补零/截断:这里 panic 等于整条音路被带走,不如发点糊的。
        let n = self.ch.min(frame.len());
        self.buf[at..at + n].copy_from_slice(&frame[..n]);
        self.buf[at + n..at + self.ch].fill(0.0);
        self.frames += 1;
    }

    /// 取一帧到 `out`。环空返回 `false`,由调用方决定是补静音还是收尾。
    fn take_frame(&mut self, out: &mut [Sample]) -> bool {
        if self.frames == 0 {
            return false;
        }
        let at = self.head * self.ch;
        let n = self.ch.min(out.len());
        out[..n].copy_from_slice(&self.buf[at..at + n]);
        out[n..].fill(0.0);
        self.head = (self.head + 1) % self.cap;
        self.frames -= 1;
        true
    }

    /// 清空:seek 之后旧样本再听下去就是错的。
    fn clear(&mut self) {
        self.head = 0;
        self.frames = 0;
    }
}

/// 环当前状态:`ended` 由解码线程置位,表示「后面不会再有样本了」。
struct Stream {
    ring: Ring,
    ended: bool,
    /// `ended` 是多久以前的事。只用来给 [`Shared::drained`] 算宽限期,
    /// 所以必须在每一处置 `ended` 的地方同时刷新,否则宽限会说谎。
    ended_at: Option<Instant>,
}

/// 取帧的三种结论。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pull {
    /// 拿到了真实一帧。
    Real,
    /// 环见底但流没完:补静音,位置不动。
    Silent,
    /// 流已收尾且环空:source 该结束了。
    Done,
}

/// 音频这条线走到哪一步了 —— 决定「位置由谁说了算」。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// 已派单,解码线程还没把 source 挂上去。进度钉在 seek 目标上别放电影:音频一起来就得往回跳。
    Waiting,
    /// source 在队列里:位置以真正送进输出的样本为准。
    Live,
    /// 这一首没指望了(开不出、解不了、超时):交给影子时钟,行为与接 rodio 前一致。
    GivenUp,
}

/// 一首歌的共享状态:解码线程、输出回调、UI 线程三方都在这里换值。
struct Shared {
    cancel: Arc<AtomicBool>,
    stream: Mutex<Stream>,
    /// 投给解码线程的 seek,容量 1:投不进说明后面还有更新的会盖上来。
    seeks: Sender<f64>,
    /// 起播前就想去的秒数,由解码线程挂好 source 后自取。
    pending: Mutex<f64>,
    /// 采样率,单位 Hz。0 = 解码器还没建好。
    rate: AtomicU32,
    /// 已经交给输出设备的**真实**帧数(静音补帧不计)。
    delivered: AtomicU64,
    /// seek 带来的帧偏移:位置 = (delivered + offset) / rate。
    offset: AtomicI64,
    /// source 已挂上队列。
    appended: AtomicBool,
    /// 这首彻底没声,交给墙钟。
    failed: AtomicBool,
    /// 解码线程还活着。死了以后 seek 就只能重开一轨(单曲循环播完再切靠它)。
    alive: AtomicBool,
    /// 解码器从容器头报出的真实总长,按位存的 f64;0 = 还不知道。
    real_secs: AtomicU64,
    created: Instant,
}

impl Shared {
    fn new(cancel: Arc<AtomicBool>, ch: usize) -> (Self, Receiver<f64>) {
        let (tx, rx) = bounded(1);
        (
            Self {
                cancel,
                stream: Mutex::new(Stream {
                    ring: Ring::new(ch),
                    ended: false,
                    ended_at: None,
                }),
                seeks: tx,
                pending: Mutex::new(0.0),
                rate: AtomicU32::new(0),
                delivered: AtomicU64::new(0),
                offset: AtomicI64::new(0),
                appended: AtomicBool::new(false),
                failed: AtomicBool::new(false),
                alive: AtomicBool::new(true),
                real_secs: AtomicU64::new(0),
                created: Instant::now(),
            },
            rx,
        )
    }

    /// 锁拿不到就当没被别处动过:这条链路上没有需要跨锁保持一致的不变量。
    fn stream(&self) -> MutexGuard<'_, Stream> {
        self.stream.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn pending_secs(&self) -> f64 {
        *self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_pending(&self, secs: f64) {
        *self.pending.lock().unwrap_or_else(PoisonError::into_inner) = secs;
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn abort(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    fn give_up(&self) {
        self.failed.store(true, Ordering::Release);
        self.mark_ended();
    }

    /// 宣告「后面不会再有样本了」。每一处走到末尾的都要走这里,不直接改 `ended`:
    /// 宽限期是跟着这个时刻算的,漏记一次就等于那一首永不判完。
    fn mark_ended(&self) {
        let mut stream = self.stream();
        stream.ended = true;
        stream.ended_at = Some(Instant::now());
    }

    fn mark_appended(&self) {
        self.appended.store(true, Ordering::Release);
    }

    fn mark_dead(&self) {
        self.alive.store(false, Ordering::Release);
    }

    fn alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    fn set_rate(&self, rate: u32) {
        self.rate.store(rate, Ordering::Release);
    }

    fn rate(&self) -> u32 {
        self.rate.load(Ordering::Acquire).max(1)
    }

    /// 记下解码器报出的真实总长。平台的元数据会说谎(实测有一首现场版报 320s、实物放到 469s),
    /// 容器头里那一个才是听得到的长度。不合理的数一律不记,宁可让上层退回元数据。
    fn set_real_secs(&self, secs: f64) {
        if secs.is_finite() && secs > 0.0 {
            self.real_secs.store(secs.to_bits(), Ordering::Release);
        }
    }

    fn real_secs(&self) -> Option<f64> {
        let bits = self.real_secs.load(Ordering::Acquire);
        if bits == 0 {
            return None;
        }
        let secs = f64::from_bits(bits);
        secs.is_finite().then_some(secs)
    }

    /// 解码器报出真实声道数后重建样本环:环按错的声道数记账,放出来的就是声道错位的糊声。
    fn set_channels(&self, ch: usize) {
        let mut stream = self.stream();
        if stream.ring.ch != ch {
            stream.ring = Ring::new(ch);
        }
    }

    fn phase(&self) -> Phase {
        if self.failed.load(Ordering::Acquire) {
            return Phase::GivenUp;
        }
        if self.appended.load(Ordering::Acquire) {
            return Phase::Live;
        }
        if self.created.elapsed() <= START_DEADLINE {
            Phase::Waiting
        } else {
            Phase::GivenUp
        }
    }

    /// 把位置钉到 `secs`:偏移 = 目标帧数 - 已交付帧数。
    fn reposition(&self, secs: f64) {
        let target = (secs.max(0.0) * self.rate() as f64) as i64;
        let delivered = self.delivered.load(Ordering::Acquire) as i64;
        self.offset.store(target - delivered, Ordering::Release);
    }

    /// 收到一个 seek 目标后的收尾:旧样本作废、位置钉过去、末尾标记撤回(否则源会被判已结束)。
    fn land_seek(&self, secs: f64) {
        {
            let mut stream = self.stream();
            stream.ring.clear();
            // 撤回得真撤:解码器刚 `try_seek` 成功,后面还有样本要来。只清环不清标记,
            // 一个已经走完的流被拖回来仍然判「已结束」,进度条就会卡在末尾不动。
            stream.ended = false;
            stream.ended_at = None;
        }
        self.reposition(secs);
    }

    fn request_seek(&self, secs: f64) -> bool {
        self.set_pending(secs);
        if self.alive() {
            // 投不进就什么都不做:解码线程下一轮会从 `pending` 里读到最新那个值。
            let _ = self.seeks.try_send(secs);
            true
        } else {
            false
        }
    }

    /// 位置 = 已交付真实帧 + seek 偏移,换算成秒。
    fn position_secs(&self) -> f64 {
        let frames =
            self.delivered.load(Ordering::Acquire) as i64 + self.offset.load(Ordering::Acquire);
        frames.max(0) as f64 / self.rate() as f64
    }

    fn note_frame(&self) {
        self.delivered.fetch_add(1, Ordering::Relaxed);
    }

    /// 解码收尾且环已排空 —— 这首真的放完了。
    ///
    /// 环一直排不空就是那头没人取样本了,不能干等:过了按采样率折算的耐心再多加
    /// [`DRAIN_GRACE`],就当它放完了。否则这一首之后的每一首都不会再开始。
    fn drained(&self) -> bool {
        let stream = self.stream();
        if !stream.ended {
            return false;
        }
        if stream.ring.frames == 0 {
            return true;
        }
        // 不能拿一个固定秒数去判:低频的流能把环压到八秒以上,那样判就是生生把歌截断。
        let hold = stream.ring.frames as f64 / self.rate() as f64;
        let patience = DRAIN_GRACE + Duration::from_secs_f64(hold.max(0.0));
        stream.ended_at.is_some_and(|at| at.elapsed() >= patience)
    }
}

/// 挂在 rodio 队列里的那一路样本。它唯一的职责是:**永不阻塞、永不提前结束**。
struct RingSource {
    shared: Arc<Shared>,
    rate: SampleRate,
    ch: u16,
    /// 当前帧内已经发出几个声道。
    slot: usize,
    frame: [Sample; MAX_CH],
    /// 手上这一帧是不是真实样本(静音补帧不计入位置)。
    real: bool,
}

impl RingSource {
    fn new(shared: Arc<Shared>, rate: SampleRate, ch: u16) -> Self {
        Self {
            shared,
            rate,
            // 定长缓冲只开到 MAX_CH:再多也按 MAX_CH 发,好过 panic 把音路带走。
            ch: ch.clamp(1, MAX_CH as u16),
            slot: 0,
            frame: [0.0; MAX_CH],
            real: false,
        }
    }

    fn pull(&mut self) -> Pull {
        let mut stream = self.shared.stream();
        if stream.ring.take_frame(&mut self.frame[..self.ch as usize]) {
            return Pull::Real;
        }
        if stream.ended {
            return Pull::Done;
        }
        // 环见底:吐一帧静音。位置不动,于是进度条跟着停住而不是继续跑 —— 卡顿可见,但不会说谎。
        self.frame.fill(0.0);
        Pull::Silent
    }
}

impl Iterator for RingSource {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        if self.slot == 0 {
            match self.pull() {
                Pull::Done => return None,
                Pull::Real => self.real = true,
                Pull::Silent => self.real = false,
            }
        }
        let value = self.frame[self.slot];
        self.slot += 1;
        if self.slot >= self.ch as usize {
            self.slot = 0;
            // 一帧的最后一个声道发出去才算「听见了一帧」;静音补帧不计。
            if self.real {
                self.shared.note_frame();
            }
        }
        Some(value)
    }
}

impl Source for RingSource {
    /// 报 `None` = 「这一路还长,别按帧数截断」。报了有限值 rodio 会把它当成整段的长度,
    /// 数够样本就把我们摘掉 —— 那首歌只听一半就没了。
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> NonZero<u16> {
        NonZero::new(self.ch).unwrap_or(NonZero::new(1).expect("one channel always exists"))
    }

    fn sample_rate(&self) -> SampleRate {
        self.rate
    }

    /// 总长由音源给,这里报 `None` 即可:队列自己会看 `current_span_len`。
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

/// 起一轨:开流 → 建解码器 → 挂 source → 循环喂环。全程在解码线程上,阻塞都等得起。
fn run_track(
    shared: Arc<Shared>,
    player: Arc<Player>,
    url: String,
    hint: Option<String>,
    cache_dir: Option<PathBuf>,
    rx: Receiver<f64>,
) {
    if let Err(e) = serve(
        &shared,
        &player,
        &url,
        hint.as_deref(),
        cache_dir.as_deref(),
        &rx,
    ) && !shared.cancelled()
    {
        eprintln!("音频:{e},这首只走墙钟(有进度没声音)。");
        shared.give_up();
    }
    shared.mark_dead();
    // 线程走了但环里可能还剩最后一秒:让 source 把它发完再收尾,别切歌切得戛然而止。
    shared.mark_ended();
}

fn serve(
    shared: &Arc<Shared>,
    player: &Arc<Player>,
    url: &str,
    hint: Option<&str>,
    cache_dir: Option<&Path>,
    rx: &Receiver<f64>,
) -> Result<(), String> {
    let reader = ChunkReader::open(
        CachedFetch::new(
            HttpFetch {
                cancel: shared.cancel.clone(),
            },
            cache_dir.map(Path::to_path_buf),
            url,
        ),
        url,
        shared.cancel.clone(),
    )
    .map_err(|e| format!("开流失败:{e}"))?;
    let total = reader.total();
    let mut decoder = build_decoder(reader, total, hint)?;
    // 容器头里的真实长度:进度条的分母得跟着实物走,不能拿平台那句元数据当数。
    shared.set_real_secs(decoder.total_duration().map_or(0.0, |d| d.as_secs_f64()));
    if shared.cancelled() {
        return Ok(());
    }
    let rate = decoder.sample_rate();
    let ch: u16 = decoder.channels().get();
    shared.set_rate(rate.get());
    // 环得按真实声道数记账,而且必须在 `append` 之前定下来 —— 挂上去后就改不了了。
    shared.set_channels(ch as usize);
    // 挂上去之前先就位:省掉「先响一秒再跳到三分半」那种难看的过场。
    let start_at = shared.pending_secs();
    if start_at > 0.0 && decoder.try_seek(Duration::from_secs_f64(start_at)).is_ok() {
        shared.reposition(start_at);
    }
    // `append` 会当场读走 channels 与 sample_rate 做重采样配置,所以必须先建好解码器再挂。
    player.append(RingSource::new(shared.clone(), rate, ch));
    shared.mark_appended();

    let mut frame = vec![0.0; ch as usize];
    loop {
        if shared.cancelled() {
            return Ok(());
        }
        // 一帧帧收,最新那个目标胜出:容量 1 的槽只存得下一个,剩下的早被拖动覆盖掉了。
        let mut target = None;
        while let Ok(secs) = rx.try_recv() {
            target = Some(secs);
        }
        if let Some(secs) = target {
            match decoder.try_seek(Duration::from_secs_f64(secs)) {
                Ok(()) => shared.land_seek(secs),
                // 解不动就算了:位置跟着真实进度走,不假装跳过去了,否则进度条会说谎。
                Err(e) => eprintln!("音频:这一处跳不过去({e}),继续放当前的。"),
            }
        }
        // 灌环。锁只在拷贝那一瞬持有 —— 解码可能要回源等网络,绝不能压着锁等。
        let mut batch = 0;
        while batch < FILL_BATCH {
            if shared.stream().ring.room() < 1 {
                break; // 环满了:留给回调腾空间,这一帧不解,免得丢
            }
            if !pull_frame(&mut decoder, &mut frame) {
                shared.mark_ended();
                return Ok(());
            }
            shared.stream().ring.push_frame(&frame);
            batch += 1;
        }
        if batch < FILL_BATCH {
            // 解码器暂时没给够,或者环满了:等一会儿再看,顺带把 seek 的延迟压到毫秒级。
            match rx.recv_timeout(FILL_TICK) {
                Ok(_) | Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
    }
}

/// 从解码器取一帧。`false` = 流到头。
fn pull_frame<D: Iterator<Item = Sample>>(decoder: &mut D, frame: &mut [Sample]) -> bool {
    for slot in frame.iter_mut() {
        match decoder.next() {
            Some(value) => *slot = value,
            None => return false,
        }
    }
    true
}

/// 用按需 reader 建解码器。`byte_len` 只有在服务端报了总长时才给,给了它才谈得上准的时长与 seek。
fn build_decoder<F: Fetch>(
    reader: ChunkReader<F>,
    total: u64,
    hint: Option<&str>,
) -> Result<Decoder<ChunkReader<F>>, String> {
    let mut builder = Decoder::builder().with_data(reader).with_seekable(true);
    if total > 0 {
        builder = builder.with_byte_len(total);
    }
    if let Some(hint) = hint {
        builder = builder.with_hint(hint);
    }
    builder.build().map_err(|e| format!("解码器建不起来:{e}"))
}

/// 从 URL 后缀掐个格式提示出来。查询串里什么都可能是,先砍掉 `?` 之后的部分。
fn format_hint(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let last = path.rsplit('/').next()?;
    let (_, ext) = last.rsplit_once('.')?;
    // 纯数字的「后缀」是 ID 而不是格式(如 `/1234.5678`),递错了反而误导解码器。
    let ok = ext.len() <= 4
        && ext.chars().all(|c| c.is_ascii_alphanumeric())
        && ext.chars().any(|c| c.is_ascii_alphabetic());
    ok.then(|| ext.to_ascii_lowercase())
}

/// 接了真实输出设备的 sink。
pub struct RodioSink {
    /// 设备句柄必须活得比 player 久:它一 drop,声音就没了。
    device: Arc<MixerDeviceSink>,
    player: Arc<Player>,
    /// 影子时钟:音频指望不上时由它接管位置。音频当家时它原地待命,免得两边数不到一块。
    clock: RefCell<ClockSink>,
    /// 当前这一路的共享状态,换歌就换一个新的(旧的随即作废)。
    shared: Arc<Shared>,
    /// 音频缓存目录;`None` = 不存盘。
    cache: Option<PathBuf>,
    state: SinkState,
    volume: f32,
}

impl RodioSink {
    /// 开设备并起第一路,不碰磁盘。设备被别的程序独占、一台都没有、线程起不来,都在这儿变成 `Err`,
    /// 由调用方退回墙钟 —— 启动不该因为「没声音」而失败。
    pub fn new() -> Result<Self, String> {
        Self::with_cache(None)
    }

    /// 同上,但把听过的字节存到 `dir`。给 `None` 就是 [`RodioSink::new()`] 的行为。
    pub fn with_cache(dir: Option<PathBuf>) -> Result<Self, String> {
        let mut device =
            DeviceSinkBuilder::open_default_sink().map_err(|e| format!("输出设备开不出来:{e}"))?;
        // 退出时往 stderr 打一句「stream dropped」是给库开发者看的,不是给用户看的。
        device.log_on_drop(false);
        let player = Arc::new(Player::connect_new(device.mixer()));
        let (shared, _rx) = Shared::new(Arc::new(AtomicBool::new(false)), 2);
        // 占位的这一路当场判死:不然一首歌都没派单时 `phase()` 还是 Waiting,seek 会白投一次。
        shared.give_up();
        Ok(Self {
            device: Arc::new(device),
            player,
            clock: RefCell::new(ClockSink::new()),
            shared: Arc::new(shared),
            cache: dir.filter(|p| !p.as_os_str().is_empty()),
            state: SinkState::Idle,
            volume: 1.0,
        })
    }

    /// 正在用的输出设备。留着它的唯一理由是:它一没,混音器就没地方送样本了。
    pub fn device(&self) -> &MixerDeviceSink {
        &self.device
    }

    pub fn volume(&self) -> f32 {
        self.volume
    }

    /// 起一轨。`start_at` 是挂上 source 后要立刻跳去的秒数:重播与缓冲期里的拖动都靠它。
    fn dispatch(&mut self, start_at: f64, target: &StreamTarget) {
        // 上一首的解码线程与在飞的 HTTP 请求当场作废。
        self.shared.abort();
        {
            // 重新派单 = 基准挪回 start_at。先把时钟摁停再挪,免得它在后台偷偷跑。
            let mut clock = self.clock.borrow_mut();
            clock.pause();
            clock.seek(start_at);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let (shared, rx) = Shared::new(cancel, 2);
        shared.set_pending(start_at);
        let shared = Arc::new(shared);
        self.shared = shared.clone();
        let url = target.url.clone();
        let hint = format_hint(&target.url);
        let player = self.player.clone();
        let cache_dir = self.cache.clone();
        if let Err(e) = thread::Builder::new()
            .name("mingsi-audio".to_string())
            .spawn(move || run_track(shared, player, url, hint, cache_dir, rx))
        {
            eprintln!("音频:解码线程起不来:{e},这首只走墙钟。");
            self.shared.give_up();
        }
    }

    /// 音频不当家了:让时钟从「刚冻住的那个值」原地起表,进度条不会在退回的一刻突跳。
    fn take_over_by_clock(&self) {
        if self.state != SinkState::Playing {
            return;
        }
        let mut clock = self.clock.borrow_mut();
        if clock.state() != SinkState::Playing {
            clock.play();
        }
    }
}

impl AudioSink for RodioSink {
    fn load(&mut self, target: &StreamTarget) {
        self.clock.borrow_mut().load(target);
        self.state = SinkState::Idle;
        self.dispatch(0.0, target);
    }

    fn play(&mut self) {
        self.state = SinkState::Playing;
        self.player.play();
        // 只有时钟当家时才跟着起表;音频当家时它得保持住场,否则两边各数各的。
        if self.shared.phase() == Phase::GivenUp {
            self.clock.borrow_mut().play();
        }
    }

    fn pause(&mut self) {
        self.player.pause();
        self.clock.borrow_mut().pause();
        if self.state == SinkState::Playing {
            self.state = SinkState::Paused;
        }
    }

    fn stop(&mut self) {
        self.clock.borrow_mut().stop();
        self.shared.abort();
        // 不调 `player.stop()`:它会把 `stopped` 置位,此后一次 `append` 就得等队列排空,
        // 而我们在解码线程里 append —— 等于让那一轨白等一趟。让 source 自己发完收尾即可。
        self.shared.give_up();
        self.state = SinkState::Stopped;
    }

    fn seek(&mut self, secs: f64) {
        let secs = secs.max(0.0);
        self.clock.borrow_mut().seek(secs);
        if self.shared.phase() == Phase::GivenUp {
            return;
        }
        if self.shared.request_seek(secs) {
            // 线程还活着:先把显示钉到目标上,拖动才不回弹;落地与否由解码线程说了算。
            if self.shared.phase() == Phase::Live {
                self.shared.reposition(secs);
            }
            return;
        }
        // 线程已经收工(播完、断流):只能重开一轨。单曲循环回头就走的是这条。
        let target = self.clock.borrow().target().cloned();
        if let Some(target) = target {
            self.dispatch(secs, &target);
            if self.state == SinkState::Playing {
                self.player.play();
            }
        }
    }

    fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
        self.clock.borrow_mut().set_volume(self.volume);
        self.player.set_volume(self.volume);
    }

    fn position_secs(&self) -> f64 {
        match self.shared.phase() {
            // 音频真在吐样本,它数的就是听见的。
            Phase::Live => self.shared.position_secs(),
            Phase::Waiting => self.clock.borrow().base_secs(),
            Phase::GivenUp => {
                self.take_over_by_clock();
                self.clock.borrow().position_secs()
            }
        }
    }

    fn state(&self) -> SinkState {
        self.state
    }

    fn real_duration_secs(&self) -> Option<f64> {
        // 解码线程还没建好解码器时这里是 `None`,上层因此接着用曲库那一条。
        self.shared.real_secs()
    }

    fn is_finished(&self) -> bool {
        if self.state != SinkState::Playing {
            return false;
        }
        match self.shared.phase() {
            // 解码收尾且样本环排空才算放完。缓冲中、卡顿中都还不算。
            Phase::Live => self.shared.drained(),
            Phase::Waiting => false,
            Phase::GivenUp => {
                self.take_over_by_clock();
                self.clock.borrow().is_finished()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// 假回源:按需从一段内存里切,顺带记账,好断言「seek 到底有没有发请求」。
    struct FakeFetch {
        body: Vec<u8>,
        ranged: bool,
        /// 报出去的内容长度上限,用来模拟只给一部分的服务端。
        cap: Option<usize>,
        calls: AtomicUsize,
        /// 下标小于它的调用一律失败,用来验重试。
        fail_until: usize,
    }

    impl FakeFetch {
        fn new(body: Vec<u8>) -> Self {
            Self {
                body,
                ranged: true,
                cap: None,
                calls: AtomicUsize::new(0),
                fail_until: 0,
            }
        }
    }

    impl Fetch for FakeFetch {
        fn get(
            &mut self,
            _url: &str,
            start: u64,
            len: u64,
        ) -> io::Result<(Vec<u8>, Option<u64>, bool)> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n < self.fail_until {
                return Err(io::Error::other("模拟回源失败"));
            }
            if !self.ranged {
                return Ok((self.body.clone(), Some(self.body.len() as u64), false));
            }
            let from = start as usize;
            let to = self.body.len().min(from + len as usize);
            let Some(cap) = self.cap else {
                return Ok((
                    self.body[from..to].to_vec(),
                    Some(self.body.len() as u64),
                    true,
                ));
            };
            let to = to.min(from + cap);
            Ok((
                self.body[from..to].to_vec(),
                Some(self.body.len() as u64),
                true,
            ))
        }
    }

    fn open(body: Vec<u8>) -> ChunkReader<FakeFetch> {
        ChunkReader::open(FakeFetch::new(body), "u", Arc::new(AtomicBool::new(false))).unwrap()
    }

    fn fresh() -> Arc<Shared> {
        let (shared, _rx) = Shared::new(Arc::new(AtomicBool::new(false)), 2);
        shared.set_rate(1000);
        Arc::new(shared)
    }

    #[test]
    fn seeking_costs_no_request_at_all() {
        // 这是整套设计的立足点:拖动只挪游标,一条 HTTP 都不发。
        let body: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let mut reader = open(body);
        // 把缓存削小,让「跳到的地方明明在块外」也求不出一个请求来。
        reader.chunk.truncate(8);
        let before = reader.fetch.calls.load(Ordering::SeqCst);
        reader.seek(SeekFrom::Start(1234)).unwrap();
        reader.seek(SeekFrom::Start(7)).unwrap();
        assert_eq!(
            reader.fetch.calls.load(Ordering::SeqCst),
            before,
            "seek 不该回源"
        );
    }

    #[test]
    fn a_read_past_the_cached_block_fetches_from_there() {
        let body: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let mut reader = open(body.clone());
        // 第一块只覆盖 CHUNK 之内,把缓存缩到看得见边界的地步。
        reader.fetch.cap = Some(8);
        reader.chunk.truncate(8);
        reader.seek(SeekFrom::Start(4)).unwrap();
        let mut got = [0u8; 4];
        reader.read_exact(&mut got).unwrap();
        assert_eq!(got, body[4..8]);
        // 越过缓存:必须从游标处重取,而不是从 0 重来。
        let mut tail = [0u8; 4];
        reader.read_exact(&mut tail).unwrap();
        assert_eq!(tail, body[8..12]);
        assert_eq!(reader.base, 8, "回源起点应当就是游标");
    }

    #[test]
    fn a_server_that_ignores_range_holds_the_whole_body() {
        let body: Vec<u8> = (0..512u32).map(|i| i as u8).collect();
        let mut reader = open(body.clone());
        reader.fetch.ranged = false;
        reader.chunk = body.clone();
        reader.total = body.len() as u64;
        let before = reader.fetch.calls.load(Ordering::SeqCst);
        reader.seek(SeekFrom::Start(300)).unwrap();
        let mut got = [0u8; 8];
        reader.read_exact(&mut got).unwrap();
        assert_eq!(got, body[300..308]);
        // 整包已在内存里:往后读也不该再回源。
        reader.seek(SeekFrom::Start(500)).unwrap();
        assert!(reader.read(&mut got).unwrap() > 0);
        assert_eq!(reader.fetch.calls.load(Ordering::SeqCst), before);
    }

    #[test]
    fn a_failing_origin_is_retried_before_it_is_reported() {
        let body: Vec<u8> = vec![7u8; 64];
        let mut reader = open(body.clone());
        let before = reader.fetch.calls.load(Ordering::SeqCst);
        // 开场那一块已经拿到了,从下一号起连败两回,第三回才成。
        reader.fetch.fail_until = before + 2;
        reader.chunk.clear();
        reader.base = u64::MAX;
        let mut got = [0u8; 4];
        assert_eq!(reader.read(&mut got).unwrap(), 4);
        assert_eq!(got, [7, 7, 7, 7]);
        assert_eq!(
            reader.fetch.calls.load(Ordering::SeqCst),
            before + 3,
            "重试两回才读到东西"
        );
    }

    #[test]
    fn reading_past_the_end_reports_eof_not_an_error() {
        let mut reader = open(vec![1u8, 2, 3]);
        reader.seek(SeekFrom::End(0)).unwrap();
        let mut got = [0u8; 4];
        assert_eq!(reader.read(&mut got).unwrap(), 0, "末尾应当安静地报 EOF");
        assert!(reader.read(&mut got).is_ok());
    }

    #[test]
    fn seeking_outside_the_resource_is_refused() {
        let mut reader = open(vec![0u8; 16]);
        assert!(reader.seek(SeekFrom::Start(9999)).is_err());
        assert!(reader.seek(SeekFrom::Current(-1)).is_err());
    }

    #[test]
    fn an_underrun_yields_silence_and_freezes_the_position() {
        // 环里没货、流又没完:发静音,位置一步都不许走。
        let shared = fresh();
        let mut source = RingSource::new(shared.clone(), NonZero::new(1000).unwrap(), 2);
        for _ in 0..2 {
            assert_eq!(source.next(), Some(0.0));
        }
        assert_eq!(shared.position_secs(), 0.0, "静音补帧不计入位置");
    }

    #[test]
    fn real_frames_advance_the_position_and_silence_does_not() {
        let shared = fresh();
        shared.stream().ring.push_frame(&[0.25, -0.25]);
        let mut source = RingSource::new(shared.clone(), NonZero::new(1000).unwrap(), 2);
        assert_eq!(source.next(), Some(0.25));
        assert_eq!(source.next(), Some(-0.25));
        assert_eq!(shared.position_secs(), 0.001, "一帧才算一步");
        // 环空了:这一帧静音,位置停在原处。
        assert_eq!(source.next(), Some(0.0));
        assert_eq!(source.next(), Some(0.0));
        assert_eq!(shared.position_secs(), 0.001);
        // 货补上了,位置才接着往前走。
        shared.stream().ring.push_frame(&[0.5, -0.5]);
        assert_eq!(source.next(), Some(0.5));
        assert_eq!(source.next(), Some(-0.5));
        assert_eq!(shared.position_secs(), 0.002);
    }

    #[test]
    fn a_drained_stream_ends_the_source_and_counts_as_finished() {
        let shared = fresh();
        {
            let mut stream = shared.stream();
            stream.ring.push_frame(&[0.1, 0.2]);
            stream.ended = true;
        }
        let mut source = RingSource::new(shared.clone(), NonZero::new(1000).unwrap(), 2);
        assert!(!shared.drained(), "还剩一帧就不算放完");
        assert_eq!(source.next(), Some(0.1));
        assert_eq!(source.next(), Some(0.2));
        assert_eq!(source.next(), None, "收尾之后交给 rodio 摘掉");
        assert!(shared.drained());
    }

    #[test]
    fn a_stalled_ring_still_counts_as_finished_after_the_grace() {
        // 那头不再来取样本(设备被抢、流被系统掐掉):环里的货清不掉,
        // 但绝不能因此永远不判完 —— 那一首之后整条队列都会卡死在这儿。
        let shared = fresh();
        {
            let mut stream = shared.stream();
            stream.ring.push_frame(&[0.0, 0.0]);
            stream.ended = true;
            stream.ended_at = Some(Instant::now());
        }
        assert!(!shared.drained(), "刚收尾还在排空,不该抢跑");
        {
            let mut stream = shared.stream();
            // 环里一帧 = 1/1000 秒(`fresh` 把采样率钉在 1000)。过完宽限再加这点账。
            stream.ended_at = Some(Instant::now() - DRAIN_GRACE - Duration::from_millis(2));
        }
        assert!(shared.drained(), "宽限期都过了,不能还等一个不来取的读者");
    }

    #[test]
    fn a_landed_seek_voids_the_end_mark() {
        // 文档早就承诺「末尾标记撤回」,代码得真做到:一个走完的流被拖回来仍然判
        // 「已结束」的话,进度条就会卡在末尾一动不动。
        let shared = fresh();
        shared.mark_ended();
        assert!(shared.drained(), "环空且已收尾,就是放完了");
        shared.land_seek(12.0);
        assert!(!shared.stream().ended, "末尾标记得真撤回");
        assert!(!shared.drained(), "seek 回去以后还有样本要来,不能判已结束");
    }

    #[test]
    fn the_seek_slot_holds_one_request_and_drops_the_rest() {
        // 拖动每帧都想 seek:槽里只放得下一个,后来的直接丢弃,引擎线程一次都不会等。
        let (shared, rx) = Shared::new(Arc::new(AtomicBool::new(false)), 2);
        let shared = Arc::new(shared);
        shared.mark_appended();
        assert!(shared.request_seek(10.0));
        assert!(!shared.seeks.try_send(11.0).is_ok(), "槽满就该咽下去");
        assert_eq!(rx.try_recv().unwrap(), 10.0);
        // 取走以后又能投,而且 UI 侧的 `pending` 始终是最新那个。
        assert!(shared.request_seek(12.0));
        assert_eq!(rx.try_recv().unwrap(), 12.0);
        assert_eq!(shared.pending_secs(), 12.0);
    }

    #[test]
    fn a_landed_seek_lands_the_bar_and_voids_the_stale_frames() {
        let shared = fresh();
        {
            let mut stream = shared.stream();
            stream.ring.push_frame(&[0.1, 0.1]);
            stream.ring.push_frame(&[0.2, 0.2]);
        }
        shared.note_frame();
        shared.note_frame();
        assert_eq!(shared.position_secs(), 0.002);
        shared.land_seek(30.0);
        assert_eq!(shared.position_secs(), 30.0, "位置得立刻跟到手势上");
        assert_eq!(shared.stream().ring.frames, 0, "旧样本作废");
    }

    #[test]
    fn phase_goes_from_waiting_to_audio_then_fallback() {
        let shared = fresh();
        assert_eq!(shared.phase(), Phase::Waiting);
        shared.mark_appended();
        assert_eq!(shared.phase(), Phase::Live);
        // `player.stop()` 一类的收尾不该把「队列空」当成播完:这里显式失败才算退回。
        shared.give_up();
        assert_eq!(shared.phase(), Phase::GivenUp);
        assert!(shared.drained(), "作废的一路不该还占着在播");
    }

    #[test]
    fn the_decoded_length_starts_unknown_and_rejects_bad_numbers() {
        // 进度条的分母只有一个来源可信:解码器从容器头报出的那一个。
        let shared = fresh();
        assert_eq!(shared.real_secs(), None, "解码器还没建好,不该瞎报一个总长");
        shared.set_real_secs(469.2);
        assert_eq!(shared.real_secs(), Some(469.2));
        // 坏数一律不收:已经记下的那一个不能被冲掉,上层宁可退回元数据。
        shared.set_real_secs(0.0);
        shared.set_real_secs(-3.0);
        shared.set_real_secs(f64::NAN);
        assert_eq!(shared.real_secs(), Some(469.2), "坏数不该抹掉已有的总长");
    }

    #[test]
    fn a_dead_thread_sends_seek_back_to_the_sink() {
        // 解码线程收工后 seek 投不进去,由 sink 重开一轨(单曲循环回头走的正是这条路)。
        let shared = fresh();
        shared.mark_dead();
        assert!(!shared.request_seek(0.0));
    }

    #[test]
    fn the_ring_never_looses_frames_when_it_wraps() {
        let mut ring = Ring::new(2);
        let cap = ring.cap as u32;
        // 一路灌到跨过末尾:头尾来回绕,取出来的必须按灌进去的顺序。
        let mut taken = 0u32;
        let mut pushed = 0u32;
        while pushed < cap + 5 {
            while ring.room() < 1 {
                let mut out = [0.0; MAX_CH];
                assert!(ring.take_frame(&mut out), "没排空前不该取到空");
                assert_eq!((out[0], out[1]), (taken as f32, -(taken as f32)));
                taken += 1;
            }
            let value = pushed as f32;
            ring.push_frame(&[value, -value]);
            pushed += 1;
        }
        // 剩下的依次读干净,序号得接得上。
        let mut out = [0.0; MAX_CH];
        while taken < pushed {
            assert!(ring.take_frame(&mut out));
            assert_eq!(
                (out[0], out[1]),
                (taken as f32, -(taken as f32)),
                "回绕处该接得上"
            );
            taken += 1;
        }
        assert!(!ring.take_frame(&mut out), "排空后该安静地返回 false");
    }

    #[test]
    fn hint_comes_from_the_path_not_the_query_string() {
        assert_eq!(
            format_hint("https://cdn/a/b.mp3?token=x").as_deref(),
            Some("mp3")
        );
        assert_eq!(
            format_hint("https://cdn/a/b.flac#t").as_deref(),
            Some("flac")
        );
        assert_eq!(format_hint("https://cdn/a/b.FLAC").as_deref(), Some("flac"));
        assert_eq!(
            format_hint("https://cdn/a/1234.5678"),
            None,
            "纯数字后缀是 ID"
        );
        assert_eq!(format_hint("https://cdn/a/b"), None);
    }

    // ---------------------------------------------------------------------
    // 磁盘缓存
    // ---------------------------------------------------------------------

    /// 带签名的地址:键只认去掉签名后的那半截,所以换签名不换缓存。
    const SIGNED: &str = "https://p.dbankcdn.cn/a/b.mp3?sign=111";

    /// 一个不会相互撞车的临时目录。这几例直接读写文件系统,各开一个才互不干扰。
    fn scratch(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("mingsi-audio-{tag}-{stamp}"))
    }

    fn body(n: u32) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }

    fn cached(dir: &Path, all: Vec<u8>) -> CachedFetch<FakeFetch> {
        CachedFetch::new(FakeFetch::new(all), Some(dir.to_path_buf()), SIGNED)
    }

    #[test]
    fn a_cached_prefix_answers_without_touching_the_network() {
        let dir = scratch("reuse");
        let all = body(2048);
        let mut first = cached(&dir, all.clone());
        let (bytes, total, ranged) = first.get(SIGNED, 0, 1024).unwrap();
        assert_eq!(bytes, all[..1024]);
        assert_eq!(total, Some(2048));
        assert!(ranged);
        drop(first);
        // 换一个新实例、换一个签名:同一首的开头该从盘上来,一条请求都不发。
        let mut again = cached(&dir, all.clone());
        let before = again.net.calls.load(Ordering::SeqCst);
        let (bytes, _, _) = again.get(SIGNED, 0, 1024).unwrap();
        assert_eq!(bytes, all[..1024], "落下去的字节得原样还回来");
        assert_eq!(
            again.net.calls.load(Ordering::SeqCst),
            before,
            "命中就不该回源"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_partial_hit_hands_the_rest_back_to_the_origin() {
        let dir = scratch("partial");
        let all = body(4096);
        let mut fetch = cached(&dir, all.clone());
        fetch.get(SIGNED, 0, 512).unwrap();
        assert_eq!(fetch.have, 512);
        // 要得多、存得少:先把盘上那 512 字节交出去,而不是整块退回源。
        let (bytes, _, _) = fetch.get(SIGNED, 0, 4096).unwrap();
        assert_eq!(bytes, all[..512]);
        assert_eq!(fetch.have, 512, "命中不改动落盘进度");
        // 从衔接的地方接着要:这才该是一次真正的回源。
        let before = fetch.net.calls.load(Ordering::SeqCst);
        let (bytes, _, _) = fetch.get(SIGNED, 512, 512).unwrap();
        assert_eq!(bytes, all[512..1024]);
        assert_eq!(fetch.net.calls.load(Ordering::SeqCst), before + 1);
        assert_eq!(fetch.have, 1024, "接上的那段得记进进度里");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hole_stops_the_writing_but_not_the_playing() {
        let dir = scratch("hole");
        let all = body(8192);
        let mut fetch = cached(&dir, all.clone());
        fetch.get(SIGNED, 0, 512).unwrap();
        // 用户拖到了没下过的地方:这段照给,但洞前面的字节补不上,从此别再尝试落盘。
        let (bytes, _, _) = fetch.get(SIGNED, 3000, 512).unwrap();
        assert_eq!(bytes, all[3000..3512]);
        assert_eq!(fetch.have, 512, "断档的那段不该被接到文件末尾");
        // 回到连续处也不写了:`appending` 已经关掉,省得后面每一块都白试一次。
        fetch.get(SIGNED, 512, 512).unwrap();
        assert_eq!(fetch.have, 512);
        let file = cache::file_for(&dir, &cache::cache_key(SIGNED).unwrap());
        assert_eq!(std::fs::metadata(file).unwrap().len(), AUDIO_HEADER + 512);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_is_not_a_cache_gets_replaced() {
        let dir = scratch("junk");
        std::fs::create_dir_all(&dir).unwrap();
        let path = cache::file_for(&dir, &cache::cache_key(SIGNED).unwrap());
        std::fs::write(&path, vec![9u8; 4096]).unwrap();
        let mut fetch = cached(&dir, body(1024));
        fetch.get(SIGNED, 0, 512).unwrap();
        assert_eq!(fetch.have, 512, "认不出的旧文件该让位给一份新缓存");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_total_length_survives_the_restart() {
        let dir = scratch("header");
        let all = body(1024);
        {
            let mut fetch = cached(&dir, all.clone());
            fetch.get(SIGNED, 0, 1024).unwrap();
        }
        let path = cache::file_for(&dir, &cache::cache_key(SIGNED).unwrap());
        let (have, total) = read_header(&path).expect("写完就该认得这个头");
        assert_eq!((have, total), (1024, 1024));
        // 整曲都在盘上了:往后每一块都不该再联网。
        let mut again = cached(&dir, all.clone());
        let before = again.net.calls.load(Ordering::SeqCst);
        let (bytes, reported, _) = again.get(SIGNED, 500, 524).unwrap();
        assert_eq!(bytes, all[500..1024]);
        assert_eq!(
            reported,
            Some(1024),
            "总长要从头里给出来,否则分块边界算不准"
        );
        assert_eq!(again.net.calls.load(Ordering::SeqCst), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_sink_without_a_dir_just_forwards() {
        let all = body(1024);
        let mut fetch = CachedFetch::new(FakeFetch::new(all.clone()), None, SIGNED);
        let (bytes, total, ranged) = fetch.get(SIGNED, 0, 512).unwrap();
        assert_eq!(bytes, all[..512]);
        assert_eq!(total, Some(1024));
        assert!(ranged);
        assert_eq!(fetch.have, 0, "没地方存就不该记落盘的账");
    }
}
