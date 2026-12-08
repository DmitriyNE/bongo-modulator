//! Writes the target frame rate to a small file that the patched hyprlock polls.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub struct FpsWriter {
    path: PathBuf,
    min_change: f32,
    last: Option<f32>,
}

impl FpsWriter {
    pub fn new(path: PathBuf, min_change: f32) -> Self {
        Self {
            path,
            min_change,
            last: None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes `fps` if it differs from the last written value by more than `min_change`.
    /// Returns whether the file was written.
    pub fn update(&mut self, fps: f32) -> io::Result<bool> {
        if let Some(last) = self.last {
            if (fps - last).abs() <= self.min_change {
                return Ok(false);
            }
        }
        self.force(fps)?;
        Ok(true)
    }

    /// Writes `fps` unconditionally.
    pub fn force(&mut self, fps: f32) -> io::Result<()> {
        write_atomic(&self.path, format!("{fps:.2}\n").as_bytes())?;
        self.last = Some(fps);
        Ok(())
    }

    /// Removes the file; a missing file is not an error.
    pub fn remove(&mut self) -> io::Result<()> {
        self.last = None;
        match fs::remove_file(&self.path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

/// Writes via a temp file in the same directory and renames it into place, so a reader never
/// sees a partial value.
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".tmp.{}", std::process::id()));
    let tmp = dir.join(tmp_name);
    let res = (|| {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(data)?;
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "bongo-modulator-test-{}-{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn writes_creates_dirs_and_leaves_no_temp_files() {
        let dir = temp_dir("atomic");
        let path = dir.join("nested/fps");
        let mut w = FpsWriter::new(path.clone(), 0.2);
        w.force(2.0).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "2.00\n");
        let entries: Vec<_> = fs::read_dir(path.parent().unwrap()).unwrap().collect();
        assert_eq!(entries.len(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn small_changes_are_skipped() {
        let dir = temp_dir("hysteresis");
        let path = dir.join("fps");
        let mut w = FpsWriter::new(path.clone(), 0.2);
        assert!(w.update(5.0).unwrap());
        assert!(!w.update(5.15).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "5.00\n");
        assert!(w.update(5.5).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "5.50\n");
        w.remove().unwrap();
        assert!(!path.exists());
        // Removing twice is fine, and the next update writes again.
        w.remove().unwrap();
        assert!(w.update(5.5).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }
}
