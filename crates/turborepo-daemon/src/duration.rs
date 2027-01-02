use std::time::Duration;

/// Parses a Go-style duration such as `300ms`, `1h45m`, or `-1.5h`.
#[inline(never)]
pub fn parse_duration(input: &str) -> Option<Duration> {
    parse_nanos(input).map(|nanos| Duration::from_nanos(nanos as u64))
}

fn parse_nanos(input: &str) -> Option<i64> {
    let mut rest = input;
    let mut negative = false;
    if let Some(value) = rest.strip_prefix('-') {
        negative = true;
        rest = value;
    } else if let Some(value) = rest.strip_prefix('+') {
        rest = value;
    }
    if rest == "0" {
        return Some(0);
    }
    if rest.is_empty() {
        return None;
    }

    let mut total: i64 = 0;
    while !rest.is_empty() {
        let bytes = rest.as_bytes();
        let mut index = 0;
        let mut value: i64 = 0;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            value = value
                .checked_mul(10)?
                .checked_add(i64::from(bytes[index] - b'0'))?;
            index += 1;
        }
        let had_int = index > 0;

        let mut fraction: i64 = 0;
        let mut scale = 1.0_f64;
        let mut had_fraction = false;
        if index < bytes.len() && bytes[index] == b'.' {
            index += 1;
            let fraction_start = index;
            let mut overflow = false;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                if !overflow {
                    match fraction
                        .checked_mul(10)
                        .and_then(|value| value.checked_add(i64::from(bytes[index] - b'0')))
                    {
                        Some(next) => {
                            fraction = next;
                            scale *= 10.0;
                        }
                        None => overflow = true,
                    }
                }
                index += 1;
            }
            had_fraction = index > fraction_start;
        }
        if !had_int && !had_fraction {
            return None;
        }

        let unit_start = index;
        while index < bytes.len() && !bytes[index].is_ascii_digit() && bytes[index] != b'.' {
            index += 1;
        }
        if index == unit_start {
            return None;
        }
        let unit: i64 = match &rest[unit_start..index] {
            "ns" => 1,
            "us" | "µs" | "μs" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60_000_000_000,
            "h" => 3_600_000_000_000,
            _ => return None,
        };
        if value > i64::MAX / unit {
            return None;
        }
        value *= unit;
        if fraction > 0 {
            let fraction_nanos = (fraction as f64 * (unit as f64 / scale)) as i64;
            value = value.checked_add(fraction_nanos)?;
            if value < 0 {
                return None;
            }
        }
        total = total.checked_add(value)?;
        rest = &rest[index..];
    }
    Some(if negative { -total } else { total })
}

/// Formats a duration the way `humantime::format_duration` does, with spaced
/// units such as `2h 37m`.
#[inline(never)]
pub fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    let nanos = duration.subsec_nanos();
    if secs == 0 && nanos == 0 {
        return "0s".to_owned();
    }

    let years = secs / 31_557_600;
    let year_days = secs % 31_557_600;
    let months = year_days / 2_630_016;
    let month_days = year_days % 2_630_016;
    let days = month_days / 86_400;
    let day_secs = month_days % 86_400;
    let hours = day_secs / 3_600;
    let minutes = day_secs % 3_600 / 60;
    let seconds = day_secs % 60;
    let millis = u64::from(nanos / 1_000_000);
    let micros = u64::from(nanos / 1_000 % 1_000);
    let nanosecs = u64::from(nanos % 1_000);

    let mut formatted = String::new();
    let mut started = false;
    push_plural(&mut formatted, &mut started, "year", years);
    push_plural(&mut formatted, &mut started, "month", months);
    push_plural(&mut formatted, &mut started, "day", days);
    push_unit(&mut formatted, &mut started, "h", hours);
    push_unit(&mut formatted, &mut started, "m", minutes);
    push_unit(&mut formatted, &mut started, "s", seconds);
    push_unit(&mut formatted, &mut started, "ms", millis);
    push_unit(&mut formatted, &mut started, "us", micros);
    push_unit(&mut formatted, &mut started, "ns", nanosecs);
    formatted
}

fn push_plural(formatted: &mut String, started: &mut bool, unit: &str, value: u64) {
    if value == 0 {
        return;
    }
    if *started {
        formatted.push(' ');
    }
    formatted.push_str(&value.to_string());
    formatted.push_str(unit);
    if value > 1 {
        formatted.push('s');
    }
    *started = true;
}

