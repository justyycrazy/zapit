//! RTP/MPEG-TS 探测器：
//! 1) 校验 RTP 头（V=2、CC 合法、长度自洽），提取 payload；
//! 2) 跨包累积 payload，扫描 MPEG-TS 结构（0x47 + 188 字节对齐 + ≥4 连续包）；
//! 3) 只凭单个 0x47 不认定 TS。

use super::{PayloadProber, ProbeOutcome};
use crate::ProductionError;

/// 判定所需的连续 TS 包数（≥4 才认定结构成立）。
const TS_CONFIRM_PACKETS: usize = 4;
const TS_PACKET_SIZE: usize = 188;
/// RTP 头不合法的判定阈值（前 N 个包全部非法才拒绝）。
const RTP_INVALID_THRESHOLD: u32 = 32;
/// TS 结构不成立的判定阈值（合法 RTP 包观察量，字节窗约 256×1400 ≈ 350KB）。
const TS_INVALID_THRESHOLD: u32 = 256;
/// 跨包累积字节窗上限（超出丢弃最旧数据，防内存膨胀）。
const ACCUM_CAP: usize = 64 * 1024;

/// RTP 头解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtpHeader {
    pub version: u8,
    pub padding: bool,
    pub extension: bool,
    pub csrc_count: u8,
    pub payload_type: u8,
    pub sequence: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    /// payload 起始偏移（跳过固定头 + CSRC + 扩展头）。
    pub payload_offset: usize,
}

/// 解析 RTP 头；不合法返回 None。
pub fn parse_rtp_header(packet: &[u8]) -> Option<RtpHeader> {
    if packet.len() < 12 {
        return None;
    }
    let b0 = packet[0];
    let version = b0 >> 6;
    let padding = (b0 >> 5) & 1 == 1;
    let extension = (b0 >> 4) & 1 == 1;
    let csrc_count = b0 & 0x0F;
    let payload_type = packet[1] & 0x7F;
    // marker = (packet[1] >> 7) & 1;
    let sequence = u16::from_be_bytes([packet[2], packet[3]]);
    let timestamp = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    let ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
    if version != 2 {
        return None;
    }
    let mut payload_offset = 12 + 4 * csrc_count as usize;
    if extension {
        // 扩展头：2 字节 profile + 2 字节长度（单位 32 位字）
        if packet.len() < payload_offset + 4 {
            return None;
        }
        let ext_words =
            u16::from_be_bytes([packet[payload_offset + 2], packet[payload_offset + 3]]) as usize;
        payload_offset += 4 + 4 * ext_words;
    }
    if payload_offset > packet.len() {
        return None;
    }
    Some(RtpHeader {
        version,
        padding,
        extension,
        csrc_count,
        payload_type,
        sequence,
        timestamp,
        ssrc,
        payload_offset,
    })
}

/// RTP/MPEG-TS 探测器（跨包状态）。
pub struct RtpMpegTsProber {
    /// 已观察的合法 RTP 包数。
    valid_packets: u32,
    /// 已观察的非法 RTP 包数。
    invalid_packets: u32,
    /// 跨包 payload 累积窗。
    accum: Vec<u8>,
    /// 结论已出（Confirmed 后 observe 直接短路）。
    decided: bool,
    /// 显式 RtpMpegTs 模式（PT 期望 33，偏差仅告警）。
    expect_pt_33: bool,
    warned_pt_mismatch: bool,
}

impl RtpMpegTsProber {
    pub fn new() -> Self {
        Self::with_payload_mode(crate::config::PayloadMode::Auto)
    }

    pub fn with_payload_mode(mode: crate::config::PayloadMode) -> Self {
        Self {
            valid_packets: 0,
            invalid_packets: 0,
            accum: Vec::with_capacity(16 * 1024),
            decided: false,
            expect_pt_33: mode == crate::config::PayloadMode::RtpMpegTs,
            warned_pt_mismatch: false,
        }
    }

    /// 把一个 RTP 包的 payload 追加进累积窗（超限丢最旧）。
    fn accumulate(&mut self, payload: &[u8]) {
        self.accum.extend_from_slice(payload);
        if self.accum.len() > ACCUM_CAP {
            let drop = self.accum.len() - ACCUM_CAP;
            self.accum.drain(..drop);
        }
    }

    /// 扫描 MPEG-TS 结构：0x47 起始且 +188/+376/+564 同为 0x47，且无传输错误指示位。
    fn scan_ts_structure(&self) -> bool {
        if self.accum.len() < TS_PACKET_SIZE * TS_CONFIRM_PACKETS {
            return false;
        }
        let last_candidate = self.accum.len() - TS_PACKET_SIZE * TS_CONFIRM_PACKETS;
        for start in 0..=last_candidate.min(ACCUM_CAP - TS_PACKET_SIZE * TS_CONFIRM_PACKETS) {
            let ok = (0..TS_CONFIRM_PACKETS).all(|i| {
                let off = start + i * TS_PACKET_SIZE;
                self.accum[off] == 0x47 && (self.accum[off + 1] & 0x80) == 0 // TEI = 0
            });
            if ok {
                return true;
            }
        }
        false
    }
}

impl Default for RtpMpegTsProber {
    fn default() -> Self {
        Self::new()
    }
}

impl PayloadProber for RtpMpegTsProber {
    fn name(&self) -> &'static str {
        "rtp-mpegts"
    }

    fn observe(&mut self, packet: &[u8]) -> ProbeOutcome {
        if self.decided {
            return ProbeOutcome::Confirmed;
        }
        let Some(header) = parse_rtp_header(packet) else {
            self.invalid_packets += 1;
            if self.invalid_packets >= RTP_INVALID_THRESHOLD && self.valid_packets == 0 {
                self.decided = true;
                return ProbeOutcome::Rejected(ProductionError::RtpStructureInvalid(
                    RTP_INVALID_THRESHOLD,
                ));
            }
            return ProbeOutcome::Undecided;
        };
        self.valid_packets += 1;
        if self.expect_pt_33 && header.payload_type != 33 && !self.warned_pt_mismatch {
            self.warned_pt_mismatch = true;
            diagnostics::diag_warn!(
                "RtpMpegTs 模式下 PT={} ≠ 33（继续按结构验证，不提前拒绝）",
                header.payload_type
            );
        }
        self.accumulate(&packet[header.payload_offset..]);
        if self.scan_ts_structure() {
            self.decided = true;
            return ProbeOutcome::Confirmed;
        }
        if self.valid_packets >= TS_INVALID_THRESHOLD {
            self.decided = true;
            return ProbeOutcome::Rejected(ProductionError::TsStructureInvalid(
                TS_INVALID_THRESHOLD,
            ));
        }
        ProbeOutcome::Undecided
    }
}

#[cfg(test)]
mod tests;
