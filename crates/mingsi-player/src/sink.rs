//! 音频输出抽象。
//!
//! 编排层不关心用什么解码 / 播设备:真实接入时宿主把 `rodio` / `cpal` 之类包成一个
//! [`AudioSink`] 塞进来;测试与无头环境下用 [`NullSink`]。时钟以 sink 为准——
//! [`AudioSink::position_secs`] 是当前播放位置的唯一真源,播放器只查询不自己数秒。

use std::fmt;

use mingsi_proto::types::Access;

/// 解析出来、交给后端去播的一路流。
///
/// `url` 是带签名的临时地址,**只在内存里传给后端,绝不落库 / 入日志**,故手写
/// `Debug` 做脱敏。
#[derive(Clone, Default)]
pub struct StreamTarget {
    pub url: String,
    pub quality: String,
    pub access: Access,
    /// 服务端给的时长(秒);缺省时后端自行探测。
    pub duration_seconds: Option<f64>,
}

impl fmt::Debug for StreamTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamTarget")
            .field("url", &"<redacted>")
            .field("quality", &self.quality)
            .field("access", &self.access)
            .field("duration_seconds", &self.duration_seconds)
            .finish()
    }
}

/// 后端报告的播放状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SinkState {
    #[default]
    /// 尚未 load 任何流。
    Idle,
    Playing,
    Paused,
    Stopped,
}

/// 一路音频输出的最小能力集。方法一律 `&mut self`:实现者内部持有设备句柄。
#[allow(unused_variables)]
pub trait AudioSink: Send {
    /// 装载新流,位置归零。
    fn load(&mut self, target: &StreamTarget);
    fn play(&mut self);
    fn pause(&mut self);
    /// 彻底停止并释放当前流。
    fn stop(&mut self);
    /// 跳到绝对秒数。
    fn seek(&mut self, secs: f64);
    /// 音量 0.0~1.0。
    fn set_volume(&mut self, volume: f32);
    /// 当前播放位置(秒)。
    fn position_secs(&self) -> f64;
    fn state(&self) -> SinkState;
    /// 后端是否报告「当前曲目已播完」。无时长信息时保守返回 false,由播放器主动 next。
    fn is_finished(&self) -> bool {
        false
    }
    /// 解码器从容器头算出的真实总长(秒)。留着它是因为平台的元数据会说谎:
    /// 实测有一首现场版报 320s,实物放到 469s。拿不到就回 `None`,由调用方退回元数据。
    fn real_duration_secs(&self) -> Option<f64> {
        None
    }
}

/// 无设备实现:记录状态与位置,不做任何真实解码。用于测试与无头运行。
#[derive(Debug, Default)]
pub struct NullSink {
    target: Option<StreamTarget>,
    state: SinkState,
    position: f64,
    volume: f32,
    finished: bool,
}

impl NullSink {
    pub fn new() -> Self {
        Self {
            volume: 1.0,
            ..Default::default()
        }
    }

    /// 手动把已播完标志翻成某值,供「曲目结束 → 自动切歌」一类的测试驱动。
    pub fn set_finished(&mut self, finished: bool) {
        self.finished = finished;
    }

    pub fn target(&self) -> Option<&StreamTarget> {
        self.target.as_ref()
    }

    pub fn volume(&self) -> f32 {
        self.volume
    }
}

impl AudioSink for NullSink {
    fn load(&mut self, target: &StreamTarget) {
        self.target = Some(target.clone());
        self.position = 0.0;
        self.finished = false;
        self.state = SinkState::Idle;
    }

    fn play(&mut self) {
        self.state = SinkState::Playing;
    }

    fn pause(&mut self) {
        if self.state == SinkState::Playing {
            self.state = SinkState::Paused;
        }
    }

    fn stop(&mut self) {
        self.state = SinkState::Stopped;
        self.position = 0.0;
        self.finished = false;
    }

    fn seek(&mut self, secs: f64) {
        self.position = secs.max(0.0);
        // 手动 seek 回中段视为未播完。
        if secs
            < self
                .target
                .as_ref()
                .and_then(|t| t.duration_seconds)
                .unwrap_or(f64::MAX)
        {
            self.finished = false;
        }
    }

    fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
    }

    fn position_secs(&self) -> f64 {
        self.position
    }

    fn state(&self) -> SinkState {
        self.state
    }

    fn is_finished(&self) -> bool {
        self.finished
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_signed_url() {
        let t = StreamTarget {
            url: "https://cdn.example.org/a.mp3?sign=SECRET".into(),
            quality: "standard".into(),
            ..Default::default()
        };
        let dbg = format!("{t:?}");
        assert!(!dbg.contains("SECRET"));
        assert!(!dbg.contains("cdn.example.org"));
    }

    #[test]
    fn null_sink_tracks_state_and_position() {
        let mut sink = NullSink::new();
        assert_eq!(sink.state(), SinkState::Idle);
        sink.load(&StreamTarget {
            url: "x".into(),
            duration_seconds: Some(10.0),
            ..Default::default()
        });
        sink.play();
        assert_eq!(sink.state(), SinkState::Playing);
        sink.seek(4.0);
        assert_eq!(sink.position_secs(), 4.0);
        sink.pause();
        assert_eq!(sink.state(), SinkState::Paused);
        sink.stop();
        assert_eq!(sink.state(), SinkState::Stopped);
        assert_eq!(sink.position_secs(), 0.0);
    }
}
