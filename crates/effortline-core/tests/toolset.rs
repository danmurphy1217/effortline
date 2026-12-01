//! Toolset tests use only synthetic FIT bytes in a disposable encrypted library.
mod support;

use effortline_core::fit_import::Sport;
use effortline_core::library::{
    ActivityLibrary, DeviceId, LibrarySecret, LibrarySecretProvider, SecretUnavailable,
};
use effortline_core::toolset::{
    change, compute, compute_grouped, find_activities, list_activities, read_activities,
    read_activity, summarize_training, ActivityFilter, GroupKey, Grouping, ListOrder, Measure,
    ToolError, ANALYSIS_VERSION, MAX_FIND_RESULTS, MAX_READ_SAMPLES, MAX_SUMMARY_WEEKS,
};
use support::{synthetic_activity, SyntheticActivity, FIT_TIME};
use tempfile::tempdir;

struct TestSecret;
impl LibrarySecretProvider for TestSecret {
    fn load_secret(&self) -> Result<LibrarySecret, SecretUnavailable> {
        Ok(LibrarySecret::from_bytes([7; 32]))
    }
}

const DAY_MS: i64 = 86_400_000;
/// FIT time starts at 1989-12-31; this is FIT_TIME in Unix milliseconds.
const START_MS: i64 = (FIT_TIME as i64 + 631_065_600) * 1000;

struct Planned {
    fit_sport: u8,
    day: u32,
    km: u32,
    minutes: u32,
    heart_rate: Option<u8>,
    climb_m: Option<u16>,
}

/// Day 0 is the oldest activity.
const PLAN: [Planned; 7] = [
    Planned {
        fit_sport: 1,
        day: 0,
        km: 5,
        minutes: 30,
        heart_rate: Some(150),
        climb_m: None,
    },
    Planned {
        fit_sport: 2,
        day: 1,
        km: 40,
        minutes: 90,
        heart_rate: Some(130),
        climb_m: Some(200),
    },
    Planned {
        fit_sport: 1,
        day: 2,
        km: 10,
        minutes: 55,
        heart_rate: Some(146),
        climb_m: None,
    },
    Planned {
        fit_sport: 5,
        day: 3,
        km: 2,
        minutes: 40,
        heart_rate: None,
        climb_m: None,
    },
    Planned {
        fit_sport: 17,
        day: 4,
        km: 12,
        minutes: 180,
        heart_rate: Some(110),
        climb_m: Some(600),
    },
    Planned {
        fit_sport: 2,
        day: 5,
        km: 60,
        minutes: 150,
        heart_rate: Some(128),
        climb_m: Some(400),
    },
    Planned {
        fit_sport: 15,
        day: 6,
        km: 8,
        minutes: 45,
        heart_rate: Some(140),
        climb_m: None,
    },
];

fn library(directory: &std::path::Path) -> (ActivityLibrary, Vec<String>) {
    let mut library = ActivityLibrary::open(directory, &TestSecret).unwrap();
    let ids = PLAN
        .iter()
        .map(|plan| {
            let bytes = synthetic_activity(&SyntheticActivity {
                fit_sport: plan.fit_sport,
                fit_sub_sport: None,
                start_time: FIT_TIME + plan.day * 86_400,
                duration_seconds: plan.minutes * 60,
                distance_centimeters: plan.km * 100_000,
                sample_count: 21,
                product_id: 42,
                heart_rate_bpm: plan.heart_rate,
                climb_m: plan.climb_m,
                timer_seconds: None,
                total_ascent_m: None,
                device_summary: None,
            });
            let saved = library.import_fit_bytes(&bytes).unwrap();
            effortline_core::toolset::source_id(&saved.identity)
        })
        .collect();
    (library, ids)
}

