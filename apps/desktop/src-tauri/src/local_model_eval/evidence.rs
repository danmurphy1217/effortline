//! The database evidence a judge question about the athlete's training carries: each saved
//! activity, and totals, medians, and changes that code computed for common periods and recent
//! weeks, read from
//! the library database through the app's core reads. The judge compares the reply with it and
//! never adds anything up (founder, 2026-11-13).

use super::fixtures::{Athlete, AthleteTemplate, Day, EVAL_TODAY};
use effortline_core::fit_import::Sport;
use effortline_core::library::{ActivityLibrary, DeviceId};
use effortline_core::toolset::{
    change, read_activities, read_activity, ActivityRow, PeriodSummary, SportSummary,
};
use serde::Serialize;
use serde_json::value::RawValue;
use std::sync::OnceLock;

const DAY_MS: i64 = 86_400_000;
const METERS_PER_MILE: f64 = 1_609.344;
/// Periods that end today, in days, each with the period of the same length before it.
const WINDOW_DAYS: [i64; 4] = [7, 28, 30, 31];
/// Calendar months back from this one.
const MONTHS: i64 = 3;
/// 7-day blocks back from today, as the chat tool's weekly volume counts them: two 28-day periods.
const WEEKS: i64 = 8;

#[derive(Serialize)]
struct DatabaseEvidence {
    today: String,
    /// Newest first.
    activities: Vec<ActivityEvidence>,
    periods: Vec<PeriodEvidence>,
    /// Newest first.
    weeks: Vec<WeekEvidence>,
    devices: Vec<DeviceEvidence>,
}

#[derive(Serialize)]
struct WeekEvidence {
    from: String,
    to: String,
    sports: Vec<WeekSportEvidence>,
}

#[derive(Serialize)]
struct WeekSportEvidence {
    sport: &'static str,
    activities: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    km: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minutes: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    median_pace: Option<String>,
}

#[derive(Serialize)]
struct ActivityEvidence {
    date: String,
    start_time: String,
    sport: &'static str,
    minutes: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    km: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    median_heart_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    elevation_gain_m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    device: Option<String>,
}

#[derive(Serialize)]
struct PeriodEvidence {
    period: String,
    from: String,
    to: String,
    activities: usize,
    sports: Vec<SportEvidence>,
}

#[derive(Serialize)]
struct SportEvidence {
    sport: &'static str,
    activities: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    km: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minutes: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    longest: Option<LongestEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    median_pace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    median_heart_rate: Option<f64>,
    activities_without_heart_rate: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    elevation_gain_m: Option<f64>,
    /// The change from the same sport in the period of the same length just before.
    #[serde(skip_serializing_if = "Option::is_none")]
    change_from_period_before: Option<ChangeEvidence>,
}

#[derive(Serialize)]
struct LongestEvidence {
    date: String,
    start_time: String,
    minutes: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    km: Option<f64>,
}

#[derive(Serialize)]
struct ChangeEvidence {
    activities: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    km: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minutes: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    median_pace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    median_heart_rate: Option<f64>,
}

#[derive(Serialize)]
struct DeviceEvidence {
    device: String,
    first: String,
    last: String,
    activities: usize,
}

/// One athlete's evidence, built once from a copy of their library and kept for the run.
pub(super) fn evidence_for(athlete: Athlete) -> &'static RawValue {
    static EVIDENCE: [OnceLock<&'static RawValue>; Athlete::ALL.len()] =
        [const { OnceLock::new() }; Athlete::ALL.len()];
    let index = Athlete::ALL
        .iter()
        .position(|known| *known == athlete)
        .expect("every athlete is listed");
    EVIDENCE[index].get_or_init(|| {
        let template = AthleteTemplate::build(athlete);
        let (_directory, library) = template.open_copy();
        let json =
            serde_json::to_string(&database_evidence(&library)).expect("the evidence serializes");
        Box::leak(RawValue::from_string(json).expect("the evidence is JSON"))
    })
}

