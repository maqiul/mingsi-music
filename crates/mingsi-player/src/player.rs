//! 播放编排器:把三层能力串成「搜索 → 取流 → 播放」的完整链路。
//!
//! 职责边界:
//! - **不做**真实音频解码 / 设备输出(那是 [`AudioSink`] 实现方的事);
//! - **不做**协议 / 存储细节(委托给 [`PlayableSource`] 与 [`Library`]);
//! - 只做「此刻该放哪首、从哪个源取流、歌词同步到哪一行、放完切哪首」这套状态机。

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use mingsi_library::{Library, PlaylistId, SourceRef};
use mingsi_lyrics::Lyrics;
use mingsi_lyrics::timing::Progress;
use mingsi_proto::error::SourceError;
use mingsi_proto::types::{LyricLine, Page, Playback, Track};

use crate::error::{PlayerError, Result};
use crate::model::{NowPlaying, PlayMode, QueueEntry, RecordingId, Rng, track_from_source_ref};
use crate::sink::{AudioSink, NullSink, SinkState, StreamTarget};
use crate::source::{PlayableSource, SourceRegistry};

/// 默认音质标识,原样透传给音源的 `resolve`。不同平台各自解释。
const DEFAULT_QUALITY: &str = "standard";

/// 歌词缓存的新鲜期。平台偶尔会补词、修时间轴,过期就重问一回;
/// 而三十天内把同一首听第二遍是常驻场景,省下那一次插件往返就够本。
const LYRIC_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// 播放编排器。持有曲库、音源表、一路音频输出与当前播放状态。
pub struct Player {
    library: Library,
    sources: SourceRegistry,
    sink: Box<dyn AudioSink>,
    queue: Vec<QueueEntry>,
    current: Option<usize>,
    now_playing: Option<NowPlaying>,
    mode: PlayMode,
    quality: String,
    volume: f32,
    // 随机模式:一个本轮次顺序 + 轮内游标。
    shuffle_order: Vec<usize>,
    shuffle_pos: usize,
    rng_seed: u64,
}

impl Player {
    // -- 构造 --------------------------------------------------------------

    /// 用无设备 [`NullSink`] 起一个播放器(测试 / 无头)。
    pub fn new(library: Library) -> Self {
        Self::with_sink(library, Box::new(NullSink::new()))
    }

    /// 接入自定义音频后端。
    pub fn with_sink(library: Library, sink: Box<dyn AudioSink>) -> Self {
        Self {
            library,
            sources: SourceRegistry::new(),
            sink,
            queue: Vec::new(),
            current: None,
            now_playing: None,
            mode: PlayMode::default(),
            quality: DEFAULT_QUALITY.to_string(),
            volume: 1.0,
            shuffle_order: Vec::new(),
            shuffle_pos: 0,
            rng_seed: default_seed(),
        }
    }

    // -- 装配 --------------------------------------------------------------

    /// 注册一个音源(同 id 覆盖)。
    pub fn register_source(&mut self, source: Arc<dyn PlayableSource>) {
        self.sources.register(source);
    }

    pub fn source(&self, id: &str) -> Option<Arc<dyn PlayableSource>> {
        self.sources.get(id)
    }

    pub fn source_ids(&self) -> &[String] {
        self.sources.ids()
    }

    pub fn sources(&self) -> &SourceRegistry {
        &self.sources
    }

    /// 直接读底层曲库(收藏 / 歌单之外的复杂查询走这里)。
    pub fn library(&self) -> &Library {
        &self.library
    }

    pub fn set_quality(&mut self, quality: impl Into<String>) {
        self.quality = quality.into();
    }

    pub fn quality(&self) -> &str {
        &self.quality
    }

    pub fn set_mode(&mut self, mode: PlayMode) {
        self.mode = mode;
        if mode == PlayMode::Shuffle {
            self.reshuffle();
        }
    }

    pub fn mode(&self) -> PlayMode {
        self.mode
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
        self.sink.set_volume(self.volume);
    }

    pub fn volume(&self) -> f32 {
        self.volume
    }

    /// 固定随机种子,便于测试复现洗牌顺序。
    pub fn set_shuffle_seed(&mut self, seed: u64) {
        self.rng_seed = seed;
        if self.mode == PlayMode::Shuffle {
            self.reshuffle();
        }
    }

    // -- 搜索 --------------------------------------------------------------

