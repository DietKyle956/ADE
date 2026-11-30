use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tessik_protocol::Clock;
use tessik_testkit::FixedClock;

/// Reads the clock only through the shared trait, so the assertion depends on
/// `FixedClock`'s `Clock` impl rather than its inherent API.
fn read(clock: &dyn Clock) -> SystemTime {
    clock.now()
}

#[test]
fn starts_at_the_provided_instant() {
    let start = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let clock = FixedClock::new(start);

    assert_eq!(
        read(&clock),
        UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    );
}

#[test]
fn advance_moves_time_by_the_requested_duration() {
    let clock = FixedClock::new(UNIX_EPOCH);

    clock.advance(Duration::from_secs(90));

    assert_eq!(read(&clock), UNIX_EPOCH + Duration::from_secs(90));
}

#[test]
fn successive_advances_accumulate() {
    let clock = FixedClock::new(UNIX_EPOCH);

    clock.advance(Duration::from_secs(30));
    clock.advance(Duration::from_secs(45));

    assert_eq!(read(&clock), UNIX_EPOCH + Duration::from_secs(75));
}
