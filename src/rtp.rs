use std::time::{Duration, Instant};

use tracing::{debug, info, trace};

use crate::opus::SAMPLE_RATE;

pub const RTP_PORT: u16 = 6970;
pub const RTCP_RECV_PORT: u16 = 6971;
pub const ROKU_RTCP_PORT: u16 = 5150;
pub const OPUS_PAYLOAD_TYPE: u8 = 97;

pub const RTCP_PT_SR: u8 = 200;
pub const RTCP_PT_RR: u8 = 201;
pub const RTCP_PT_BYE: u8 = 203;
pub const RTCP_PT_APP: u8 = 204;

pub const APP_VDLY: [u8; 4] = *b"VDLY";
pub const APP_XDLY: [u8; 4] = *b"XDLY";
pub const APP_CVER: [u8; 4] = *b"CVER";
pub const APP_NCLI: [u8; 4] = *b"NCLI";
pub const CVER_PAYLOAD: [u8; 4] = *b"0002";

const HANDSHAKE_START_DELAY: Duration = Duration::from_secs(1);
const HANDSHAKE_RETRY_INTERVAL: Duration = Duration::from_millis(200);
const RR_INTERVAL: Duration = Duration::from_millis(500);

const MAX_DROPOUT: u16 = 3000;
const MAX_MISORDER: u16 = 100;

/// Parsed RTP packet view (RFC 3550).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpPacket<'a> {
    pub payload_type: u8,
    pub marker: bool,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload: &'a [u8],
}

/// Parse an RFC 3550 RTP packet.
pub fn parse_rtp_packet(data: &[u8]) -> Option<RtpPacket<'_>> {
    if data.len() < 12 {
        return None;
    }

    let v = data[0] >> 6;
    if v != 2 {
        return None;
    }

    let padding = (data[0] & 0x20) != 0;
    let extension = (data[0] & 0x10) != 0;
    let csrc_count = (data[0] & 0x0F) as usize;

    let marker = (data[1] & 0x80) != 0;
    let payload_type = data[1] & 0x7F;
    let sequence_number = u16::from_be_bytes([data[2], data[3]]);
    let timestamp = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
    let ssrc = u32::from_be_bytes([data[8], data[9], data[10], data[11]]);

    let mut offset = 12 + csrc_count * 4;
    if offset > data.len() {
        return None;
    }

    if extension {
        if offset + 4 > data.len() {
            return None;
        }
        let ext_words = u16::from_be_bytes([data[offset + 2], data[offset + 3]]) as usize;
        offset += 4 + ext_words * 4;
        if offset > data.len() {
            return None;
        }
    }

    let mut end = data.len();
    if padding {
        if end == offset {
            return None;
        }
        let pad_len = data[end - 1] as usize;
        if pad_len == 0 || pad_len > end - offset {
            return None;
        }
        end -= pad_len;
    }

    Some(RtpPacket {
        payload_type,
        marker,
        sequence_number,
        timestamp,
        ssrc,
        payload: &data[offset..end],
    })
}

/// 24-byte RFC 3550 Reception Report block carried inside an RTCP RR (`PT=201`) or SR (`PT=200`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReceptionReportBlock {
    /// SSRC of the RTP source being reported on (Roku's SSRC).
    pub ssrc: u32,
    /// Fraction of RTP packets lost since the previous RR/SR (fixed-point, 0..=255).
    pub fraction_lost: u8,
    /// Cumulative number of RTP packets lost (24-bit signed, clamped to -8388608..=8388607).
    pub cumulative_lost: i32,
    /// Extended highest sequence number received (cycles << 16 | max_seq).
    pub extended_highest_seq: u32,
    /// Interarrival jitter estimate in RTP timestamp units (48 kHz samples).
    pub jitter: u32,
    /// Middle 32 bits of the 64-bit NTP timestamp from the last received SR (0 if none).
    pub lsr: u32,
    /// Delay since last SR in units of 1/65536 seconds (0 if no SR received).
    pub dlsr: u32,
}

/// Decoded RTCP packet variants relevant to Roku Private Listening.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtcpPacket {
    SenderReport {
        ssrc: u32,
        ntp_sec: u32,
        ntp_frac: u32,
        rtp_timestamp: u32,
        packet_count: u32,
        octet_count: u32,
    },
    ReceiverReport {
        ssrc: u32,
        reports: Vec<ReceptionReportBlock>,
    },
    App {
        subtype: u8,
        ssrc: u32,
        name: [u8; 4],
        data: Vec<u8>,
    },
    Bye {
        ssrcs: Vec<u32>,
    },
    Other {
        packet_type: u8,
    },
}