    /// 单源首页搜索。
    pub fn search(&self, source_id: &str, query: &str, limit: u32) -> Result<Vec<Track>> {
        Ok(self.search_page(source_id, query, "", limit)?.items)
    }

    /// 单源分页搜索。
    pub fn search_page(
        &self,
        source_id: &str,
        query: &str,
        cursor: &str,
        limit: u32,
    ) -> Result<Page<Track>> {
        let client = self
            .sources
            .get(source_id)
            .ok_or_else(|| PlayerError::SourceNotRegistered(source_id.to_string()))?;
        Ok(client.search(query, cursor, limit)?)
    }

    /// 跨所有支持搜索的音源聚合,单个源失败(含不支持)静默跳过。
    pub fn search_all(&self, query: &str, limit: u32) -> Result<Vec<Track>> {
        let mut out = Vec::new();
        for client in self.sources.iter() {
            if !client.supports("search") {
                continue;
            }
            if let Ok(page) = client.search(query, "", limit) {
                out.extend(page.items);
            }
        }
        Ok(out)
    }

    // -- 入库 --------------------------------------------------------------

    /// 把一条平台曲目并入本地库,返回录音行 ID。
    pub fn ingest(&mut self, track: &Track) -> Result<RecordingId> {
        Ok(self.library.upsert_track(track)?)
    }

    // -- 队列 --------------------------------------------------------------

    /// 用一组录音 ID 覆盖当前队列,`start` 为起始下标;顺便同步进库。
    /// 库中已不存在的 ID 会被跳过。不会自动起播。
    pub fn set_queue(&mut self, ids: &[RecordingId], start: usize) -> Result<()> {
        let mut entries = Vec::new();
        let mut kept = Vec::new();
        for &id in ids {
            if let Some(rec) = self.library.get_recording(id)? {
                entries.push(QueueEntry::from_recording(&rec));
                kept.push(id);
            }
        }
        self.queue = entries;
        self.current = if kept.is_empty() {
            None
        } else {
            Some(start.min(kept.len() - 1))
        };
        self.now_playing = None;
        if self.mode == PlayMode::Shuffle {
            self.reshuffle();
        }
        self.library.set_queue(&kept, self.current.unwrap_or(0))?;
        Ok(())
    }

    /// 从曲库恢复上次的队列与当前下标(启动时调用)。
    /// 队列为空时是空操作;库里已不存在的录音行会被跳过。
    pub fn restore_queue(&mut self) -> Result<()> {
        let (ids, current) = self.library.queue()?;
        if ids.is_empty() {
            return Ok(());
        }
        let mut entries = Vec::with_capacity(ids.len());
        let mut kept_current = None;
        for (pos, rid) in ids.iter().enumerate() {
            let Some(rec) = self.library.get_recording(*rid)? else {
                continue;
            };
            if pos == current {
                kept_current = Some(entries.len());
            }
            entries.push(QueueEntry::from_recording(&rec));
        }
        if entries.is_empty() {
            return Ok(());
        }
        self.current = Some(kept_current.unwrap_or_else(|| current.min(entries.len() - 1)));
        self.queue = entries;
        self.now_playing = None;
        self.shuffle_order.clear();
        self.shuffle_pos = 0;
        if self.mode == PlayMode::Shuffle {
            let keep = self.current;
            self.reshuffle();
            // 洗牌那句「本轮从第一首开始」是给新一轮用的,不该盖掉恢复出来的落点:
            // 否则随机模式下开机播放条显示一首,按下播放键放的是另一首。
            if let Some(at) = keep
                && let Some(pos) = self.shuffle_order.iter().position(|&i| i == at)
            {
                self.shuffle_pos = pos;
                self.current = Some(at);
            }
        }
        Ok(())
    }

    /// 追加一条到队尾。库里已经没有的 ID 不报错也不占位 —— 列表那一页可能是
    /// 几分钟前拉回来的,排不进去就算了。队列原本为空则落点指到第一条,但只是
    /// 「排好了等着」,并不起播:从列表上点「加入队列」就把音乐切走,是拿别人的
    /// 听感换自己的方便。随机模式不用在这里特殊照顾:下一首时 `advance_shuffle`
    /// 发现序列长度对不上会自己重洗。
    pub fn enqueue(&mut self, id: RecordingId) -> Result<()> {
        if let Some(rec) = self.library.get_recording(id)? {
            self.queue.push(QueueEntry::from_recording(&rec));
            if self.current.is_none() {
                self.current = Some(0);
            }
            self.persist_queue()?;
        }
        Ok(())
    }

