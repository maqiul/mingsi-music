//! 墙钟驱动的音频输出:没有声音可依靠时,让进度条与歌词仍能按秒推进。
//!
//! 这不是「假装在播」的桩:它把 [`mingsi_player::AudioSink`] 的时钟语义实现完整——
//! `play` 起表、`pause` 结算、`seek` 改基准、`stop` 归零,并按时长判定 `is_finished`,
//! 于是「播完自动切歌」这条链路能被端到端验证。
//! 真实后端 [`crate::audio::RodioSink`] 把它嵌在里头当影子时钟:设备开不出、
//! 格式解不了、下载断流时,位置仍旧由它往前数,而不是把界面冻在 0:00。

use std::time::Instant;

use mingsi_player::{AudioSink, SinkState, StreamTarget};

/// 按墙上时间走秒的 sink。
#[derive(Debug)]
pub struct ClockSink {
    target: Option<StreamTarget>,
    state: SinkState,
    /// 已结算的位置(暂停 / 停止时的秒数)。
    base: f64,
    /// 最近一次进入 Playing 的时刻;非播放态为 None。
    running_since: Option<Instant>,
    volume: f32,
}

impl Default for ClockSink {
    fn default() -> Self {
        Self::new()
    }
}

impl ClockSink {
    pub fn new() -> Self {
        Self {
            target: None,
            state: SinkState::Idle,
            base: 0.0,
            running_since: None,
            volume: 1.0,
        }
    }

    /// 当前流的时长(秒)。未给时长的流永不报告播完。
    pub fn duration(&self) -> Option<f64> {
        self.target
            .as_ref()
            .and_then(|t| t.duration_seconds)
            .filter(|d| *d > 0.0)
    }

    /// 装载的流(只读,便于测试断言时长与音质)。
    pub fn target(&self) -> Option<&StreamTarget> {
        self.target.as_ref()
    }

    pub fn volume(&self) -> f32 {
        self.volume
    }

    /// 播放中额外走过的秒数;非播放态为 0。
    fn elapsed(&self) -> f64 {
        match self.running_since {
            Some(t) if self.state == SinkState::Playing => t.elapsed().as_secs_f64().max(0.0),
            _ => 0.0,
        }
    }

    /// 把当前位置结算进 `base`,停掉计时(进入暂停 / 停止态的公共动作)。
    fn settle(&mut self) {
        self.base = self.position_secs();
        self.running_since = None;
    }

    /// 已结算位置(不含运行时间)。真实后端在「音频还没开始吐样本」的那段缓冲期里
    /// 拿它当显示值,免得进度条先跑起来、声音一接通又往回跳。
    pub fn base_secs(&self) -> f64 {
        match self.duration() {
            Some(d) => self.base.min(d),
            None => self.base.max(0.0),
        }
    }
}

impl AudioSink for ClockSink {
    fn load(&mut self, target: &StreamTarget) {
        self.target = Some(target.clone());
        self.base = 0.0;
        self.running_since = None;
        self.state = SinkState::Idle;
    }

    fn play(&mut self) {
        if self.state != SinkState::Playing {
            self.running_since = Some(Instant::now());
            self.state = SinkState::Playing;
        }
    }

    fn pause(&mut self) {
        if self.state == SinkState::Playing {
            self.settle();
            self.state = SinkState::Paused;
        }
    }

    fn stop(&mut self) {
        self.state = SinkState::Stopped;
        self.base = 0.0;
        self.running_since = None;
    }

    fn seek(&mut self, secs: f64) {
        self.base = secs.max(0.0);
        // 播放中跳转要重新起表,否则旧的起表时刻会继续叠加。
        if self.state == SinkState::Playing {
            self.running_since = Some(Instant::now());
        }
    }

    fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
    }

    fn position_secs(&self) -> f64 {
        let raw = self.base + self.elapsed();
        match self.duration() {
            // 夹在时长内:UI 不必再处理「120/100 秒」这种越界显示。
            Some(d) => raw.min(d),
            None => raw.max(0.0),
        }
    }

    fn state(&self) -> SinkState {
        self.state
    }

    fn is_finished(&self) -> bool {
        self.state == SinkState::Playing
            && self
                .duration()
                .is_some_and(|d| self.base + self.elapsed() >= d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;

    fn target(seconds: Option<f64>) -> StreamTarget {
        StreamTarget {
            url: "https://cdn.example.org/a.mp3?sign=SECRET".into(),
            quality: "standard".into(),
            duration_seconds: seconds,
            ..Default::default()
        }
    }

    /// 睡一小段,断言范围而不是精确值:CI 上的调度抖动不该让测试变红。
    fn advance(millis: u64) -> f64 {
        sleep(std::time::Duration::from_millis(millis));
        millis as f64 / 1000.0
    }

    /// 播放态下的位置永远比 seek 目标大那么一点(墙钟已经在走),
    /// 这类断言只能比容差。需要精确值时先 `pause`,非播放态下 `elapsed()` 恒为 0。
    fn near(actual: f64, want: f64) -> bool {
        (actual - want).abs() < 0.05
    }

    #[test]
    fn load_resets_the_clock() {
        let mut sink = ClockSink::new();
        sink.load(&target(Some(10.0)));
        sink.play();
        sink.seek(4.0);
        assert!(near(sink.position_secs(), 4.0), "刚拖完应在 4 秒附近");
        // 暂停态不重新起表,位置就是 seek 目标本身,这里可以拿精确值卡死。
        sink.pause();
        sink.seek(6.0);
        assert_eq!(sink.position_secs(), 6.0);
        sink.load(&target(Some(20.0)));
        assert_eq!(sink.position_secs(), 0.0);
        assert_eq!(sink.state(), SinkState::Idle);
        assert_eq!(sink.duration(), Some(20.0));
    }

    #[test]
    fn playing_advances_by_wall_clock_and_pause_freezes() {
        let mut sink = ClockSink::new();
        sink.load(&target(None));
        assert_eq!(sink.position_secs(), 0.0);
        sink.play();
        let spent = advance(120);
        let first = sink.position_secs();
        assert!(first >= spent * 0.5, "位置该跟着墙钟走: {first} vs {spent}");
        sink.pause();
        assert_eq!(sink.state(), SinkState::Paused);
        let frozen = sink.position_secs();
        advance(80);
        assert_eq!(sink.position_secs(), frozen, "暂停后位置不能继续跑");
        sink.play();
        assert!(sink.position_secs() >= frozen, "恢复后从暂停处继续,不回零");
    }

    #[test]
    fn repeated_play_does_not_rewind_the_clock() {
        let mut sink = ClockSink::new();
        sink.load(&target(None));
        sink.play();
        advance(80);
        let before = sink.position_secs();
        sink.play();
        sink.play();
        assert!(sink.position_secs() >= before, "重复 play 不该重置起表时刻");
    }

    #[test]
    fn stop_zeroes_and_seek_restarts_the_timer() {
        let mut sink = ClockSink::new();
        sink.load(&target(Some(60.0)));
        sink.play();
        advance(80);
        sink.stop();
        assert_eq!(sink.position_secs(), 0.0);
        assert_eq!(sink.state(), SinkState::Stopped);
        assert!(!sink.is_finished(), "停止态不算播完");
        sink.play();
        sink.seek(30.0);
        assert!(near(sink.position_secs(), 30.0), "seek 后应在 30 秒附近");
        advance(80);
        let after = sink.position_secs();
        assert!(
            after > 30.0 && after < 31.0,
            "seek 后从新基准继续走: {after}"
        );
    }

    #[test]
    fn finish_is_reported_once_duration_is_reached() {
        let mut sink = ClockSink::new();
        sink.load(&target(Some(0.05)));
        sink.play();
        assert!(!sink.is_finished());
        advance(150);
        assert!(sink.is_finished(), "超过时长就该报播完");
        // 位置被夹在时长内,不给 UI 越界值。
        assert!((sink.position_secs() - 0.05).abs() < 1e-9);
    }

    #[test]
    fn stream_without_duration_never_self_terminates() {
        let mut sink = ClockSink::new();
        sink.load(&target(None));
        sink.play();
        advance(120);
        assert!(
            !sink.is_finished(),
            "不知道时长就保守地不报播完,由播放器主动 next"
        );
        assert!(sink.position_secs() > 0.0);
        assert!(sink.duration().is_none());
    }

    #[test]
    fn volume_is_clamped_like_the_real_backend() {
        let mut sink = ClockSink::new();
        sink.set_volume(2.0);
        assert_eq!(sink.volume(), 1.0);
        sink.set_volume(-1.0);
        assert_eq!(sink.volume(), 0.0);
    }

    #[test]
    fn debug_output_does_not_leak_the_signed_url() {
        let mut sink = ClockSink::new();
        sink.load(&target(Some(1.0)));
        let dbg = format!("{sink:?}");
        assert!(!dbg.contains("SECRET"), "{dbg}");
    }
}