fn push_unit(formatted: &mut String, started: &mut bool, unit: &str, value: u64) {
    if value == 0 {
        return;
    }
    if *started {
        formatted.push(' ');
    }
    formatted.push_str(&value.to_string());
    formatted.push_str(unit);
    *started = true;
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{format_duration, parse_duration, parse_nanos};

    #[test]
    fn parses_go_durations() {
        assert_eq!(parse_duration("50ns"), Some(Duration::from_nanos(50)));
        assert_eq!(parse_duration("3ms"), Some(Duration::from_millis(3)));
        assert_eq!(parse_duration("2us"), Some(Duration::from_micros(2)));
        assert_eq!(parse_duration("4s"), Some(Duration::from_secs(4)));
        assert_eq!(parse_duration("1h45m"), Some(Duration::from_secs(6_300)));
        assert_eq!(parse_duration("4h0m0s"), Some(Duration::from_secs(14_400)));
        assert_eq!(parse_duration("1m"), Some(Duration::from_secs(60)));
        assert_eq!(parse_duration(".5s"), Some(Duration::from_millis(500)));
        assert_eq!(parse_duration("1.s"), Some(Duration::from_secs(1)));
        assert_eq!(parse_duration("1.5h"), Some(Duration::from_secs(5_400)));
        assert_eq!(parse_duration("2µs"), Some(Duration::from_micros(2)));
        assert_eq!(parse_duration("2μs"), Some(Duration::from_micros(2)));
        assert_eq!(parse_duration("0"), Some(Duration::ZERO));
        assert_eq!(parse_duration("+0"), Some(Duration::ZERO));
        assert_eq!(parse_duration("-0"), Some(Duration::ZERO));
        assert_eq!(parse_duration("0s"), Some(Duration::ZERO));
        assert_eq!(
            parse_duration("0.12345678901234567890123456789s"),
            Some(Duration::from_nanos(123_456_789))
        );
        assert_eq!(
            parse_duration("9223372036854775807ns"),
            Some(Duration::from_nanos(i64::MAX as u64))
        );
        assert_eq!(
            parse_duration("2562047h47m16.854775807s"),
            Some(Duration::from_nanos(i64::MAX as u64))
        );
    }

    #[test]
    fn rejects_invalid_go_durations() {
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("+"), None);
        assert_eq!(parse_duration("-"), None);
        assert_eq!(parse_duration("."), None);
        assert_eq!(parse_duration(".s"), None);
        assert_eq!(parse_duration("-.s"), None);
        assert_eq!(parse_duration("1"), None);
        assert_eq!(parse_duration("00"), None);
        assert_eq!(parse_duration("1x"), None);
        assert_eq!(parse_duration("1d"), None);
        assert_eq!(parse_duration("invalid"), None);
        assert_eq!(parse_duration("1s "), None);
        assert_eq!(parse_duration(" 1s"), None);
        assert_eq!(parse_duration("1 s"), None);
        assert_eq!(parse_duration("1s2"), None);
        assert_eq!(parse_duration("1.2.3s"), None);
        assert_eq!(parse_duration("1s-2s"), None);
        assert_eq!(parse_duration("1é"), None);
        assert_eq!(parse_duration("1é2s"), None);
        assert_eq!(parse_duration("9223372036854775808ns"), None);
        assert_eq!(parse_duration("9223372036.854775808s"), None);
        assert_eq!(parse_duration("2562047h47m16.854775808s"), None);
        assert_eq!(parse_duration("2562048h"), None);
    }

    #[test]
    fn keeps_signed_value_for_caller_conversion() {
        assert_eq!(parse_nanos("-1.5h"), Some(-5_400_000_000_000));
        assert_eq!(parse_nanos("+1s"), Some(1_000_000_000));
        assert_eq!(
            parse_duration("-1s"),
            Some(Duration::from_nanos((-1_000_000_000_i64) as u64))
        );
    }

    #[test]
    fn formats_durations_like_humantime() {
        assert_eq!(format_duration(Duration::ZERO), "0s");
        assert_eq!(format_duration(Duration::from_nanos(1)), "1ns");
        assert_eq!(format_duration(Duration::from_nanos(999)), "999ns");
        assert_eq!(format_duration(Duration::from_micros(1)), "1us");
        assert_eq!(format_duration(Duration::new(0, 1_500)), "1us 500ns");
        assert_eq!(format_duration(Duration::from_millis(32)), "32ms");
        assert_eq!(
            format_duration(Duration::new(0, 999_999_999)),
            "999ms 999us 999ns"
        );
        assert_eq!(format_duration(Duration::from_secs(59)), "59s");
        assert_eq!(format_duration(Duration::from_secs(60)), "1m");
        assert_eq!(format_duration(Duration::from_secs(9_420)), "2h 37m");
        assert_eq!(
            format_duration(Duration::from_secs(86_400 + 3_600)),
            "1day 1h"
        );
        assert_eq!(format_duration(Duration::from_secs(2 * 86_400)), "2days");
        assert_eq!(format_duration(Duration::from_secs(2_630_016)), "1month");
        assert_eq!(
            format_duration(Duration::from_secs(2 * 2_630_016)),
            "2months"
        );
        assert_eq!(format_duration(Duration::from_secs(31_557_600)), "1year");
        assert_eq!(
            format_duration(Duration::from_secs(2 * 31_557_600)),
            "2years"
        );
        assert_eq!(
            format_duration(Duration::new(
                31_557_600 + 2_630_016 + 86_400 + 3_600 + 60 + 1,
                1_001_001
            )),
            "1year 1month 1day 1h 1m 1s 1ms 1us 1ns"
        );
    }
}