    /// 以收藏列表建队。
    pub fn queue_from_favorites(&mut self, start: usize) -> Result<()> {
        let ids: Vec<RecordingId> = self
            .library
            .list_favorites()?
            .into_iter()
            .map(|r| r.id)
            .collect();
        self.set_queue(&ids, start)
    }

    /// 以本地歌单建队。
    pub fn queue_from_playlist(&mut self, playlist: PlaylistId, start: usize) -> Result<()> {
        let ids = self.library.playlist_recording_ids(playlist)?;
        self.set_queue(&ids, start)
    }

    /// 建队并立即从 `start` 起播。
    pub fn play_queue(&mut self, ids: &[RecordingId], start: usize) -> Result<()> {
        self.set_queue(ids, start)?;
        self.play_current()
    }

    fn persist_queue(&self) -> Result<()> {
        let ids: Vec<RecordingId> = self.queue.iter().map(|e| e.recording_id).collect();
        self.library.set_queue(&ids, self.current.unwrap_or(0))?;
        Ok(())
    }

    /// 跳到队列指定项并立即播放。越界不静默纠正,交给调用方报给用户。
    pub fn play_at(&mut self, index: usize) -> Result<()> {
        if index >= self.queue.len() {
            return Err(PlayerError::QueueIndexOutOfBounds(index));
        }
        self.current = Some(index);
        self.persist_queue()?;
        self.play_current()
    }

    /// 删除指定项。删掉的是当前曲目时先停止播放,并把当前下标落到下一首
    /// (队尾删除则落到上一首);返回是否删的是当前项,调用方据此决定要不要续播。
    pub fn remove_at(&mut self, index: usize) -> Result<bool> {
        if index >= self.queue.len() {
            return Err(PlayerError::QueueIndexOutOfBounds(index));
        }
        let was_current = self.current == Some(index);
        if was_current {
            self.sink.stop();
            self.now_playing = None;
        }
        self.queue.remove(index);
        // 随机序列里存的是队列下标:被删的那一格丢掉,它后面的整体左移一格。
        self.shuffle_order.retain(|slot| *slot != index);
        for slot in &mut self.shuffle_order {
            if *slot > index {
                *slot -= 1;
            }
        }
        self.shuffle_pos = self
            .shuffle_pos
            .min(self.shuffle_order.len().saturating_sub(1));
        self.current = match self.current {
            _ if self.queue.is_empty() => None,
            Some(_) if was_current => Some(index.min(self.queue.len() - 1)),
            Some(cur) if index < cur => Some(cur - 1),
            other => other,
        };
        self.persist_queue()?;
        Ok(was_current)
    }

    /// 清空队列并停止播放,同时把空队列落库。
    pub fn clear_queue(&mut self) -> Result<()> {
        self.sink.stop();
        self.queue.clear();
        self.current = None;
        self.now_playing = None;
        self.shuffle_order.clear();
        self.shuffle_pos = 0;
        self.library.clear_queue()?;
        Ok(())
    }

    // -- 播放核心 ----------------------------------------------------------

    /// 完整链路示范:搜索某源首页 → 取第一条 → 入库 → 建队 → 起播。返回 (命中数, 录音 ID)。
    pub fn search_and_play(
        &mut self,
        source_id: &str,
        query: &str,
        limit: u32,
    ) -> Result<(usize, RecordingId)> {
        let tracks = self.search(source_id, query, limit)?;
        let count = tracks.len();
        let track = tracks
            .into_iter()
            .next()
            .ok_or_else(|| SourceError::NotFound("搜索没有命中任何曲目".into()))?;
        let rid = self.play_track(&track)?;
        Ok((count, rid))
    }

    /// 直接把一条平台曲目入库并单曲起播。
    pub fn play_track(&mut self, track: &Track) -> Result<RecordingId> {
        let rid = self.library.upsert_track(track)?;
        self.set_queue(&[rid], 0)?;
        self.play_current()?;
        Ok(rid)
    }