#[test]
fn find_filters_by_sport_dates_and_ranges_newest_first() {
    let directory = tempdir().unwrap();
    let (library, ids) = library(directory.path());

    let rides = find_activities(
        &library,
        &ActivityFilter {
            sport: Some(Sport::Cycling),
            ..ActivityFilter::default()
        },
        10,
    )
    .unwrap();
    assert_eq!(rides.matching, 2);
    let ride_ids: Vec<&str> = rides
        .activities
        .iter()
        .map(|row| row.source_id.as_str())
        .collect();
    assert_eq!(ride_ids, [ids[5].as_str(), ids[1].as_str()], "newest first");
    assert_eq!(rides.activities[0].distance_m, Some(60_000.0));
    assert_eq!(rides.activities[0].duration_seconds, 150 * 60);
    assert_eq!(rides.activities[0].altitude_coverage, 1.0);
    assert_eq!(
        rides.activities[0].device,
        Some(DeviceId {
            manufacturer: 1,
            product: 42
        }),
        "the device the FIT file names"
    );

    let middle = find_activities(
        &library,
        &ActivityFilter {
            from_unix_ms: Some(START_MS + 2 * DAY_MS),
            to_unix_ms: Some(START_MS + 5 * DAY_MS),
            min_distance_m: Some(3_000.0),
            ..ActivityFilter::default()
        },
        10,
    )
    .unwrap();
    let sports: Vec<Sport> = middle.activities.iter().map(|row| row.sport).collect();
    assert_eq!(
        sports,
        [Sport::Hiking, Sport::Running],
        "the 2 km swim is below the minimum"
    );
    assert!(
        middle.before_period.is_empty(),
        "only an empty period has them"
    );

    let later_rides = find_activities(
        &library,
        &ActivityFilter {
            sport: Some(Sport::Cycling),
            from_unix_ms: Some(START_MS + 30 * DAY_MS),
            ..ActivityFilter::default()
        },
        10,
    )
    .unwrap();
    let before: Vec<&str> = later_rides
        .before_period
        .iter()
        .map(|row| row.source_id.as_str())
        .collect();
    assert_eq!(
        (later_rides.matching, before),
        (0, vec![ids[5].as_str(), ids[1].as_str()]),
        "an empty period points to the newest rides before it"
    );

    let swim = &find_activities(
        &library,
        &ActivityFilter {
            sport: Some(Sport::Swimming),
            ..ActivityFilter::default()
        },
        1,
    )
    .unwrap()
    .activities[0];
    assert_eq!(
        swim.heart_rate_coverage, 0.0,
        "missing heart rate is reported, not estimated"
    );

    let limited = find_activities(&library, &ActivityFilter::default(), 3).unwrap();
    assert_eq!((limited.activities.len(), limited.matching), (3, 7));
}

#[test]
fn read_activities_totals_every_match_and_points_past_an_empty_range() {
    let directory = tempdir().unwrap();
    let (library, ids) = library(directory.path());

    let week = read_activities(&library, START_MS, START_MS + 7 * DAY_MS, None, false).unwrap();
    assert_eq!(week.range.citations.len(), 7, "totals cover every match");
    let newest: Vec<&str> = week
        .activities
        .iter()
        .map(|row| row.source_id.as_str())
        .collect();
    let mut oldest_first: Vec<&str> = ids.iter().map(String::as_str).collect();
    oldest_first.reverse();
    assert_eq!(newest, oldest_first, "every match, newest first");
    assert_eq!(week.range.weeks.len(), 1);
    assert!(week.previous.is_none() && week.before_range.is_empty());

    let later = read_activities(
        &library,
        START_MS + 3 * DAY_MS,
        START_MS + 7 * DAY_MS,
        None,
        true,
    )
    .unwrap();
    let previous = later.previous.unwrap();
    assert_eq!(
        (later.range.citations.len(), previous.citations.len()),
        (4, 3),
        "the range before has the same length"
    );

    let empty = read_activities(
        &library,
        START_MS + 30 * DAY_MS,
        START_MS + 37 * DAY_MS,
        Some(Sport::Cycling),
        false,
    )
    .unwrap();
    let before: Vec<&str> = empty
        .before_range
        .iter()
        .map(|row| row.source_id.as_str())
        .collect();
    assert_eq!(
        before,
        [ids[5].as_str(), ids[1].as_str()],
        "the newest rides before it"
    );
    assert_eq!(
        invalid(read_activities(&library, START_MS, START_MS, None, false)),
        "date range"
    );
}

