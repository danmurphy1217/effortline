//! The FIT files inside a zip archive, as Garmin Connect serves an activity's original file. The
//! archive is untrusted input: every offset and size is checked, and each file is bounded by
//! `MAX_FIT_BYTES` before and after it is inflated. Each FIT file still goes through the one
//! canonical importer.

use crate::fit_import::MAX_FIT_BYTES;
use std::io::Read;

const END_OF_DIRECTORY: u32 = 0x0605_4b50;
const DIRECTORY_ENTRY: u32 = 0x0201_4b50;
const LOCAL_HEADER: u32 = 0x0403_4b50;
const END_OF_DIRECTORY_BYTES: usize = 22;
const MAX_COMMENT_BYTES: usize = 0xffff;
/// An activity archive holds one FIT file; this bounds the work an odd archive can ask for.
const MAX_ENTRIES: usize = 64;
const STORED: u16 = 0;
const DEFLATED: u16 = 8;
const ENCRYPTED_FLAG: u16 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveError {
    /// Not a zip archive, or its directory is cut short or out of bounds.
    Corrupt,
    /// Encrypted, ZIP64, or compressed by a method other than stored or deflated.
    Unsupported,
    /// A file is larger than a FIT file may be.
    TooLarge,
}

fn u16_at(bytes: &[u8], at: usize) -> Result<u16, ArchiveError> {
    bytes
        .get(at..at + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .ok_or(ArchiveError::Corrupt)
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32, ArchiveError> {
    bytes
        .get(at..at + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or(ArchiveError::Corrupt)
}

fn usize_at(bytes: &[u8], at: usize) -> Result<usize, ArchiveError> {
    let value = u32_at(bytes, at)?;
    if value == u32::MAX {
        return Err(ArchiveError::Unsupported);
    }
    usize::try_from(value).map_err(|_| ArchiveError::Corrupt)
}

/// Every file in the archive whose name ends in `.fit`, in directory order.
pub fn fit_files_in_zip(bytes: &[u8]) -> Result<Vec<Vec<u8>>, ArchiveError> {
    let search_from = bytes
        .len()
        .saturating_sub(END_OF_DIRECTORY_BYTES + MAX_COMMENT_BYTES);
    let end = (search_from..=bytes.len().saturating_sub(END_OF_DIRECTORY_BYTES))
        .rev()
        .find(|&at| u32_at(bytes, at) == Ok(END_OF_DIRECTORY))
        .ok_or(ArchiveError::Corrupt)?;
    let entries = usize::from(u16_at(bytes, end + 10)?);
    if entries > MAX_ENTRIES {
        return Err(ArchiveError::Unsupported);
    }
    let mut at = usize_at(bytes, end + 16)?;
    let mut files = Vec::new();
    for _ in 0..entries {
        if u32_at(bytes, at)? != DIRECTORY_ENTRY {
            return Err(ArchiveError::Corrupt);
        }
        let flags = u16_at(bytes, at + 8)?;
        let method = u16_at(bytes, at + 10)?;
        let compressed = usize_at(bytes, at + 20)?;
        let size = usize_at(bytes, at + 24)?;
        let name_length = usize::from(u16_at(bytes, at + 28)?);
        let extra_length = usize::from(u16_at(bytes, at + 30)?);
        let comment_length = usize::from(u16_at(bytes, at + 32)?);
        let local = usize_at(bytes, at + 42)?;
        let name = bytes
            .get(at + 46..at + 46 + name_length)
            .ok_or(ArchiveError::Corrupt)?;
        at += 46 + name_length + extra_length + comment_length;
        if !name.to_ascii_lowercase().ends_with(b".fit") {
            continue;
        }
        if flags & ENCRYPTED_FLAG != 0 {
            return Err(ArchiveError::Unsupported);
        }
        if size > MAX_FIT_BYTES || compressed > MAX_FIT_BYTES {
            return Err(ArchiveError::TooLarge);
        }
        if u32_at(bytes, local)? != LOCAL_HEADER {
            return Err(ArchiveError::Corrupt);
        }
        let start = local
            + 30
            + usize::from(u16_at(bytes, local + 26)?)
            + usize::from(u16_at(bytes, local + 28)?);
        let data = bytes
            .get(start..start + compressed)
            .ok_or(ArchiveError::Corrupt)?;
        let file = match method {
            STORED => data.to_vec(),
            DEFLATED => {
                let mut file = Vec::with_capacity(size);
                flate2::read::DeflateDecoder::new(data)
                    .take(MAX_FIT_BYTES as u64 + 1)
                    .read_to_end(&mut file)
                    .map_err(|_| ArchiveError::Corrupt)?;
                file
            }
            _ => return Err(ArchiveError::Unsupported),
        };
        if file.len() != size {
            return Err(if file.len() > MAX_FIT_BYTES {
                ArchiveError::TooLarge
            } else {
                ArchiveError::Corrupt
            });
        }
        files.push(file);
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A zip archive with the given (name, contents, deflate) entries.
    fn zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut archive = Vec::new();
        let mut directory = Vec::new();
        for (name, contents, deflate) in entries {
            let data = if *deflate {
                let mut encoder =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(contents).unwrap();
                encoder.finish().unwrap()
            } else {
                contents.to_vec()
            };
            let method: u16 = if *deflate { DEFLATED } else { STORED };
            let local = archive.len() as u32;
            archive.extend(LOCAL_HEADER.to_le_bytes());
            archive.extend([20, 0, 0, 0]);
            archive.extend(method.to_le_bytes());
            archive.extend([0; 8]);
            archive.extend((data.len() as u32).to_le_bytes());
            archive.extend((contents.len() as u32).to_le_bytes());
            archive.extend((name.len() as u16).to_le_bytes());
            archive.extend([0, 0]);
            archive.extend(name.as_bytes());
            archive.extend(&data);
            directory.extend(DIRECTORY_ENTRY.to_le_bytes());
            directory.extend([20, 0, 20, 0, 0, 0]);
            directory.extend(method.to_le_bytes());
            directory.extend([0; 8]);
            directory.extend((data.len() as u32).to_le_bytes());
            directory.extend((contents.len() as u32).to_le_bytes());
            directory.extend((name.len() as u16).to_le_bytes());
            directory.extend([0; 12]);
            directory.extend(local.to_le_bytes());
            directory.extend(name.as_bytes());
        }
        let directory_at = archive.len() as u32;
        archive.extend(&directory);
        archive.extend(END_OF_DIRECTORY.to_le_bytes());
        archive.extend([0; 4]);
        archive.extend((entries.len() as u16).to_le_bytes());
        archive.extend((entries.len() as u16).to_le_bytes());
        archive.extend((directory.len() as u32).to_le_bytes());
        archive.extend(directory_at.to_le_bytes());
        archive.extend([0, 0]);
        archive
    }

    #[test]
    fn reads_stored_and_deflated_fit_files_and_skips_the_rest() {
        let fit = b".FIT activity bytes ".repeat(50);
        let archive = zip(&[
            ("123_ACTIVITY.fit", &fit, true),
            ("notes.txt", b"not a fit file", false),
            ("456.FIT", b"stored", false),
        ]);
        assert_eq!(
            fit_files_in_zip(&archive).unwrap(),
            vec![fit, b"stored".to_vec()]
        );
    }

    #[test]
    fn rejects_what_is_not_a_well_formed_archive() {
        assert_eq!(fit_files_in_zip(b"PK"), Err(ArchiveError::Corrupt));
        let archive = zip(&[("a.fit", b"data", false)]);
        assert_eq!(
            fit_files_in_zip(&archive[..archive.len() - 30]),
            Err(ArchiveError::Corrupt),
            "a cut-short archive"
        );
        let mut lying = archive.clone();
        // The directory says the file is larger than the data that follows it.
        let size_at = lying.len() - 22 - (46 + 5) + 20;
        lying[size_at..size_at + 4].copy_from_slice(&1_000_000u32.to_le_bytes());
        assert_eq!(fit_files_in_zip(&lying), Err(ArchiveError::Corrupt));
        let mut big = archive;
        let size_at = big.len() - 22 - (46 + 5) + 24;
        big[size_at..size_at + 4].copy_from_slice(&(MAX_FIT_BYTES as u32 + 1).to_le_bytes());
        assert_eq!(fit_files_in_zip(&big), Err(ArchiveError::TooLarge));
    }
}
