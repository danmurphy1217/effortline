//! The FIT files in a bulk export: a zip archive as Garmin Connect or COROS exports an account,
//! which can hold zip archives of its own, or a folder of such files (D14). The export is
//! untrusted input: nesting, folder depth, file counts, and every size are bounded, and each FIT
//! file still goes through the one canonical importer.

use crate::fit_import::MAX_FIT_BYTES;
use std::io::{Read, Seek, SeekFrom};
use std::ops::ControlFlow;
use std::path::Path;

/// The most FIT files one export may hold.
pub const MAX_EXPORT_FIT_FILES: usize = 100_000;
/// A zip archive inside the export's zip archive is read; one more level is not.
const MAX_NESTING: usize = 2;
/// How deep a chosen folder is searched.
const MAX_FOLDER_DEPTH: usize = 8;
/// The largest zip archive inside an export that is read. It is spooled to a temporary file.
const MAX_NESTED_ZIP_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Zip archives held in memory before they spill to the temporary file.
const SPOOL_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportError {
    /// The chosen file or folder could not be read.
    Unreadable,
    /// The chosen file is not a zip archive, or its directory is damaged.
    NotAnArchive,
    /// The export holds more FIT files than one import may take.
    TooManyFiles,
}

/// What a walk of an export found, apart from the FIT files it visited.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExportWalk {
    /// FIT files handed to the visitor.
    pub fit_files: usize,
    /// FIT files or inner archives that could not be read: too large, encrypted, damaged, or
    /// nested too deeply.
    pub unreadable: usize,
    /// Whether the visitor stopped the walk, such as when the athlete cancelled.
    pub stopped: bool,
}

/// Visit each FIT file in the export at `path`, a zip archive or a folder, in a stable order.
/// `visit` gets the file's bytes and returns `ControlFlow::Break` to stop the walk.
pub fn for_each_fit_file(
    path: &Path,
    visit: &mut dyn FnMut(Vec<u8>) -> ControlFlow<()>,
) -> Result<ExportWalk, ExportError> {
    let mut walk = ExportWalk::default();
    let metadata = std::fs::symlink_metadata(path).map_err(|_| ExportError::Unreadable)?;
    let flow = if metadata.is_dir() {
        walk_folder(path, 0, &mut walk, visit)?
    } else {
        let file = std::fs::File::open(path).map_err(|_| ExportError::Unreadable)?;
        let archive = zip::ZipArchive::new(file).map_err(|_| ExportError::NotAnArchive)?;
        walk_archive(archive, 1, &mut walk, visit)?
    };
    walk.stopped = flow.is_break();
    Ok(walk)
}

fn extension_is(path: &str, extension: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, found)| found.eq_ignore_ascii_case(extension))
}

fn hand_over(
    bytes: Vec<u8>,
    walk: &mut ExportWalk,
    visit: &mut dyn FnMut(Vec<u8>) -> ControlFlow<()>,
) -> Result<ControlFlow<()>, ExportError> {
    if walk.fit_files == MAX_EXPORT_FIT_FILES {
        return Err(ExportError::TooManyFiles);
    }
    walk.fit_files += 1;
    Ok(visit(bytes))
}

/// The files of a folder and its subfolders, sorted by name. Symbolic links are not followed.
fn walk_folder(
    folder: &Path,
    depth: usize,
    walk: &mut ExportWalk,
    visit: &mut dyn FnMut(Vec<u8>) -> ControlFlow<()>,
) -> Result<ControlFlow<()>, ExportError> {
    let mut entries: Vec<_> = std::fs::read_dir(folder)
        .map_err(|_| ExportError::Unreadable)?
        .filter_map(Result::ok)
        .collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            walk.unreadable += 1;
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let flow = if kind.is_dir() && depth < MAX_FOLDER_DEPTH {
            walk_folder(&path, depth + 1, walk, visit)?
        } else if kind.is_file() && extension_is(&name, "fit") {
            match read_fit_file(&path) {
                Some(bytes) => hand_over(bytes, walk, visit)?,
                None => {
                    walk.unreadable += 1;
                    ControlFlow::Continue(())
                }
            }
        } else if kind.is_file() && extension_is(&name, "zip") {
            match std::fs::File::open(&path)
                .ok()
                .and_then(|file| zip::ZipArchive::new(file).ok())
            {
                Some(archive) => walk_archive(archive, 1, walk, visit)?,
                None => {
                    walk.unreadable += 1;
                    ControlFlow::Continue(())
                }
            }
        } else {
            ControlFlow::Continue(())
        };
        if flow.is_break() {
            return Ok(flow);
        }
    }
    Ok(ControlFlow::Continue(()))
}

fn read_fit_file(path: &Path) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_FIT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= MAX_FIT_BYTES).then_some(bytes)
}

