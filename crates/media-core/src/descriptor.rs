//! SourceDescriptor：探测完成的源描述；NormalizationPlan：标准化为统一 HLS 的计划。
//!
//! 阶段 2 只有一条计划：RTP/MPEG-TS 中的 H.264（直拷）+ MP2（解码→AAC-LC）。
//! 新格式 = 新 Prober + 新 Descriptor 变体 + 新 Plan（静态注册表扩展点）。

/// 视频编码（首版支持的验证结果）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
}

/// 音频编码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    /// MPEG-1/2 Audio Layer II（源格式），输出侧转 AAC-LC。
    Mp2,
    /// AAC（源已是 AAC 时不转码——首版源规格不含，预留给扩展）。
    Aac,
}

/// 探测产出的源描述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceDescriptor {
    pub video: VideoCodec,
    pub audio: AudioCodec,
    /// 容器标识（阶段 2 恒为 "mpeg-ts-in-rtp"）。
    pub container: &'static str,
}

impl SourceDescriptor {
    /// 唯一受支持的描述符（阶段 2）。
    pub fn h264_mp2_ts() -> Self {
        Self {
            video: VideoCodec::H264,
            audio: AudioCodec::Mp2,
            container: "mpeg-ts-in-rtp",
        }
    }
}

/// 标准化输出规格（PLAN.md §6 固定规格）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HlsOutputSpec {
    /// 目标分片时长（秒）。切片实际落在关键帧上，允许受源 GOP 影响。
    pub target_duration_s: u32,
    /// 播放列表保留分片数。
    pub max_files: u32,
}

impl Default for HlsOutputSpec {
    fn default() -> Self {
        Self {
            target_duration_s: 2,
            max_files: 5,
        }
    }
}

/// 标准化计划：由 Descriptor 派生的管线构建说明。
///
/// 阶段 2 实现只有一条：H264 copy + MP2→AAC-LC(48k/stereo/192k) + MPEG-TS 分片。
/// `plan_for` 是静态注册表入口：不认识的 Descriptor 返回错误（不猜测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NormalizationPlan {
    /// H.264 直拷 + MP2 解码转 AAC-LC + hlssink2。
    H264CopyMp2ToAac,
}

pub fn plan_for(descriptor: &SourceDescriptor) -> Result<NormalizationPlan, crate::ProductionError> {
    match (descriptor.video, descriptor.audio, descriptor.container) {
        (VideoCodec::H264, AudioCodec::Mp2, "mpeg-ts-in-rtp") => {
            Ok(NormalizationPlan::H264CopyMp2ToAac)
        }
        (VideoCodec::H264, AudioCodec::Aac, "mpeg-ts-in-rtp") => Err(
            crate::ProductionError::UnsupportedAudioCodec("AAC（首版源规格不含）".into()),
        ),
        (v, a, c) => Err(crate::ProductionError::UnsupportedContainer(format!(
            "组合不支持: video={v:?}, audio={a:?}, container={c}"
        ))),
    }
}