fn invalid<T: std::fmt::Debug>(result: Result<T, ToolError>) -> &'static str {
    match result {
        Err(ToolError::InvalidRequest(field)) => field,
        other => panic!("expected an invalid request, got {other:?}"),
    }
}

#[test]
fn tools_reject_out_of_range_requests() {
    let directory = tempdir().unwrap();
    let (library, ids) = library(directory.path());
    let all = ActivityFilter::default();

    assert_eq!(invalid(find_activities(&library, &all, 0)), "limit");
    assert_eq!(
        invalid(find_activities(&library, &all, MAX_FIND_RESULTS + 1)),
        "limit"
    );
    let backwards = ActivityFilter {
        from_unix_ms: Some(START_MS + DAY_MS),
        to_unix_ms: Some(START_MS),
        ..ActivityFilter::default()
    };
    assert_eq!(
        invalid(find_activities(&library, &backwards, 5)),
        "date range"
    );
    let negative = ActivityFilter {
        min_distance_m: Some(-1.0),
        ..ActivityFilter::default()
    };
    assert_eq!(
        invalid(compute(&library, Measure::Count, &negative, None)),
        "distance"
    );
    assert_eq!(invalid(read_activity(&library, &ids[0], 1)), "max_samples");
    assert_eq!(
        invalid(read_activity(&library, &ids[0], MAX_READ_SAMPLES + 1)),
        "max_samples"
    );
    assert_eq!(
        invalid(read_activity(&library, "not-a-source-id", 10)),
        "source_id"
    );
    assert!(matches!(
        read_activity(&library, &"0".repeat(64), 10),
        Err(ToolError::NotFound)
    ));
}

#[test]
fn read_downsamples_evenly_and_reports_elevation_and_heart_rate() {
    let directory = tempdir().unwrap();
    let (library, ids) = library(directory.path());

    let hike = read_activity(&library, &ids[4], 5).unwrap();
    assert_eq!(hike.activity.sport, Sport::Hiking);
    assert_eq!(hike.samples.len(), 5);
    assert_eq!(hike.samples[0].offset_seconds, 0.0);
    assert_eq!(
        hike.samples[4].offset_seconds,
        180.0 * 60.0,
        "the last sample is kept"
    );
    assert_eq!(hike.samples[0].altitude_m, Some(100.0));
    assert_eq!(hike.elevation_gain_m, Some(600.0));
    assert_eq!(
        hike.heart_rate_bpm,
        Some(110.0),
        "no device average: the samples' median"
    );

    let swim = read_activity(&library, &ids[3], MAX_READ_SAMPLES).unwrap();
    assert_eq!(swim.samples.len(), 21, "never more samples than recorded");
    assert_eq!(swim.elevation_gain_m, None);
    assert_eq!(swim.heart_rate_bpm, None);
    assert!(swim
        .samples
        .iter()
        .all(|sample| sample.heart_rate_bpm.is_none()));
}

