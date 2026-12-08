//! The operator's journey from Prepare consent to a Scan session's first
//! Capture pair, tapped through the real application.
//!
//! Fake-backed: scripted cameras, a Monospace that answers every command and
//! streams a calibratable pressure, and a fake ODrive whose native Home ends
//! cleanly.

mod support;

use support::fixtures::portrait_full_frame;
use support::session::{Session, T1};

#[test]
fn returning_to_setup_after_stop_closes_diagnostics() {
    let mut session = Session::scanner(portrait_full_frame(), T1);
    session.tap_label("Diagnostics");
    assert!(session.has("Capture pair"));
    session.tap_label("Stop");
    session.wait_for_label("Stop confirmed");
    session.tap_label("Clear Stop");
    session.wait_for_label("Diagnostics");
    assert!(session.has("Preparation required"));
    assert!(session.has("Prepare"));
    assert!(!session.has("Capture pair"));
}

#[test]
fn prepare_new_book_page_width_and_start_reach_the_first_pair() {
    let mut session = Session::scanner(portrait_full_frame(), T1);

    session.tap_label("Diagnostics");
    assert!(session.has("Capture pair"));
    assert!(session.has("Reconnect lift axis"));
    assert!(!session.has("Prepare"));
    session.tap_label("Back");
    assert!(session.has("Prepare homes the lift, then runs the vacuum for about 5 s."));
    session.tap_label("Prepare");
    session.wait_for_label("Calibrating vacuum");
    session.wait_for_label("Idle");
    assert!(session.has("Prepare again"), "Prepare stays available");
    assert!(session.has("Unsealed drop"));
    assert!(session.has("1.00 mbar, σ 0.010 mbar"));
    assert!(session.has("Keep hands clear when using Prepare again."));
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
        "Capture cycle 1",
        "Left Full-page preview",
        "Left 0000",
        "Right 0001",
        "Both pages",
        "100%",
    ] {
        assert!(session.has(label), "{label}");
    }
    let stop = session.rect("Stop");
    session.tap_label("Right 0001");
    assert!(session.in_body("Right Full-page preview"));
    session.tap_label("100%");
    assert!(session.in_body("Right 100% preview"));
    session.tap_label("Session");
    for label in ["Attempt", "0000 / 0001", "Pressure", "Session directory"] {
        assert!(session.in_body(label), "{label}");
    }
    session.tap_label("Back");
    assert!(session.in_body("Right 100% preview"));
    session.tap_label("Fit");
    session.tap_label("Both pages");
    assert!(session.in_body("Left Full-page preview"));
    assert!(session.in_body("Right Full-page preview"));
    assert_eq!(stop, session.rect("Stop"));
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

#[test]
fn the_rail_and_keypad_fit_the_portrait_display_at_each_scale() {
    use support::session::{T3, T4};

    for viewport in [T1, T3, T4] {
        let mut session = Session::scanner(portrait_full_frame(), viewport);
        let stop = session.rect("Stop");
        for (button, next) in [("Prepare", "Idle"), ("New Book", "Enter page width")] {
            assert_eq!(session.rect("Stop"), stop);
            session.tap_label(button);
            session.wait_for_label(next);
        }
        for key in ["1", "3", "Clear", "0", "Delete"] {
            assert!(
                session.in_body(key),
                "{key} at {}: {:?} vs {:?}",
                viewport.name,
                session.rect(key),
                session.body()
            );
            assert!(session.rect(key).height() >= 55.9);
        }
        for key in ["2", "1", "0", "Set 210 mm"] {
            session.tap_label(key);
        }
        session.wait_for_label("Start");
        assert_eq!(session.rect("Stop"), stop);
        session.tap_label("Start");
        session.wait_for_label("Left Full-page preview");
        for key in [
            "Left Full-page preview",
            "Left 0000",
            "Right 0001",
            "Both pages",
            "100%",
        ] {
            assert!(
                session.in_body(key),
                "{key} at {}: {:?} vs {:?}",
                viewport.name,
                session.rect(key),
                session.body()
            );
            assert!(session.rect(key).height() >= 55.9);
        }
        assert_eq!(session.rect("Stop"), stop);
        session.tap_label("Left Full-page preview");
        assert!(session.in_body("Left 100% preview"));
        session.tap_label("Right 0001");
        assert!(session.in_body("Right 100% preview"));
        session.tap_label("Both pages");
        assert!(session.in_body("Left 100% preview"));
        assert!(session.in_body("Right 100% preview"));
        session.tap_label("Right 100% preview");
        assert!(session.has("Both pages"));
        session.tap_label("Stop");
        session.wait_for_label("Stop confirmed");
        assert_eq!(session.rect("Stop"), stop);
        assert!(session.has("Clear Stop"));
        assert!(!session.has("Start"));
        session.tap_label("Clear Stop");
        session.wait_for_label("Idle");
    }
}

#[test]
fn a_blocked_scan_offers_abort_book_which_ends_on_book_aborted() {
    let mut session = Session::scanner(portrait_full_frame(), T1);
    session.tap_label("Prepare");
    session.wait_for_label("Idle");
    session.tap_label("New Book");
    session.wait_for_label("Enter page width");
    for key in ["2", "1", "0"] {
        session.tap_label(key);
    }
    session.tap_label("Set 210 mm");
    session.wait_for_label("Page width: 210 mm");
    session.tap_label("Start");
    session.wait_for_label("Left Full-page preview");
    let (stop, details) = (session.rect("Stop"), session.rect("Session"));

    // The fixture Monospace's drop never passes the Unsealed drop, so the page
    // never seals.
    session.wait_for_label("Scan blocked");
    // Recovery adds a row above; the Stop row, Session included, stays put.
    assert_eq!(session.rect("Stop"), stop);
    assert_eq!(session.rect("Session"), details);
    assert!(!session.has("Retry Capture"));
    assert!(!session.has("Retry Save"));
    session.tap_label("Abort Book");

    session.wait_for_label("Book aborted");
    assert!(session.has("This book is incomplete."));
    session.tap_label("New Book");
    session.wait_for_label("Enter page width");
}
