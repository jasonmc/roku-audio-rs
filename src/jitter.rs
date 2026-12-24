use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const DEFAULT_FRAME_DURATION: Duration = Duration::from_millis(10);
const MIN_FRAME_DURATION: Duration = Duration::from_micros(2500);
const MAX_FRAME_DURATION: Duration = Duration::from_millis(120);
const MAX_SEQ_JUMP: i64 = 500;

/// Action produced when draining the jitter buffer for the next audio frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PopAction {
    /// Decode packet `seq` normally (`decode_fec = false`).
    Packet { seq: u16, payload: Vec<u8> },
    /// Packet `missing_seq` is lost, but `missing_seq + 1` is already buffered:
    /// decode `missing_seq` via Opus in-band FEC (`decode_fec = true`) on `next_payload`.
    Fec {
        missing_seq: u16,
        next_payload: Vec<u8>,
    },
    /// Packet `missing_seq` is lost and `missing_seq + 1` is unavailable:
    /// conceal via Opus PLC (`None` packet).
    Plc { missing_seq: u16 },
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct JitterStats {
    pub received: u64,
    pub late_dropped: u64,
    pub duplicate_dropped: u64,
    pub reordered: u64,
    pub lost: u64,
    pub fec: u64,
    pub plc: u64,
}

/// Sequence-numbered RTP jitter buffer supporting out-of-order reassembly,
/// 16-bit sequence wraparound, Opus in-band FEC, PLC fallback, and dynamic frame duration.
pub struct JitterBuffer {
    packets: BTreeMap<i64, Vec<u8>>,
    next_ext_seq: Option<i64>,
    highest_ext_seq: Option<i64>,
    gap_since: Option<Instant>,
    last_emit_at: Option<Instant>,
    jitter_ms: u32,
    frame_duration: Duration,
    reorder_window: Duration,
    max_packets: usize,
    stats: JitterStats,
}

impl JitterBuffer {
    /// Create a jitter buffer tuned for `jitter_ms` target buffering depth.
    /// Defaults to 10 ms frame duration (Roku's observed 100 pps stream) and adapts
    /// dynamically via [`Self::set_frame_duration`].
    pub fn new(jitter_ms: u32) -> Self {
        // Wait up to half of jitter_ms (clamped to 15..=40ms) for a missing
        // packet to arrive out-of-order before declaring it lost and invoking FEC/PLC.
        let reorder_ms = (jitter_ms / 2).clamp(15, 40);
        let max_packets = compute_max_packets(jitter_ms, DEFAULT_FRAME_DURATION);

        Self {
            packets: BTreeMap::new(),
            next_ext_seq: None,
            highest_ext_seq: None,
            gap_since: None,
            last_emit_at: None,
            jitter_ms,
            frame_duration: DEFAULT_FRAME_DURATION,
            reorder_window: Duration::from_millis(reorder_ms as u64),
            max_packets,
            stats: JitterStats::default(),
        }
    }

    /// Update the observed per-packet audio frame duration (e.g. 10 ms or 20 ms),
    /// recalculating PLC pacing and buffer capacity automatically.
    pub fn set_frame_duration(&mut self, duration: Duration) {
        let clamped = duration.clamp(MIN_FRAME_DURATION, MAX_FRAME_DURATION);
        self.frame_duration = clamped;
        self.max_packets = compute_max_packets(self.jitter_ms, clamped);
    }

    pub fn frame_duration(&self) -> Duration {
        self.frame_duration
    }

    pub fn stats(&self) -> JitterStats {
        self.stats
    }

    pub fn buffered_packets(&self) -> usize {
        self.packets.len()
    }

    /// Current buffered packet depth in milliseconds using the observed frame duration.
    pub fn buffered_ms(&self) -> f64 {
        (self.packets.len() as f64) * self.frame_duration.as_secs_f64() * 1000.0
    }

    pub fn reorder_window(&self) -> Duration {
        self.reorder_window
    }

    pub fn reset(&mut self) {
        self.packets.clear();
        self.next_ext_seq = None;
        self.highest_ext_seq = None;
        self.gap_since = None;
        self.last_emit_at = None;
    }

