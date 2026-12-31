//! The random-changes run of src/stress.rs as a test, for images too large to
//! keep in the repository. Set ARCA_STRESS to
//! `<image>;<seed>;<transactions>;<mirror folder>` and run the ignored tests.
//!
//! The image is changed in place: give it a copy.

#[path = "../src/stress.rs"]
mod stress;

#[test]
#[ignore = "needs ARCA_STRESS"]
fn random_changes_match_the_model() {
    let spec = std::env::var("ARCA_STRESS").expect("ARCA_STRESS is not set");
    let parts: Vec<&str> = spec.split(';').collect();
    assert_eq!(parts.len(), 4, "ARCA_STRESS needs four parts");
    stress::run(parts[0].as_ref(), parts[1].parse().unwrap(), parts[2].parse().unwrap(), parts[3].as_ref()).unwrap();
}