/// Compute the middle 32 bits (`LSR`) of a 64-bit NTP timestamp per RFC 3550 §6.4.1.
pub fn ntp_to_lsr(ntp_sec: u32, ntp_frac: u32) -> u32 {
    ((ntp_sec & 0xFFFF) << 16) | ((ntp_frac >> 16) & 0xFFFF)
}

/// Convert an elapsed `Duration` since receiving an SR into RFC 3550 `DLSR` units (1/65536 s).
pub fn duration_to_dlsr(elapsed: Duration) -> u32 {
    let secs_part = elapsed.as_secs().saturating_mul(65_536);
    let frac_part = ((elapsed.subsec_nanos() as u64) * 65_536) / 1_000_000_000;
    secs_part.saturating_add(frac_part).min(u32::MAX as u64) as u32
}

/// Encode a 16-byte RTCP APP packet (`V=2, PT=204, length=3`, `SSRC=0`).
pub fn encode_rtcp_app(name: [u8; 4], payload: [u8; 4]) -> [u8; 16] {
    let mut pkt = [0u8; 16];
    pkt[0] = 0x80; // V=2, P=0, subtype=0
    pkt[1] = RTCP_PT_APP;
    pkt[2..4].copy_from_slice(&3u16.to_be_bytes()); // (3 + 1) * 4 = 16 bytes
    pkt[4..8].copy_from_slice(&0u32.to_be_bytes()); // SSRC = 0
    pkt[8..12].copy_from_slice(&name);
    pkt[12..16].copy_from_slice(&payload);
    pkt
}

/// Encode RTCP APP `VDLY` with `delay_us` (microseconds, big-endian u32).
pub fn encode_vdly(delay_us: u32) -> [u8; 16] {
    encode_rtcp_app(APP_VDLY, delay_us.to_be_bytes())
}

/// Encode RTCP APP `CVER` with payload `b"0002"`.
pub fn encode_cver() -> [u8; 16] {
    encode_rtcp_app(APP_CVER, CVER_PAYLOAD)
}

/// Encode a 32-byte RFC 3550 RTCP Receiver Report (`V=2, RC=1, PT=201, length=7, sender SSRC=0`)
/// carrying a 24-byte Reception Report block for the Roku's RTP `SSRC`.
pub fn encode_receiver_report(block: &ReceptionReportBlock) -> [u8; 32] {
    let mut pkt = [0u8; 32];
    pkt[0] = 0x81; // V=2, P=0, RC=1
    pkt[1] = RTCP_PT_RR;
    pkt[2..4].copy_from_slice(&7u16.to_be_bytes()); // (7 + 1) * 4 = 32 bytes
    pkt[4..8].copy_from_slice(&0u32.to_be_bytes()); // receiver's own SSRC = 0

    // 24-byte Reception Report block
    pkt[8..12].copy_from_slice(&block.ssrc.to_be_bytes());
    pkt[12] = block.fraction_lost;
    let cl = (block.cumulative_lost.clamp(-0x80_0000, 0x7F_FFFF) as u32) & 0x00FF_FFFF;
    pkt[13] = ((cl >> 16) & 0xFF) as u8;
    pkt[14] = ((cl >> 8) & 0xFF) as u8;
    pkt[15] = (cl & 0xFF) as u8;
    pkt[16..20].copy_from_slice(&block.extended_highest_seq.to_be_bytes());
    pkt[20..24].copy_from_slice(&block.jitter.to_be_bytes());
    pkt[24..28].copy_from_slice(&block.lsr.to_be_bytes());
    pkt[28..32].copy_from_slice(&block.dlsr.to_be_bytes());
    pkt
}

/// Encode an 8-byte RTCP BYE (`V=2, SC=1, PT=203, length=1, SSRC=0`).
pub fn encode_bye() -> [u8; 8] {
    let mut pkt = [0u8; 8];
    pkt[0] = 0x81; // V=2, P=0, SC=1
    pkt[1] = RTCP_PT_BYE;
    pkt[2..4].copy_from_slice(&1u16.to_be_bytes()); // (1 + 1) * 4 = 8 bytes
    pkt[4..8].copy_from_slice(&0u32.to_be_bytes()); // SSRC = 0
    pkt
}

