//! The metric check (D18): import Garmin or COROS exports, folders, or single FIT files into a
//! throwaway library, then compare each activity's values in Effortline with the file's own values,
//! and each fallback calculation with those values too.
//! It prints counts in tolerance bands only, never file names, dates, or activity values, so its
//! output can go into the testing guide. The library has a random key and is deleted at the end.
//!
//! `cargo run -p effortline-core --release --example metric_check -- <zip, folder, or FIT>...`

use effortline_core::bulk_export::for_each_fit_file;
use effortline_core::fit_import::import_fit_activity;
use effortline_core::library::{
    ActivityLibrary, ActivityOverview, DeviceId, LibrarySecret, LibrarySecretProvider,
    SecretUnavailable,
};
use effortline_core::toolset::{
    computed_elevation_gain, computed_heart_rate, computed_pace, read_activity, source_id,
};
use fitparser::profile::MesgNum;
use fitparser::Value;
use std::collections::{BTreeMap, HashMap};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

struct RandomSecret;

impl LibrarySecretProvider for RandomSecret {
    fn load_secret(&self) -> Result<LibrarySecret, SecretUnavailable> {
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).map_err(|_| SecretUnavailable)?;
        Ok(LibrarySecret::from_bytes(bytes))
    }
}

/// The file's own values, from its session, laps, activity, and file ID messages.
#[derive(Default)]
struct FileValues {
    sport: Option<String>,
    sub_sport: Option<String>,
    total_distance: Option<f64>,
    lap_distance: Option<f64>,
    total_timer_time: Option<f64>,
    total_elapsed_time: Option<f64>,
    total_ascent: Option<f64>,
    avg_heart_rate: Option<f64>,
    avg_speed: Option<f64>,
    /// This Mac's offset from UTC at the session's start, in seconds, as the chat's dates use it.
    mac_offset: Option<i64>,
    /// The recorder's offset from UTC, in seconds, from the activity message.
    utc_offset: Option<i64>,
    /// Maker, product, serial number, and creation time: the same recording, whatever its bytes.
    device_file: Option<(String, String, String, i64)>,
}

fn number(value: &Value) -> Option<f64> {
    Some(match value {
        Value::Float64(v) => *v,
        Value::Float32(v) => f64::from(*v),
        Value::UInt8(v) | Value::UInt8z(v) | Value::Enum(v) => f64::from(*v),
        Value::UInt16(v) | Value::UInt16z(v) => f64::from(*v),
        Value::UInt32(v) | Value::UInt32z(v) => f64::from(*v),
        Value::UInt64(v) | Value::UInt64z(v) => *v as f64,
        Value::SInt8(v) => f64::from(*v),
        Value::SInt16(v) => f64::from(*v),
        Value::SInt32(v) => f64::from(*v),
        Value::SInt64(v) => *v as f64,
        _ => return None,
    })
}

fn timestamp(value: &Value) -> Option<i64> {
    match value {
        Value::Timestamp(time) => Some(time.timestamp()),
        _ => None,
    }
}

fn file_values(bytes: &[u8]) -> Option<FileValues> {
    let records = fitparser::from_bytes(bytes).ok()?;
    let mut values = FileValues::default();
    let mut lap_distance = 0.0;
    let mut laps = 0;
    let mut activity_time = None;
    let mut local_time = None;
    for record in &records {
        let field = |name: &str| {
            record
                .fields()
                .iter()
                .find(|field| field.name() == name)
                .map(|field| field.value())
        };
        match record.kind() {
            MesgNum::Session => {
                values.sport = field("sport").map(ToString::to_string);
                values.sub_sport = field("sub_sport").map(ToString::to_string);
                values.total_distance = field("total_distance").and_then(number);
                values.total_timer_time = field("total_timer_time").and_then(number);
                values.total_elapsed_time = field("total_elapsed_time").and_then(number);
                values.total_ascent = field("total_ascent").and_then(number);
                values.avg_heart_rate = field("avg_heart_rate").and_then(number);
                values.avg_speed = field("enhanced_avg_speed")
                    .and_then(number)
                    .or_else(|| field("avg_speed").and_then(number));
                // The decoder gives times in this Mac's zone, with its offset at that time.
                values.mac_offset = field("start_time").and_then(|value| match value {
                    Value::Timestamp(time) => Some(i64::from(time.offset().local_minus_utc())),
                    _ => None,
                });
            }
            MesgNum::Lap => {
                if let Some(distance) = field("total_distance").and_then(number) {
                    lap_distance += distance;
                    laps += 1;
                }
            }
            MesgNum::Activity => {
                activity_time = field("timestamp").and_then(timestamp);
                local_time = field("local_timestamp").and_then(|value| match value {
                    Value::Timestamp(time) => Some(time.timestamp()),
                    other => number(other).map(|seconds| seconds as i64 + FIT_EPOCH),
                });
            }
            MesgNum::FileId => {
                let text = |name: &str| field(name).map(ToString::to_string).unwrap_or_default();
                if let Some(created) = field("time_created").and_then(timestamp) {
                    let product = if field("garmin_product").is_some() {
                        text("garmin_product")
                    } else {
                        text("product")
                    };
                    values.device_file = Some((
                        text("manufacturer"),
                        product,
                        text("serial_number"),
                        created,
                    ));
                }
            }
            _ => {}
        }
    }
    if laps > 0 {
        values.lap_distance = Some(lap_distance);
    }
    // A local timestamp counts seconds since the FIT epoch on the recorder's clock; a decoder that
    // reads it as UTC still keeps the difference, which is the recorder's offset.
    values.utc_offset = activity_time
        .zip(local_time)
        .map(|(utc, local)| local - utc)
        .filter(|offset| offset.abs() <= 14 * 3600);
    Some(values)
}

