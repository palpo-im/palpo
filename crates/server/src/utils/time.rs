use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jiff::Timestamp;

use crate::{AppError, AppResult};

#[inline]
#[must_use]
#[allow(clippy::as_conversions, clippy::cast_possible_truncation)]
pub fn now_millis() -> u64 {
    UNIX_EPOCH
        .elapsed()
        .expect("positive duration after epoch")
        .as_millis() as u64
}

#[inline]
pub fn parse_timepoint_ago(ago: &str) -> AppResult<SystemTime> {
    timepoint_ago(parse_duration(ago)?)
}

#[inline]
pub fn timepoint_ago(duration: Duration) -> AppResult<SystemTime> {
    SystemTime::now()
        .checked_sub(duration)
        .ok_or_else(|| AppError::public(format!("Duration {duration:?} is too large")))
}

#[inline]
pub fn timepoint_from_now(duration: Duration) -> AppResult<SystemTime> {
    SystemTime::now()
        .checked_add(duration)
        .ok_or_else(|| AppError::public(format!("Duration {duration:?} is too large")))
}

#[inline]
pub fn parse_duration(duration: &str) -> AppResult<Duration> {
    cyborgtime::parse_duration(duration).map_err(|e| {
        AppError::public(format!(
            "'{duration:?}' is not a valid duration string: {e:?}"
        ))
    })
}

#[must_use]
pub fn rfc2822_from_seconds(epoch: i64) -> String {
    Timestamp::from_second(epoch)
        .unwrap_or(Timestamp::UNIX_EPOCH)
        .strftime("%a, %-d %b %Y %T %z")
        .to_string()
}

#[must_use]
pub fn format(ts: SystemTime, pattern: &str) -> String {
    let ts = Timestamp::try_from(ts).expect("timestamp outside Jiff's range");
    if pattern == "%+" {
        // Preserve the admin API's explicit UTC offset and 0/3/6/9 fractional digits.
        let precision = match ts.subsec_nanosecond() {
            0 => 0,
            ns if ns % 1_000_000 == 0 => 3,
            ns if ns % 1_000 == 0 => 6,
            _ => 9,
        };
        let utc = ts.display_with_offset(jiff::tz::Offset::UTC);
        return format!("{utc:.precision$}");
    }
    ts.strftime(pattern).to_string()
}

#[must_use]
#[allow(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
pub fn pretty(d: Duration) -> String {
    use Unit::*;

    let fmt = |w, f, u| format!("{w}.{f} {u}");
    let gen64 = |w, f, u| fmt(w, (f * 100.0) as u32, u);
    let gen128 = |w, f, u| gen64(u64::try_from(w).expect("u128 to u64"), f, u);
    match whole_and_frac(d) {
        (Days(whole), frac) => gen64(whole, frac, "days"),
        (Hours(whole), frac) => gen64(whole, frac, "hours"),
        (Mins(whole), frac) => gen64(whole, frac, "minutes"),
        (Secs(whole), frac) => gen64(whole, frac, "seconds"),
        (Millis(whole), frac) => gen128(whole, frac, "milliseconds"),
        (Micros(whole), frac) => gen128(whole, frac, "microseconds"),
        (Nanos(whole), frac) => gen128(whole, frac, "nanoseconds"),
    }
}

/// Return a pair of (whole part, frac part) from a duration where. The whole
/// part is the largest Unit containing a non-zero value, the frac part is a
/// rational remainder left over.
#[must_use]
#[allow(clippy::as_conversions, clippy::cast_precision_loss)]
pub fn whole_and_frac(d: Duration) -> (Unit, f64) {
    use Unit::*;

    let whole = whole_unit(d);
    (
        whole,
        match whole {
            Days(_) => (d.as_secs() % 86_400) as f64 / 86_400.0,
            Hours(_) => (d.as_secs() % 3_600) as f64 / 3_600.0,
            Mins(_) => (d.as_secs() % 60) as f64 / 60.0,
            Secs(_) => f64::from(d.subsec_millis()) / 1000.0,
            Millis(_) => f64::from(d.subsec_micros()) / 1000.0,
            Micros(_) => f64::from(d.subsec_nanos()) / 1000.0,
            Nanos(_) => 0.0,
        },
    )
}

/// Return the largest Unit which represents the duration. The value is
/// rounded-down, but never zero.
#[must_use]
pub fn whole_unit(d: Duration) -> Unit {
    use Unit::*;

    match d.as_secs() {
        86_400.. => Days(d.as_secs() / 86_400),
        3_600..=86_399 => Hours(d.as_secs() / 3_600),
        60..=3_599 => Mins(d.as_secs() / 60),

        _ => match d.as_micros() {
            1_000_000.. => Secs(d.as_secs()),
            1_000..=999_999 => Millis(d.subsec_millis().into()),

            _ => match d.as_nanos() {
                1_000.. => Micros(d.subsec_micros().into()),

                _ => Nanos(d.subsec_nanos().into()),
            },
        },
    }
}

#[derive(Eq, PartialEq, Clone, Copy, Debug)]
pub enum Unit {
    Days(u64),
    Hours(u64),
    Mins(u64),
    Secs(u64),
    Millis(u128),
    Micros(u128),
    Nanos(u128),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_formats_preserve_single_digit_days_and_epoch_fallback() {
        assert_eq!(rfc2822_from_seconds(-1), "Wed, 31 Dec 1969 23:59:59 +0000");
        assert_eq!(
            rfc2822_from_seconds(i64::MAX),
            "Thu, 1 Jan 1970 00:00:00 +0000"
        );
        assert_eq!(format(UNIX_EPOCH, "%F %T"), "1970-01-01 00:00:00");
    }

    #[test]
    fn admin_time_preserves_fractional_precision_and_offset() {
        for (nanos, fraction) in [
            (0, ""),
            (120_000_000, ".120"),
            (120_000, ".000120"),
            (100, ".000000100"),
        ] {
            assert_eq!(
                format(UNIX_EPOCH + Duration::from_nanos(nanos), "%+"),
                format!("1970-01-01T00:00:00{fraction}+00:00")
            );
        }
    }
}