    /// 解析并播放队列当前项。
    pub fn play_current(&mut self) -> Result<()> {
        let idx = self.current.ok_or(PlayerError::QueueEmpty)?;
        let entry = self.queue.get(idx).ok_or(PlayerError::QueueEmpty)?.clone();
        let (src, playback) = self.resolve_recording(entry.recording_id)?;
        let target = StreamTarget {
            url: playback.url.clone(),
            quality: playback.quality.clone(),
            access: playback.access,
            duration_seconds: playback.duration_seconds.or(entry.duration_seconds),
        };
        self.sink.load(&target);
        self.sink.set_volume(self.volume);
        self.sink.play();
        let lyrics = self.fetch_lyrics(&src.source, &src.platform_track_id);
        self.now_playing = Some(NowPlaying {
            recording_id: entry.recording_id,
            index: idx,
            source_id: src.source.clone(),
            platform_track_id: src.platform_track_id.clone(),
            title: entry.title,
            cover_url: entry.cover_url,
            url: playback.url,
            quality: playback.quality,
            access: playback.access,
            duration_seconds: target.duration_seconds,
            lyrics,
        });
        // 尽力同步当前下标入库,失败不影响正在播的这首。
        let _ = self.library.set_queue_current(idx);
        // 起播真的成功了才记一笔:解析失败、换源重试的那些次不算「听过」。
        // 同样尽力而为 —— 库写不进去不该把已经响起来的歌停下来。
        let _ = self.library.touch_history(entry.recording_id);
        Ok(())
    }

