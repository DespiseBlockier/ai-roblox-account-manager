//! Serialize timestamps the way System.Text.Json writes DateTimeOffset, so vaults
//! written by the Rust app stay readable by the C# app and vice versa.

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Deserializer, Serializer};

pub fn parse(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .map(|d| d.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            // .NET can write a value without an offset when the Kind is unspecified.
            chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f").ok().map(|n| n.and_utc())
        })
}

pub fn format(value: &DateTime<Utc>) -> String {
    // Seven fractional digits and an explicit offset, matching .NET's round-trip format.
    let base = value.to_rfc3339_opts(SecondsFormat::Secs, false);
    let base = base.trim_end_matches("+00:00");
    format!("{base}.{:07}+00:00", value.timestamp_subsec_nanos() / 100)
}

pub mod option {
    use super::*;
    pub fn serialize<S: Serializer>(value: &Option<DateTime<Utc>>, s: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(v) => s.serialize_str(&format(v)),
            None => s.serialize_none(),
        }
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<DateTime<Utc>>, D::Error> {
        let text: Option<String> = Option::deserialize(d)?;
        match text {
            None => Ok(None),
            Some(t) => parse(&t).map(Some).ok_or_else(|| serde::de::Error::custom("invalid date")),
        }
    }
}

/// Local display helpers.
pub fn local(value: &DateTime<Utc>, pattern: &str) -> String {
    value.with_timezone(&chrono::Local).format(pattern).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn round_trips_dotnet_format() {
        let d = parse("2026-11-11T10:20:30.1234567+00:00").unwrap();
        assert_eq!(format(&d), "2026-11-11T10:20:30.1234567+00:00");
        let other = parse("2026-11-11T12:20:30.5+02:00").unwrap();
        assert_eq!(format(&other), "2026-11-11T10:20:30.5000000+00:00");
    }
}
