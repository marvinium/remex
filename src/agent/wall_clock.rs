use chrono::{DateTime, SecondsFormat, Utc};

pub(crate) fn now_iso8601() -> String {
    iso8601(Utc::now())
}

fn iso8601(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_render_as_utc_iso8601_with_millis_and_a_z_suffix() {
        let table: &[(i64, &str)] = &[
            (0, "1970-01-01T00:00:00.000Z"),
            (-1, "1969-12-31T23:59:59.999Z"),
            (1_757_592_245_123, "2025-09-11T12:04:05.123Z"),
        ];
        for (millis, expected) in table {
            let at = DateTime::from_timestamp_millis(*millis).unwrap();
            assert_eq!(iso8601(at), *expected, "at {millis}");
        }
    }
}