fn database_evidence(library: &ActivityLibrary) -> DatabaseEvidence {
    let today_end = (EVAL_TODAY.0 + 1) * DAY_MS;
    let read = |from: i64, to: i64, compare: bool| {
        read_activities(library, from, to, None, compare).expect("read the fixture library")
    };
    let mut periods = Vec::new();
    for days in WINDOW_DAYS {
        let recent = read(today_end - days * DAY_MS, today_end, true);
        let before = recent
            .previous
            .as_ref()
            .expect("a compared read has a period before");
        periods.push(period(
            &format!("last {days} days"),
            &recent.range,
            Some(before),
        ));
        periods.push(period(
            &format!("the {days} days before the last {days}"),
            before,
            None,
        ));
    }
    let (year, month, _) = EVAL_TODAY.civil();
    for back in 0..MONTHS {
        let index = year * 12 + month - 1 - back;
        let first = |index: i64| Day::from_civil(index.div_euclid(12), index.rem_euclid(12) + 1, 1);
        let name = match back {
            0 => "this calendar month".to_owned(),
            1 => "last calendar month".to_owned(),
            _ => format!("{back} calendar months ago"),
        };
        // With the period of the same length just before it, as a comparison reads it, such as
        // February against the 28 days before it.
        let month_read = read(first(index).0 * DAY_MS, first(index + 1).0 * DAY_MS, true);
        let before = month_read
            .previous
            .as_ref()
            .expect("a compared read has a period before");
        let days = (first(index + 1).0 - first(index).0) as usize;
        periods.push(period(&name, &month_read.range, Some(before)));
        periods.push(period(
            &format!("the {days} days before {name}"),
            before,
            None,
        ));
    }
    let weeks = (0..WEEKS)
        .map(|back| {
            let to = today_end - back * 7 * DAY_MS;
            let week = read(to - 7 * DAY_MS, to, false).range;
            WeekEvidence {
                from: date(week.from_unix_ms),
                to: date(week.to_unix_ms - 1),
                sports: week
                    .sports
                    .iter()
                    .map(|part| WeekSportEvidence {
                        sport: sport_name(part.sport),
                        activities: part.activities,
                        km: part.distance.value.map(|meters| round(meters / 1000.0, 1)),
                        minutes: part.duration.value.map(|seconds| round(seconds / 60.0, 0)),
                        median_pace: part
                            .median_pace
                            .value
                            .map(|seconds| pace_text(seconds, part.sport == Sport::Swimming)),
                    })
                    .collect(),
            }
        })
        .collect();
    let all = read(0, today_end, false);
    periods.push(period("all saved activities", &all.range, None));
    let activities = all
        .activities
        .iter()
        .map(|row| {
            let detail =
                read_activity(library, &row.source_id, 2).expect("read a fixture activity");
            ActivityEvidence {
                date: date(row.start_unix_ms),
                start_time: clock_time(row.start_unix_ms),
                sport: sport_name(row.sport),
                minutes: round(row.duration_seconds as f64 / 60.0, 1),
                km: row.distance_m.map(|meters| round(meters / 1000.0, 2)),
                pace: row_pace(row),
                median_heart_rate: detail.median_heart_rate_bpm.map(|bpm| round(bpm, 0)),
                elevation_gain_m: detail.elevation_gain_m.map(|meters| round(meters, 0)),
                device: row.device.map(device_name),
            }
        })
        .collect();
    let devices = all
        .devices
        .iter()
        .map(|used| DeviceEvidence {
            device: used
                .device
                .map(device_name)
                .unwrap_or_else(|| "not recorded".into()),
            first: date(used.first_unix_ms),
            last: date(used.last_unix_ms),
            activities: used.activities,
        })
        .collect();
    DatabaseEvidence {
        today: date(EVAL_TODAY.0 * DAY_MS),
        activities,
        periods,
        weeks,
        devices,
    }
}

fn period(name: &str, summary: &PeriodSummary, before: Option<&PeriodSummary>) -> PeriodEvidence {
    PeriodEvidence {
        period: name.to_owned(),
        from: date(summary.from_unix_ms),
        to: date(summary.to_unix_ms - 1),
        activities: summary.citations.len(),
        sports: summary
            .sports
            .iter()
            .map(|part| sport(part, before))
            .collect(),
    }
}