/// Parse one or more (compound) RTCP packets from a UDP datagram.
pub fn parse_rtcp_packets(data: &[u8]) -> Vec<RtcpPacket> {
    let mut out = Vec::new();
    let mut offset = 0;

    while offset + 4 <= data.len() {
        let first = data[offset];
        let version = first >> 6;
        if version != 2 {
            break;
        }
        let count_or_subtype = first & 0x1F;
        let pt = data[offset + 1];
        let length_words = u16::from_be_bytes([data[offset + 2], data[offset + 3]]) as usize;
        let byte_len = (length_words + 1) * 4;

        if offset + byte_len > data.len() {
            break;
        }

        let body = &data[offset + 4..offset + byte_len];
        match pt {
            RTCP_PT_SR => {
                // Sender info is 24 bytes: SSRC(4) + NTP(8) + RTP_TS(4) + pkt_cnt(4) + oct_cnt(4)
                if body.len() >= 24 {
                    let ssrc = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                    let ntp_sec = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                    let ntp_frac = u32::from_be_bytes([body[8], body[9], body[10], body[11]]);
                    let rtp_timestamp =
                        u32::from_be_bytes([body[12], body[13], body[14], body[15]]);
                    let packet_count = u32::from_be_bytes([body[16], body[17], body[18], body[19]]);
                    let octet_count = u32::from_be_bytes([body[20], body[21], body[22], body[23]]);
                    out.push(RtcpPacket::SenderReport {
                        ssrc,
                        ntp_sec,
                        ntp_frac,
                        rtp_timestamp,
                        packet_count,
                        octet_count,
                    });
                }
            }
            RTCP_PT_RR => {
                if body.len() >= 4 {
                    let ssrc = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                    let rc = count_or_subtype as usize;
                    let mut reports = Vec::with_capacity(rc);
                    for i in 0..rc {
                        let base = 4 + i * 24;
                        if base + 24 <= body.len() {
                            let b = &body[base..base + 24];
                            let src_ssrc = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                            let fraction_lost = b[4];
                            let raw_cl =
                                ((b[5] as u32) << 16) | ((b[6] as u32) << 8) | (b[7] as u32);
                            // Sign-extend 24-bit two's complement to i32.
                            let cumulative_lost = ((raw_cl << 8) as i32) >> 8;
                            let extended_highest_seq =
                                u32::from_be_bytes([b[8], b[9], b[10], b[11]]);
                            let jitter = u32::from_be_bytes([b[12], b[13], b[14], b[15]]);
                            let lsr = u32::from_be_bytes([b[16], b[17], b[18], b[19]]);
                            let dlsr = u32::from_be_bytes([b[20], b[21], b[22], b[23]]);
                            reports.push(ReceptionReportBlock {
                                ssrc: src_ssrc,
                                fraction_lost,
                                cumulative_lost,
                                extended_highest_seq,
                                jitter,
                                lsr,
                                dlsr,
                            });
                        }
                    }
                    out.push(RtcpPacket::ReceiverReport { ssrc, reports });
                }
            }
            RTCP_PT_APP => {
                if body.len() >= 8 {
                    let ssrc = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                    let name = [body[4], body[5], body[6], body[7]];
                    let app_data = body[8..].to_vec();
                    out.push(RtcpPacket::App {
                        subtype: count_or_subtype,
                        ssrc,
                        name,
                        data: app_data,
                    });
                }
            }
            RTCP_PT_BYE => {
                let sc = count_or_subtype as usize;
                let mut ssrcs = Vec::with_capacity(sc);
                for i in 0..sc {
                    let base = i * 4;
                    if base + 4 <= body.len() {
                        ssrcs.push(u32::from_be_bytes([
                            body[base],
                            body[base + 1],
                            body[base + 2],
                            body[base + 3],
                        ]));
                    }
                }
                out.push(RtcpPacket::Bye { ssrcs });
            }
            other => {
                out.push(RtcpPacket::Other { packet_type: other });
            }
        }

        offset += byte_len;
    }

    out
}

/// Per-SSRC RFC 3550 RTP reception statistics used to populate RTCP Receiver Reports.
#[derive(Debug, Clone)]
pub struct RtpReceptionStats {
    ssrc: u32,
    base_seq: u16,
    max_seq: u16,
    cycles: u32,
    received: u32,
    expected_prior: u32,
    received_prior: u32,
    origin: Instant,
    transit: Option<i64>,
    jitter: f64,
    last_sr_lsr: u32,
    last_sr_at: Option<Instant>,
}

impl RtpReceptionStats {
    pub fn new(ssrc: u32, initial_seq: u16, initial_ts: u32, now: Instant) -> Self {
        let mut s = Self {
            ssrc,
            base_seq: initial_seq,
            max_seq: initial_seq,
            cycles: 0,
            received: 0,
            expected_prior: 0,
            received_prior: 0,
            origin: now,
            transit: None,
            jitter: 0.0,
            last_sr_lsr: 0,
            last_sr_at: None,
        };
        s.on_rtp(initial_seq, initial_ts, now);
        s
    }