    /// Discard the oldest buffered packets when a network burst delivers far more audio than
    /// the target jitter depth, keeping at most `keep_packets` of the freshest packets and
    /// advancing `next_ext_seq` to the new head. Returns the number of stale packets dropped.
    pub fn trim_to_latest(&mut self, keep_packets: usize) -> usize {
        let keep = keep_packets.max(1);
        if self.packets.len() <= keep {
            return 0;
        }
        let drop_count = self.packets.len() - keep;
        for _ in 0..drop_count {
            if let Some((&oldest, _)) = self.packets.iter().next() {
                self.packets.remove(&oldest);
            }
        }
        if let Some((&new_head, _)) = self.packets.iter().next() {
            self.next_ext_seq = Some(new_head);
        }
        self.gap_since = None;
        drop_count
    }

    /// Insert an incoming RTP Opus packet with sequence number `seq`.
    pub fn push(&mut self, seq: u16, payload: Vec<u8>, now: Instant) {
        self.stats.received += 1;

        let next_ext = match self.next_ext_seq {
            Some(n) => n,
            None => {
                let ext = seq as i64;
                self.next_ext_seq = Some(ext);
                self.highest_ext_seq = Some(ext);
                self.packets.insert(ext, payload);
                return;
            }
        };

        let diff = seq.wrapping_sub(next_ext as u16) as i16 as i64;
        if diff < 0 {
            self.stats.late_dropped += 1;
            return;
        }

        if diff > MAX_SEQ_JUMP {
            // Stream jumped far ahead (e.g. sender reset sequence numbers).
            let ext = next_ext + diff;
            self.packets.clear();
            self.next_ext_seq = Some(ext);
            self.highest_ext_seq = Some(ext);
            self.gap_since = None;
            self.packets.insert(ext, payload);
            return;
        }

        let ext = next_ext + diff;
        if let Some(high) = self.highest_ext_seq {
            if ext < high {
                self.stats.reordered += 1;
            } else {
                self.highest_ext_seq = Some(ext);
            }
        } else {
            self.highest_ext_seq = Some(ext);
        }

        if self.packets.contains_key(&ext) {
            self.stats.duplicate_dropped += 1;
            return;
        }

        self.packets.insert(ext, payload);

        // If the expected packet is missing and a later packet arrived, start the reorder timer.
        if !self.packets.contains_key(&next_ext) && self.gap_since.is_none() {
            self.gap_since = Some(now);
        }

        // Prevent unbounded memory growth if a huge burst arrives without draining.
        while self.packets.len() > self.max_packets {
            if let Some((&oldest, _)) = self.packets.iter().next() {
                self.packets.remove(&oldest);
                if let Some(n) = self.next_ext_seq {
                    if oldest >= n {
                        self.next_ext_seq = Some(oldest + 1);
                    }
                }
            }
        }
    }

    /// Pop the next frame if ready:
    /// - If `next_seq` is buffered, returns `PopAction::Packet` immediately.
    /// - If `next_seq` is missing and a later packet is buffered, waits up to `reorder_window`
    ///   (or immediately if `force_conceal` is true, e.g. ring buffer is running low) before
    ///   emitting `PopAction::Fec` (when `next_seq + 1` is buffered) or `PopAction::Plc`.
    /// - If no packets are buffered at all and `force_conceal` is true after one `frame_duration`,
    ///   emits `PopAction::Plc` so playback remains continuous across brief network blackouts.
    pub fn pop(&mut self, now: Instant, force_conceal: bool) -> Option<PopAction> {
        let next_ext = self.next_ext_seq?;

        // 1. Expected packet is available: release immediately.
        if let Some(payload) = self.packets.remove(&next_ext) {
            self.next_ext_seq = Some(next_ext + 1);
            self.last_emit_at = Some(now);
            self.gap_since = if !self.packets.is_empty()
                && !self.packets.contains_key(&(next_ext + 1))
            {
                Some(now)
            } else {
                None
            };
            return Some(PopAction::Packet {
                seq: next_ext as u16,
                payload,
            });
        }

        // 2. Expected packet is missing, but future packets are buffered.
        if !self.packets.is_empty() {
            let gap_start = *self.gap_since.get_or_insert(now);
            let gap_expired = now.duration_since(gap_start) >= self.reorder_window;
            // Release early if queued future span exceeds half of max capacity.
            let ahead_span = self
                .packets
                .keys()
                .next_back()
                .map(|&k| k - next_ext)
                .unwrap_or(0);
            let span_exceeded = ahead_span >= (self.max_packets as i64 / 2).max(3);

            if gap_expired || span_exceeded || force_conceal {
                return Some(self.conceal_next(next_ext, now));
            }
            return None;
        }

        // 3. Buffer completely empty: only synthesize PLC if caller indicates the ring buffer
        //    is running low and at least one frame_duration has passed since the last emit.
        if force_conceal {
            let due = self
                .last_emit_at
                .map(|t| now.duration_since(t) >= self.frame_duration)
                .unwrap_or(false);
            if due {
                return Some(self.conceal_next(next_ext, now));
            }
        }

        None
    }

