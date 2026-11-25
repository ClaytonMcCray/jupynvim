//! Straight-alpha RGBA8 pixels to an 8-bit RGBA PNG.

use std::cell::Cell;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use super::MathErr;

/// Streaming IDAT chunk buffer size (must be at least 53 bytes so `fdeflate`'s
/// header writes stay buffered in `ChunkWriter`).
const STREAM_BUF: usize = 16 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Enforce,
    Finalize,
    Sink,
}

/// A `Vec<u8>` writer that enforces a byte cap and cancellation during active
/// scanline streaming, then absorbs writes without returning I/O errors during
/// encoder finalization or drop so `fdeflate`'s `flush`/`finish` paths never
/// panic on an underlying write failure.
struct LimitedWriter<'a> {
    buf: Vec<u8>,
    max: usize,
    cancel: &'a AtomicBool,
    mode: &'a Cell<Mode>,
    err: Option<MathErr>,
}

impl Write for LimitedWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.err.is_some() || self.mode.get() == Mode::Sink {
            return Ok(data.len());
        }
        if self.mode.get() == Mode::Enforce {
            if self.cancel.load(Ordering::Relaxed) {
                self.err = Some(MathErr::Cancelled);
                return Err(io::Error::other("cancelled"));
            }
            let next = self.buf.len().saturating_add(data.len());
            if next > self.max {
                self.err = Some(MathErr::Size(format!(
                    "the image is {next} bytes, at most {}",
                    self.max
                )));
                return Err(io::Error::other("size"));
            }
            if self.buf.try_reserve(data.len()).is_err() {
                self.err = Some(MathErr::Internal("png: out of memory".into()));
                return Err(io::Error::other("oom"));
            }
            self.buf.extend_from_slice(data);
            return Ok(data.len());
        }
        // Mode::Finalize: record allocation failure without returning Err.
        if self.buf.try_reserve(data.len()).is_err() {
            self.err = Some(MathErr::Internal("png: out of memory".into()));
            return Ok(data.len());
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Encode `rgba` (`width * height * 4` bytes) as a PNG, fast compression,
/// aborting once the encoded output exceeds `max_bytes` or `cancel` is set.
pub fn encode_rgba(
    rgba: &[u8],
    width: u32,
    height: u32,
    max_bytes: usize,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, MathErr> {
    let want = width as u64 * height as u64 * 4;
    if width == 0 || height == 0 || rgba.len() as u64 != want {
        return Err(MathErr::Internal(format!("png: {} bytes for {width}x{height} pixels", rgba.len())));
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(MathErr::Cancelled);
    }
    let mode = Cell::new(Mode::Enforce);
    let mut lw = LimitedWriter {
        buf: Vec::new(),
        max: max_bytes,
        cancel,
        mode: &mode,
        err: None,
    };
    let encode_err = {
        let res: Result<(), png::EncodingError> = (|| {
            let mut enc = png::Encoder::new(&mut lw, width, height);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.set_compression(png::Compression::Fast);
            let mut w = enc.write_header()?;
            let mut sw = w.stream_writer_with_size(STREAM_BUF)?;
            let row_bytes = width as usize * 4;
            for (row_idx, row) in rgba.chunks_exact(row_bytes).enumerate() {
                if row_idx % 16 == 0 && cancel.load(Ordering::Relaxed) {
                    mode.set(Mode::Sink);
                    drop(sw);
                    drop(w);
                    return Ok(());
                }
                if let Err(e) = sw.write_all(row) {
                    mode.set(Mode::Sink);
                    drop(sw);
                    drop(w);
                    return Err(png::EncodingError::IoError(e));
                }
            }
            mode.set(Mode::Finalize);
            sw.finish()?;
            w.finish()?;
            Ok(())
        })();
        res.err()
    };

    if let Some(e) = lw.err {
        return Err(e);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(MathErr::Cancelled);
    }
    if let Some(e) = encode_err {
        return Err(MathErr::Internal(format!("png: {e}")));
    }
    if lw.buf.len() > max_bytes {
        return Err(MathErr::Size(format!(
            "the image is {} bytes, at most {max_bytes}",
            lw.buf.len()
        )));
    }
    Ok(lw.buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noisy_rgba(w: u32, h: u32) -> Vec<u8> {
        let mut seed = 0x1234_5678u32;
        (0..w as usize * h as usize * 4)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn round_trips_through_the_decoder() {
        let (w, h) = (7u32, 3u32);
        let rgba: Vec<u8> = (0..w * h * 4).map(|i| (i * 37 % 256) as u8).collect();
        let never = AtomicBool::new(false);
        let png = encode_rgba(&rgba, w, h, usize::MAX, &never).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let again = encode_rgba(&rgba, w, h, usize::MAX, &never).unwrap();
        assert_eq!(png, again, "encoding is deterministic");
        let dec = png::Decoder::new(std::io::Cursor::new(&png));
        let mut reader = dec.read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (w, h));
        assert_eq!((info.color_type, info.bit_depth), (png::ColorType::Rgba, png::BitDepth::Eight));
        assert_eq!(&buf[..info.buffer_size()], rgba.as_slice());
    }

    #[test]
    fn a_wrong_length_is_internal() {
        let never = AtomicBool::new(false);
        assert!(matches!(
            encode_rgba(&[0; 15], 2, 2, usize::MAX, &never),
            Err(MathErr::Internal(m)) if m.starts_with("png: 15 bytes")
        ));
        assert!(matches!(encode_rgba(&[], 0, 0, usize::MAX, &never), Err(MathErr::Internal(_))));
    }

    #[test]
    fn aborts_above_max_bytes_without_panicking() {
        let never = AtomicBool::new(false);
        let (w, h) = (256u32, 256u32);
        let rgba = noisy_rgba(w, h);
        let full = encode_rgba(&rgba, w, h, usize::MAX, &never).unwrap();
        assert!(full.len() > 64 * 1024, "need multi-chunk image: {}", full.len());
        // Exact limit fits.
        assert_eq!(encode_rgba(&rgba, w, h, full.len(), &never).unwrap(), full);
        // Header cap, mid-stream cap, and tight finalization cap all report exact Size wording.
        for cap in [10usize, 40, 20 * 1024, full.len() - 1] {
            let err = encode_rgba(&rgba, w, h, cap, &never).unwrap_err();
            let msg = err.message();
            let n: usize = msg
                .strip_prefix("math: size: the image is ")
                .and_then(|m| m.strip_suffix(&format!(" bytes, at most {cap}")))
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| panic!("cap {cap}: {msg}"));
            assert!(n > cap, "cap {cap}: {msg}");
        }
    }

    #[test]
    fn cancels_before_and_during_encoding_without_panicking() {
        let blank = vec![0u8; 2000 * 4000 * 4];
        let set = AtomicBool::new(true);
        let start = std::time::Instant::now();
        assert_eq!(encode_rgba(&blank, 2000, 4000, usize::MAX, &set), Err(MathErr::Cancelled));
        assert!(start.elapsed() < std::time::Duration::from_millis(50));

        // Verify mid-stream cancel and sink behavior directly on LimitedWriter.
        let cancel = AtomicBool::new(false);
        let mode = Cell::new(Mode::Enforce);
        let mut lw = LimitedWriter { buf: Vec::new(), max: 1024, cancel: &cancel, mode: &mode, err: None };
        assert_eq!(lw.write(b"head").unwrap(), 4);
        cancel.store(true, Ordering::Relaxed);
        assert!(lw.write(b"body").is_err());
        assert_eq!(lw.err, Some(MathErr::Cancelled));
        // Subsequent writes (such as drop-time flushes) succeed as no-ops.
        assert_eq!(lw.write(b"tail").unwrap(), 4);
        assert_eq!(lw.buf, b"head");
    }
}