fn sport(part: &SportSummary, before: Option<&PeriodSummary>) -> SportEvidence {
    let swims = part.sport == Sport::Swimming;
    SportEvidence {
        sport: sport_name(part.sport),
        activities: part.activities,
        km: part.distance.value.map(|meters| round(meters / 1000.0, 1)),
        minutes: part.duration.value.map(|seconds| round(seconds / 60.0, 0)),
        longest: part
            .longest_distance
            .longest
            .as_ref()
            .map(|row| LongestEvidence {
                date: date(row.start_unix_ms),
                start_time: clock_time(row.start_unix_ms),
                minutes: round(row.duration_seconds as f64 / 60.0, 1),
                km: row.distance_m.map(|meters| round(meters / 1000.0, 2)),
            }),
        median_pace: part
            .median_pace
            .value
            .map(|seconds| pace_text(seconds, swims)),
        median_heart_rate: part.median_heart_rate.value.map(|bpm| round(bpm, 0)),
        activities_without_heart_rate: part.median_heart_rate.missing,
        elevation_gain_m: part.elevation_gain.value.map(|meters| round(meters, 0)),
        change_from_period_before: before
            .and_then(|before| before.sports.iter().find(|old| old.sport == part.sport))
            .map(|old| ChangeEvidence {
                activities: part.activities as i64 - old.activities as i64,
                km: change(&part.distance, &old.distance)
                    .map(|difference| round(difference.difference / 1000.0, 1)),
                minutes: change(&part.duration, &old.duration)
                    .map(|difference| round(difference.difference / 60.0, 0)),
                median_pace: change(&part.median_pace, &old.median_pace)
                    .map(|difference| pace_change_text(difference.difference, swims)),
                median_heart_rate: change(&part.median_heart_rate, &old.median_heart_rate)
                    .map(|difference| round(difference.difference, 0)),
            }),
    }
}

fn row_pace(row: &ActivityRow) -> Option<String> {
    row.distance_m
        .filter(|meters| *meters > 0.0 && row.sport != Sport::Cycling)
        .map(|meters| {
            pace_text(
                row.duration_seconds as f64 / (meters / 1000.0),
                row.sport == Sport::Swimming,
            )
        })
}

fn sport_name(sport: Sport) -> &'static str {
    match sport {
        Sport::Running => "running",
        Sport::Cycling => "cycling",
        Sport::Swimming => "swimming",
        Sport::Walking => "walking",
        Sport::Hiking => "hiking",
        Sport::Rowing => "rowing",
        Sport::CrossCountrySkiing => "cross_country_skiing",
        Sport::Other => "other",
        Sport::Unknown => "unknown",
    }
}

/// The device as the chat tool names it, so the judge compares the same words.
fn device_name(device: DeviceId) -> String {
    crate::chat_tools::device_name(device)
}

fn date(unix_ms: i64) -> String {
    let (year, month, day) = Day(unix_ms.div_euclid(DAY_MS)).civil();
    format!("{year:04}-{month:02}-{day:02}")
}

/// A start time, HH:MM, on the evaluation's UTC calendar, as the chat tool shows it.
fn clock_time(unix_ms: i64) -> String {
    let minute = unix_ms.rem_euclid(DAY_MS) / 60_000;
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

fn round(value: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (value * scale).round() / scale
}

fn pace_string(seconds: f64, per: &str) -> String {
    let total = seconds.round() as i64;
    format!("{}:{:02} {per}", total / 60, total % 60)
}

/// A pace per km and per mile, or per 100 m for swims.
fn pace_text(seconds_per_km: f64, swims: bool) -> String {
    if swims {
        pace_string(seconds_per_km / 10.0, "per 100 m")
    } else {
        format!(
            "{} ({})",
            pace_string(seconds_per_km, "per km"),
            pace_string(seconds_per_km * METERS_PER_MILE / 1000.0, "per mile")
        )
    }
}

/// A pace change in words: lower seconds per km is faster.
fn pace_change_text(seconds_per_km: f64, swims: bool) -> String {
    let (seconds, per) = if swims {
        (seconds_per_km / 10.0, "per 100 m")
    } else {
        (seconds_per_km, "per km")
    };
    if seconds.round() == 0.0 {
        return "about the same pace".into();
    }
    let direction = if seconds < 0.0 { "faster" } else { "slower" };
    format!("{} {direction}", pace_string(seconds.abs(), per))
}
