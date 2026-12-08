//! The operator's journey from Prepare consent to a Scan session's first
//! Capture pair, tapped through the real application.
//!
//! Fake-backed: scripted cameras, a Monospace that answers every command and
//! streams a calibratable pressure, and a fake ODrive whose native Home ends
//! cleanly.

mod support;

use support::fixtures::portrait_full_frame;
use support::session::{Session, T1};

const PREPARE_CONSENT: &str = "Prepare homes the lift, then runs the vacuum for about 5 s. \
    Keep hands clear of the machine, then press Prepare.";

#[test]
fn prepare_new_book_page_width_and_start_reach_the_first_pair() {
    let mut session = Session::scanner(portrait_full_frame(), T1);

    assert!(session.has(PREPARE_CONSENT));
    session.tap_label("Prepare");
    session.wait_for_label("Calibrating vacuum...");
    session.wait_for_label("Idle");
    assert!(session.has("Prepare again"), "Prepare stays available");
    assert!(session.has(PREPARE_CONSENT));
    assert!(session.has("Vacuum calibration: Unsealed drop 1.00 mbar, σ 0.010 mbar"));
    session.tap_label("New Book");
    session.wait_for_label("Enter page width");
    for key in ["2", "1", "0"] {
        session.tap_label(key);
    }
    session.tap_label("Set 210 mm");
    session.wait_for_label("Page width: 210 mm");
    assert!(session.has("Start"));

    session.tap_label("Start");
    session.wait_for_label("Left Full-page preview");

    for label in [
        "Stop",
        "Capture cycle 1  attempt 1  Sequence 0000/0001",
        "Left Full-page preview",
        "Right Full-page preview",
    ] {
        assert!(session.has(label), "{label}");
    }
    assert_eq!(session.calls.left(), 1);
}

#[test]
fn a_page_width_outside_the_profile_bounds_is_rejected() {
    let mut session = Session::scanner(portrait_full_frame(), T1);
    session.tap_label("Prepare");
    session.wait_for_label("Idle");
    session.tap_label("New Book");
    session.wait_for_label("Enter page width");

    for key in ["9", "9"] {
        session.tap_label(key);
    }
    session.tap_label("Set 99 mm");

    session.wait_for_label("99 mm is outside 100–350 mm.");
}