    fn conceal_next(&mut self, missing_ext: i64, now: Instant) -> PopAction {
        self.next_ext_seq = Some(missing_ext + 1);
        self.last_emit_at = Some(now);
        self.stats.lost += 1;

        if let Some(next_payload) = self.packets.get(&(missing_ext + 1)).cloned() {
            self.stats.fec += 1;
            self.gap_since = None;
            PopAction::Fec {
                missing_seq: missing_ext as u16,
                next_payload,
            }
        } else {
            self.stats.plc += 1;
            self.gap_since = if self.packets.is_empty() {
                None
            } else {
                Some(now)
            };
            PopAction::Plc {
                missing_seq: missing_ext as u16,
            }
        }
    }
}

fn compute_max_packets(jitter_ms: u32, frame_duration: Duration) -> usize {
    let jitter_us = (jitter_ms as u128) * 1000;
    let frame_us = frame_duration.as_micros().max(1);
    let target_packets = (jitter_us / frame_us) as usize;
    target_packets.saturating_mul(4).max(16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reorders_out_of_order_packets_losslessly() {
        let t0 = Instant::now();
        let mut jb = JitterBuffer::new(60);

        // Packet 10 arrives first and pops immediately.
        jb.push(10, vec![10], t0);
        assert_eq!(
            jb.pop(t0, false),
            Some(PopAction::Packet {
                seq: 10,
                payload: vec![10]
            })
        );

        // Packet 12 arrives before 11 -> waits during reorder window.
        let t1 = t0 + Duration::from_millis(10);
        jb.push(12, vec![12], t1);
        assert_eq!(jb.pop(t1, false), None);

        // Packet 11 arrives 5ms later -> both 11 and 12 pop in exact order with 0 loss.
        let t2 = t1 + Duration::from_millis(5);
        jb.push(11, vec![11], t2);
        assert_eq!(
            jb.pop(t2, false),
            Some(PopAction::Packet {
                seq: 11,
                payload: vec![11]
            })
        );
        assert_eq!(
            jb.pop(t2, false),
            Some(PopAction::Packet {
                seq: 12,
                payload: vec![12]
            })
        );
        assert_eq!(jb.pop(t2, false), None);

        let st = jb.stats();
        assert_eq!(st.reordered, 1);
        assert_eq!(st.lost, 0);
        assert_eq!(st.fec, 0);
        assert_eq!(st.plc, 0);
    }

    #[test]
    fn triggers_opus_fec_when_n_missing_and_n_plus_1_buffered() {
        let t0 = Instant::now();
        let mut jb = JitterBuffer::new(60); // reorder_window = 30ms

        jb.push(100, vec![100], t0);
        assert_eq!(
            jb.pop(t0, false),
            Some(PopAction::Packet {
                seq: 100,
                payload: vec![100]
            })
        );

        // Packet 101 is lost; packet 102 arrives.
        let t1 = t0 + Duration::from_millis(20);
        jb.push(102, vec![0xAA, 0xBB], t1);
        // Still waiting within reorder window.
        assert_eq!(jb.pop(t1 + Duration::from_millis(10), false), None);

        // After reorder window expires, 101 is reconstructed via FEC from 102, then 102 pops normally.
        let t2 = t1 + jb.reorder_window();
        assert_eq!(
            jb.pop(t2, false),
            Some(PopAction::Fec {
                missing_seq: 101,
                next_payload: vec![0xAA, 0xBB],
            })
        );
        assert_eq!(
            jb.pop(t2, false),
            Some(PopAction::Packet {
                seq: 102,
                payload: vec![0xAA, 0xBB],
            })
        );

        let st = jb.stats();
        assert_eq!(st.lost, 1);
        assert_eq!(st.fec, 1);
        assert_eq!(st.plc, 0);
    }

    #[test]
    fn triggers_plc_then_fec_across_two_packet_loss() {
        let t0 = Instant::now();
        let mut jb = JitterBuffer::new(60);

        jb.push(1, vec![1], t0);
        assert_eq!(
            jb.pop(t0, false),
            Some(PopAction::Packet {
                seq: 1,
                payload: vec![1]
            })
        );

        // Packets 2 and 3 are lost; packet 4 arrives.
        let t1 = t0 + Duration::from_millis(30);
        jb.push(4, vec![4], t1);

        let t2 = t1 + jb.reorder_window();
        // Missing 2: 3 is NOT buffered -> PLC.
        assert_eq!(jb.pop(t2, false), Some(PopAction::Plc { missing_seq: 2 }));
        // Missing 3: 4 IS buffered -> FEC from 4 (after reorder window or force).
        let t3 = t2 + jb.reorder_window();
        assert_eq!(
            jb.pop(t3, false),
            Some(PopAction::Fec {
                missing_seq: 3,
                next_payload: vec![4]
            })
        );
        // Packet 4 pops normally.
        assert_eq!(
            jb.pop(t3, false),
            Some(PopAction::Packet {
                seq: 4,
                payload: vec![4]
            })
        );

        let st = jb.stats();
        assert_eq!(st.lost, 2);
        assert_eq!(st.plc, 1);
        assert_eq!(st.fec, 1);
    }

    #[test]
    fn handles_u16_sequence_wraparound_with_reordering() {
        let t0 = Instant::now();
        let mut jb = JitterBuffer::new(60);

        jb.push(65534, vec![1], t0);
        assert_eq!(
            jb.pop(t0, false),
            Some(PopAction::Packet {
                seq: 65534,
                payload: vec![1]
            })
        );

        // Packet 0 arrives before 65535.
        let t1 = t0 + Duration::from_millis(10);
        jb.push(0, vec![3], t1);
        assert_eq!(jb.pop(t1, false), None);

        // Packet 65535 arrives -> pops 65535 then 0.
        let t2 = t1 + Duration::from_millis(5);
        jb.push(65535, vec![2], t2);
        assert_eq!(
            jb.pop(t2, false),
            Some(PopAction::Packet {
                seq: 65535,
                payload: vec![2]
            })
        );
        assert_eq!(
            jb.pop(t2, false),
            Some(PopAction::Packet {
                seq: 0,
                payload: vec![3]
            })
        );

        // Late packet 65534 is dropped.
        jb.push(65534, vec![99], t2);
        assert_eq!(jb.stats().late_dropped, 1);
        assert_eq!(jb.stats().reordered, 1);
    }

    #[test]
    fn emits_plc_when_empty_and_forced_using_dynamic_frame_duration() {
        let t0 = Instant::now();
        let mut jb = JitterBuffer::new(60); // default 10ms frame duration

        jb.push(50, vec![50], t0);
        assert_eq!(
            jb.pop(t0, false),
            Some(PopAction::Packet {
                seq: 50,
                payload: vec![50]
            })
        );

        // Default 10ms: before 10ms -> None; at 10ms -> PLC.
        assert_eq!(jb.pop(t0 + Duration::from_millis(5), true), None);
        let t1 = t0 + Duration::from_millis(10);
        assert_eq!(jb.pop(t1, true), Some(PopAction::Plc { missing_seq: 51 }));

        // Dynamically switch to 20ms frame duration: at +10ms -> None; at +20ms -> PLC.
        jb.set_frame_duration(Duration::from_millis(20));
        assert_eq!(jb.pop(t1 + Duration::from_millis(10), true), None);
        assert_eq!(
            jb.pop(t1 + Duration::from_millis(20), true),
            Some(PopAction::Plc { missing_seq: 52 })
        );
        assert_eq!(jb.stats().plc, 2);
    }

    #[test]
    fn trim_to_latest_discards_stale_burst_and_keeps_freshest_packets() {
        let t0 = Instant::now();
        let mut jb = JitterBuffer::new(60);

        // Simulate a 40-packet Wi-Fi burst arriving all at once.
        for seq in 100..140u16 {
            jb.push(seq, vec![seq as u8], t0);
        }

        let dropped = jb.trim_to_latest(6);
        assert!(dropped > 0);
        assert_eq!(jb.buffered_packets(), 6);

        // Only the newest 6 packets (134..140) should pop in order.
        for expected in 134..140u16 {
            assert_eq!(
                jb.pop(t0, false),
                Some(PopAction::Packet {
                    seq: expected,
                    payload: vec![expected as u8],
                })
            );
        }
        assert_eq!(jb.pop(t0, false), None);
    }
}
