//! SourceDescriptor：探测完成的源描述；NormalizationPlan：标准化为统一 HLS 的计划。
//!
//! 当前三条计划：MPEG-TS 中的 H.264（直拷）+ MP2（解码→AAC-LC）；
//! MPEG-TS 中的 H.264 + AAC（达标 AAC-LC 48k/2ch 直通，否则转码归一）；
//! RTSP 直推 ES 的 H.264 + AAC（与 TS 同一机制的条件归一）。
//! 新格式 = 新 Prober + 新 Descriptor 变体 + 新 Plan（静态注册表扩展点）。

/// 视频编码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
}

/// 音频编码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    /// MPEG-1/2 Audio Layer II（源格式），输出侧转 AAC-LC。
    Mp2,
    /// AAC（达标 AAC-LC 48k/2ch 直通；未达标解码转码归一）。
    Aac,
}

/// 探测产出的源描述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceDescriptor {
    pub video: VideoCodec,
    pub audio: AudioCodec,
    /// 容器标识（"mpeg-ts-in-rtp" 或 "rtp-es-rtsp"）。
    pub container: &'static str,
}

impl SourceDescriptor {
    /// RTP/MPEG-TS 中的 H.264 + MP2（RTP 组播与 RTSP/TS 共用）。
    pub fn h264_mp2_ts() -> Self {
        Self {
            video: VideoCodec::H264,
            audio: AudioCodec::Mp2,
            container: "mpeg-ts-in-rtp",
        }
    }

    /// RTSP 直推 ES：H.264 视频 + AAC 音频（条件归一：达标直通、否则转码）。
    /// 输出 AAC 规格恒为 AAC-LC 48k/立体声（192k 仅约束转码路径）。
    pub fn h264_aac_es() -> Self {
        Self {
            video: VideoCodec::H264,
            audio: AudioCodec::Aac,
            container: "rtp-es-rtsp",
        }
    }
}

/// 标准化输出规格。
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
/// 当前三条计划（静态注册表）：H264 copy + MP2→AAC-LC 转码；H264 copy +
/// TS/ES 中 AAC 条件归一（达标直通、否则转码）
/// （RTSP ES）。`plan_for` 是注册表入口：不认识的 Descriptor 返回错误
/// （不猜测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NormalizationPlan {
    /// H.264 直拷 + MP2 解码转 AAC-LC + hlssink2（RTP/MPEG-TS 路径）。
    H264CopyMp2ToAac,
    /// H.264 直拷 + TS 中 AAC 条件归一：达标（AAC-LC 48k/2ch）直通，
    /// 否则解码转码归一（RTP/RTSP MPEG-TS 路径，caps 驱动分支）。
    H264CopyAacTs,
    /// H.264 直拷 + AAC 条件归一 + hlssink2（RTSP H.264+AAC ES 路径）。
    H264CopyAacPassthrough,
}

pub fn plan_for(
    descriptor: &SourceDescriptor,
) -> Result<NormalizationPlan, crate::ProductionError> {
    match (descriptor.video, descriptor.audio, descriptor.container) {
        (VideoCodec::H264, AudioCodec::Mp2, "mpeg-ts-in-rtp") => {
            Ok(NormalizationPlan::H264CopyMp2ToAac)
        }
        (VideoCodec::H264, AudioCodec::Aac, "mpeg-ts-in-rtp") => {
            Ok(NormalizationPlan::H264CopyAacTs)
        }
        (VideoCodec::H264, AudioCodec::Aac, "rtp-es-rtsp") => {
            Ok(NormalizationPlan::H264CopyAacPassthrough)
        }
        (v, a, c) => {
            diagnostics::diag_error!(
                "不支持的音视频容器组合: video={v:?}, audio={a:?}, container={c}"
            );
            Err(crate::ProductionError::UnsupportedContainer(
                "音视频编码组合不受支持".into(),
            ))
        }
    }
}