/// Each FIT file of an archive in its directory order, and of the archives inside it.
fn walk_archive<R: Read + Seek>(
    mut archive: zip::ZipArchive<R>,
    nesting: usize,
    walk: &mut ExportWalk,
    visit: &mut dyn FnMut(Vec<u8>) -> ControlFlow<()>,
) -> Result<ControlFlow<()>, ExportError> {
    for index in 0..archive.len() {
        let Ok(mut entry) = archive.by_index(index) else {
            walk.unreadable += 1;
            continue;
        };
        if !entry.is_file() {
            continue;
        }
        let Ok(name) = entry.name().map(|name| name.into_owned()) else {
            walk.unreadable += 1;
            continue;
        };
        let flow = if extension_is(&name, "fit") {
            let mut bytes = Vec::new();
            let read = entry.size() <= MAX_FIT_BYTES as u64
                && (&mut entry)
                    .take(MAX_FIT_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)
                    .is_ok()
                && bytes.len() <= MAX_FIT_BYTES;
            if read {
                hand_over(bytes, walk, visit)?
            } else {
                walk.unreadable += 1;
                ControlFlow::Continue(())
            }
        } else if extension_is(&name, "zip") {
            match (nesting < MAX_NESTING)
                .then(|| spool(&mut entry))
                .flatten()
                .and_then(|inner| zip::ZipArchive::new(inner).ok())
            {
                Some(inner) => walk_archive(inner, nesting + 1, walk, visit)?,
                None => {
                    walk.unreadable += 1;
                    ControlFlow::Continue(())
                }
            }
        } else {
            ControlFlow::Continue(())
        };
        if flow.is_break() {
            return Ok(flow);
        }
    }
    Ok(ControlFlow::Continue(()))
}

/// An inner archive, copied so it can be read out of order: in memory while small, then in an
/// unnamed temporary file that the system removes when it is closed.
fn spool(entry: &mut impl Read) -> Option<tempfile::SpooledTempFile> {
    let mut spooled = tempfile::spooled_tempfile(SPOOL_BYTES);
    let copied = std::io::copy(&mut entry.take(MAX_NESTED_ZIP_BYTES + 1), &mut spooled).ok()?;
    if copied > MAX_NESTED_ZIP_BYTES {
        return None;
    }
    spooled.seek(SeekFrom::Start(0)).ok()?;
    Some(spooled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(&mut bytes);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, contents) in files {
            writer.start_file(*name, options).unwrap();
            writer.write_all(contents).unwrap();
        }
        writer.finish().unwrap();
        bytes.into_inner()
    }

    fn collect(path: &Path) -> (Vec<Vec<u8>>, ExportWalk) {
        let mut found = Vec::new();
        let walk = for_each_fit_file(path, &mut |bytes| {
            found.push(bytes);
            ControlFlow::Continue(())
        })
        .unwrap();
        (found, walk)
    }

    #[test]
    fn an_export_zip_yields_its_fit_files_and_those_of_the_zips_inside_it() {
        let inner = zip_of(&[("b.fit", b"second"), ("notes.json", b"{}")]);
        let too_deep = zip_of(&[("c.zip", &zip_of(&[("d.fit", b"too deep")]))]);
        let export = zip_of(&[
            ("DI_CONNECT/a.FIT", b"first"),
            ("DI_CONNECT/part1.zip", &inner),
            ("DI_CONNECT/deep.zip", &too_deep),
            ("summary.csv", b"x"),
        ]);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("export.zip");
        std::fs::write(&path, export).unwrap();
        let (found, walk) = collect(&path);
        assert_eq!(found, [b"first".to_vec(), b"second".to_vec()]);
        assert_eq!(walk.fit_files, 2);
        assert_eq!(
            walk.unreadable, 1,
            "a zip inside a zip inside the export is not read"
        );
        assert!(!walk.stopped);
    }

    #[test]
    fn a_folder_yields_its_fit_files_and_zips_in_name_order() {
        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path();
        std::fs::create_dir_all(folder.join("2026").join("march")).unwrap();
        std::fs::write(folder.join("2026").join("march").join("b.fit"), b"two").unwrap();
        std::fs::write(folder.join("a.fit"), b"one").unwrap();
        std::fs::write(folder.join("c.zip"), zip_of(&[("c.fit", b"three")])).unwrap();
        std::fs::write(folder.join("readme.txt"), b"skip").unwrap();
        let (found, walk) = collect(folder);
        assert_eq!(found, [b"two".to_vec(), b"one".to_vec(), b"three".to_vec()]);
        assert_eq!(walk.fit_files, 3);
        assert_eq!(walk.unreadable, 0);
    }

    #[test]
    fn a_walk_stops_when_the_visitor_says_so_and_bad_input_is_named() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("export.zip");
        std::fs::write(&path, zip_of(&[("a.fit", b"1"), ("b.fit", b"2")])).unwrap();
        let mut seen = 0;
        let walk = for_each_fit_file(&path, &mut |_| {
            seen += 1;
            ControlFlow::Break(())
        })
        .unwrap();
        assert_eq!((seen, walk.stopped), (1, true));

        let not_zip = directory.path().join("export.zip.txt");
        std::fs::write(&not_zip, b"not an archive").unwrap();
        assert_eq!(
            for_each_fit_file(&not_zip, &mut |_| ControlFlow::Continue(())),
            Err(ExportError::NotAnArchive)
        );
        assert_eq!(
            for_each_fit_file(&directory.path().join("missing"), &mut |_| {
                ControlFlow::Continue(())
            }),
            Err(ExportError::Unreadable)
        );
    }
}
