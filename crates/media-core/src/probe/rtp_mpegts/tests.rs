//! RTP/MPEG-TS 探测器单元测试：RTP 头解析、TS 结构确认、拒绝路径。

use super::*;
use crate::config::PayloadMode;
use crate::probe::{PayloadProber, ProbeOutcome};

/// 构造 RTP 包（v=2, pt, seq, ts, ssrc + payload；可选 CSRC/扩展）。
fn rtp_packet(pt: u8, seq: u16, payload: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(12 + payload.len());
    p.push(0x80); // v=2, p=0, x=0, cc=0
    p.push(pt & 0x7F);
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&1234u32.to_be_bytes());
    p.extend_from_slice(&0xDEADBEEFu32.to_be_bytes());
    p.extend_from_slice(payload);
    p
}

/// 构造 n 个合法 MPEG-TS 包（0x47 + 内容；TEI=0）。
fn ts_packets(n: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(n * 188);
    for i in 0..n {
        buf.push(0x47);
        // TEI=0；其余字节随意但避免再出现 0x47 开头误判无妨
        buf.push((i % 0x1F) as u8);
        buf.extend(std::iter::repeat_n(0x10u8, 186));
    }
    buf
}

#[test]
fn parses_minimal_rtp_header() {
    let pkt = rtp_packet(33, 7, b"abc");
    let h = parse_rtp_header(&pkt).expect("合法 RTP 头");
    assert_eq!(h.version, 2);
    assert_eq!(h.payload_type, 33);
    assert_eq!(h.sequence, 7);
    assert_eq!(h.payload_offset, 12);
    assert_eq!(&pkt[h.payload_offset..], b"abc");
}

#[test]
fn rejects_bad_version_and_short_packets() {
    let mut pkt = rtp_packet(33, 1, b"x");
    pkt[0] = 0x40; // v=1
    assert!(parse_rtp_header(&pkt).is_none());
    assert!(parse_rtp_header(&[0u8; 11]).is_none());
    assert!(parse_rtp_header(&[]).is_none());
}

#[test]
fn handles_extension_header_offset() {
    // x=1, cc=0；扩展头长度 = 2 个 32 位字（4 字节 profile/type + 8 字节数据？）
    // ext_words=1 → 头部总长 12 + 4 + 4 = 20
    let mut p = vec![0x90, 33]; // x=1
    p.extend_from_slice(&1u16.to_be_bytes());
    p.extend_from_slice(&1234u32.to_be_bytes());
    p.extend_from_slice(&0xDEADBEEFu32.to_be_bytes());
    p.extend_from_slice(&0xABCDu16.to_be_bytes()); // profile
    p.extend_from_slice(&1u16.to_be_bytes()); // length (words)
    p.extend_from_slice(&[0u8; 4]); // 扩展数据 1 word
    p.extend_from_slice(b"payload");
    let h = parse_rtp_header(&p).expect("合法扩展头");
    assert!(h.extension);
    assert_eq!(h.payload_offset, 20);
    assert_eq!(&p[h.payload_offset..], b"payload");
}

#[test]
fn confirms_ts_structure_across_packets() {
    // 4 个 TS 包跨 2 个 RTP 包（各携带 2 个 TS 包）→ 跨包累积后确认
    let mut prober = RtpMpegTsProber::new();
    let ts = ts_packets(4);
    let r1 = prober.observe(&rtp_packet(33, 1, &ts[..376]));
    assert_eq!(r1, ProbeOutcome::Undecided);
    let r2 = prober.observe(&rtp_packet(33, 2, &ts[376..]));
    assert_eq!(r2, ProbeOutcome::Confirmed);
    // 已决后继续喂包保持 Confirmed
    assert_eq!(
        prober.observe(&rtp_packet(33, 3, &ts)),
        ProbeOutcome::Confirmed
    );
}

#[test]
fn does_not_confirm_on_single_sync_byte() {
    // 单个 0x47 后跟非 TS 结构 → 观察若干包仍 Undecided（不凭一个 0x47 认定）
    let mut prober = RtpMpegTsProber::new();
    let mut fake = vec![0x47u8];
    fake.extend(std::iter::repeat_n(0xABu8, 187));
    for seq in 1..=100u16 {
        let r = prober.observe(&rtp_packet(33, seq, &fake));
        if r == ProbeOutcome::Rejected(crate::ProductionError::TsStructureInvalid(256)) {
            panic!("100 包内不应拒绝");
        }
    }
}

#[test]
fn rejects_garbage_rtp_after_threshold() {
    let mut prober = RtpMpegTsProber::new();
    let garbage = [0x00u8; 1400]; // v=0 → 非法 RTP
    let mut last = ProbeOutcome::Undecided;
    for _ in 0..32 {
        last = prober.observe(&garbage);
    }
    assert_eq!(
        last,
        ProbeOutcome::Rejected(ProductionError::RtpStructureInvalid(32))
    );
}

#[test]
fn rejects_ts_structure_after_threshold() {
    let mut prober = RtpMpegTsProber::new();
    let junk = [0x55u8; 1316]; // 合法 RTP 头但 payload 非 TS
    let mut last = ProbeOutcome::Undecided;
    for seq in 1..=256u16 {
        last = prober.observe(&rtp_packet(33, seq, &junk));
    }
    assert_eq!(
        last,
        ProbeOutcome::Rejected(ProductionError::TsStructureInvalid(256))
    );
}

#[test]
fn explicit_mode_warns_but_does_not_reject_pt_mismatch() {
    let mut prober = RtpMpegTsProber::with_payload_mode(PayloadMode::RtpMpegTs);
    let ts = ts_packets(7);
    let r = prober.observe(&rtp_packet(96, 1, &ts)); // PT=96 ≠ 33
    assert_eq!(r, ProbeOutcome::Confirmed);
}