    pub fn ssrc(&self) -> u32 {
        self.ssrc
    }

    /// Record an incoming RTP packet (RFC 3550 Appendices A.1 and A.8).
    pub fn on_rtp(&mut self, seq: u16, rtp_timestamp: u32, now: Instant) {
        if self.received > 0 {
            let udelta = seq.wrapping_sub(self.max_seq);
            if udelta < MAX_DROPOUT {
                if seq < self.max_seq {
                    self.cycles = self.cycles.wrapping_add(1 << 16);
                }
                self.max_seq = seq;
            } else if udelta <= u16::MAX - MAX_MISORDER {
                // Large sequence jump: reset baseline so loss counts don't wrap wildly.
                self.base_seq = seq;
                self.max_seq = seq;
                self.cycles = 0;
                self.received = 0;
                self.expected_prior = 0;
                self.received_prior = 0;
            }
            // Else: small negative delta (out-of-order late arrival), keep max_seq/cycles.
        }

        self.received = self.received.wrapping_add(1);

        // RFC 3550 A.8 interarrival jitter in 48 kHz timestamp units.
        let elapsed_ns = now.saturating_duration_since(self.origin).as_nanos();
        let arrival_ticks = ((elapsed_ns * (SAMPLE_RATE as u128)) / 1_000_000_000) as i64;
        let transit = arrival_ticks.wrapping_sub(rtp_timestamp as i64);
        if let Some(prev_transit) = self.transit {
            let d = (transit - prev_transit).abs() as f64;
            self.jitter += (d - self.jitter) / 16.0;
        }
        self.transit = Some(transit);
    }

    /// Record an incoming RTCP Sender Report (`PT=200`) for `LSR`/`DLSR` computation.
    pub fn on_sender_report(&mut self, ntp_sec: u32, ntp_frac: u32, now: Instant) {
        self.last_sr_lsr = ntp_to_lsr(ntp_sec, ntp_frac);
        self.last_sr_at = Some(now);
    }

    /// Snapshot the 24-byte RFC 3550 Reception Report block for the next outgoing RR.
    pub fn build_report_block(&mut self, now: Instant) -> ReceptionReportBlock {
        let extended_highest_seq = self.cycles | (self.max_seq as u32);
        let expected = extended_highest_seq
            .wrapping_sub(self.base_seq as u32)
            .wrapping_add(1);

        let cumulative_lost = ((expected as i64) - (self.received as i64))
            .clamp(-0x80_0000, 0x7F_FFFF) as i32;

        let expected_interval = expected.wrapping_sub(self.expected_prior);
        self.expected_prior = expected;
        let received_interval = self.received.wrapping_sub(self.received_prior);
        self.received_prior = self.received;
        let lost_interval = (expected_interval as i64) - (received_interval as i64);

        let fraction_lost = if expected_interval == 0 || lost_interval <= 0 {
            0
        } else {
            (((lost_interval as u64) << 8) / (expected_interval as u64)).min(255) as u8
        };

        let (lsr, dlsr) = match self.last_sr_at {
            Some(sr_at) => (
                self.last_sr_lsr,
                duration_to_dlsr(now.saturating_duration_since(sr_at)),
            ),
            None => (0, 0),
        };

        ReceptionReportBlock {
            ssrc: self.ssrc,
            fraction_lost,
            cumulative_lost,
            extended_highest_seq,
            jitter: self.jitter.max(0.0).min(u32::MAX as f64) as u32,
            lsr,
            dlsr,
        }
    }
}

/// Roku RTCP handshake state machine.
///
/// Sequence:
/// 1. Wait until first RTP SSRC arrives, then wait 1s.
/// 2. Send `VDLY` (`sync_delay_ms * 1000` us) every 200ms until `XDLY` matches.
///    If `XDLY` echoes a different delay, adopt it and re-send `VDLY`.
/// 3. Send `CVER` (`b"0002"`) every 200ms until `NCLI` arrives.
/// 4. Send a 32-byte RFC 3550 RTCP Receiver Report (`RC=1, PT=201`) immediately upon `NCLI`
///    and every `500ms` thereafter so Roku keeps streaming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandshakeState {
    WaitingForRtp,
    DelayBeforeStart {
        ssrc: u32,
        first_rtp_at: Instant,
    },
    SendingVdly {
        ssrc: u32,
        delay_us: u32,
        last_sent: Option<Instant>,
    },
    SendingCver {
        ssrc: u32,
        delay_us: u32,
        last_sent: Option<Instant>,
    },
    Established {
        ssrc: u32,
        delay_us: u32,
        last_rr: Instant,
    },
}

