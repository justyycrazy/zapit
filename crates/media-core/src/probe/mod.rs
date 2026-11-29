//! 负载探测器：静态注册表 + trait（PLAN.md §5，首版仅 RTP/MPEG-TS 一条）。
//!
//! 职责：仅判断"传输层与容器形态"（RTP 头合法 + MPEG-TS 188 字节结构）；
//! 音视频编码的最终验证交给 tsdemux 动态 pad caps（见 pipeline.rs）。

mod rtp_mpegts;

pub use rtp_mpegts::RtpMpegTsProber;

use crate::ProductionError;

/// 探测结论。
#[derive(Debug, PartialEq)]
pub enum ProbeOutcome {
    /// 数据尚不足以判定（继续观察）。
    Undecided,
    /// 容器确认：RTP/MPEG-TS 结构成立。编码验证仍需 tsdemux caps。
    Confirmed,
    /// 明确拒绝（携带分类错误与统计上下文）。
    Rejected(ProductionError),
}

/// 负载探测器 trait（静态注册表扩展点）。
pub trait PayloadProber: Send {
    fn name(&self) -> &'static str;
    /// 喂入一个 RTP 包（含 RTP 头）。跨包状态由实现方维护。
    fn observe(&mut self, packet: &[u8]) -> ProbeOutcome;
}

/// 构造默认探测器链（静态注册表；阶段 3 增加 RTSP 探测器时在此扩展）。
pub fn default_prober_chain() -> Vec<Box<dyn PayloadProber>> {
    vec![Box::new(RtpMpegTsProber::new())]
}