/// Seconds from the Unix epoch to the FIT epoch (1989-12-31 00:00 UTC).
const FIT_EPOCH: i64 = 631_065_600;

/// One metric's comparison: how many activities in each band, and how many lack a value.
#[derive(Default)]
struct Tally {
    bands: [usize; 4],
    missing_effortline: usize,
    missing_file: usize,
}

impl Tally {
    fn add(
        &mut self,
        effortline: Option<f64>,
        file: Option<f64>,
        band: impl Fn(f64, f64) -> usize,
    ) {
        match (effortline, file) {
            (Some(ours), Some(theirs)) => self.bands[band(ours, theirs)] += 1,
            (None, None) => {}
            (None, _) => self.missing_effortline += 1,
            (_, None) => self.missing_file += 1,
        }
    }
}

/// Band 0, 1, or 2 by the absolute difference.
fn absolute(limits: [f64; 2]) -> impl Fn(f64, f64) -> usize {
    move |ours, theirs| {
        let difference = (ours - theirs).abs();
        if difference <= limits[0] {
            0
        } else if difference <= limits[1] {
            1
        } else {
            2
        }
    }
}

/// Band 0, 1, or 2 by the difference as a share of the file's value.
fn relative(limits: [f64; 2]) -> impl Fn(f64, f64) -> usize {
    move |ours, theirs| {
        let share = if theirs == 0.0 {
            if ours == 0.0 {
                0.0
            } else {
                f64::INFINITY
            }
        } else {
            ((ours - theirs) / theirs).abs()
        };
        if share <= limits[0] {
            0
        } else if share <= limits[1] {
            1
        } else {
            2
        }
    }
}

