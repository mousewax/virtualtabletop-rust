use std::io::{Cursor, Read, Write};

use anyhow::{Context, Result};
use indexmap::IndexMap;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

/// Read the central directory of a ZIP buffer without decompressing any entry.
/// Returns `{ filename: uncompressed_size }` preserving archive order.
pub fn list_entries(buffer: &[u8]) -> Result<IndexMap<String, u64>> {
    let cursor = Cursor::new(buffer);
    let mut archive = ZipArchive::new(cursor).context("invalid ZIP archive")?;
    let mut entries = IndexMap::with_capacity(archive.len());
    for i in 0..archive.len() {
        let file = archive
            .by_index_raw(i)
            .context("failed reading ZIP index entry")?;
        entries.insert(file.name().to_string(), file.size());
    }
    Ok(entries)
}

/// Decompress a single named entry from a ZIP buffer, capping reads at `max_bytes`
/// to defend against zip bombs whose headers lie about uncompressed size.
pub fn read_entry(buffer: &[u8], name: &str, max_bytes: u64) -> Result<Vec<u8>> {
    let cursor = Cursor::new(buffer);
    let mut archive = ZipArchive::new(cursor).context("invalid ZIP archive")?;
    let file = archive
        .by_name(name)
        .with_context(|| format!("{name} is not in the zip file."))?;
    let mut out = Vec::new();
    let limit = max_bytes.saturating_add(1);
    file.take(limit)
        .read_to_end(&mut out)
        .with_context(|| format!("failed to read {name} from zip"))?;
    if out.len() as u64 > max_bytes {
        anyhow::bail!("{name} exceeds size limit of {max_bytes} bytes");
    }
    Ok(out)
}

/// Decompress a single named entry as UTF-8 text.
pub fn read_string(buffer: &[u8], name: &str, max_bytes: u64) -> Result<String> {
    let bytes = read_entry(buffer, name, max_bytes)?;
    String::from_utf8(bytes).with_context(|| format!("{name} is not valid UTF-8"))
}

/// Create a ZIP buffer from `(name, bytes)` pairs.
/// Uses deflate compression when `compress` is true, stored otherwise (matching `Zip.create()`).
pub fn create_zip(files: Vec<(String, Vec<u8>)>, compress: bool) -> Result<Vec<u8>> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        let method = if compress {
            CompressionMethod::Deflated
        } else {
            CompressionMethod::Stored
        };
        let options = SimpleFileOptions::default().compression_method(method);

        for (name, data) in files {
            writer
                .start_file(&name, options)
                .with_context(|| format!("failed to start zip entry {name}"))?;
            writer
                .write_all(&data)
                .with_context(|| format!("failed to write zip entry {name}"))?;
        }
        writer.finish().context("failed to finalize zip archive")?;
    }
    Ok(cursor.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_roundtrip_stored_and_deflated() {
        let input = vec![
            (
                "0.json".to_string(),
                br#"{"_meta":{"version":24}}"#.to_vec(),
            ),
            ("assets/123_4".to_string(), vec![1, 2, 3, 4]),
        ];
        for compress in [false, true] {
            let z = create_zip(input.clone(), compress).expect("create");
            let listed = list_entries(&z).expect("list");
            assert_eq!(listed.get("0.json"), Some(&(input[0].1.len() as u64)));
            assert_eq!(listed.get("assets/123_4"), Some(&4));
            assert_eq!(
                read_string(&z, "0.json", 1024).expect("read str"),
                r#"{"_meta":{"version":24}}"#
            );
            assert_eq!(
                read_entry(&z, "assets/123_4", 1024).expect("read bytes"),
                vec![1, 2, 3, 4]
            );
        }
    }
}
