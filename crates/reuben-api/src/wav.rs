//! WAV decode from bytes, for a host that reads its files some way other than `std::fs`.

use alloc::format;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;
use std::io::Read;

use reuben_core::resources::SampleBuffer;
use reuben_document::resources::ResolveError;

/// Decode a WAV file's bytes into a planar [`SampleBuffer`] at its native sample rate. Integer PCM
/// is normalized to `[-1, 1)`; float PCM passes through.
pub fn decode_wav_bytes(bytes: &[u8]) -> Result<SampleBuffer, ResolveError> {
    decode_wav_reader(bytes)
}

/// [`decode_wav_bytes`] from a stream, reading no further than it has to.
pub(crate) fn decode_wav_reader(wav: impl Read) -> Result<SampleBuffer, ResolveError> {
    let undecodable = |e: hound::Error| ResolveError::Decode(e.to_string());
    let mut reader = hound::WavReader::new(wav).map_err(undecodable)?;
    let spec = reader.spec();
    let channels = spec.channels as usize;
    if channels == 0 {
        return Err(ResolveError::Decode("zero channels".to_string()));
    }
    let sample_rate = spec.sample_rate as f32;

    // De-interleave into one Vec per channel.
    let mut planar: Vec<Vec<f32>> = vec![Vec::new(); channels];
    match spec.sample_format {
        hound::SampleFormat::Float => {
            for (i, s) in reader.samples::<f32>().enumerate() {
                planar[i % channels].push(s.map_err(undecodable)?);
            }
        }
        hound::SampleFormat::Int => {
            if !(1..=32).contains(&spec.bits_per_sample) {
                return Err(ResolveError::Decode(format!(
                    "{} bits per sample",
                    spec.bits_per_sample
                )));
            }
            // Normalize by the full-scale magnitude for the bit depth.
            let scale = (1i64 << (spec.bits_per_sample - 1)) as f32;
            for (i, s) in reader.samples::<i32>().enumerate() {
                planar[i % channels].push(s.map_err(undecodable)? as f32 / scale);
            }
        }
    }

    Ok(SampleBuffer::new(planar, sample_rate))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    /// Three frames of 16-bit stereo, the channels unlike each other.
    fn stereo() -> Vec<u8> {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut bytes = Cursor::new(Vec::new());
        let mut writer = hound::WavWriter::new(&mut bytes, spec).unwrap();
        for sample in [i16::MIN, 0, 16_384, -16_384, 0, 8_192] {
            writer.write_sample(sample).unwrap();
        }
        writer.finalize().unwrap();
        bytes.into_inner()
    }

    #[test]
    fn stereo_16_bit_bytes_decode_to_normalized_channels() {
        let buffer = decode_wav_bytes(&stereo()).unwrap();
        assert_eq!(buffer.sample_rate(), 44_100.0);
        assert_eq!((buffer.channel_count(), buffer.frame_count()), (2, 3));
        let channel = |c| [0, 1, 2].map(|frame| buffer.sample(c, frame));
        assert_eq!(channel(0), [-1.0, 0.5, 0.0]);
        assert_eq!(channel(1), [0.0, -0.5, 0.25]);
    }

    #[test]
    fn bytes_cut_short_anywhere_are_a_decode_error() {
        let whole = stereo();
        for len in 0..whole.len() {
            assert!(
                matches!(
                    decode_wav_bytes(&whole[..len]),
                    Err(ResolveError::Decode(_))
                ),
                "cut to {len} of {} bytes",
                whole.len()
            );
        }
    }

    /// The extensible header states the depth twice, and only one of the two is checked by `hound`.
    #[test]
    fn a_header_claiming_an_impossible_depth_is_a_decode_error() {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 44_100,
            bits_per_sample: 24,
            sample_format: hound::SampleFormat::Int,
        };
        let mut bytes = Cursor::new(Vec::new());
        let mut writer = hound::WavWriter::new(&mut bytes, spec).unwrap();
        writer.write_sample(1).unwrap();
        writer.finalize().unwrap();
        let mut bytes = bytes.into_inner();
        const VALID_BITS: usize = 38;
        assert_eq!(bytes[VALID_BITS], 24);
        assert!(decode_wav_bytes(&bytes).is_ok());
        bytes[VALID_BITS] = 127;
        assert!(matches!(
            decode_wav_bytes(&bytes),
            Err(ResolveError::Decode(_))
        ));
    }

    #[test]
    fn what_is_not_a_wav_is_refused_from_its_first_bytes() {
        struct Counted(usize);
        impl Read for Counted {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.0 += buf.len();
                assert!(self.0 < 1024, "read on past the header");
                buf.fill(0);
                Ok(buf.len())
            }
        }
        assert!(matches!(
            decode_wav_reader(Counted(0)),
            Err(ResolveError::Decode(_))
        ));
    }

    #[cfg(feature = "fs-resolver")]
    #[test]
    fn a_file_decodes_to_what_its_bytes_do() {
        let path = std::env::temp_dir().join(alloc::format!(
            "reuben_wav_bytes_{}.wav",
            std::process::id()
        ));
        std::fs::write(&path, stereo()).unwrap();
        let from_file = crate::fs_resolver::decode_wav(&path);
        std::fs::write(&path, &stereo()[..50]).unwrap();
        let cut = crate::fs_resolver::decode_wav(&path);
        let _ = std::fs::remove_file(&path);

        let (file, bytes) = (from_file.unwrap(), decode_wav_bytes(&stereo()).unwrap());
        assert_eq!(file.sample_rate(), bytes.sample_rate());
        assert_eq!(file.frame_count(), bytes.frame_count());
        for frame in 0..bytes.frame_count() {
            for channel in 0..2 {
                assert_eq!(file.sample(channel, frame), bytes.sample(channel, frame));
            }
        }
        assert!(
            matches!(&cut, Err(ResolveError::Decode(why)) if why.contains("reuben_wav_bytes_")),
            "a file that will not decode is named"
        );
    }
}