#[test]
fn compute_cites_what_it_used_and_counts_what_was_missing() {
    let directory = tempdir().unwrap();
    let (library, ids) = library(directory.path());
    let all = ActivityFilter::default();
    let rides = ActivityFilter {
        sport: Some(Sport::Cycling),
        ..ActivityFilter::default()
    };

    let distance = compute(&library, Measure::TotalDistance, &rides, None).unwrap();
    assert_eq!(distance.selection.value, Some(100_000.0));
    assert_eq!(
        distance.selection.citations,
        [ids[1].clone(), ids[5].clone()],
        "oldest first"
    );
    assert_eq!(distance.analysis_version, ANALYSIS_VERSION);

    let heart_rate = compute(&library, Measure::MedianHeartRate, &all, None).unwrap();
    assert_eq!(
        heart_rate.selection.missing, 1,
        "the swim has no heart rate"
    );
    assert_eq!(heart_rate.selection.citations.len(), 6);
    assert!(!heart_rate.selection.citations.contains(&ids[3]));

    let nothing = ActivityFilter {
        sport: Some(Sport::CrossCountrySkiing),
        ..ActivityFilter::default()
    };
    let none = compute(&library, Measure::LongestDistance, &nothing, None).unwrap();
    assert_eq!((none.selection.value, none.selection.missing), (None, 0));
    let longest = compute(&library, Measure::LongestDistance, &rides, None).unwrap();
    assert_eq!(
        longest.selection.citations,
        [ids[5].clone()],
        "only the longest ride"
    );
    assert_eq!(longest.selection.used, 2, "both rides were compared");
    assert_eq!(
        longest.selection.longest.map(|row| row.source_id),
        Some(ids[5].clone())
    );
    let count = compute(&library, Measure::Count, &nothing, None).unwrap();
    assert_eq!(count.selection.value, Some(0.0));

    let split = compute_grouped(
        &library,
        Measure::TotalDuration,
        &all,
        Grouping::Sport,
        &|ms| ms,
    )
    .unwrap();
    let sports: Vec<GroupKey> = split.iter().map(|part| part.key).collect();
    assert_eq!(
        sports,
        [
            Sport::Running,
            Sport::Cycling,
            Sport::Swimming,
            Sport::Hiking,
            Sport::Rowing
        ]
        .map(GroupKey::Sport),
        "only sports with activities, in a fixed order"
    );
    assert_eq!(split[1].value.value, Some(f64::from((90 + 150) * 60)));
    assert_eq!(split[1].value.citations, [ids[1].clone(), ids[5].clone()]);
    let shares: f64 = split.iter().filter_map(|part| part.share_percent).sum();
    assert!((shares - 100.0).abs() < 1e-9, "shares add up to 100");
    let pace_split = compute_grouped(
        &library,
        Measure::MedianPace,
        &all,
        Grouping::Sport,
        &|ms| ms,
    )
    .unwrap();
    assert!(
        pace_split.iter().all(|part| part.share_percent.is_none()),
        "a median has no share"
    );
    let devices =
        compute_grouped(&library, Measure::Count, &all, Grouping::Device, &|ms| ms).unwrap();
    assert_eq!(
        devices.iter().map(|part| part.key).collect::<Vec<_>>(),
        [GroupKey::Device(Some(DeviceId {
            manufacturer: 1,
            product: 42
        }))],
        "one watch throughout"
    );
    let weeks = compute_grouped(&library, Measure::Count, &all, Grouping::Week, &|ms| ms).unwrap();
    assert_eq!(
        weeks.iter().map(|part| part.key).collect::<Vec<_>>(),
        [GroupKey::Week {
            from_unix_ms: START_MS.div_euclid(DAY_MS) * DAY_MS
        }],
        "seven days in one block that ends at the end of the last day"
    );
    let ten_days = ActivityFilter {
        to_unix_ms: Some(START_MS + 10 * DAY_MS),
        ..ActivityFilter::default()
    };
    let counts: Vec<Option<f64>> =
        compute_grouped(&library, Measure::Count, &ten_days, Grouping::Week, &|ms| {
            ms
        })
        .unwrap()
        .iter()
        .map(|part| part.value.value)
        .collect();
    assert_eq!(
        counts,
        [Some(3.0), Some(4.0)],
        "oldest first; the last block ends at the selection's end"
    );
    let months =
        compute_grouped(&library, Measure::Count, &all, Grouping::Month, &|ms| ms).unwrap();
    assert_eq!(
        months
            .iter()
            .map(|part| part.value.value)
            .collect::<Vec<_>>(),
        [Some(7.0)]
    );
    // A local clock 14 days behind UTC puts the first activity, on 14 November, in October.
    let local_months = compute_grouped(&library, Measure::Count, &all, Grouping::Month, &|ms| {
        ms - 14 * DAY_MS
    })
    .unwrap();
    assert_eq!(
        local_months
            .iter()
            .map(|part| (part.key, part.value.value))
            .collect::<Vec<_>>(),
        [
            (
                GroupKey::Month {
                    year: 2023,
                    month: 10
                },
                Some(1.0)
            ),
            (
                GroupKey::Month {
                    year: 2023,
                    month: 11
                },
                Some(6.0)
            ),
        ],
        "months follow the athlete's local clock"
    );

    let first_half = ActivityFilter {
        to_unix_ms: Some(START_MS + 3 * DAY_MS),
        ..ActivityFilter::default()
    };
    let second_half = ActivityFilter {
        from_unix_ms: Some(START_MS + 3 * DAY_MS),
        ..ActivityFilter::default()
    };
    let compared = compute(
        &library,
        Measure::TotalDuration,
        &second_half,
        Some(&first_half),
    )
    .unwrap();
    assert_eq!(
        compared.selection.value,
        Some(f64::from((40 + 180 + 150 + 45) * 60))
    );
    let before = compared.comparison.unwrap();
    assert_eq!(before.value, Some(f64::from((30 + 90 + 55) * 60)));
    let difference = change(&compared.selection, &before).unwrap();
    assert_eq!(difference.difference, f64::from((415 - 175) * 60));
    assert_eq!(
        difference.percent,
        Some(f64::from(415 - 175) / 175.0 * 100.0)
    );
    assert_eq!(
        change(&compared.selection, &none.selection),
        None,
        "no value, no change"
    );
}

