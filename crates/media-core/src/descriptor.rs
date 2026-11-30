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
    /// RTP/MPEG-TS 中的 H.264 + MP2（RTP 组播与 RTSP/TS 共用）。
    pub fn h264_mp2_ts() -> Self {
        Self {
            video: VideoCodec::H264,
            audio: AudioCodec::Mp2,
            container: "mpeg-ts-in-rtp",
        }
    }

    /// RTSP 直推 ES：H.264 视频 + AAC 音频（AAC 直 copy 不转码）。
    /// （阶段 3 末经用户确认的规格扩展；输出 AAC 参数随源，与
    /// 固定 48k/stereo/192k 规格存在偏差——转码规格仅约束 MP2 路径。）
    pub fn h264_aac_es() -> Self {
        Self {
            video: VideoCodec::H264,
            audio: AudioCodec::Aac,
            container: "rtp-es-rtsp",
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
/// 当前两条计划（静态注册表）：H264 copy + MP2→AAC-LC 转码；H264 copy +
/// AAC 直 copy（RTSP ES）。`plan_for` 是注册表入口：不认识的 Descriptor
/// 返回错误（不猜测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NormalizationPlan {
    /// H.264 直拷 + MP2 解码转 AAC-LC + hlssink2（RTP/MPEG-TS 路径）。
    H264CopyMp2ToAac,
    /// H.264 直拷 + AAC 直 copy + hlssink2（RTSP H.264+AAC ES 路径）。
    H264CopyAacPassthrough,
}

pub fn plan_for(descriptor: &SourceDescriptor) -> Result<NormalizationPlan, crate::ProductionError> {
    match (descriptor.video, descriptor.audio, descriptor.container) {
        (VideoCodec::H264, AudioCodec::Mp2, "mpeg-ts-in-rtp") => {
            Ok(NormalizationPlan::H264CopyMp2ToAac)
        }
        (VideoCodec::H264, AudioCodec::Aac, "rtp-es-rtsp") => {
            Ok(NormalizationPlan::H264CopyAacPassthrough)
        }
        (VideoCodec::H264, AudioCodec::Aac, "mpeg-ts-in-rtp") => Err(
            crate::ProductionError::UnsupportedAudioCodec(
                "MPEG-TS 中的 AAC（首版仅支持 ES 直推形态）".into(),
            ),
        ),
        (v, a, c) => Err(crate::ProductionError::UnsupportedContainer(format!(
            "组合不支持: video={v:?}, audio={a:?}, container={c}"
        ))),
    }
}
