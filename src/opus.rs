use std::ffi::{c_char, c_int, CStr};
use std::fmt;
use std::ptr;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
pub const FRAME_SAMPLES: usize = 960; // 20 ms @ 48 kHz
pub const FRAME_PCM_LEN: usize = FRAME_SAMPLES * CHANNELS;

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
    /// (960 samples for 20 ms @ 48 kHz).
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
    fn decoder_creates_and_generates_plc_frame() {
        let mut dec = OpusDecoder::new(SAMPLE_RATE, CHANNELS).expect("create decoder");
        let mut pcm = [0.0f32; FRAME_PCM_LEN];
        let samples = dec
            .decode_plc(FRAME_SAMPLES, &mut pcm)
            .expect("PLC decode");
        assert_eq!(samples, FRAME_SAMPLES);
    }
}
