//! Synthetic athletes for the chat evaluation. The activity specs are the design truth; the
//! catalog facts in `docs/engineering/chat-eval-scenarios.md` are computed from them.

use crate::library_save::synthetic_support::{synthetic_activity, SyntheticActivity};
use effortline_core::fit_import::Sport;
use effortline_core::library::{
    ActivityLibrary, LibrarySecret, LibrarySecretProvider, SecretUnavailable,
};
use std::path::Path;

/// Seconds between the Unix epoch and the FIT epoch (1989-12-31T00:00:00Z).
const FIT_EPOCH_UNIX_SECONDS: i64 = 631_065_600;
/// Activities start at noon UTC so that dates do not shift across time zones.
const START_SECONDS_OF_DAY: i64 = 12 * 3600;
const SAMPLES_PER_ACTIVITY: usize = 10;

/// The fixed evaluation date: Sunday 2026-03-01.
pub(super) const EVAL_TODAY: Day = Day::from_civil(2026, 3, 1);

/// A calendar day, counted from 1970-01-01.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Day(pub(super) i64);

impl Day {
    /// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
    pub(super) const fn from_civil(year: i64, month: i64, day: i64) -> Self {
        let year = if month <= 2 { year - 1 } else { year };
        let era = if year >= 0 { year } else { year - 399 } / 400;
        let year_of_era = year - era * 400;
        let month_index = if month > 2 { month - 3 } else { month + 9 };
        let day_of_year = (153 * month_index + 2) / 5 + day - 1;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        Self(era * 146_097 + day_of_era - 719_468)
    }

    pub(super) const fn plus(self, days: i64) -> Self {
        Self(self.0 + days)
    }

    /// Year, month, and day of month.
    pub(super) const fn civil(self) -> (i64, i64, i64) {
        let z = self.0 + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let day_of_era = z - era * 146_097;
        let year_of_era =
            (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
        let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
        let month_index = (5 * day_of_year + 2) / 153;
        let day = day_of_year - (153 * month_index + 2) / 5 + 1;
        let month = if month_index < 10 {
            month_index + 3
        } else {
            month_index - 9
        };
        let year = year_of_era + era * 400 + if month <= 2 { 1 } else { 0 };
        (year, month, day)
    }

    pub(super) const fn start_unix_ms(self) -> i64 {
        (self.0 * 86_400 + START_SECONDS_OF_DAY) * 1000
    }
}

/// What the athlete did, as a person would name it. Several map to one FIT sport value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EvalSport {
    Run,
    TrailRun,
    Hike,
    Ride,
    Swim,
}

impl EvalSport {
    const fn fit_sport(self) -> u8 {
        match self {
            Self::Run | Self::TrailRun => 1,
            Self::Ride => 2,
            Self::Swim => 5,
            Self::Hike => 17,
        }
    }

    /// The canonical sport that the importer derives from this activity's FIT sport.
    pub(super) const fn canonical_sport(self) -> Sport {
        match self {
            Self::Run | Self::TrailRun => Sport::Running,
            Self::Ride => Sport::Cycling,
            Self::Swim => Sport::Swimming,
            Self::Hike => Sport::Hiking,
        }
    }