#[test]
fn summary_covers_recent_weeks_the_weeks_before_and_the_devices() {
    let directory = tempdir().unwrap();
    let (library, ids) = library(directory.path());

    // One week that ends after day 6 holds every activity; the week before holds none.
    let summary = summarize_training(&library, START_MS + 7 * DAY_MS, 1, None).unwrap();
    let sports: Vec<Sport> = summary
        .recent
        .sports
        .iter()
        .map(|part| part.sport)
        .collect();
    assert_eq!(
        sports,
        [
            Sport::Running,
            Sport::Cycling,
            Sport::Swimming,
            Sport::Hiking,
            Sport::Rowing
        ]
    );
    let running = &summary.recent.sports[0];
    assert_eq!(running.activities, 2);
    assert_eq!(running.distance.value, Some(15_000.0));
    assert_eq!(running.median_pace.value, Some(345.0));
    assert_eq!(running.longest_distance.citations, [ids[2].clone()]);
    assert_eq!(
        summary.recent.citations, ids,
        "every activity, oldest first"
    );
    assert_eq!(summary.recent.weeks.len(), 1);
    assert_eq!(summary.recent.weeks[0].activities, 7);
    assert_eq!(summary.recent.weeks[0].distance_m, 137_000.0);
    assert_eq!(summary.devices.len(), 1, "one watch throughout");
    assert_eq!(summary.devices[0].activities, 7);
    assert!(summary.previous.sports.is_empty() && summary.previous.citations.is_empty());
    assert_eq!(summary.previous.to_unix_ms, summary.recent.from_unix_ms);
    assert_eq!(
        (summary.saved_activities, summary.first_activity_unix_ms),
        (7, Some(START_MS))
    );
    assert_eq!(
        summary.latest_activity, None,
        "the recent week has activities"
    );
    let later = summarize_training(&library, START_MS + 30 * DAY_MS, 1, None).unwrap();
    assert_eq!(
        later.latest_activity.map(|row| row.source_id),
        Some(ids[6].clone()),
        "an empty week points to the newest saved activity"
    );

    let rides =
        summarize_training(&library, START_MS + 7 * DAY_MS, 1, Some(Sport::Cycling)).unwrap();
    assert_eq!(
        (rides.recent.citations.clone(), rides.saved_activities),
        (vec![ids[1].clone(), ids[5].clone()], 2),
        "one sport only"
    );
    assert_eq!(
        rides.devices[0].activities, 7,
        "devices cover every sport, so a sport filter does not hide a device change"
    );

    // Two one-week blocks split the activities by start time.
    let split = summarize_training(&library, START_MS + 3 * DAY_MS, 1, None).unwrap();
    assert_eq!(split.recent.citations, ids[..3].to_vec());

    assert_eq!(
        invalid(summarize_training(&library, START_MS, 0, None)),
        "weeks"
    );
    assert_eq!(
        invalid(summarize_training(
            &library,
            START_MS,
            MAX_SUMMARY_WEEKS + 1,
            None
        )),
        "weeks"
    );
}