/// Elevation gain: within 2 m or 2%, within 10%, or more than 10% over (2) or under (3).
fn ascent_band(ours: f64, theirs: f64) -> usize {
    let difference = ours - theirs;
    if difference.abs() <= 2.0_f64.max(theirs * 0.02) {
        0
    } else if difference.abs() <= theirs * 0.10 {
        1
    } else if difference > 0.0 {
        2
    } else {
        3
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PathKind {
    Export,
    Folder,
    SingleFile,
}

impl PathKind {
    fn of(path: &Path, fit_files: usize) -> Self {
        if path.is_dir() {
            Self::Folder
        } else if path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("fit"))
            || fit_files <= 1
        {
            Self::SingleFile
        } else {
            Self::Export
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Export => "export archive",
            Self::Folder => "folder",
            Self::SingleFile => "single file or download",
        }
    }
}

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

fn main() -> ExitCode {
    let paths: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    if paths.is_empty() {
        eprintln!("usage: metric_check <zip archive, folder, or FIT file>...");
        return ExitCode::from(2);
    }
    let Ok(directory) = tempfile::tempdir() else {
        eprintln!("cannot create a temporary library");
        return ExitCode::FAILURE;
    };
    let Ok(mut library) = ActivityLibrary::open(directory.path(), &RandomSecret) else {
        eprintln!("cannot open a temporary library");
        return ExitCode::FAILURE;
    };

    // Each distinct file's own values, by its identity, and the import paths it arrived by.
    let mut files: HashMap<[u8; 32], (FileValues, Vec<PathKind>)> = HashMap::new();
    for (number, path) in paths.iter().enumerate() {
        let mut found: Vec<Vec<u8>> = Vec::new();
        if path.is_file()
            && path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("fit"))
        {
            match std::fs::read(path) {
                Ok(bytes) => found.push(bytes),
                Err(_) => {
                    eprintln!("cannot read path {}", number + 1);
                    return ExitCode::FAILURE;
                }
            }
        } else if let Err(error) = for_each_fit_file(path, &mut |bytes| {
            found.push(bytes);
            ControlFlow::Continue(())
        }) {
            eprintln!("cannot read path {}: {error:?}", number + 1);
            return ExitCode::FAILURE;
        }
        let kind = PathKind::of(path, found.len());
        for bytes in found {
            let Ok(imported) = import_fit_activity(&bytes) else {
                continue;
            };
            if library.import_fit_bytes(&bytes).is_err() {
                continue;
            }
            let entry = files
                .entry(imported.source.identity.sha256)
                .or_insert_with(|| (file_values(&bytes).unwrap_or_default(), Vec::new()));
            entry.1.push(kind);
        }
    }
    let Ok(overviews) = library.activity_overviews() else {
        eprintln!("cannot read the saved activities back");
        return ExitCode::FAILURE;
    };

    // What Effortline shows, against the file's own values: these should match. Then each
    // fallback that Effortline uses when a file lacks a value, against the same values, to show
    // how accurate that best-effort path is (D18).
    let metrics = [
        ("Distance", ["≤ 0.1%", "≤ 1%", "> 1%", ""]),
        ("Timer time", ["≤ 1 s", "≤ 5 s", "> 5 s", ""]),
        ("Elapsed time", ["≤ 1 s", "≤ 5 s", "> 5 s", ""]),
        ("Average pace", ["≤ 1 s/km", "≤ 5 s/km", "> 5 s/km", ""]),
        ("Heart rate", ["≤ 1 bpm", "≤ 3 bpm", "> 3 bpm", ""]),
        (
            "Elevation gain",
            ["≤ 2 m or 2%", "≤ 10%", "> 10% over", "> 10% under"],
        ),
        (
            "Fallback pace: duration over distance",
            ["≤ 1 s/km", "≤ 5 s/km", "> 5 s/km", ""],
        ),
        (
            "Fallback heart rate: the mean of the samples",
            ["≤ 1 bpm", "≤ 3 bpm", "> 3 bpm", ""],
        ),
        (
            "Fallback elevation gain: climbs over 2 m in the altitude samples",
            ["≤ 2 m or 2%", "≤ 10%", "> 10% over", "> 10% under"],
        ),
        (
            "Fallback elapsed time: the first to the last record",
            ["≤ 1 s", "≤ 5 s", "> 5 s", ""],
        ),
    ];
    let mut tallies: BTreeMap<(String, String), [Tally; 10]> = BTreeMap::new();
    let mut sports: BTreeMap<(String, String, String), usize> = BTreeMap::new();
    let (mut dates_differ, mut no_local_time, mut dates_compared) = (0, 0, 0);
    let mut by_recording: HashMap<(String, String, String, i64), Vec<&ActivityOverview>> =
        HashMap::new();
    let mut paths_by_pair: BTreeMap<String, usize> = BTreeMap::new();

    for activity in &overviews {
        let Some((file, kinds)) = files.get(&activity.identity.sha256) else {
            continue;
        };
        let detail = read_activity(&library, &source_id(&activity.identity), 2).ok();
        let row = detail.as_ref().map(|detail| &detail.activity);
        let key = (
            format!("{:?}", activity.sport),
            device_name(activity.device),
        );
        let tally = tallies.entry(key.clone()).or_default();
        let imported = library.find_activity(&activity.identity).ok().flatten();
        let duration = row.map(|row| row.duration_seconds as f64);
        let distance = activity.total_distance_m.filter(|distance| *distance > 0.0);
        tally[0].add(
            distance,
            file.total_distance.filter(|d| *d > 0.0),
            relative([0.001, 0.01]),
        );
        tally[1].add(duration, file.total_timer_time, absolute([1.0, 5.0]));
        let span = (activity.end_unix_ms - activity.start_unix_ms) as f64 / 1000.0;
        let elapsed = activity.elapsed_seconds.or(Some(span));
        tally[2].add(elapsed, file.total_elapsed_time, absolute([1.0, 5.0]));
        let file_pace = file
            .avg_speed
            .filter(|speed| *speed > 0.0)
            .map(|speed| 1000.0 / speed);
        let pace = row.and_then(|row| row.average_pace_s_per_km);
        if pace.is_some() || file_pace.is_some() {
            tally[3].add(pace, file_pace, absolute([1.0, 5.0]));
        }
        let heart_rate = detail.as_ref().and_then(|detail| detail.heart_rate_bpm);
        if heart_rate.is_some() || file.avg_heart_rate.is_some() {
            tally[4].add(heart_rate, file.avg_heart_rate, absolute([1.0, 3.0]));
        }
        let gain = detail.as_ref().and_then(|detail| detail.elevation_gain_m);
        if gain.is_some() || file.total_ascent.is_some() {
            tally[5].add(gain, file.total_ascent, ascent_band);
        }
        // The fallbacks, only where the file has the value to compare with.
        if file_pace.is_some() {
            tally[6].add(computed_pace(activity), file_pace, absolute([1.0, 5.0]));
        }
        if file.avg_heart_rate.is_some() {
            let computed = imported.as_ref().and_then(computed_heart_rate);
            tally[7].add(computed, file.avg_heart_rate, absolute([1.0, 3.0]));
        }
        if file.total_ascent.is_some() {
            let computed = imported.as_ref().and_then(computed_elevation_gain);
            tally[8].add(computed, file.total_ascent, ascent_band);
        }
        if file.total_elapsed_time.is_some() {
            tally[9].add(Some(span), file.total_elapsed_time, absolute([1.0, 5.0]));
        }

        *sports
            .entry((
                file.sport.clone().unwrap_or_else(|| "none".into()),
                file.sub_sport.clone().unwrap_or_else(|| "none".into()),
                key.0.clone(),
            ))
            .or_default() += 1;

        let start = activity.start_unix_ms.div_euclid(1000);
        match file.utc_offset.zip(file.mac_offset) {
            Some((offset, mac_offset)) => {
                dates_compared += 1;
                if (start + offset).div_euclid(86_400) != (start + mac_offset).div_euclid(86_400) {
                    dates_differ += 1;
                }
            }
            None => no_local_time += 1,
        }

        if let Some(recording) = &file.device_file {
            by_recording
                .entry(recording.clone())
                .or_default()
                .push(activity);
        }
        if kinds.len() > 1 {
            let mut kinds: Vec<&str> = kinds.iter().map(|kind| kind.name()).collect();
            kinds.sort_unstable();
            kinds.dedup();
            *paths_by_pair.entry(kinds.join(" + ")).or_default() += 1;
        }
    }

    println!("{} activities compared.", overviews.len());
    for (index, (metric, bands)) in metrics.iter().enumerate() {
        println!();
        println!("**{metric}**");
        println!();
        let columns: Vec<&str> = bands
            .iter()
            .copied()
            .filter(|band| !band.is_empty())
            .collect();
        println!(
            "| Sport | Device | {} | Not in Effortline | Not in file |",
            columns.join(" | ")
        );
        println!(
            "| --- | --- |{} ---: | ---: |",
            " ---: |".repeat(columns.len())
        );
        for ((sport, device), tally) in &tallies {
            let tally = &tally[index];
            if tally.bands.iter().sum::<usize>() + tally.missing_effortline + tally.missing_file
                == 0
            {
                continue;
            }
            let counts: Vec<String> = tally.bands[..columns.len()]
                .iter()
                .map(ToString::to_string)
                .collect();
            println!(
                "| {sport} | {device} | {} | {} | {} |",
                counts.join(" | "),
                tally.missing_effortline,
                tally.missing_file
            );
        }
    }

    println!();
    println!("**Sport: the file's sport and sub-sport, as Effortline names them**");
    println!();
    println!("| FIT sport | FIT sub-sport | Effortline | Activities |");
    println!("| --- | --- | --- | ---: |");
    for ((sport, sub_sport, ours), count) in &sports {
        println!("| {sport} | {sub_sport} | {ours} | {count} |");
    }

    println!();
    println!(
        "**Dates:** {dates_compared} activities have the recorder's local time. On {dates_differ} of them, the date in this Mac's time zone differs from the recorder's date. {no_local_time} have no local time."
    );

    let repeats = by_recording
        .values()
        .filter(|activities| activities.len() > 1)
        .count();
    println!();
    println!(
        "**Duplicates:** {repeats} recordings (the same device, serial number, and creation time) were saved more than once, with different bytes."
    );
    let overlaps = overlapping_pairs(&overviews);
    println!(
        "{overlaps} pairs of activities from different devices overlap in time, such as one workout recorded on two watches."
    );
    if !paths_by_pair.is_empty() {
        println!();
        println!("| Same bytes arrived through | Activities |");
        println!("| --- | ---: |");
        for (pair, count) in &paths_by_pair {
            println!("| {pair} | {count} |");
        }
    }
    ExitCode::SUCCESS
}

/// Pairs of activities from different devices whose times overlap.
fn overlapping_pairs(activities: &[ActivityOverview]) -> usize {
    let mut pairs = 0;
    for (index, a) in activities.iter().enumerate() {
        for b in &activities[index + 1..] {
            if a.device != b.device
                && a.start_unix_ms < b.end_unix_ms
                && b.start_unix_ms < a.end_unix_ms
            {
                pairs += 1;
            }
        }
    }
    pairs
}
