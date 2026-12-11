#![allow(clippy::unwrap_used)] // Test expectations should fail at the mismatched value.

use me_types::types::{Duration, Timestamp};

#[test]
fn legacy_timestamp_contract() {
    let parse = |text: &str| text.parse::<Timestamp>().unwrap();
    let midnight = parse("1970-01-01T00:00:00Z");
    let before = parse("1970-01-01T00:59:59.100+01:00");
    assert_eq!(before.timestamp(), -1);
    assert_eq!(before.timestamp_micros(), -900_000);
    assert_eq!(before.to_rfc3339(), "1969-12-31T23:59:59.100+00:00");
    assert_eq!(
        serde_json::to_value(before).unwrap(),
        "1969-12-31T23:59:59.100Z"
    );
    let precise = parse("1970-01-01T00:00:00.123400Z");
    assert_eq!(precise.to_utc_micros(), "1970-01-01T00:00:00.123400Z");
    assert_eq!(precise.to_utc_millis(), "1970-01-01T00:00:00.123Z");
    assert_eq!(precise.to_utc_seconds(), "1970-01-01T00:00:00Z");
    assert_eq!(
        serde_json::to_value(Some(precise)).unwrap(),
        "1970-01-01T00:00:00.123400Z"
    );
    assert_eq!(
        serde_json::from_str::<Option<Timestamp>>("null").unwrap(),
        None
    );

    let leap = parse("1970-01-01T00:59:60.123456789123+01:00");
    assert_eq!(
        serde_json::to_value(leap).unwrap(),
        "1969-12-31T23:59:60.123456789Z"
    );
    assert!(before < leap && leap < midnight);
    assert_eq!(leap.timestamp_subsec_nanos(), 1_123_456_789);
    assert_eq!(
        leap + Duration::seconds(1),
        parse("1970-01-01T00:00:00.123456789Z")
    );
    assert_eq!(
        leap - Duration::seconds(1),
        parse("1969-12-31T23:59:59.123456789Z")
    );
    assert_eq!(leap, Timestamp::from_timestamp(-1, 1_123_456_789).unwrap());
    assert!(Timestamp::from_timestamp(0, 1_123_456_789).is_none());
    assert!(Timestamp::from_timestamp(i64::MAX, 0).is_none());

    let signed = parse("+10000-01-02T03:04:05Z");
    assert_eq!(
        serde_json::to_value(signed).unwrap(),
        "+10000-01-02T03:04:05Z"
    );
    assert_eq!(
        serde_json::to_value(parse("-0001-01-01T00:00:00Z")).unwrap(),
        "-0001-01-01T00:00:00Z"
    );
    assert!(
        parse("+262142-12-31T23:59:59Z")
            .checked_add(Duration::seconds(1))
            .is_none()
    );
    assert!("+262143-01-01T00:00:00Z".parse::<Timestamp>().is_err());
    assert_eq!(parse(" 1970- 1-1 0 :0 :0 UTC "), midnight);
    assert_eq!(
        Timestamp::parse_rfc3339("1970-01-01t00:00:00−00:00").unwrap(),
        midnight
    );
    assert!(Timestamp::parse_rfc3339("+10000-01-02T03:04:05Z").is_err());
    assert!(Timestamp::parse_rfc3339("1970-01-01T00:00:00+0000").is_err());
    let naive = Timestamp::parse_naive_utc("-0001-1-2T 3:4:60").unwrap();
    assert_eq!(
        serde_json::to_value(naive).unwrap(),
        "-0001-01-02T03:04:60Z"
    );
}