/// These values pin the measure rules. If a rule changes on purpose, bump ANALYSIS_VERSION and
/// update the values; a rule change that keeps the old version fails here.
#[test]
fn measure_rules_match_their_analysis_version() {
    let directory = tempdir().unwrap();
    let (library, _) = library(directory.path());
    let all = ActivityFilter::default();
    let runs = ActivityFilter {
        sport: Some(Sport::Running),
        ..ActivityFilter::default()
    };
    let value = |measure, filter: &ActivityFilter| {
        compute(&library, measure, filter, None)
            .unwrap()
            .selection
            .value
            .unwrap()
    };
    assert_eq!(
        ANALYSIS_VERSION, 2,
        "update the pinned values below with the new version"
    );
    assert_eq!(value(Measure::Count, &all), 7.0);
    assert_eq!(value(Measure::TotalDistance, &all), 137_000.0);
    assert_eq!(value(Measure::TotalDuration, &all), 590.0 * 60.0);
    assert_eq!(value(Measure::LongestDistance, &all), 60_000.0);
    assert_eq!(value(Measure::LongestDuration, &all), 180.0 * 60.0);
    // Median of 360 s/km (5 km in 30 min) and 330 s/km (10 km in 55 min).
    assert_eq!(value(Measure::MedianPace, &runs), 345.0);
    // Median of the six per-activity medians: 110, 128, 130, 140, 146, 150.
    assert_eq!(value(Measure::MedianHeartRate, &all), 135.0);
    // Rides climb 200 m and 400 m, and the hike 600 m; each comes back down.
    assert_eq!(value(Measure::TotalElevationGain, &all), 1_200.0);
    // Rides cover 100 of the 137 km.
    let rides = compute_grouped(
        &library,
        Measure::TotalDistance,
        &all,
        Grouping::Sport,
        &|ms| ms,
    )
    .unwrap()[1]
        .clone();
    assert_eq!(rides.key, GroupKey::Sport(Sport::Cycling));
    assert_eq!(rides.share_percent, Some(100_000.0 / 137_000.0 * 100.0));
}

#[test]
fn elevation_gain_is_the_devices_total_ascent_when_the_file_has_one() {
    let directory = tempdir().unwrap();
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret).unwrap();
    let hilly = |start_time, total_ascent_m| SyntheticActivity {
        fit_sport: 1,
        fit_sub_sport: None,
        start_time,
        duration_seconds: 3_600,
        distance_centimeters: 1_000_000,
        sample_count: 21,
        product_id: 42,
        heart_rate_bpm: None,
        climb_m: Some(40),
        timer_seconds: None,
        total_ascent_m,
        device_summary: None,
    };
    library
        .import_fit_bytes(&synthetic_activity(&hilly(FIT_TIME, Some(57))))
        .unwrap();
    library
        .import_fit_bytes(&synthetic_activity(&hilly(FIT_TIME + 86_400, None)))
        .unwrap();
    let found = find_activities(&library, &ActivityFilter::default(), 2).unwrap();
    let gains: Vec<Option<f64>> = found
        .activities
        .iter()
        .map(|row| {
            read_activity(&library, &row.source_id, 2)
                .unwrap()
                .elevation_gain_m
        })
        .collect();
    assert_eq!(
        gains,
        [Some(40.0), Some(57.0)],
        "newest first: without a total ascent, the samples' climb; with one, the device's value"
    );
}

