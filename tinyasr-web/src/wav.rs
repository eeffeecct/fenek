//! The sound of a microphone recording: a WAV file that can be continued later.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

const HEADER: u64 = 44;
const RATE: u32 = 16_000;
/// How often the length in the header is refreshed: if the computer loses power, no more than this is lost.
const REFRESH_BYTES: u64 = 5 * RATE as u64 * 2;

/// 16 kHz, mono, 16 bits.
pub struct WavFile {
    file: File,
    bytes: u64,
    written: u64,
}

impl WavFile {
    /// Creates a file or opens the existing one to add to its end.
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
        let len = file.metadata()?.len();
        let mut mark = [0u8; 4];
        if len > 0 && (len < HEADER || file.read_exact(&mut mark).is_err() || &mark != b"RIFF") {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "not a WAV file"));
        }
        // An odd byte can only appear if writing was interrupted.
        let mut wav = Self { file, bytes: len.saturating_sub(HEADER) / 2 * 2, written: 0 };
        wav.write_header()?;
        Ok(wav)
    }

    pub fn secs(&self) -> f32 {
        (self.bytes / 2) as f32 / RATE as f32
    }

    pub fn write(&mut self, pcm: &[u8]) -> io::Result<()> {
        self.file.write_all(pcm)?;
        self.bytes += pcm.len() as u64;
        self.written += pcm.len() as u64;
        if self.written >= REFRESH_BYTES {
            self.write_header()?;
        }
        Ok(())
    }

    /// Writes the header with the current length and returns to the end of the sound.
    fn write_header(&mut self) -> io::Result<()> {
        let data = u32::try_from(self.bytes).unwrap_or(u32::MAX - 36);
        let mut h = Vec::with_capacity(HEADER as usize);
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&(data + 36).to_le_bytes());
        h.extend_from_slice(b"WAVEfmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        for v in [1u16, 1] {
            h.extend_from_slice(&v.to_le_bytes());
        }
        h.extend_from_slice(&RATE.to_le_bytes());
        h.extend_from_slice(&(RATE * 2).to_le_bytes());
        for v in [2u16, 16] {
            h.extend_from_slice(&v.to_le_bytes());
        }
        h.extend_from_slice(b"data");
        h.extend_from_slice(&data.to_le_bytes());
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&h)?;
        self.file.seek(SeekFrom::Start(HEADER + self.bytes))?;
        self.written = 0;
        Ok(())
    }
}

impl Drop for WavFile {
    fn drop(&mut self) {
        let _ = self.write_header();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn recording_can_be_continued_and_repaired() {
        let path = std::env::temp_dir().join(format!("tinyasr_tool_wav_{}.wav", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut wav = WavFile::open(&path).unwrap();
        wav.write(&[1, 0, 2, 0]).unwrap();
        drop(wav);
        let mut wav = WavFile::open(&path).unwrap();
        assert_eq!(wav.bytes, 4);
        wav.write(&[3, 0]).unwrap();
        // The program crashed: the header was not refreshed, and half a sample was written.
        std::mem::forget(wav);
        OpenOptions::new().append(true).open(&path).unwrap().write_all(&[9]).unwrap();
        drop(WavFile::open(&path).unwrap());
        let bytes = fs::read(&path).unwrap();
        assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 6);
        assert_eq!(&bytes[44..50], [1, 0, 2, 0, 3, 0]);

        fs::write(&path, b"some text that is not sound at all, forty-four bytes").unwrap();
        assert!(WavFile::open(&path).is_err());
        let _ = fs::remove_file(&path);
    }
}