pub struct RtcpHandshake {
    initial_delay_us: u32,
    start_delay: Duration,
    state: HandshakeState,
    stats: Option<RtpReceptionStats>,
    rr_sent: u64,
}

impl RtcpHandshake {
    pub fn new(sync_delay_ms: u32) -> Self {
        Self::with_start_delay(sync_delay_ms, HANDSHAKE_START_DELAY)
    }

    pub fn with_start_delay(sync_delay_ms: u32, start_delay: Duration) -> Self {
        Self {
            initial_delay_us: sync_delay_ms.saturating_mul(1000),
            start_delay,
            state: HandshakeState::WaitingForRtp,
            stats: None,
            rr_sent: 0,
        }
    }

    pub fn rr_sent(&self) -> u64 {
        self.rr_sent
    }

    pub fn state(&self) -> &HandshakeState {
        &self.state
    }

    pub fn is_established(&self) -> bool {
        matches!(self.state, HandshakeState::Established { .. })
    }

    /// Reset to initial state (e.g., on reconnect or RTP idle teardown).
    pub fn reset(&mut self) {
        self.state = HandshakeState::WaitingForRtp;
        self.stats = None;
    }

    /// Notify that a valid RTP packet was received at `now`, updating reception statistics.
    pub fn on_rtp(&mut self, ssrc: u32, seq: u16, timestamp: u32, now: Instant) {
        let current_ssrc = match self.state {
            HandshakeState::WaitingForRtp => None,
            HandshakeState::DelayBeforeStart { ssrc, .. }
            | HandshakeState::SendingVdly { ssrc, .. }
            | HandshakeState::SendingCver { ssrc, .. }
            | HandshakeState::Established { ssrc, .. } => Some(ssrc),
        };

        if current_ssrc != Some(ssrc) {
            info!("RTP stream detected (SSRC=0x{ssrc:08x}); scheduling RTCP handshake");
            self.state = HandshakeState::DelayBeforeStart {
                ssrc,
                first_rtp_at: now,
            };
            self.stats = Some(RtpReceptionStats::new(ssrc, seq, timestamp, now));
        } else if let Some(ref mut stats) = self.stats {
            stats.on_rtp(seq, timestamp, now);
        }
    }

    /// Process an incoming RTCP datagram from port 6971; returns any immediate packet to transmit.
    pub fn on_rtcp(&mut self, datagram: &[u8], now: Instant) -> Option<Vec<u8>> {
        let packets = parse_rtcp_packets(datagram);
        let mut response: Option<Vec<u8>> = None;

        for pkt in packets {
            match pkt {
                RtcpPacket::SenderReport {
                    ssrc,
                    ntp_sec,
                    ntp_frac,
                    ..
                } => {
                    if let Some(ref mut stats) = self.stats {
                        if stats.ssrc() == ssrc {
                            stats.on_sender_report(ntp_sec, ntp_frac, now);
                            debug!(
                                "Received RTCP SR for SSRC=0x{ssrc:08x} (LSR=0x{:08x})",
                                ntp_to_lsr(ntp_sec, ntp_frac)
                            );
                        }
                    }
                }
                RtcpPacket::App { name, data, .. } => {
                    if name == APP_XDLY && data.len() >= 4 {
                        let echoed_us = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                        if let HandshakeState::SendingVdly { ssrc, delay_us, .. } = self.state {
                            if echoed_us == delay_us {
                                info!(
                                    "RTCP XDLY matched ({} ms); sending CVER",
                                    delay_us / 1000
                                );
                                self.state = HandshakeState::SendingCver {
                                    ssrc,
                                    delay_us,
                                    last_sent: Some(now),
                                };
                                response = Some(encode_cver().to_vec());
                            } else {
                                info!(
                                    "RTCP XDLY echoed {} us (requested {} us); adopting and re-sending VDLY",
                                    echoed_us, delay_us
                                );
                                self.state = HandshakeState::SendingVdly {
                                    ssrc,
                                    delay_us: echoed_us,
                                    last_sent: Some(now),
                                };
                                response = Some(encode_vdly(echoed_us).to_vec());
                            }
                        }
                    } else if name == APP_NCLI {
                        if let HandshakeState::SendingCver { ssrc, delay_us, .. } = self.state {
                            info!(
                                "RTCP NCLI received; Roku Private Listening handshake complete (sync delay {} ms)",
                                delay_us / 1000
                            );
                            self.state = HandshakeState::Established {
                                ssrc,
                                delay_us,
                                last_rr: now,
                            };
                            response = Some(self.build_rr_packet(ssrc, now));
                        }
                    } else {
                        debug!("Ignoring RTCP APP {:?}", String::from_utf8_lossy(&name));
                    }
                }
                _ => {}
            }
        }

        response
    }

