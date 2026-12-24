use std::ffi::{c_char, c_int, CStr};
use std::fmt;
use std::ptr;
use std::time::Duration;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// Default Opus frame size observed from Roku Private Listening (10 ms @ 48 kHz = 100 pps).
/// Updated dynamically at runtime from the actual sample count returned by `decode_packet()`.
pub const DEFAULT_FRAME_SAMPLES: usize = 480;
/// Maximum Opus frame size per channel (120 ms @ 48 kHz per RFC 6716).
pub const MAX_FRAME_SAMPLES: usize = 5760;
pub const MAX_FRAME_PCM_LEN: usize = MAX_FRAME_SAMPLES * CHANNELS;

/// Convert a per-channel sample count at 48 kHz to a `Duration`.
pub fn frame_duration_from_samples(samples_per_channel: usize) -> Duration {
    let us = ((samples_per_channel as u64).saturating_mul(1_000_000)) / (SAMPLE_RATE as u64);
    Duration::from_micros(us.max(2500))
}

#[repr(C)]
struct OpusDecoderRaw {
    _private: [u8; 0],
}

extern "C" {
    fn opus_decoder_create(fs: i32, channels: c_int, error: *mut c_int) -> *mut OpusDecoderRaw;
    fn opus_decoder_destroy(st: *mut OpusDecoderRaw);
    fn opus_decode_float(
        st: *mut OpusDecoderRaw,
        data: *const u8,
        len: i32,
        pcm: *mut f32,
        frame_size: c_int,
        decode_fec: c_int,
    ) -> c_int;
    fn opus_strerror(error: c_int) -> *const c_char;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpusError {
    pub code: i32,
    pub message: String,
}

impl OpusError {
    fn from_code(code: i32) -> Self {
        let message = unsafe {
            let ptr = opus_strerror(code);
            if ptr.is_null() {
                format!("unknown opus error ({code})")
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        };
        Self { code, message }
    }
}

impl fmt::Display for OpusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "libopus error {}: {}", self.code, self.message)
    }
}

impl std::error::Error for OpusError {}

/// Safe thin FFI wrapper around `libopus`'s `OpusDecoder`.
pub struct OpusDecoder {
    raw: *mut OpusDecoderRaw,
    channels: usize,
}

// SAFETY: OpusDecoder has unique ownership of the underlying C decoder state
// and is never shared concurrently across threads without &mut self.
unsafe impl Send for OpusDecoder {}

impl OpusDecoder {
    pub fn new(sample_rate: u32, channels: usize) -> Result<Self, OpusError> {
        let mut err: c_int = 0;
        let raw = unsafe { opus_decoder_create(sample_rate as i32, channels as c_int, &mut err) };
        if raw.is_null() || err != 0 {
            return Err(OpusError::from_code(err));
        }
        Ok(Self { raw, channels })
    }

    /// Decode a normal Opus packet (`decode_fec = 0`) into interleaved `f32` PCM.
    /// Returns the number of decoded samples per channel.
    pub fn decode_packet(&mut self, packet: &[u8], out: &mut [f32]) -> Result<usize, OpusError> {
        let max_frame_size = (out.len() / self.channels) as c_int;
        let ret = unsafe {
            opus_decode_float(
                self.raw,
                packet.as_ptr(),
                packet.len() as i32,
                out.as_mut_ptr(),
                max_frame_size,
                0,
            )
        };
        if ret < 0 {
            Err(OpusError::from_code(ret))
        } else {
            Ok(ret as usize)
        }
    }

    /// Reconstruct a lost frame using in-band FEC from the next packet (`decode_fec = 1`).
    /// Per libopus requirements, `frame_samples` must match the exact duration of the lost frame
    /// (e.g., 480 samples for 10 ms or 960 samples for 20 ms @ 48 kHz).
    pub fn decode_fec(
        &mut self,
        next_packet: &[u8],
        frame_samples: usize,
        out: &mut [f32],
    ) -> Result<usize, OpusError> {
        debug_assert!(out.len() >= frame_samples * self.channels);
        let ret = unsafe {
            opus_decode_float(
                self.raw,
                next_packet.as_ptr(),
                next_packet.len() as i32,
                out.as_mut_ptr(),
                frame_samples as c_int,
                1,
            )
        };
        if ret < 0 {
            Err(OpusError::from_code(ret))
        } else {
            Ok(ret as usize)
        }
    }

    /// Generate Packet Loss Concealment (PLC) audio (`data = NULL, len = 0`).
    pub fn decode_plc(
        &mut self,
        frame_samples: usize,
        out: &mut [f32],
    ) -> Result<usize, OpusError> {
        debug_assert!(out.len() >= frame_samples * self.channels);
        let ret = unsafe {
            opus_decode_float(
                self.raw,
                ptr::null(),
                0,
                out.as_mut_ptr(),
                frame_samples as c_int,
                0,
            )
        };
        if ret < 0 {
            Err(OpusError::from_code(ret))
        } else {
            Ok(ret as usize)
        }
    }
}

impl Drop for OpusDecoder {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                opus_decoder_destroy(self.raw);
            }
            self.raw = ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_creates_and_generates_plc_for_10ms_and_20ms_frames() {
        let mut dec = OpusDecoder::new(SAMPLE_RATE, CHANNELS).expect("create decoder");
        let mut pcm = vec![0.0f32; MAX_FRAME_PCM_LEN];

        let samples_10ms = dec.decode_plc(480, &mut pcm).expect("10ms PLC decode");
        assert_eq!(samples_10ms, 480);
        assert_eq!(frame_duration_from_samples(480), Duration::from_millis(10));

        let samples_20ms = dec.decode_plc(960, &mut pcm).expect("20ms PLC decode");
        assert_eq!(samples_20ms, 960);
        assert_eq!(frame_duration_from_samples(960), Duration::from_millis(20));
    }
}