#[test]
fn heart_rate_and_pace_are_the_devices_averages_when_the_file_has_them() {
    let directory = tempdir().unwrap();
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret).unwrap();
    let run = |start_time, device_summary| SyntheticActivity {
        fit_sport: 1,
        fit_sub_sport: None,
        start_time,
        duration_seconds: 3_000,
        distance_centimeters: 1_000_000,
        sample_count: 21,
        product_id: 42,
        heart_rate_bpm: Some(150),
        climb_m: None,
        timer_seconds: Some(3_000),
        total_ascent_m: None,
        device_summary,
    };
    library
        .import_fit_bytes(&synthetic_activity(&run(
            FIT_TIME,
            Some(support::DeviceSummary {
                elapsed_seconds: 3_100,
                avg_heart_rate_bpm: 143,
                avg_speed_mm_s: 3_125,
            }),
        )))
        .unwrap();
    library
        .import_fit_bytes(&synthetic_activity(&run(FIT_TIME + 86_400, None)))
        .unwrap();
    let found = find_activities(&library, &ActivityFilter::default(), 2).unwrap();
    let read: Vec<(Option<f64>, Option<f64>)> = found
        .activities
        .iter()
        .map(|row| {
            let detail = read_activity(&library, &row.source_id, 2).unwrap();
            (detail.heart_rate_bpm, row.average_pace_s_per_km)
        })
        .collect();
    assert_eq!(
        read,
        [(Some(150.0), Some(300.0)), (Some(143.0), Some(320.0))],
        "newest first: without device averages, the samples' mean and duration over distance; \
         with them, the device's values"
    );
}

#[test]
fn pace_and_duration_leave_out_pauses_as_the_watch_does() {
    let directory = tempdir().unwrap();
    let mut library = ActivityLibrary::open(directory.path(), &TestSecret).unwrap();
    // 10 km over 60 minutes on the clock, with 10 minutes paused: 50 minutes on the timer.
    library
        .import_fit_bytes(&synthetic_activity(&SyntheticActivity {
            fit_sport: 1,
            fit_sub_sport: None,
            start_time: FIT_TIME,
            duration_seconds: 3_600,
            distance_centimeters: 1_000_000,
            sample_count: 21,
            product_id: 42,
            heart_rate_bpm: None,
            climb_m: None,
            timer_seconds: Some(3_000),
            total_ascent_m: None,
            device_summary: None,
        }))
        .unwrap();
    let value = |measure| {
        compute(&library, measure, &ActivityFilter::default(), None)
            .unwrap()
            .selection
            .value
            .unwrap()
    };
    assert_eq!(value(Measure::MedianPace), 300.0, "5:00 per km, not 6:00");
    assert_eq!(value(Measure::TotalDuration), 3_000.0);
}

#[test]
fn a_list_orders_by_climbing_or_distance_and_carries_each_climb() {
    let directory = tempdir().unwrap();
    let (library, _) = library(directory.path());
    let read = read_activities(&library, START_MS, START_MS + 7 * DAY_MS, None, false).unwrap();
    let list = |order| list_activities(&library, &read.activities, order).unwrap();

    let climbing = list(ListOrder::MostClimbing);
    let gains: Vec<Option<f64>> = climbing.iter().map(|row| row.elevation_gain_m).collect();
    // The hike climbs 600 m, the rides 400 m and 200 m; the rest recorded no altitude.
    assert_eq!(&gains[..3], &[Some(600.0), Some(400.0), Some(200.0)]);
    assert!(
        gains[3..].iter().all(Option::is_none),
        "no altitude goes last"
    );

    let longest = list(ListOrder::Longest);
    let km: Vec<f64> = longest
        .iter()
        .map(|row| row.activity.distance_m.unwrap_or_default())
        .collect();
    assert!(km.windows(2).all(|pair| pair[0] >= pair[1]), "{km:?}");

    let newest: Vec<i64> = list(ListOrder::Newest)
        .iter()
        .map(|row| row.activity.start_unix_ms)
        .collect();
    assert!(newest.windows(2).all(|pair| pair[0] >= pair[1]));
}
