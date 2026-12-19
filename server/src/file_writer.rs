use std::fs;
use std::io;
use std::path::Path;

/// Atomically writes `content` to `target` via `<target>.tmp` + rename.
/// Mirrors `server/filewriter.mjs` so readers never observe truncated files.
pub fn write_file_atomic(target: &Path, content: &[u8]) -> io::Result<()> {
    write_through_temp_file(target, |temp_path| fs::write(temp_path, content))
}

/// Atomically copies `source` to `target` via `<target>.tmp` + rename.
/// Works across filesystems unlike a plain rename.
pub fn copy_file_atomic(source: &Path, target: &Path) -> io::Result<()> {
    write_through_temp_file(target, |temp_path| fs::copy(source, temp_path).map(|_| ()))
}

fn write_through_temp_file<F>(target: &Path, fill: F) -> io::Result<()>
where
    F: FnOnce(&Path) -> io::Result<()>,
{
    let mut temp_os = target.as_os_str().to_os_string();
    temp_os.push(".tmp");
    let temp_path = Path::new(&temp_os);

    match fill(temp_path) {
        Ok(()) => {
            if let Err(err) = fs::rename(temp_path, target) {
                let _ = fs::remove_file(temp_path);
                Err(err)
            } else {
                Ok(())
            }
        }
        Err(err) => {
            let _ = fs::remove_file(temp_path);
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_creates_file_without_tmp() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("data.json");
        write_file_atomic(&target, b"{\"ok\":true}").expect("write");
        assert_eq!(fs::read(&target).expect("read"), b"{\"ok\":true}");
        assert!(!dir.path().join("data.json.tmp").exists());
    }

    #[test]
    fn atomic_copy_creates_file_without_tmp() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("src.txt");
        let dst = dir.path().join("dst.txt");
        fs::write(&src, b"hello").expect("write src");
        copy_file_atomic(&src, &dst).expect("copy");
        assert_eq!(fs::read(&dst).expect("read dst"), b"hello");
        assert!(!dir.path().join("dst.txt.tmp").exists());
    }

    #[test]
    fn failed_write_leaves_no_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("config.json");
        // A directory at config.json.tmp forces the write to fail, matching Node's test.
        fs::create_dir(dir.path().join("config.json.tmp")).expect("mkdir");
        assert!(write_file_atomic(&target, b"{}").is_err());
        assert!(!target.exists());
    }
}
