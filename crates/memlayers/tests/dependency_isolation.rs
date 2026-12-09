//! Automated dependency and domain-isolation guard for `memlayers`.
//!
//! Ensures the standalone framework crate never silently grows a dependency on Effortline,
//! platform/UI runtimes, model/LLM clients, or athlete-specific domain concepts.

use std::fs;
use std::path::Path;

#[test]
fn cargo_manifest_has_no_effortline_or_model_dependencies() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = fs::read_to_string(manifest_dir.join("Cargo.toml"))
        .expect("read crates/memlayers/Cargo.toml");
    let lower = manifest.to_lowercase();

    for forbidden in [
        "effortline",
        "llama",
        "openai",
        "anthropic",
        "tauri",
        "reqwest",
        "fitparser",
    ] {
        assert!(
            !lower.contains(forbidden),
            "crates/memlayers/Cargo.toml must not depend on or mention {forbidden:?}"
        );
    }
}

#[test]
fn core_sources_contain_no_effortline_or_athlete_specific_concepts() {
    let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut checked = 0usize;
    for entry in fs::read_dir(&src_dir).expect("read memlayers/src") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let text = fs::read_to_string(&path).expect("read source file");
        let lower = text.to_lowercase();
        for forbidden in [
            "effortline",
            "athlete",
            "fit_import",
            "garmin",
            "strava",
            "marathon",
            "user_edit",
            "llama",
            "openai",
            "anthropic",
            "tauri",
        ] {
            assert!(
                !lower.contains(forbidden),
                "{} must not contain Effortline/domain/model token {forbidden:?}",
                path.display()
            );
        }
        checked += 1;
    }
    assert!(
        checked >= 5,
        "expected at least 5 source files in crates/memlayers/src, found {checked}"
    );
}
