use std::time::{Duration, Instant};

use tracing::{debug, info};

pub const RTP_PORT: u16 = 6970;
pub const RTCP_RECV_PORT: u16 = 6971;
pub const ROKU_RTCP_PORT: u16 = 5150;
pub const OPUS_PAYLOAD_TYPE: u8 = 97;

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
const RR_INTERVAL: Duration = Duration::from_secs(5);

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

/// Decoded RTCP packet variants relevant to Roku Private Listening.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtcpPacket {
    App {
        subtype: u8,
        ssrc: u32,
        name: [u8; 4],
        data: Vec<u8>,
    },
    ReceiverReport {
        ssrc: u32,
    },
    Bye {
        ssrcs: Vec<u32>,
    },
    Other {
        packet_type: u8,
    },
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

/// Encode a minimal 8-byte RTCP Receiver Report (`V=2, RC=0, PT=201, length=1, SSRC=0`).
pub fn encode_receiver_report() -> [u8; 8] {
    let mut pkt = [0u8; 8];
    pkt[0] = 0x80; // V=2, P=0, RC=0
    pkt[1] = RTCP_PT_RR;
    pkt[2..4].copy_from_slice(&1u16.to_be_bytes()); // (1 + 1) * 4 = 8 bytes
    pkt[4..8].copy_from_slice(&0u32.to_be_bytes()); // SSRC = 0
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
            RTCP_PT_RR => {
                if body.len() >= 4 {
                    let ssrc = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                    out.push(RtcpPacket::ReceiverReport { ssrc });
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

/// Roku RTCP handshake state machine.
///
/// Sequence:
/// 1. Wait until first RTP SSRC arrives, then wait 1s.
/// 2. Send `VDLY` (`sync_delay_ms * 1000` us) every 200ms until `XDLY` matches.
///    If `XDLY` echoes a different delay, adopt it and re-send `VDLY`.
/// 3. Send `CVER` (`b"0002"`) every 200ms until `NCLI` arrives.
/// 4. Periodically send minimal RTCP Receiver Reports (`PT=201`, `SSRC=0`).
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
        }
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
    }

    /// Notify that a valid RTP packet with `ssrc` was received at `now`.
    pub fn on_rtp(&mut self, ssrc: u32, now: Instant) {
        let current_ssrc = match self.state {
            HandshakeState::WaitingForRtp => None,
            HandshakeState::DelayBeforeStart { ssrc, .. }
            | HandshakeState::SendingVdly { ssrc, .. }
            | HandshakeState::SendingCver { ssrc, .. }
            | HandshakeState::Established { ssrc, .. } => Some(ssrc),
        };

        if current_ssrc != Some(ssrc) {
            info!("RTP stream detected (SSRC=0x{ssrc:08x}); scheduling RTCP handshake in 1s");
            self.state = HandshakeState::DelayBeforeStart {
                ssrc,
                first_rtp_at: now,
            };
        }
    }

    /// Process an incoming RTCP datagram from port 6971; returns any immediate packet to transmit.
    pub fn on_rtcp(&mut self, datagram: &[u8], now: Instant) -> Option<Vec<u8>> {
        let packets = parse_rtcp_packets(datagram);
        let mut response: Option<Vec<u8>> = None;

        for pkt in packets {
            if let RtcpPacket::App { name, data, .. } = pkt {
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
                        response = Some(encode_receiver_report().to_vec());
                    }
                } else {
                    debug!(
                        "Ignoring RTCP APP {:?}",
                        String::from_utf8_lossy(&name)
                    );
                }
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
            HandshakeState::Established { last_rr, .. } => {
                if now.duration_since(*last_rr) >= RR_INTERVAL {
                    *last_rr = now;
                    debug!("Sending periodic RTCP Receiver Report");
                    Some(encode_receiver_report().to_vec())
                } else {
                    None
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtcp_app_vdly_encode_decode_roundtrip() {
        let pkt = encode_vdly(120_000);
        assert_eq!(pkt.len(), 16);
        assert_eq!(pkt[0], 0x80);
        assert_eq!(pkt[1], 204);
        assert_eq!(u16::from_be_bytes([pkt[2], pkt[3]]), 3);
        assert_eq!(&pkt[4..8], &[0, 0, 0, 0]);
        assert_eq!(&pkt[8..12], b"VDLY");
        assert_eq!(u32::from_be_bytes([pkt[12], pkt[13], pkt[14], pkt[15]]), 120_000);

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
    fn rtcp_app_xdly_cver_ncli_and_bye_encode_decode() {
        let xdly = encode_rtcp_app(APP_XDLY, 150_000u32.to_be_bytes());
        let cver = encode_cver();
        let ncli = encode_rtcp_app(APP_NCLI, [0, 0, 0, 1]);
        let bye = encode_bye();
        let rr = encode_receiver_report();

        // Combine into a single compound RTCP packet to verify compound parsing too.
        let mut compound = Vec::new();
        compound.extend_from_slice(&rr);
        compound.extend_from_slice(&xdly);
        compound.extend_from_slice(&cver);
        compound.extend_from_slice(&ncli);
        compound.extend_from_slice(&bye);

        let parsed = parse_rtcp_packets(&compound);
        assert_eq!(parsed.len(), 5);
        assert_eq!(parsed[0], RtcpPacket::ReceiverReport { ssrc: 0 });
        assert_eq!(
            parsed[1],
            RtcpPacket::App {
                subtype: 0,
                ssrc: 0,
                name: *b"XDLY",
                data: 150_000u32.to_be_bytes().to_vec(),
            }
        );
        assert_eq!(
            parsed[2],
            RtcpPacket::App {
                subtype: 0,
                ssrc: 0,
                name: *b"CVER",
                data: b"0002".to_vec(),
            }
        );
        assert_eq!(
            parsed[3],
            RtcpPacket::App {
                subtype: 0,
                ssrc: 0,
                name: *b"NCLI",
                data: vec![0, 0, 0, 1],
            }
        );
        assert_eq!(parsed[4], RtcpPacket::Bye { ssrcs: vec![0] });
    }

    #[test]
    fn handshake_adopts_mismatched_xdly_then_completes_with_cver_ncli() {
        let t0 = Instant::now();
        let mut hs = RtcpHandshake::new(120);
        assert_eq!(hs.poll(t0), None);

        // First RTP packet arrives.
        hs.on_rtp(0x1122_3344, t0);
        // Before 1s has elapsed, nothing is sent.
        assert_eq!(hs.poll(t0 + Duration::from_millis(900)), None);

        // At 1s, VDLY(120_000) is emitted.
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(hs.poll(t1), Some(encode_vdly(120_000).to_vec()));

        // Retries after 200ms.
        assert_eq!(hs.poll(t1 + Duration::from_millis(100)), None);
        let t2 = t1 + Duration::from_millis(200);
        assert_eq!(hs.poll(t2), Some(encode_vdly(120_000).to_vec()));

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

        // Roku responds with NCLI -> handshake established + immediate RR.
        let ncli = encode_rtcp_app(APP_NCLI, [0, 0, 0, 0]);
        let t3 = t2 + Duration::from_millis(80);
        assert_eq!(hs.on_rtcp(&ncli, t3), Some(encode_receiver_report().to_vec()));
        assert!(hs.is_established());

        // Periodic RR every 5 seconds.
        assert_eq!(hs.poll(t3 + Duration::from_secs(4)), None);
        assert_eq!(
            hs.poll(t3 + Duration::from_secs(5)),
            Some(encode_receiver_report().to_vec())
        );
    }

    #[test]
    fn rtp_parser_handles_basic_and_extension_and_padding() {
        // Basic 12-byte RTP header + 4-byte payload.
        let mut pkt = vec![
            0x80, // V=2, P=0, X=0, CC=0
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