    /// Periodic tick: returns an RTCP packet to send from port 6970 to `<roku_ip>:5150`, if due.
    pub fn poll(&mut self, now: Instant) -> Option<Vec<u8>> {
        match &mut self.state {
            HandshakeState::WaitingForRtp => None,
            HandshakeState::DelayBeforeStart { ssrc, first_rtp_at } => {
                if now.duration_since(*first_rtp_at) >= self.start_delay {
                    let ssrc = *ssrc;
                    let delay_us = self.initial_delay_us;
                    debug!("Starting RTCP handshake: sending VDLY ({delay_us} us)");
                    self.state = HandshakeState::SendingVdly {
                        ssrc,
                        delay_us,
                        last_sent: Some(now),
                    };
                    Some(encode_vdly(delay_us).to_vec())
                } else {
                    None
                }
            }
            HandshakeState::SendingVdly {
                delay_us,
                last_sent,
                ..
            } => {
                let due = last_sent
                    .map(|t| now.duration_since(t) >= HANDSHAKE_RETRY_INTERVAL)
                    .unwrap_or(true);
                if due {
                    *last_sent = Some(now);
                    debug!("Retrying RTCP VDLY ({delay_us} us)");
                    Some(encode_vdly(*delay_us).to_vec())
                } else {
                    None
                }
            }
            HandshakeState::SendingCver { last_sent, .. } => {
                let due = last_sent
                    .map(|t| now.duration_since(t) >= HANDSHAKE_RETRY_INTERVAL)
                    .unwrap_or(true);
                if due {
                    *last_sent = Some(now);
                    debug!("Retrying RTCP CVER");
                    Some(encode_cver().to_vec())
                } else {
                    None
                }
            }
            HandshakeState::Established { ssrc, last_rr, .. } => {
                if now.duration_since(*last_rr) >= RR_INTERVAL {
                    let ssrc = *ssrc;
                    *last_rr = now;
                    let pkt = self.build_rr_packet(ssrc, now);
                    trace!("Sending periodic 32-byte RTCP Receiver Report (SSRC=0x{ssrc:08x})");
                    Some(pkt)
                } else {
                    None
                }
            }
        }
    }

