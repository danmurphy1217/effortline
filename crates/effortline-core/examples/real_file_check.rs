//! The real-file check (M1-17): import Garmin or COROS exports, folders, or single FIT files into
//! one throwaway library and print a sport-by-device table. It prints counts, sports, device numbers,
//! and error codes only, never file names, dates, or activity values, so its output can go into
//! the testing guide. The library has a random key and is deleted when the check ends.
//!
//! `cargo run -p effortline-core --release --example real_file_check -- <zip, folder, or FIT>...`

use effortline_core::bulk_export::for_each_fit_file;
use effortline_core::fit_import::{import_fit_activity, Sport};
use effortline_core::library::{
    ActivityLibrary, DeviceId, ImportStatus, LibrarySecret, LibrarySecretProvider,
    SecretUnavailable,
};
use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

struct RandomSecret;

impl LibrarySecretProvider for RandomSecret {
    fn load_secret(&self) -> Result<LibrarySecret, SecretUnavailable> {
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).map_err(|_| SecretUnavailable)?;
        Ok(LibrarySecret::from_bytes(bytes))
    }
}

/// How many saved activities of one sport and device have each kind of data.
#[derive(Default)]
struct Coverage {
    activities: usize,
    distance: usize,
    timer: usize,
    heart_rate: usize,
    altitude: usize,
}

#[derive(Default)]
struct Imports {
    saved: usize,
    repeats: usize,
    /// Files the library did not save, by stable error code.
    errors: BTreeMap<&'static str, usize>,
    /// Raw FIT sport and sub-sport codes of saved activities outside the canonical sports.
    other_sports: BTreeMap<(Option<u8>, Option<u8>), usize>,
    slowest: Duration,
}

impl Imports {
    fn add(&mut self, library: &mut ActivityLibrary, bytes: &[u8]) {
        let started = Instant::now();
        match library.import_fit_bytes(bytes) {
            Ok(result) if result.status == ImportStatus::AlreadyPresent => self.repeats += 1,
            Ok(result) => {
                self.saved += 1;
                if matches!(result.summary.sport, Sport::Other | Sport::Unknown) {
                    if let Ok(activity) = import_fit_activity(bytes) {
                        let codes = (activity.data.fit_sport, activity.data.fit_sub_sport);
                        *self.other_sports.entry(codes).or_default() += 1;
                    }
                }
            }
            Err(error) => *self.errors.entry(error.code()).or_default() += 1,
        }
        self.slowest = self.slowest.max(started.elapsed());
    }
}

fn is_fit_file(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("fit"))
}

fn main() -> ExitCode {
    let paths: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    if paths.is_empty() {
        eprintln!("usage: real_file_check <zip archive, folder, or FIT file>...");
        return ExitCode::from(2);
    }
    let directory = match tempfile::tempdir() {
        Ok(directory) => directory,
        Err(error) => {
            eprintln!("cannot create a temporary library: {error}");
            return ExitCode::FAILURE;
        }
    };
    let mut library = match ActivityLibrary::open(directory.path(), &RandomSecret) {
        Ok(library) => library,
        Err(error) => {
            eprintln!("cannot open a temporary library: {}", error.code());
            return ExitCode::FAILURE;
        }
    };

    let started = Instant::now();
    let mut imports = Imports::default();
    let (mut fit_files, mut unreadable) = (0, 0);
    for (number, path) in paths.iter().enumerate() {
        if is_fit_file(path) {
            match std::fs::read(path) {
                Ok(bytes) => {
                    fit_files += 1;
                    imports.add(&mut library, &bytes);
                }
                Err(_) => unreadable += 1,
            }
            continue;
        }
        let walk = for_each_fit_file(path, &mut |bytes| {
            imports.add(&mut library, &bytes);
            ControlFlow::Continue(())
        });
        match walk {
            Ok(walk) => {
                fit_files += walk.fit_files;
                unreadable += walk.unreadable;
            }
            Err(error) => {
                eprintln!("cannot read path {}: {error:?}", number + 1);
                return ExitCode::FAILURE;
            }
        }
    }
    let overviews = match library.activity_overviews() {
        Ok(overviews) => overviews,
        Err(error) => {
            eprintln!("cannot read the saved activities back: {}", error.code());
            return ExitCode::FAILURE;
        }
    };

    let mut table: BTreeMap<(String, String), Coverage> = BTreeMap::new();
    for activity in &overviews {
        let row = table
            .entry((
                format!("{:?}", activity.sport),
                device_name(activity.device),
            ))
            .or_default();
        row.activities += 1;
        row.distance += usize::from(activity.total_distance_m.is_some());
        row.timer += usize::from(activity.timer_seconds.is_some());
        row.heart_rate += usize::from(activity.heart_rate_samples > 0);
        row.altitude += usize::from(activity.altitude_samples > 0);
    }

    let not_saved: usize = imports.errors.values().sum();
    println!(
        "{} FIT files: {} saved, {} already saved, {} not saved, {} unreadable. {:.0} s; slowest file {} ms.",
        fit_files,
        imports.saved,
        imports.repeats,
        not_saved,
        unreadable,
        started.elapsed().as_secs_f64(),
        imports.slowest.as_millis(),
    );
    if overviews.len() != imports.saved {
        println!(
            "MISMATCH: {} saved, but the library reads back {}.",
            imports.saved,
            overviews.len()
        );
    }
    println!();
    println!("| Sport | Device | Activities | Distance | Timer time | Heart rate | Altitude |");
    println!("| --- | --- | ---: | ---: | ---: | ---: | ---: |");
    for ((sport, device), row) in &table {
        println!(
            "| {sport} | {device} | {} | {} | {} | {} | {} |",
            row.activities, row.distance, row.timer, row.heart_rate, row.altitude
        );
    }
    if !imports.errors.is_empty() {
        println!();
        println!("| Not saved | Files |");
        println!("| --- | ---: |");
        for (code, files) in &imports.errors {
            println!("| `{code}` | {files} |");
        }
    }
    if !imports.other_sports.is_empty() {
        println!();
        println!("| FIT sport | FIT sub-sport | Activities |");
        println!("| ---: | ---: | ---: |");
        for ((sport, sub_sport), activities) in &imports.other_sports {
            println!("| {} | {} | {activities} |", code(*sport), code(*sub_sport));
        }
    }
    ExitCode::SUCCESS
}

/// The device as the chat's read tool names it.
fn device_name(device: Option<DeviceId>) -> String {
    match device {
        None => "not named".to_owned(),
        Some(device) => match device.manufacturer_name() {
            Some(maker) => format!("{maker}, product {}", device.product),
            None => format!(
                "manufacturer {}, product {}",
                device.manufacturer, device.product
            ),
        },
    }
}

fn code(value: Option<u8>) -> String {
    value.map_or_else(|| "none".to_owned(), |value| value.to_string())
}