    /// 依次尝试该录音的每个已注册来源,返回第一个能拿到非空地址的 `(来源, 播放信息)`。
    /// 全失败时:优先报登录需求,其次报注册缺失,最后透传首个音源错误。
    fn resolve_recording(&self, rid: RecordingId) -> Result<(SourceRef, Playback)> {
        let refs = self.library.sources_of(rid)?;
        if refs.is_empty() {
            return Err(PlayerError::NoSource(rid));
        }
        let first_source = refs[0].source.clone();
        let mut login_source: Option<String> = None;
        // 「要登录」要连音源那句原因一起抄下来,否则上层只剩一个分类。
        let mut login_reason: Option<String> = None;
        let mut first_err: Option<SourceError> = None;
        let mut any_registered = false;

        for src in refs {
            let Some(client) = self.sources.get(&src.source) else {
                continue;
            };
            any_registered = true;
            if !client.supports("resolve") {
                continue;
            }
            let track = track_from_source_ref(&src);
            match client.resolve(&track, &self.quality) {
                Ok(pb) if !pb.url.trim().is_empty() => return Ok((src, pb)),
                Ok(_) => {} // 地址为空,换下一个来源再试
                Err(e) => {
                    if let SourceError::Login(reason) = &e
                        && login_source.is_none()
                    {
                        login_source = Some(src.source.clone());
                        login_reason = Some(reason.clone());
                    }
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }

        if let Some(source_id) = login_source {
            // 音源没说原因也不能空着:得留下一句用户能照着做的话。
            let reason = login_reason
                .filter(|r| !r.trim().is_empty())
                .unwrap_or_else(|| "凭据已失效,请重新登录".to_string());
            return Err(PlayerError::NeedsLogin { source_id, reason });
        }
        if !any_registered {
            return Err(PlayerError::SourceNotRegistered(first_source));
        }
        match first_err {
            Some(e) => Err(e.into()),
            None => Err(PlayerError::NoPlayableStream(rid)),
        }
    }

    /// 尽力拉歌词;不支持、出错或空都当作「没有词」而非致命错误。
    ///
    /// 先问曲库再问插件:重听同一首是常驻场景,而一首词的寿命远比一次会话长。
    /// 「问过但确实没词」也占一格,所以空结果同样入库 —— 否则每一遍都白请一次插件。
    fn fetch_lyrics(&self, source_id: &str, platform_id: &str) -> Option<Lyrics> {
        let client = self.sources.get(source_id)?;
        if let Some(known) = self.cached_lyrics(source_id, platform_id) {
            return known;
        }
        if !client.supports("lyrics") {
            return None;
        }
        let lines = client.lyrics(platform_id).ok()?;
        // 存不进去只是下次重问一回,不值得把已经响起来的歌停下来。
        let _ = self.library.set_lyric_cache(source_id, platform_id, &lines);
        if lines.is_empty() {
            None
        } else {
            Some(Lyrics::new(lines))
        }
    }

    /// 曲库里那一格还能不能用。外层的双层 `Option` 是为了把两种「没词」分开:
    /// `None` = 没存过或存老了,该去问插件;`Some(None)` = 存过,确实没词。
    fn cached_lyrics(&self, source_id: &str, platform_id: &str) -> Option<Option<Lyrics>> {
        let hit = self
            .library
            .lyric_cache(source_id, platform_id)
            .ok()
            .flatten()?;
        if !lyric_fresh(hit.fetched_at, clock_ms()) {
            return None;
        }
        if hit.lines.is_empty() {
            return Some(None);
        }
        Some(Some(Lyrics::new(hit.lines)))
    }

    // -- 传输控制 ----------------------------------------------------------

    /// 有当前曲目则继续播;否则从头起播队列。
    pub fn play(&mut self) -> Result<()> {
        if self.now_playing.is_some() {
            self.sink.play();
            Ok(())
        } else {
            self.play_current()
        }
    }

    pub fn pause(&mut self) {
        self.sink.pause();
    }

    pub fn resume(&mut self) {
        self.sink.play();
    }

    /// 停止并清空当前曲目(队列保留)。
    pub fn stop(&mut self) {
        self.sink.stop();
        self.now_playing = None;
    }

    pub fn seek(&mut self, secs: f64) {
        self.sink.seek(secs);
    }

    /// 下一首(按播放模式)。顺序模式到队尾会停止。
    ///
    /// 名字与 `Iterator::next` 撞了,但播放器不是迭代器:队列不消费、
    /// 播放模式会影响落点、到达末尾会停下来而不是返回 `None`,所以保留 `next`/`prev` 这对惯用名。
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<()> {
        let len = self.queue.len();
        if len == 0 {
            return Err(PlayerError::QueueEmpty);
        }
        let cur = self.current.unwrap_or(0);
        match self.mode {
            PlayMode::OneLoop => {} // 重播当前
            PlayMode::Sequential => {
                if cur + 1 >= len {
                    self.stop();
                    return Ok(());
                }
                self.current = Some(cur + 1);
            }
            PlayMode::ListLoop => self.current = Some((cur + 1) % len),
            PlayMode::Shuffle => {
                let n = self.advance_shuffle(len);
                self.current = Some(n);
            }
        }
        self.play_current()
    }

    /// 上一首。已播超过 3 秒时算「重听当前」,与常规播放器一致。
    pub fn prev(&mut self) -> Result<()> {
        let len = self.queue.len();
        if len == 0 {
            return Err(PlayerError::QueueEmpty);
        }
        if self.sink.position_secs() > 3.0 {
            self.sink.seek(0.0);
            return Ok(());
        }
        let cur = self.current.unwrap_or(0);
        match self.mode {
            PlayMode::OneLoop => {}
            PlayMode::Sequential => self.current = Some(cur.saturating_sub(1)),
            PlayMode::ListLoop => self.current = Some((cur + len - 1) % len),
            PlayMode::Shuffle => {
                let n = self.rewind_shuffle(len);
                self.current = Some(n);
            }
        }
        self.play_current()
    }

    /// 后端报告当前曲目播完时调用。
    pub fn on_finished(&mut self) -> Result<()> {
        match self.mode {
            PlayMode::OneLoop => {
                self.sink.seek(0.0);
                self.sink.play();
                Ok(())
            }
            _ => self.next(),
        }
    }

    /// 轮询:若后端已报播完则推进,返回是否发生了切歌。宿主定时调用。
    pub fn poll_finished(&mut self) -> Result<bool> {
        if self.now_playing.is_some() && self.sink.is_finished() {
            self.on_finished()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    // -- 收藏 --------------------------------------------------------------

    pub fn toggle_favorite(&mut self, rid: RecordingId) -> Result<bool> {
        Ok(self.library.toggle_favorite(rid)?)
    }

    pub fn is_favorite(&self, rid: RecordingId) -> Result<bool> {
        Ok(self.library.is_favorite(rid)?)
    }

    /// 收藏 / 取消收藏当前曲目。
    pub fn favorite_current(&mut self) -> Result<Option<bool>> {
        match self.now_playing.as_ref().map(|n| n.recording_id) {
            Some(rid) => Ok(Some(self.library.toggle_favorite(rid)?)),
            None => Ok(None),
        }
    }

    // -- 状态查询 ----------------------------------------------------------

    pub fn now_playing(&self) -> Option<&NowPlaying> {
        self.now_playing.as_ref()
    }

    pub fn current_index(&self) -> Option<usize> {
        self.current
    }

    pub fn queue(&self) -> &[QueueEntry] {
        &self.queue
    }

    pub fn queue_len(&self) -> usize {
        self.queue.len()
    }

    pub fn position_secs(&self) -> f64 {
        self.sink.position_secs()
    }

    pub fn duration_secs(&self) -> Option<f64> {
        // 解码器报出的真实总长优先。曲库那一条是平台元数据,实测会跟实物对不上;
        // 拿它当分母,进度条就能在实物还没放完时一路冲到 100% 停在那儿。
        if let Some(real) = self
            .sink
            .real_duration_secs()
            .filter(|secs| secs.is_finite() && *secs > 0.0)
        {
            return Some(real);
        }
        self.now_playing.as_ref().and_then(|n| n.duration_seconds)
    }

    /// 整曲进度 0.0~1.0(时长未知时返回 0.0)。
    pub fn fraction(&self) -> f64 {
        match (self.position_secs(), self.duration_secs()) {
            (p, Some(d)) if d > 0.0 => (p / d).clamp(0.0, 1.0),
            _ => 0.0,
        }
    }

    pub fn state(&self) -> SinkState {
        self.sink.state()
    }

    pub fn is_playing(&self) -> bool {
        self.sink.state() == SinkState::Playing
    }

    pub fn has_lyrics(&self) -> bool {
        self.lyrics().is_some_and(|l| !l.is_empty())
    }

    pub fn lyrics(&self) -> Option<&Lyrics> {
        self.now_playing.as_ref()?.lyrics.as_ref()
    }

    /// 当前播放位置对应的歌词行。
    pub fn current_line(&self) -> Option<&LyricLine> {
        let t = self.sink.position_secs();
        self.lyrics()?.active(t)
    }

    /// 当前歌词行进度。
    pub fn lyric_progress(&self) -> Option<Progress> {
        let t = self.sink.position_secs();
        self.lyrics()?.progress(t)
    }

    // -- 随机模式内部 ------------------------------------------------------

    fn bump_seed(&mut self) -> u64 {
        self.rng_seed = self
            .rng_seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.rng_seed
    }

    fn reshuffle(&mut self) {
        let mut rng = Rng::new(self.bump_seed());
        self.shuffle_order = (0..self.queue.len()).collect();
        rng.shuffle(&mut self.shuffle_order);
        self.shuffle_pos = 0;
        // 本轮从洗牌后的第一首开始,否则 current 仍停在队列下标会漏掉 order 首元素。
        if let Some(&first) = self.shuffle_order.first() {
            self.current = Some(first);
        }
    }

    fn advance_shuffle(&mut self, len: usize) -> usize {
        if self.shuffle_order.len() != len {
            self.reshuffle();
        }
        self.shuffle_pos += 1;
        if self.shuffle_pos >= self.shuffle_order.len() {
            self.reshuffle();
        }
        self.shuffle_order[self.shuffle_pos]
    }

    fn rewind_shuffle(&mut self, len: usize) -> usize {
        if self.shuffle_order.len() != len {
            self.reshuffle();
        }
        if self.shuffle_pos == 0 {
            self.shuffle_pos = self.shuffle_order.len().saturating_sub(1);
        } else {
            self.shuffle_pos -= 1;
        }
        self.shuffle_order[self.shuffle_pos]
    }
}

fn default_seed() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x243F_6A88_85A3_08D3)
}

/// 墙钟毫秒。歌词缓存的新旧靠它做减法,所以不能是 `Instant`:
/// 那个从进程起步算,而入库的时刻是绝对时间,两者不在一个原点上。
fn clock_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 这一份歌词缓存还能不能用。时间戳是存进库那一刻的墙钟,机器钟跳过就会算出
/// 「未来存的」—— 那一律当过期:宁可重问一次,也别拿一个说不清的值永远挡住更新。
fn lyric_fresh(fetched_at: i64, now: i64) -> bool {
    now >= fetched_at && now.saturating_sub(fetched_at) <= LYRIC_TTL_MS
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 24 * 60 * 60 * 1000;

    #[test]
    fn lyric_freshness_is_a_plain_subtraction() {
        let now = 1_770_000_000_000;
        assert!(lyric_fresh(now, now), "刚存的一定新鲜");
        assert!(lyric_fresh(now - DAY, now));
        assert!(lyric_fresh(now - 30 * DAY, now), "卡到上限仍然能用");
        assert!(!lyric_fresh(now - 31 * DAY, now), "过期的就该重问一次");
        // 未来的时间戳说明钟跳过,不能因此永远命中。
        assert!(!lyric_fresh(now + DAY, now));
        // 减法必须饱和:跨到整数边界不能 panic,也不能反过来永远成立。
        assert!(!lyric_fresh(i64::MIN, i64::MAX));
    }
}