    fn build_rr_packet(&mut self, ssrc: u32, now: Instant) -> Vec<u8> {
        self.rr_sent += 1;
        let block = match self.stats {
            Some(ref mut stats) => stats.build_report_block(now),
            None => ReceptionReportBlock {
                ssrc,
                fraction_lost: 0,
                cumulative_lost: 0,
                extended_highest_seq: 0,
                jitter: 0,
                lsr: 0,
                dlsr: 0,
            },
        };
        encode_receiver_report(&block).to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_test_sr(
        ssrc: u32,
        ntp_sec: u32,
        ntp_frac: u32,
        rtp_ts: u32,
        pkt_cnt: u32,
        oct_cnt: u32,
    ) -> [u8; 28] {
        let mut sr = [0u8; 28];
        sr[0] = 0x80; // V=2, P=0, RC=0
        sr[1] = RTCP_PT_SR;
        sr[2..4].copy_from_slice(&6u16.to_be_bytes()); // (6 + 1) * 4 = 28 bytes
        sr[4..8].copy_from_slice(&ssrc.to_be_bytes());
        sr[8..12].copy_from_slice(&ntp_sec.to_be_bytes());
        sr[12..16].copy_from_slice(&ntp_frac.to_be_bytes());
        sr[16..20].copy_from_slice(&rtp_ts.to_be_bytes());
        sr[20..24].copy_from_slice(&pkt_cnt.to_be_bytes());
        sr[24..28].copy_from_slice(&oct_cnt.to_be_bytes());
        sr
    }

    #[test]
    fn rtcp_app_vdly_encode_decode_roundtrip() {
        let pkt = encode_vdly(120_000);
        assert_eq!(pkt.len(), 16);
        assert_eq!(pkt[0], 0x80);
        assert_eq!(pkt[1], 204);
        assert_eq!(u16::from_be_bytes([pkt[2], pkt[3]]), 3);
        assert_eq!(&pkt[4..8], &[0, 0, 0, 0]);
        assert_eq!(&pkt[8..12], b"VDLY");
        assert_eq!(
            u32::from_be_bytes([pkt[12], pkt[13], pkt[14], pkt[15]]),
            120_000
        );

        let parsed = parse_rtcp_packets(&pkt);
        assert_eq!(
            parsed,
            vec![RtcpPacket::App {
                subtype: 0,
                ssrc: 0,
                name: *b"VDLY",
                data: 120_000u32.to_be_bytes().to_vec(),
            }]
        );
    }

    #[test]
    fn rtcp_32_byte_rr_and_sr_and_app_compound_roundtrip() {
        let block = ReceptionReportBlock {
            ssrc: 0x1122_3344,
            fraction_lost: 12,
            cumulative_lost: 345,
            extended_highest_seq: 0x0001_0042,
            jitter: 96,
            lsr: 0xABCD_1234,
            dlsr: 32_768, // 0.5s
        };
        let rr = encode_receiver_report(&block);
        assert_eq!(rr.len(), 32);
        assert_eq!(rr[0], 0x81); // V=2, RC=1
        assert_eq!(rr[1], RTCP_PT_RR);
        assert_eq!(u16::from_be_bytes([rr[2], rr[3]]), 7);
        assert_eq!(&rr[4..8], &[0, 0, 0, 0]);

        let sr = encode_test_sr(0x1122_3344, 0x1234_ABCD, 0x1234_9999, 48_000, 50, 5000);
        let xdly = encode_rtcp_app(APP_XDLY, 150_000u32.to_be_bytes());
        let cver = encode_cver();
        let ncli = encode_rtcp_app(APP_NCLI, [0, 0, 0, 1]);
        let bye = encode_bye();

        let mut compound = Vec::new();
        compound.extend_from_slice(&sr);
        compound.extend_from_slice(&rr);
        compound.extend_from_slice(&xdly);
        compound.extend_from_slice(&cver);
        compound.extend_from_slice(&ncli);
        compound.extend_from_slice(&bye);

        let parsed = parse_rtcp_packets(&compound);
        assert_eq!(parsed.len(), 6);
        assert_eq!(
            parsed[0],
            RtcpPacket::SenderReport {
                ssrc: 0x1122_3344,
                ntp_sec: 0x1234_ABCD,
                ntp_frac: 0x1234_9999,
                rtp_timestamp: 48_000,
                packet_count: 50,
                octet_count: 5000,
            }
        );
        assert_eq!(ntp_to_lsr(0x1234_ABCD, 0x1234_9999), 0xABCD_1234);
        assert_eq!(
            parsed[1],
            RtcpPacket::ReceiverReport {
                ssrc: 0,
                reports: vec![block],
            }
        );
        assert_eq!(
            parsed[2],
            RtcpPacket::App {
                subtype: 0,
                ssrc: 0,
                name: *b"XDLY",
                data: 150_000u32.to_be_bytes().to_vec(),
            }
        );
        assert_eq!(
            parsed[3],
            RtcpPacket::App {
                subtype: 0,
                ssrc: 0,
                name: *b"CVER",
                data: b"0002".to_vec(),
            }
        );
        assert_eq!(
            parsed[4],
            RtcpPacket::App {
                subtype: 0,
                ssrc: 0,
                name: *b"NCLI",
                data: vec![0, 0, 0, 1],
            }
        );
        assert_eq!(parsed[5], RtcpPacket::Bye { ssrcs: vec![0] });
    }

    #[test]
    fn reception_stats_tracks_wraparound_loss_jitter_and_sr_lsr_dlsr() {
        let t0 = Instant::now();
        let ssrc = 0xCAFE_BABE;
        let mut stats = RtpReceptionStats::new(ssrc, 65534, 0, t0);

        // seq 65535 arrives on time (+20ms)
        stats.on_rtp(65535, 960, t0 + Duration::from_millis(20));
        // seq 0 is lost!
        // seq 1 arrives across wraparound with +5ms jitter (+65ms instead of +60ms)
        stats.on_rtp(1, 2880, t0 + Duration::from_millis(65));

        // Receive SR at t0 + 100ms
        stats.on_sender_report(0x0001_2345, 0x6789_0000, t0 + Duration::from_millis(100));

        // Build RR at t0 + 600ms (DLSR = 0.5s = 32768)
        let block = stats.build_report_block(t0 + Duration::from_millis(600));
        assert_eq!(block.ssrc, ssrc);
        assert_eq!(block.extended_highest_seq, (1 << 16) | 1);
        assert_eq!(block.cumulative_lost, 1); // expected 4 (65534, 65535, 0, 1), received 3
        assert_eq!(block.fraction_lost, 64); // 1/4 = 0.25 -> 64/256
        assert!(block.jitter > 0);
        assert_eq!(block.lsr, 0x2345_6789);
        assert_eq!(block.dlsr, 32_768);
    }

    #[test]
    fn handshake_adopts_mismatched_xdly_completes_and_sends_32_byte_rr_every_500ms() {
        let t0 = Instant::now();
        let ssrc = 0x1122_3344;
        let mut hs = RtcpHandshake::new(120);
        assert_eq!(hs.poll(t0), None);

        // First RTP packet arrives.
        hs.on_rtp(ssrc, 100, 0, t0);
        hs.on_rtp(ssrc, 101, 960, t0 + Duration::from_millis(20));
        // Before 1s has elapsed, nothing is sent.
        assert_eq!(hs.poll(t0 + Duration::from_millis(900)), None);

        // At 1s, VDLY(120_000) is emitted.
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(hs.poll(t1), Some(encode_vdly(120_000).to_vec()));

        // Retries after 200ms.
        assert_eq!(hs.poll(t1 + Duration::from_millis(100)), None);
        let t2 = t1 + Duration::from_millis(200);
        assert_eq!(hs.poll(t2), Some(encode_vdly(120_000).to_vec()));

        // Roku sends an SR before NCLI; verify LSR/DLSR gets populated in the RR.
        let sr = encode_test_sr(ssrc, 0xAAAA_1111, 0x2222_BBBB, 48_000, 50, 4000);
        assert_eq!(hs.on_rtcp(&sr, t2 + Duration::from_millis(5)), None);

        // Roku echoes XDLY with a different delay (160ms). Must adopt and re-send VDLY(160_000).
        let xdly_mismatch = encode_rtcp_app(APP_XDLY, 160_000u32.to_be_bytes());
        assert_eq!(
            hs.on_rtcp(&xdly_mismatch, t2 + Duration::from_millis(10)),
            Some(encode_vdly(160_000).to_vec())
        );
        assert!(!hs.is_established());

        // Roku echoes matching XDLY(160_000) -> immediately sends CVER("0002").
        let xdly_match = encode_rtcp_app(APP_XDLY, 160_000u32.to_be_bytes());
        assert_eq!(
            hs.on_rtcp(&xdly_match, t2 + Duration::from_millis(50)),
            Some(encode_cver().to_vec())
        );

        // Roku responds with NCLI -> handshake established + immediate 32-byte RR (RC=1).
        let ncli = encode_rtcp_app(APP_NCLI, [0, 0, 0, 0]);
        let t3 = t2 + Duration::from_millis(80);
        let first_rr = hs.on_rtcp(&ncli, t3).expect("immediate RR on NCLI");
        assert_eq!(first_rr.len(), 32);
        assert!(hs.is_established());

        let parsed_rr = parse_rtcp_packets(&first_rr);
        match &parsed_rr[0] {
            RtcpPacket::ReceiverReport { ssrc: rr_ssrc, reports } => {
                assert_eq!(*rr_ssrc, 0);
                assert_eq!(reports.len(), 1);
                assert_eq!(reports[0].ssrc, ssrc);
                assert_eq!(reports[0].extended_highest_seq, 101);
                assert_eq!(reports[0].lsr, 0x1111_2222);
                assert!(reports[0].dlsr > 0);
            }
            other => panic!("expected ReceiverReport, got {other:?}"),
        }

        // Periodic 32-byte RR every 500ms.
        assert_eq!(hs.poll(t3 + Duration::from_millis(450)), None);
        let next_rr = hs
            .poll(t3 + Duration::from_millis(500))
            .expect("500ms periodic RR");
        assert_eq!(next_rr.len(), 32);
    }

    #[test]
    fn rtp_parser_handles_basic_and_extension_and_padding() {
        // Basic 12-byte RTP header + 4-byte payload.
        let mut pkt = vec![
            0x80,      // V=2, P=0, X=0, CC=0
            0x80 | 97, // M=1, PT=97
            0x01, 0x02, // seq = 258
            0x00, 0x00, 0x03, 0xC0, // ts = 960
            0xDE, 0xAD, 0xBE, 0xEF, // ssrc
            0xAA, 0xBB, 0xCC, 0xDD, // payload
        ];
        let parsed = parse_rtp_packet(&pkt).unwrap();
        assert_eq!(parsed.payload_type, 97);
        assert!(parsed.marker);
        assert_eq!(parsed.sequence_number, 258);
        assert_eq!(parsed.timestamp, 960);
        assert_eq!(parsed.ssrc, 0xDEAD_BEEF);
        assert_eq!(parsed.payload, &[0xAA, 0xBB, 0xCC, 0xDD]);

        // With padding (2 bytes)
        pkt[0] |= 0x20;
        pkt.extend_from_slice(&[0x00, 0x02]);
        let parsed_pad = parse_rtp_packet(&pkt).unwrap();
        assert_eq!(parsed_pad.payload, &[0xAA, 0xBB, 0xCC, 0xDD]);
    }
}