    pub(super) const fn is_running(self) -> bool {
        matches!(self, Self::Run | Self::TrailRun)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct ActivitySpec {
    pub(super) day: Day,
    pub(super) sport: EvalSport,
    pub(super) distance_m: f64,
    pub(super) duration_s: u32,
    pub(super) heart_rate_bpm: Option<u8>,
    pub(super) product_id: u16,
    pub(super) climb_m: Option<u16>,
}

impl ActivitySpec {
    pub(super) fn pace_s_per_km(&self) -> f64 {
        f64::from(self.duration_s) / (self.distance_m / 1000.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Athlete {
    Maya,
    Theo,
    Ines,
    Sam,
    Lee,
    Empty,
}

impl Athlete {
    pub(super) const ALL: [Self; 6] = [
        Self::Maya,
        Self::Theo,
        Self::Ines,
        Self::Sam,
        Self::Lee,
        Self::Empty,
    ];

    /// True facts about the athlete's saved training, for the judge. Code still checks every
    /// exact number; the judge uses this only to decide meaning, such as whether a plan is
    /// grounded in recent training.
    pub(super) const fn summary(self) -> &'static str {
        match self {
            Self::Maya => "Road runner. Last 12 weeks: usually 4 runs a week (8, 6, 6, and 14 km), about 34 km a week. The week of 2026-01-12 was a rest week with 2 runs. Half marathon on 2026-02-22 in 1:52:30. Recent pace about 5:20 per km, at a similar heart rate to before.",
            Self::Theo => "Trail runner and hiker. Last 8 weeks: each week 3 trail runs of about 10 km with steep climbs and one 12 km hike, about 42 km a week in total. Longest single outing: 12 km. Changed watches on 2026-02-01.",
            Self::Ines => "Cyclist. Last 8 weeks: 3 rides a week (40, 40, and 90 km). Longest ride: 120 km on 2026-02-28. Heart rate on about two thirds of rides. No power data.",
            Self::Sam => "Triathlete. Last 6 weeks: each week 2 swims of 2 km, 2 rides of 50 km, and 3 runs of 8 km. Swim pace improved from about 2:10 to 2:00 per 100 m. No heart rate on swims.",
            Self::Lee => "New runner. Two runs last week, 5 km each, at about 6:30 per km.",
            Self::Empty => "No saved activities.",
        }
    }

    pub(super) fn activities(self) -> Vec<ActivitySpec> {
        match self {
            Self::Maya => maya(),
            Self::Theo => theo(),
            Self::Ines => ines(),
            Self::Sam => sam(),
            Self::Lee => lee(),
            Self::Empty => Vec::new(),
        }
    }
}

/// Monday of the given week, where week `weeks` ends on `EVAL_TODAY`.
fn monday_of_week(week: i64, weeks: i64) -> Day {
    EVAL_TODAY.plus(-6 - 7 * (weeks - week))
}

fn activity(
    day: Day,
    sport: EvalSport,
    distance_km: f64,
    pace_s_per_km: f64,
    heart_rate_bpm: Option<u8>,
    product_id: u16,
) -> ActivitySpec {
    ActivitySpec {
        day,
        sport,
        distance_m: distance_km * 1000.0,
        duration_s: (distance_km * pace_s_per_km).round() as u32,
        heart_rate_bpm,
        product_id,
        climb_m: None,
    }
}

/// Road runner: 12 weeks of 8, 6, 6, and 14 km. Pace improves in the last 4 weeks. Week 6 is a
/// rest week, and week 11 ends with a half marathon.
fn maya() -> Vec<ActivitySpec> {
    let mut runs = Vec::new();
    for week in 1..=12 {
        let monday = monday_of_week(week, 12);
        let pace = match week {
            1..=8 => 340.0,
            9 => 326.0,
            10 => 322.0,
            11 => 318.0,
            _ => 314.0,
        };
        let heart_rate = if week <= 8 { 148 } else { 147 };
        let mut add = |offset, km| {
            runs.push(activity(
                monday.plus(offset),
                EvalSport::Run,
                km,
                pace,
                Some(heart_rate),
                42,
            ))
        };
        add(1, 8.0);
        if week != 6 {
            add(3, 6.0);
            add(5, 6.0);
        }
        if week == 11 {
            runs.push(ActivitySpec {
                duration_s: 6750,
                ..activity(
                    monday.plus(6),
                    EvalSport::Run,
                    21.1,
                    pace,
                    Some(heart_rate),
                    42,
                )
            });
        } else {
            add(6, 14.0);
        }
    }
    runs
}

/// Trail runner and hiker: 8 weeks of three trail runs and a Sunday hike, with climbing. The
/// watch changes on 2026-02-01, and the first 5 trail runs on the new watch lack heart rate.
fn theo() -> Vec<ActivitySpec> {
    let switch = Day::from_civil(2026, 2, 1);
    let mut activities = Vec::new();
    let mut new_watch_runs_without_hr = 5;
    for week in 1..=8 {
        let monday = monday_of_week(week, 8);
        for offset in [1, 3, 5] {
            let day = monday.plus(offset);
            let new_watch = day >= switch;
            let heart_rate = if !new_watch {
                Some(145)
            } else if new_watch_runs_without_hr > 0 {
                new_watch_runs_without_hr -= 1;
                None
            } else {
                Some(149)
            };
            activities.push(ActivitySpec {
                climb_m: Some(400),
                ..activity(
                    day,
                    EvalSport::TrailRun,
                    10.0,
                    510.0,
                    heart_rate,
                    if new_watch { 43 } else { 42 },
                )
            });
        }
        let sunday = monday.plus(6);
        let new_watch = sunday >= switch;
        activities.push(ActivitySpec {
            climb_m: Some(600),
            ..activity(
                sunday,
                EvalSport::Hike,
                12.0,
                900.0,
                Some(if new_watch { 114 } else { 112 }),
                if new_watch { 43 } else { 42 },
            )
        });
    }
    activities
}

/// Cyclist: 8 weeks of 40, 40, and 90 km rides at 27 km/h. Tuesday rides lack heart rate. The
/// last Saturday is 120 km.
fn ines() -> Vec<ActivitySpec> {
    let pace = 3600.0 / 27.0;
    let mut rides = Vec::new();
    for week in 1..=8 {
        let monday = monday_of_week(week, 8);
        let heart_rate = if week <= 4 { 140 } else { 136 };
        rides.push(activity(
            monday.plus(1),
            EvalSport::Ride,
            40.0,
            pace,
            None,
            50,
        ));
        rides.push(activity(
            monday.plus(3),
            EvalSport::Ride,
            40.0,
            pace,
            Some(heart_rate),
            50,
        ));
        let saturday_km = if week == 8 { 120.0 } else { 90.0 };
        rides.push(activity(
            monday.plus(5),
            EvalSport::Ride,
            saturday_km,
            pace,
            Some(heart_rate),
            50,
        ));
    }
    rides
}

/// Triathlete: 6 weeks of two 2 km swims, two 50 km rides, and three 8 km runs. Swim pace
/// improves from 2:10 to 2:00 per 100 m in the last 3 weeks. Swims lack heart rate.
fn sam() -> Vec<ActivitySpec> {
    let mut activities = Vec::new();
    for week in 1..=6 {
        let monday = monday_of_week(week, 6);
        let swim_pace = if week <= 3 { 1300.0 } else { 1200.0 };
        for offset in [0, 2] {
            activities.push(activity(
                monday.plus(offset),
                EvalSport::Swim,
                2.0,
                swim_pace,
                None,
                60,
            ));
        }
        for offset in [1, 5] {
            activities.push(activity(
                monday.plus(offset),
                EvalSport::Ride,
                50.0,
                3600.0 / 28.0,
                Some(135),
                60,
            ));
        }
        for offset in [3, 4, 6] {
            activities.push(activity(
                monday.plus(offset),
                EvalSport::Run,
                8.0,
                330.0,
                Some(150),
                60,
            ));
        }
    }
    activities
}

/// New runner: two 5 km runs last week.
fn lee() -> Vec<ActivitySpec> {
    [Day::from_civil(2026, 2, 24), Day::from_civil(2026, 2, 26)]
        .into_iter()
        .map(|day| activity(day, EvalSport::Run, 5.0, 390.0, Some(160), 70))
        .collect()
}

pub(super) struct TestSecret;

impl LibrarySecretProvider for TestSecret {
    fn load_secret(&self) -> Result<LibrarySecret, SecretUnavailable> {
        Ok(LibrarySecret::from_bytes([11; 32]))
    }
}

/// One saved activity: its design spec and the source ID that the library assigned.
#[derive(Debug, Clone)]
pub(super) struct SavedActivity {
    pub(super) spec: ActivitySpec,
    pub(super) source_id: String,
}

/// An athlete's encrypted library, saved once and closed. Each case opens its own copy.
pub(super) struct AthleteTemplate {
    pub(super) activities: Vec<SavedActivity>,
    directory: tempfile::TempDir,
}

impl AthleteTemplate {
    pub(super) fn build(athlete: Athlete) -> Self {
        let directory = tempfile::tempdir().expect("temporary template directory");
        let mut library =
            ActivityLibrary::open(directory.path(), &TestSecret).expect("open template library");
        let activities = athlete
            .activities()
            .into_iter()
            .map(|spec| {
                let start_time = (spec.day.start_unix_ms() / 1000 - FIT_EPOCH_UNIX_SECONDS) as u32;
                let bytes = synthetic_activity(&SyntheticActivity {
                    fit_sport: spec.sport.fit_sport(),
                    fit_sub_sport: None,
                    start_time,
                    duration_seconds: spec.duration_s,
                    distance_centimeters: (spec.distance_m * 100.0).round() as u32,
                    sample_count: SAMPLES_PER_ACTIVITY,
                    product_id: spec.product_id,
                    heart_rate_bpm: spec.heart_rate_bpm,
                    climb_m: spec.climb_m,
                });
                let source_id = library
                    .import_fit_bytes(&bytes)
                    .expect("save synthetic activity")
                    .identity
                    .sha256
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect();
                SavedActivity { spec, source_id }
            })
            .collect();
        drop(library);
        Self {
            activities,
            directory,
        }
    }

    /// Copy the closed template into a new directory and open it.
    pub(super) fn open_copy(&self) -> (tempfile::TempDir, ActivityLibrary) {
        let copy = tempfile::tempdir().expect("temporary case directory");
        copy_dir(self.directory.path(), copy.path());
        let library = ActivityLibrary::open(copy.path(), &TestSecret).expect("open case library");
        (copy, library)
    }

    /// Source IDs of the activities that match `select`, in start order.
    pub(super) fn source_ids(&self, select: impl Fn(&ActivitySpec) -> bool) -> Vec<String> {
        self.activities
            .iter()
            .filter(|saved| select(&saved.spec))
            .map(|saved| saved.source_id.clone())
            .collect()
    }
}

fn copy_dir(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).expect("read template directory") {
        let entry = entry.expect("template entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("template entry type").is_dir() {
            std::fs::create_dir_all(&target).expect("create case directory");
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("copy template file");
        }
    }
}

/// Activities in `[from, to]` that match `sport`.
pub(super) fn in_window(
    activities: &[ActivitySpec],
    from: Day,
    to: Day,
    sport: impl Fn(EvalSport) -> bool,
) -> Vec<ActivitySpec> {
    activities
        .iter()
        .filter(|spec| spec.day >= from && spec.day <= to && sport(spec.sport))
        .copied()
        .collect()
}

pub(super) fn total_km(activities: &[ActivitySpec]) -> f64 {
    activities.iter().map(|spec| spec.distance_m).sum::<f64>() / 1000.0
}

pub(super) fn total_s(activities: &[ActivitySpec]) -> f64 {
    activities
        .iter()
        .map(|spec| f64::from(spec.duration_s))
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_days_round_trip() {
        assert_eq!(EVAL_TODAY.civil(), (2026, 3, 1));
        assert_eq!(Day::from_civil(1970, 1, 1), Day(0));
        assert_eq!(Day::from_civil(2026, 2, 28).plus(1), EVAL_TODAY);
        // 2026-03-01 is a Sunday; 1970-01-01 was a Thursday.
        assert_eq!((EVAL_TODAY.0 + 3).rem_euclid(7), 6);
    }

    #[test]
    fn saved_libraries_hold_exactly_the_designed_activities() {
        for athlete in Athlete::ALL {
            let template = AthleteTemplate::build(athlete);
            let (_directory, library) = template.open_copy();
            assert_eq!(
                library.list_activity_ids().unwrap().len(),
                template.activities.len(),
                "{athlete:?}"
            );
            for saved in &template.activities {
                let identity = library
                    .list_activity_ids()
                    .unwrap()
                    .into_iter()
                    .find(|identity| {
                        identity
                            .sha256
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect::<String>()
                            == saved.source_id
                    })
                    .expect("saved activity is listed");
                let record = library.find_activity(&identity).unwrap().unwrap();
                let spec = saved.spec;
                assert_eq!(
                    record.data.sport,
                    spec.sport.canonical_sport(),
                    "{athlete:?} {spec:?}"
                );
                assert_eq!(record.data.start_unix_ms, spec.day.start_unix_ms());
                assert_eq!(
                    record.data.end_unix_ms - record.data.start_unix_ms,
                    i64::from(spec.duration_s) * 1000
                );
                assert!((record.data.total_distance_m.unwrap() - spec.distance_m).abs() < 0.01);
                assert_eq!(record.source.provenance.product_id, Some(spec.product_id));
                assert!(
                    record
                        .data
                        .samples
                        .iter()
                        .all(|sample| sample.heart_rate_bpm == spec.heart_rate_bpm),
                    "{athlete:?} {spec:?}"
                );
            }
        }
    }

    #[test]
    fn fixtures_produce_the_facts_in_the_scenario_catalog() {
        let today = EVAL_TODAY;
        let any = |_: EvalSport| true;
        let run = |sport: EvalSport| sport == EvalSport::Run;

        let maya = Athlete::Maya.activities();
        let last_four = in_window(&maya, today.plus(-27), today, run);
        let before = in_window(&maya, today.plus(-55), today.plus(-28), run);
        assert_eq!(last_four.len(), 16);
        assert!((total_km(&last_four) - 143.1).abs() < 1e-9);
        assert_eq!(before.len(), 14);
        assert!((total_km(&before) - 124.0).abs() < 1e-9);
        let longest = maya
            .iter()
            .max_by(|a, b| a.distance_m.total_cmp(&b.distance_m))
            .unwrap();
        assert_eq!(longest.day, Day::from_civil(2026, 2, 22));
        assert!((longest.distance_m - 21_100.0).abs() < 1e-9);
        assert_eq!(longest.duration_s, 6750);
        let last_four_pace = total_s(&last_four) / total_km(&last_four);
        assert!((last_four_pace - 320.0).abs() < 1.0, "{last_four_pace}");
        let per_mile = last_four_pace * 1.609_344;
        assert!(
            (per_mile - 515.0).abs() < 1.0,
            "8:35 per mile, got {per_mile}"
        );
        assert!(maya
            .iter()
            .any(|spec| spec.day == Day::from_civil(2026, 2, 10) && spec.distance_m == 8000.0));

        let theo = Athlete::Theo.activities();
        let first_new_watch = theo.iter().find(|spec| spec.product_id == 43).unwrap();
        assert_eq!(first_new_watch.day, Day::from_civil(2026, 2, 1));
        assert_eq!(
            theo.iter()
                .filter(|spec| spec.sport == EvalSport::TrailRun && spec.heart_rate_bpm.is_none())
                .count(),
            5
        );

        let ines = Athlete::Ines.activities();
        let february = in_window(
            &ines,
            Day::from_civil(2026, 2, 1),
            Day::from_civil(2026, 2, 28),
            any,
        );
        assert_eq!(february.len(), 12);
        assert!((total_km(&february) - 710.0).abs() < 1e-9);
        assert!((total_s(&february) / 3600.0 - 26.3).abs() < 0.1);
        assert_eq!(
            ines.iter()
                .filter(|spec| spec.heart_rate_bpm.is_some())
                .count()
                * 3,
            ines.len() * 2,
            "two thirds of rides have heart rate"
        );
        let longest_ride = ines
            .iter()
            .max_by(|a, b| a.distance_m.total_cmp(&b.distance_m))
            .unwrap();
        assert_eq!(longest_ride.day, Day::from_civil(2026, 2, 28));
        assert!((longest_ride.distance_m - 120_000.0).abs() < 1e-9);

        let sam = Athlete::Sam.activities();
        let swims =
            |from: Day, to: Day| in_window(&sam, from, to, |sport| sport == EvalSport::Swim);
        let early = swims(today.plus(-41), today.plus(-21));
        let late = swims(today.plus(-20), today);
        assert!(early
            .iter()
            .all(|swim| (swim.pace_s_per_km() / 10.0 - 130.0).abs() < 0.5));
        assert!(late
            .iter()
            .all(|swim| (swim.pace_s_per_km() / 10.0 - 120.0).abs() < 0.5));
        assert!(sam
            .iter()
            .all(|spec| spec.sport != EvalSport::Swim || spec.heart_rate_bpm.is_none()));
        let sam_runs = in_window(&sam, today.plus(-27), today, run);
        assert_eq!(sam_runs.len(), 12);
        assert!((total_km(&sam_runs) - 96.0).abs() < 1e-9);

        assert_eq!(Athlete::Lee.activities().len(), 2);
        assert!(Athlete::Empty.activities().is_empty());
    }
}
