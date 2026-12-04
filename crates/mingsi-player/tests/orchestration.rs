//! 端到端编排测试:用内存假音源与可控音频后端跑完整「搜索→取流→播放」链路,
//! 不依赖任何子进程或真实音频设备。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use mingsi_library::Library;
use mingsi_player::{
    Access, AudioSink, LyricLine, Page, PlayMode, PlayableSource, Playback, Player, PlayerError,
    SinkState, SourceError, StreamTarget, Track,
};
use mingsi_proto::types::Artist;

// ---------------------------------------------------------------------------
// 假音源
// ---------------------------------------------------------------------------

struct FakeSource {
    id: String,
    caps: Vec<&'static str>,
    tracks: Vec<Track>,
    urls: HashMap<String, String>,
    login: Vec<String>,
    blank: Vec<String>,
    missing: Vec<String>,
    lyrics: HashMap<String, Vec<LyricLine>>,
    /// 被叫了几次取词。缓存生效与否只能这么数出来。
    lyric_calls: Arc<AtomicUsize>,
}

impl FakeSource {
    fn new(id: &str) -> Self {
        Self {
            id: id.into(),
            caps: vec!["search", "resolve", "lyrics"],
            tracks: Vec::new(),
            urls: HashMap::new(),
            login: Vec::new(),
            blank: Vec::new(),
            missing: Vec::new(),
            lyrics: HashMap::new(),
            lyric_calls: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl PlayableSource for FakeSource {
    fn id(&self) -> &str {
        &self.id
    }
    fn supports(&self, c: &str) -> bool {
        self.caps.contains(&c)
    }
    fn search(&self, q: &str, _cursor: &str, _limit: u32) -> Result<Page<Track>, SourceError> {
        if !self.supports("search") {
            return Err(SourceError::Unsupported("不支持搜索".into()));
        }
        let items = self
            .tracks
            .iter()
            .filter(|t| q.is_empty() || t.title.contains(q))
            .cloned()
            .collect();
        Ok(Page {
            items,
            next_cursor: String::new(),
            has_more: false,
        })
    }
    fn resolve(&self, t: &Track, _q: &str) -> Result<Playback, SourceError> {
        if !self.supports("resolve") {
            return Err(SourceError::Unsupported("不支持解析".into()));
        }
        if self.login.iter().any(|x| x == &t.id) {
            return Err(SourceError::Login("请先登录".into()));
        }
        if self.missing.iter().any(|x| x == &t.id) {
            return Err(SourceError::NotFound("已下架".into()));
        }
        if self.blank.iter().any(|x| x == &t.id) {
            return Ok(Playback {
                url: String::new(),
                ..Default::default()
            });
        }
        match self.urls.get(&t.id) {
            Some(u) => Ok(Playback {
                url: u.clone(),
                quality: "standard".into(),
                access: Access::Full,
                duration_seconds: t.duration_seconds,
                ..Default::default()
            }),
            None => Err(SourceError::NotFound("查无此曲".into())),
        }
    }
    fn lyrics(&self, id: &str) -> Result<Vec<LyricLine>, SourceError> {
        if !self.supports("lyrics") {
            return Err(SourceError::Unsupported("不支持歌词".into()));
        }
        self.lyric_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.lyrics.get(id).cloned().unwrap_or_default())
    }
}

// ---------------------------------------------------------------------------
// 可控音频后端(用 Arc 从测试侧翻「已播完」)
// ---------------------------------------------------------------------------

struct SharedSink {
    finished: Arc<AtomicBool>,
    position: f64,
    state: SinkState,
}

impl AudioSink for SharedSink {
    fn load(&mut self, _t: &StreamTarget) {
        self.position = 0.0;
        self.finished.store(false, Ordering::SeqCst);
        self.state = SinkState::Idle;
    }
    fn play(&mut self) {
        self.state = SinkState::Playing;
    }
    fn pause(&mut self) {
        self.state = SinkState::Paused;
    }
    fn stop(&mut self) {
        self.state = SinkState::Stopped;
        self.position = 0.0;
    }
    fn seek(&mut self, secs: f64) {
        self.position = secs.max(0.0);
    }
    fn set_volume(&mut self, _v: f32) {}
    fn position_secs(&self) -> f64 {
        self.position
    }
    fn state(&self) -> SinkState {
        self.state
    }
    fn is_finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------------
// 辅助构造
// ---------------------------------------------------------------------------

fn track(source: &str, id: &str, title: &str) -> Track {
    Track {
        source: source.into(),
        id: id.into(),
        title: title.into(),
        artists: vec![Artist {
            name: "歌手".into(),
            ..Default::default()
        }],
        album: None,
        cover_url: None,
        duration_seconds: Some(180.0),
        version: None,
    }
}

fn line(time: f64, text: &str) -> LyricLine {
    LyricLine {
        time,
        text: text.into(),
        translation: None,
        romanization: None,
        words: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[test]
fn search_returns_matching_tracks() {
    let mut fs = FakeSource::new("fake");
    fs.tracks = vec![track("fake", "t1", "晴天"), track("fake", "t2", "安静")];
    let mut p = Player::new(Library::open_in_memory().unwrap());
    p.register_source(Arc::new(fs));

    let got = p.search("fake", "晴", 10).unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].title, "晴天");
}

#[test]
fn full_chain_search_import_resolve_play_with_lyrics() {
    let mut fs = FakeSource::new("fake");
    fs.tracks = vec![track("fake", "t1", "晴天")];
    fs.urls
        .insert("t1".into(), "https://cdn.example.org/x.mp3".into());
    fs.lyrics.insert(
        "t1".into(),
        vec![line(0.0, "故事的小黄花"), line(10.0, "从出生那年就飘着")],
    );

    let mut p = Player::new(Library::open_in_memory().unwrap());
    p.register_source(Arc::new(fs));

    let (count, rid) = p.search_and_play("fake", "晴天", 10).unwrap();
    assert_eq!(count, 1);

    let np = p.now_playing().unwrap();
    assert_eq!(np.recording_id, rid);
    assert_eq!(np.title, "晴天");
    assert_eq!(np.source_id, "fake");
    assert_eq!(np.url, "https://cdn.example.org/x.mp3");
    assert!(p.is_playing());
    assert!(p.has_lyrics());

    // 歌词随播放位置同步。
    p.seek(5.0);
    assert_eq!(p.current_line().unwrap().text, "故事的小黄花");
    p.seek(12.0);
    assert_eq!(p.current_line().unwrap().text, "从出生那年就飘着");
    let prog = p.lyric_progress().unwrap();
    assert_eq!(prog.index, 1);
}

#[test]
fn resolve_falls_back_to_next_source_past_login() {
    let lib = Library::open_in_memory().unwrap();
    // 同一首歌两个平台来源,先入库的 srcA 需要登录。
    let rid = lib.upsert_track(&track("srcA", "ida", "同一首")).unwrap();
    lib.upsert_track(&track("srcB", "idb", "同一首")).unwrap();

    let mut fa = FakeSource::new("srcA");
    fa.login.push("ida".into());
    let mut fb = FakeSource::new("srcB");
    fb.urls
        .insert("idb".into(), "https://cdn.example.org/b.mp3".into());

    let mut p = Player::new(lib);
    p.register_source(Arc::new(fa));
    p.register_source(Arc::new(fb));

    p.set_queue(&[rid], 0).unwrap();
    p.play_current().unwrap();
    let np = p.now_playing().unwrap();
    assert_eq!(np.source_id, "srcB", "登录源应被跳过,换下一个源播");
    assert_eq!(np.url, "https://cdn.example.org/b.mp3");
}

#[test]
fn all_sources_login_reports_needs_login() {
    let lib = Library::open_in_memory().unwrap();
    let rid = lib.upsert_track(&track("srcA", "ida", "付费曲")).unwrap();
    let mut fa = FakeSource::new("srcA");
    fa.login.push("ida".into());

    let mut p = Player::new(lib);
    p.register_source(Arc::new(fa));
    p.set_queue(&[rid], 0).unwrap();

    match p.play_current() {
        Err(mingsi_player::PlayerError::NeedsLogin { source_id, reason }) => {
            assert_eq!(source_id, "srcA");
            // 音源那句原话得跟到界面上,不能只剩一个分类。
            assert_eq!(reason, "请先登录");
            let text = mingsi_player::PlayerError::NeedsLogin { source_id, reason }.to_string();
            assert!(text.contains("srcA") && text.contains("请先登录"), "{text}");
        }
        other => panic!("期望 NeedsLogin,实际 {other:?}"),
    }
}

#[test]
fn unregistered_source_is_reported() {
    let lib = Library::open_in_memory().unwrap();
    let rid = lib.upsert_track(&track("ghost", "g1", "孤岛曲")).unwrap();

    let mut p = Player::new(lib); // 没有任何音源注册
    p.set_queue(&[rid], 0).unwrap();
    match p.play_current() {
        Err(mingsi_player::PlayerError::SourceNotRegistered(s)) => assert_eq!(s, "ghost"),
        other => panic!("期望 SourceNotRegistered,实际 {other:?}"),
    }
}

#[test]
fn blank_url_yields_no_playable_stream() {
    let lib = Library::open_in_memory().unwrap();
    let rid = lib.upsert_track(&track("s", "b1", "空地址")).unwrap();
    let mut fs = FakeSource::new("s");
    fs.blank.push("b1".into());

    let mut p = Player::new(lib);
    p.register_source(Arc::new(fs));
    p.set_queue(&[rid], 0).unwrap();
    assert!(matches!(
        p.play_current(),
        Err(mingsi_player::PlayerError::NoPlayableStream(_))
    ));
}

#[test]
fn favorites_queue_and_sequential_next() {
    let lib = Library::open_in_memory().unwrap();
    let r1 = lib.upsert_track(&track("s", "a", "甲")).unwrap();
    let r2 = lib.upsert_track(&track("s", "b", "乙")).unwrap();
    lib.toggle_favorite(r1).unwrap();
    lib.toggle_favorite(r2).unwrap();

    let mut fs = FakeSource::new("s");
    fs.urls.insert("a".into(), "ua".into());
    fs.urls.insert("b".into(), "ub".into());

    let mut p = Player::new(lib);
    p.register_source(Arc::new(fs));
    p.queue_from_favorites(0).unwrap();
    assert_eq!(p.queue_len(), 2);

    p.play_current().unwrap();
    let first = p.now_playing().unwrap().recording_id;
    p.next().unwrap();
    let second = p.now_playing().unwrap().recording_id;
    assert_ne!(first, second);
    // 顺序模式到队尾停止。
    p.next().unwrap();
    assert!(p.now_playing().is_none());
}

#[test]
fn one_loop_replays_same_track() {
    let lib = Library::open_in_memory().unwrap();
    let r1 = lib.upsert_track(&track("s", "a", "甲")).unwrap();
    let r2 = lib.upsert_track(&track("s", "b", "乙")).unwrap();
    let mut fs = FakeSource::new("s");
    fs.urls.insert("a".into(), "ua".into());
    fs.urls.insert("b".into(), "ub".into());

    let mut p = Player::new(lib);
    p.register_source(Arc::new(fs));
    p.set_queue(&[r1, r2], 0).unwrap();
    p.play_current().unwrap();
    p.set_mode(PlayMode::OneLoop);
    p.next().unwrap();
    assert_eq!(p.current_index(), Some(0), "单曲循环仍停在原曲");
    assert_eq!(p.now_playing().unwrap().recording_id, r1);
}

#[test]
fn list_loop_wraps_around() {
    let lib = Library::open_in_memory().unwrap();
    let r1 = lib.upsert_track(&track("s", "a", "甲")).unwrap();
    let r2 = lib.upsert_track(&track("s", "b", "乙")).unwrap();
    let mut fs = FakeSource::new("s");
    fs.urls.insert("a".into(), "ua".into());
    fs.urls.insert("b".into(), "ub".into());

    let mut p = Player::new(lib);
    p.register_source(Arc::new(fs));
    p.set_mode(PlayMode::ListLoop);
    p.set_queue(&[r1, r2], 0).unwrap();
    p.play_current().unwrap();
    assert_eq!(p.current_index(), Some(0));
    p.next().unwrap();
    assert_eq!(p.current_index(), Some(1));
    p.next().unwrap();
    assert_eq!(p.current_index(), Some(0), "列表循环应回到队首");
}

#[test]
fn shuffle_visits_every_track_per_cycle() {
    let lib = Library::open_in_memory().unwrap();
    let mut ids = Vec::new();
    let mut fs = FakeSource::new("s");
    for (id, url) in [("a", "ua"), ("b", "ub"), ("c", "uc")] {
        ids.push(lib.upsert_track(&track("s", id, "无题")).unwrap());
        fs.urls.insert(id.into(), url.into());
    }

    let mut p = Player::new(lib);
    p.register_source(Arc::new(fs));
    p.set_queue(&ids, 0).unwrap();
    p.set_mode(PlayMode::Shuffle);
    p.set_shuffle_seed(2026);
    p.play_current().unwrap();

    let mut visited = vec![p.current_index().unwrap()];
    for _ in 0..2 {
        p.next().unwrap();
        visited.push(p.current_index().unwrap());
    }
    visited.sort_unstable();
    assert_eq!(visited, vec![0, 1, 2], "一轮随机应不重不漏覆盖全部三首");
}

#[test]
fn shuffle_restore_queue_keeps_the_saved_spot() {
    let lib = Library::open_in_memory().unwrap();
    let mut ids = Vec::new();
    let mut fs = FakeSource::new("s");
    for (id, url) in [("a", "ua"), ("b", "ub"), ("c", "uc")] {
        ids.push(lib.upsert_track(&track("s", id, "无题")).unwrap());
        fs.urls.insert(id.into(), url.into());
    }
    // 上次退在随机模式的第三首:队列与落点都落了库。
    lib.set_queue(&ids, 2).unwrap();

    let mut p = Player::new(lib);
    p.register_source(Arc::new(fs));
    p.set_mode(PlayMode::Shuffle);
    p.set_shuffle_seed(2026);
    p.restore_queue().unwrap();
    assert_eq!(p.current_index(), Some(2), "洗牌不能把恢复出来的落点洗走");

    p.play().unwrap();
    assert_eq!(
        p.now_playing().unwrap().recording_id,
        ids[2],
        "起播的那首要和落点是同一首"
    );
}

#[test]
fn prev_restarts_current_when_past_three_seconds() {
    let lib = Library::open_in_memory().unwrap();
    let r1 = lib.upsert_track(&track("s", "a", "甲")).unwrap();
    let r2 = lib.upsert_track(&track("s", "b", "乙")).unwrap();
    let mut fs = FakeSource::new("s");
    fs.urls.insert("a".into(), "ua".into());
    fs.urls.insert("b".into(), "ub".into());

    let mut p = Player::new(lib);
    p.register_source(Arc::new(fs));
    p.set_queue(&[r1, r2], 1).unwrap();
    p.play_current().unwrap();
    assert_eq!(p.current_index(), Some(1));
    p.seek(10.0);
    p.prev().unwrap();
    // 超过 3 秒:上一首等于重听当前,从头播。
    assert_eq!(p.current_index(), Some(1));
    assert_eq!(p.position_secs(), 0.0);
}

#[test]
fn poll_finished_advances_and_resets_flag() {
    let lib = Library::open_in_memory().unwrap();
    let r1 = lib.upsert_track(&track("s", "a", "甲")).unwrap();
    let r2 = lib.upsert_track(&track("s", "b", "乙")).unwrap();
    let mut fs = FakeSource::new("s");
    fs.urls.insert("a".into(), "ua".into());
    fs.urls.insert("b".into(), "ub".into());

    let finished = Arc::new(AtomicBool::new(false));
    let sink = Box::new(SharedSink {
        finished: finished.clone(),
        position: 0.0,
        state: SinkState::Idle,
    });
    let mut p = Player::with_sink(lib, sink);
    p.register_source(Arc::new(fs));
    p.set_queue(&[r1, r2], 0).unwrap();
    p.play_current().unwrap();
    assert_eq!(p.current_index(), Some(0));

    finished.store(true, Ordering::SeqCst);
    assert!(p.poll_finished().unwrap(), "已播完应切歌");
    assert_eq!(p.current_index(), Some(1));
    assert!(
        !finished.load(Ordering::SeqCst),
        "切歌时 load 应把 finished 复位,避免连续跳"
    );
}

#[test]
fn missing_lyrics_capability_still_plays() {
    let lib = Library::open_in_memory().unwrap();
    let rid = lib.upsert_track(&track("s", "a", "纯音乐")).unwrap();
    let mut fs = FakeSource::new("s");
    fs.caps = vec!["search", "resolve"]; // 不支持歌词
    fs.urls.insert("a".into(), "ua".into());

    let mut p = Player::new(lib);
    p.register_source(Arc::new(fs));
    p.set_queue(&[rid], 0).unwrap();
    p.play_current().unwrap();
    assert_eq!(p.now_playing().unwrap().url, "ua");
    assert!(!p.has_lyrics());
    assert!(p.current_line().is_none());
}

#[test]
fn a_second_playback_of_the_same_song_reuses_the_cached_lyrics() {
    let lib = Library::open_in_memory().unwrap();
    let rid = lib.upsert_track(&track("s", "a", "晴天")).unwrap();
    let mut fs = FakeSource::new("s");
    fs.urls.insert("a".into(), "ua".into());
    fs.lyrics
        .insert("a".into(), vec![line(0.0, "故事的小黄花")]);
    let counter = fs.lyric_calls.clone();

    let mut p = Player::new(lib);
    p.register_source(Arc::new(fs));
    p.set_queue(&[rid], 0).unwrap();
    p.play_current().unwrap();
    assert!(p.has_lyrics());
    assert_eq!(counter.load(Ordering::SeqCst), 1, "第一遍总得问一次");

    // 同一首再来一遍:词该从曲库拿,不该再麻烦插件。
    p.play_current().unwrap();
    assert!(p.has_lyrics(), "命中缓存后歌词还在");
    assert_eq!(counter.load(Ordering::SeqCst), 1, "重听不该再请一次插件");
}

#[test]
fn a_known_empty_answer_is_not_asked_again() {
    let lib = Library::open_in_memory().unwrap();
    let rid = lib.upsert_track(&track("s", "a", "白噪音")).unwrap();
    let mut fs = FakeSource::new("s");
    fs.urls.insert("a".into(), "ua".into());
    // 没往 `lyrics` 里放东西 → 假源回一个空列表,那就是「问过,确实没词」。
    let counter = fs.lyric_calls.clone();

    let mut p = Player::new(lib);
    p.register_source(Arc::new(fs));
    p.set_queue(&[rid], 0).unwrap();
    p.play_current().unwrap();
    assert!(!p.has_lyrics());
    p.play_current().unwrap();
    assert_eq!(
        counter.load(Ordering::SeqCst),
        1,
        "「没词」也是个答案,不能每一遍都重问"
    );
}

#[test]
fn favorite_current_toggles_the_playing_recording() {
    let lib = Library::open_in_memory().unwrap();
    let rid = lib.upsert_track(&track("s", "a", "爱曲")).unwrap();
    let mut fs = FakeSource::new("s");
    fs.urls.insert("a".into(), "ua".into());

    let mut p = Player::new(lib);
    p.register_source(Arc::new(fs));
    p.set_queue(&[rid], 0).unwrap();
    p.play_current().unwrap();

    assert_eq!(p.favorite_current().unwrap(), Some(true));
    assert!(p.is_favorite(rid).unwrap());
}

// ---------------------------------------------------------------------------
// 队列增删改
// ---------------------------------------------------------------------------

/// 三首歌 + 后端的公共夹具。
fn three_track_player() -> (Player, [i64; 3]) {
    let lib = Library::open_in_memory().unwrap();
    let mut ids = [0i64; 3];
    let mut fs = FakeSource::new("s");
    for (ix, (id, url)) in [("a", "ua"), ("b", "ub"), ("c", "uc")]
        .into_iter()
        .enumerate()
    {
        ids[ix] = lib.upsert_track(&track("s", id, id)).unwrap();
        fs.urls.insert(id.into(), url.into());
    }
    let mut p = Player::new(lib);
    p.register_source(Arc::new(fs));
    (p, ids)
}

#[test]
fn play_at_jumps_and_rejects_out_of_bounds() {
    let (mut p, ids) = three_track_player();
    p.set_queue(&ids, 0).unwrap();
    p.play_current().unwrap();

    p.play_at(2).unwrap();
    assert_eq!(p.current_index(), Some(2));
    assert_eq!(p.now_playing().unwrap().recording_id, ids[2]);

    // 越界不静默回头,交给界面报错。
    assert!(matches!(
        p.play_at(3),
        Err(PlayerError::QueueIndexOutOfBounds(3))
    ));
    assert_eq!(p.current_index(), Some(2), "越界不应改动当前下标");
}

#[test]
fn removing_a_non_current_entry_keeps_playback_and_shifts_current() {
    let (mut p, ids) = three_track_player();
    p.set_queue(&ids, 0).unwrap();
    p.play_at(2).unwrap();

    assert!(!p.remove_at(0).unwrap(), "删的不是当前曲目");
    assert_eq!(p.current_index(), Some(1), "当前下标跟着左移");
    assert_eq!(p.now_playing().unwrap().recording_id, ids[2]);
    assert_eq!(
        p.library().queue().unwrap().0,
        vec![ids[1], ids[2]],
        "删除要落库"
    );
}

#[test]
fn removing_the_current_entry_lands_on_the_next_one() {
    let (mut p, ids) = three_track_player();
    p.set_queue(&ids, 0).unwrap();
    p.play_at(1).unwrap();

    assert!(p.remove_at(1).unwrap());
    assert!(p.now_playing().is_none(), "删当前曲目要先停下");
    assert_eq!(p.current_index(), Some(1), "落点应接替同一位置");
    assert_eq!(p.queue()[1].recording_id, ids[2]);

    // 调用方拿到 true 后负责续播落点。
    p.play_current().unwrap();
    assert_eq!(p.now_playing().unwrap().recording_id, ids[2]);
}

#[test]
fn removing_the_tail_current_entry_lands_on_the_previous_one() {
    let (mut p, ids) = three_track_player();
    p.set_queue(&ids[..2], 0).unwrap();
    p.play_at(1).unwrap();

    assert!(p.remove_at(1).unwrap());
    assert_eq!(p.queue_len(), 1);
    assert_eq!(p.current_index(), Some(0));
    assert_eq!(p.queue()[0].recording_id, ids[0]);
}

#[test]
fn removing_the_only_entry_empties_the_queue() {
    let (mut p, ids) = three_track_player();
    p.set_queue(&ids[..1], 0).unwrap();
    p.play_current().unwrap();

    assert!(p.remove_at(0).unwrap());
    assert!(p.queue().is_empty());
    assert_eq!(p.current_index(), None);
    assert!(p.now_playing().is_none());
    assert!(p.library().queue().unwrap().0.is_empty(), "空队列要落库");
}

#[test]
fn clearing_the_queue_stops_and_persists_empty() {
    let (mut p, ids) = three_track_player();
    p.set_queue(&ids, 0).unwrap();
    p.play_current().unwrap();

    p.clear_queue().unwrap();
    assert_eq!(p.queue_len(), 0);
    assert_eq!(p.current_index(), None);
    assert!(p.now_playing().is_none());
    assert!(p.library().queue().unwrap().0.is_empty());
}

#[test]
fn enqueue_appends_at_the_tail_without_interrupting_playback() {
    let (mut p, ids) = three_track_player();
    p.set_queue(&ids[..1], 0).unwrap();
    p.play_current().unwrap();

    p.enqueue(ids[1]).unwrap();
    p.enqueue(ids[2]).unwrap();
    assert_eq!(p.queue_len(), 3);
    assert_eq!(p.current_index(), Some(0), "追加不该动到在播的那首");
    assert_eq!(p.now_playing().unwrap().recording_id, ids[0]);
    assert_eq!(p.queue()[2].recording_id, ids[2]);
    assert_eq!(
        p.library().queue().unwrap().0,
        vec![ids[0], ids[1], ids[2]],
        "追加要落库"
    );
}

#[test]
fn enqueue_into_an_empty_queue_lines_up_but_stays_paused() {
    let (mut p, ids) = three_track_player();

    p.enqueue(ids[0]).unwrap();
    assert_eq!(p.current_index(), Some(0), "空队列排好后有个落点");
    assert!(p.now_playing().is_none(), "排进去不等于开始播");
}

#[test]
fn enqueue_ignores_ids_the_library_no_longer_has() {
    let (mut p, ids) = three_track_player();

    // 库里已经没有的行不报错也不占位:列表那一页可能是几分钟前拉回来的。
    let ghost = ids[0] + 99_999;
    p.enqueue(ghost).unwrap();
    assert!(p.queue().is_empty());
    assert_eq!(p.current_index(), None, "什么都没排进去就不该编造落点");

    p.enqueue(ids[0]).unwrap();
    assert_eq!(p.queue_len(), 1);
    assert_eq!(p.queue()[0].recording_id, ids[0]);
}

#[test]
fn restored_queue_keeps_order_and_current() {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("mingsi-player-restore-{stamp}"));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("library.db");

    let ids = {
        let lib = Library::open(&path).unwrap();
        let ids = [
            lib.upsert_track(&track("s", "a", "甲")).unwrap(),
            lib.upsert_track(&track("s", "b", "乙")).unwrap(),
            lib.upsert_track(&track("s", "c", "丙")).unwrap(),
        ];
        lib.set_queue(&ids, 1).unwrap();
        ids
    };

    // 换一个进程内实例重开同一份库,模拟重启。
    let mut p = Player::new(Library::open(&path).unwrap());
    p.restore_queue().unwrap();
    assert_eq!(p.queue_len(), 3);
    assert_eq!(p.current_index(), Some(1));
    assert_eq!(p.queue()[1].recording_id, ids[1]);
    assert!(p.now_playing().is_none(), "恢复队列不该自动起播");

    // 空库恢复是无操作。
    let empty = dir.join("empty.db");
    let mut p = Player::new(Library::open(&empty).unwrap());
    p.restore_queue().unwrap();
    assert_eq!(p.queue_len(), 0);
    assert_eq!(p.current_index(), None);

    std::fs::remove_dir_all(&dir).ok();
}

/// 只多报一个「解码器算出的真实总长」,其余全按最简实现走。
struct LongSink {
    position: f64,
    real: Option<f64>,
}

impl AudioSink for LongSink {
    fn load(&mut self, _t: &StreamTarget) {
        self.position = 0.0;
    }
    fn play(&mut self) {}
    fn pause(&mut self) {}
    fn stop(&mut self) {}
    fn seek(&mut self, secs: f64) {
        self.position = secs.max(0.0);
    }
    fn set_volume(&mut self, _v: f32) {}
    fn position_secs(&self) -> f64 {
        self.position
    }
    fn state(&self) -> SinkState {
        SinkState::Playing
    }
    fn real_duration_secs(&self) -> Option<f64> {
        self.real
    }
}

/// 平台元数据与实物对不上时,分母得跟着实物走。
#[test]
fn the_decoded_length_beats_the_platform_metadata() {
    let build = |real: Option<f64>| {
        let lib = Library::open_in_memory().unwrap();
        let rid = lib.upsert_track(&track("s", "a", "现场版")).unwrap();
        let mut fs = FakeSource::new("s");
        fs.urls.insert("a".into(), "ua".into());
        let mut p = Player::with_sink(
            lib,
            Box::new(LongSink {
                position: 0.0,
                real,
            }),
        );
        p.register_source(Arc::new(fs));
        p.set_queue(&[rid], 0).unwrap();
        p.play_current().unwrap();
        p.seek(400.0);
        p
    };
    // `track()` 那条元数据是 180s,实物 469s:按元数据算,进度条早就顶死在 100% 了。
    let p = build(Some(469.0));
    assert_eq!(p.duration_secs(), Some(469.0), "解码器报过长度就以它为准");
    let f = p.fraction();
    assert!(
        (f - 400.0 / 469.0).abs() < 0.01,
        "分母换了,进度才不至于顶死: {f}"
    );
    // 解码器没报数(设备没起来、格式解不了):退回元数据,不能当成没时长。
    let p = build(None);
    assert_eq!(p.duration_secs(), Some(180.0), "拿不到真实总长就退回元数据");
}
