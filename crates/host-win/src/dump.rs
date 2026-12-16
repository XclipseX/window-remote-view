//! Optional host-side bitstream dumper (diagnostics only; fully inert unless switched on).
//!
//! Writes the encoded Annex-B access units exactly as they leave the encoder (before FEC/transport)
//! plus a companion `<file>.csv` (`frame_id,key,bytes,ts_us`), so a visual artifact can be bisected:
//! play the dump with `ffplay`/`ffmpeg`; if it is clean the problem is in transport/decoder, else in
//! capture/encoder.
//!
//! Triggers (checked once when the video pipeline starts; zero per-frame cost when off):
//! 1. env `RV_DUMP_BITSTREAM=<path.h265>` (must be set on the host process; for the Windows service
//!    set it on the service itself, which is awkward), or
//! 2. flag file `%ProgramData%\RemoteView\dump_bitstream.txt` (works for the SYSTEM service): its
//!    first line is the output path; an empty file means `%ProgramData%\RemoteView\dump.h265`.
//!
//! Bounded: stops after [`MAX_SECS`] seconds or [`MAX_BYTES`] bytes. Never panics; any IO error just
//! disables the dump.

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const MAX_SECS: u64 = 30;
pub const MAX_BYTES: u64 = 500 * 1024 * 1024;
const FLAG_FILE: &str = "dump_bitstream.txt";

pub struct BitstreamDumper {
    bin: BufWriter<std::fs::File>,
    csv: BufWriter<std::fs::File>,
    started: Instant,
    bytes: u64,
}

impl BitstreamDumper {
    /// `None` (and no side effects) unless a trigger is present and the files can be created.
    pub fn from_env_or_flag() -> Option<Self> {
        let path = Self::trigger_path()?;
        match Self::create(&path) {
            Ok(d) => {
                crate::control::log(
                    crate::control::Level::Info,
                    &format!(
                        "video: dumping host bitstream to {} (+ .csv), max {} s / {} MB",
                        path.display(),
                        MAX_SECS,
                        MAX_BYTES / (1024 * 1024)
                    ),
                );
                Some(d)
            }
            Err(e) => {
                crate::control::log(
                    crate::control::Level::Warn,
                    &format!("video: bitstream dump to {} failed: {e}", path.display()),
                );
                None
            }
        }
    }

    fn trigger_path() -> Option<PathBuf> {
        if let Ok(v) = std::env::var("RV_DUMP_BITSTREAM") {
            let v = v.trim();
            if !v.is_empty() {
                return Some(PathBuf::from(v));
            }
        }
        let dir = crate::control::shared_data_dir()?;
        let text = std::fs::read_to_string(dir.join(FLAG_FILE)).ok()?;
        Some(path_from_flag(&text, &dir))
    }

    fn create(path: &Path) -> std::io::Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let _ = std::fs::create_dir_all(parent);
        }
        let bin = std::fs::File::create(path)?;
        let mut csv_os = path.as_os_str().to_os_string();
        csv_os.push(".csv");
        let mut csv = BufWriter::new(std::fs::File::create(PathBuf::from(csv_os))?);
        csv.write_all(b"frame_id,key,bytes,ts_us\n")?;
        Ok(Self { bin: BufWriter::with_capacity(1 << 20, bin), csv, started: Instant::now(), bytes: 0 })
    }

    pub fn csv_row(frame_id: u32, key: bool, bytes: usize, ts_us: u32) -> String {
        format!("{frame_id},{},{bytes},{ts_us}\n", u8::from(key))
    }

    /// Records one access unit. Returns `false` when the dump is finished (limit hit or IO error);
    /// the caller then drops the dumper.
    pub fn record(&mut self, frame_id: u32, key: bool, data: &[u8], ts_us: u32) -> bool {
        let r = self
            .bin
            .write_all(data)
            .and_then(|()| self.csv.write_all(Self::csv_row(frame_id, key, data.len(), ts_us).as_bytes()))
            .and_then(|()| if key { self.bin.flush().and_then(|()| self.csv.flush()) } else { Ok(()) });
        self.bytes += data.len() as u64;
        if let Err(e) = r {
            crate::control::log(crate::control::Level::Warn, &format!("video: bitstream dump stopped (IO error: {e})"));
            return false;
        }
        if self.bytes >= MAX_BYTES || self.started.elapsed() >= Duration::from_secs(MAX_SECS) {
            let _ = self.bin.flush();
            let _ = self.csv.flush();
            crate::control::log(
                crate::control::Level::Info,
                &format!("video: bitstream dump finished ({} bytes, {:.0} s)", self.bytes, self.started.elapsed().as_secs_f64()),
            );
            return false;
        }
        true
    }
}

impl Drop for BitstreamDumper {
    fn drop(&mut self) {
        let _ = self.bin.flush();
        let _ = self.csv.flush();
    }
}

fn path_from_flag(text: &str, dir: &Path) -> PathBuf {
    let line = text.trim_start_matches('\u{feff}').lines().next().unwrap_or("").trim().trim_matches('"');
    if line.is_empty() {
        dir.join("dump.h265")
    } else {
        PathBuf::from(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_row_format() {
        assert_eq!(BitstreamDumper::csv_row(42, true, 18500, 99000), "42,1,18500,99000\n");
        assert_eq!(BitstreamDumper::csv_row(43, false, 4200, 107333), "43,0,4200,107333\n");
    }

    #[test]
    fn flag_file_path_parsing() {
        let d = Path::new("/pd");
        assert_eq!(path_from_flag("", d), d.join("dump.h265"));
        assert_eq!(path_from_flag("\r\n", d), d.join("dump.h265"));
        assert_eq!(path_from_flag("\"C:\\x\\a.h265\"\r\nignored", d), PathBuf::from("C:\\x\\a.h265"));
    }

    #[test]
    fn writes_and_stops_on_limit() {
        let dir = std::env::temp_dir().join(format!("rv-dump-test-{}", std::process::id()));
        let p = dir.join("t.h265");
        let mut d = BitstreamDumper::create(&p).unwrap();
        assert!(d.record(0, true, &[0, 0, 0, 1, 9], 10));
        assert!(d.record(1, false, &[1, 2, 3], 20));
        d.bytes = MAX_BYTES;
        assert!(!d.record(2, false, &[4], 30));
        drop(d);
        assert_eq!(std::fs::read(&p).unwrap(), vec![0, 0, 0, 1, 9, 1, 2, 3, 4]);
        let csv = std::fs::read_to_string(dir.join("t.h265.csv")).unwrap();
        assert!(csv.starts_with("frame_id,key,bytes,ts_us\n0,1,5,10\n1,0,3,20\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_path_is_an_error_not_a_panic() {
        assert!(BitstreamDumper::create(Path::new("/proc/definitely/not/writable/x.h265")).is_err());
    }
}
