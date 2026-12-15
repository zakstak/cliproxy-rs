//! Number, time and word formatting for the dashboard. Times are the server's local
//! clock, as in the server log; the dashboard says so where it matters.

use chrono::{Local, TimeZone};

/// Milliseconds since the Unix epoch, now.
pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// An RFC 3339 time in milliseconds; `None` when it does not parse.
pub(crate) fn parse_time(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text.trim())
        .ok()
        .map(|t| t.timestamp_millis())
        .filter(|t| *t > 0)
}

/// 1,234,567.
pub(crate) fn num(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if n < 0 {
        out.push('-');
    }
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// 1,234 below ten thousand; 48.2K and 1.3M above.
pub(crate) fn compact(n: i64) -> String {
    if n.abs() < 10_000 {
        return num(n);
    }
    let (value, unit) = if n.abs() >= 1_000_000_000 {
        (n as f64 / 1e9, "B")
    } else if n.abs() >= 1_000_000 {
        (n as f64 / 1e6, "M")
    } else {
        (n as f64 / 1e3, "K")
    };
    let text = format!("{value:.1}");
    format!("{}{unit}", text.strip_suffix(".0").unwrap_or(&text))
}

/// 840 ms, 2.35 s, 12.4 s.
pub(crate) fn duration(ms: i64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else if ms < 10_000 {
        format!("{:.2} s", ms as f64 / 1000.0)
    } else {
        format!("{:.1} s", ms as f64 / 1000.0)
    }
}

/// A share as a whole percentage; "—" when there is nothing to take a share of.
pub(crate) fn percent(part: i64, whole: i64) -> String {
    if whole > 0 {
        format!("{}%", ((part as f64 / whole as f64) * 100.0).round() as i64)
    } else {
        "—".into()
    }
}

pub(crate) fn plural(n: i64, one: &str, many: &str) -> String {
    format!("{} {}", num(n), if n == 1 { one } else { many })
}

/// `plural` with the regular `s` plural.
pub(crate) fn plural_s(n: i64, one: &str) -> String {
    plural(n, one, &format!("{one}s"))
}

fn local(ms: i64) -> chrono::DateTime<Local> {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .unwrap_or_else(|| Local.timestamp_millis_opt(0).unwrap())
}

/// 14:02:11, on the 24-hour clock the server log uses.
pub(crate) fn time(ms: i64, seconds: bool) -> String {
    local(ms).format(if seconds { "%H:%M:%S" } else { "%H:%M" }).to_string()
}

/// A time today as 14:02; another day as Tue 14:02.
pub(crate) fn when(ms: i64, now: i64) -> String {
    let (t, n) = (local(ms), local(now));
    if t.date_naive() == n.date_naive() {
        t.format("%H:%M").to_string()
    } else {
        t.format("%a %H:%M").to_string()
    }
}

/// Durations like 45s, 4m, 2h 5m, 3d.
pub(crate) fn span(ms: i64) -> String {
    let s = (ms.max(0) as f64 / 1000.0).round() as i64;
    if s < 60 {
        return format!("{s}s");
    }
    let m = (s as f64 / 60.0).round() as i64;
    if m < 60 {
        return format!("{m}m");
    }
    let h = m / 60;
    if h < 48 {
        return if m % 60 > 0 {
            format!("{h}h {}m", m % 60)
        } else {
            format!("{h}h")
        };
    }
    format!("{}d", (h as f64 / 24.0).round() as i64)
}

/// How long ago `t` was, as `elapsed` words it; empty when unknown.
pub(crate) fn ago(t: i64, now: i64) -> String {
    if t <= 0 { String::new() } else { elapsed(now - t) }
}

/// How long ago, in the one style relative times use everywhere: "just now",
/// "10 min ago", "3 h ago", "2 days ago".
pub(crate) fn elapsed(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    if s < 45 {
        "just now".into()
    } else if s < 90 * 60 {
        format!("{} min ago", ((s as f64) / 60.0).round().max(1.0) as i64)
    } else if s < 48 * 3600 {
        format!("{} h ago", ((s as f64) / 3600.0).round() as i64)
    } else {
        format!("{} days ago", ((s as f64) / 86_400.0).round() as i64)
    }
}

/// A Go duration from the access log in the dashboard's words ("2 ms", "1.25 s"); the
/// text as it is when it does not parse.
pub(crate) fn go_duration(text: &str) -> String {
    match go_duration_ms(text) {
        Some(ms) if ms > 0.0 && ms < 1.0 => "under 1 ms".into(),
        Some(ms) => duration(ms.round() as i64),
        None => text.to_owned(),
    }
}

/// A Go duration as the access log prints it (`512µs`, `6ms`, `1.25s`, `2m3s`), in
/// milliseconds; `None` when it does not parse.
pub(crate) fn go_duration_ms(text: &str) -> Option<f64> {
    let mut total = 0.0;
    let mut rest = text.trim();
    if rest.is_empty() {
        return None;
    }
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let value: f64 = rest[..digits].parse().ok()?;
        rest = &rest[digits..];
        let (unit, len) = [
            ("ms", 2),
            ("µs", "µs".len()),
            ("us", 2),
            ("ns", 2),
            ("h", 1),
            ("m", 1),
            ("s", 1),
        ]
        .into_iter()
        .find(|(u, _)| rest.starts_with(u))?;
        total += value
            * match unit {
                "h" => 3_600_000.0,
                "m" => 60_000.0,
                "s" => 1000.0,
                "ms" => 1.0,
                "µs" | "us" => 0.001,
                _ => 0.000_001,
            };
        rest = &rest[len..];
    }
    Some(total)
}

/// Pretty JSON when the text is JSON; the text unchanged otherwise.
pub(crate) fn pretty(text: &str) -> String {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| serde_json::to_string_pretty(&v).ok())
        .unwrap_or_else(|| text.to_owned())
}

/// A key shortened for display: `sk-…dd29`. Never the whole key.
pub(crate) fn mask(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() > 10 {
        let head: String = chars[..3].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        // Word joiners keep the masked key on one line wherever it is shown.
        let head = head.replace('-', "-\u{2060}");
        let join = if head.ends_with('\u{2060}') { "" } else { "\u{2060}" };
        format!("{head}{join}…\u{2060}{tail}")
    } else {
        "••••".into()
    }
}

/// A round number at or above `n`: 1, 2 or 5 times a power of ten.
pub(crate) fn nice_max(n: i64) -> i64 {
    if n <= 0 {
        return 1;
    }
    let step = 10i64.pow((n as f64).log10().floor() as u32);
    [1, 2, 5, 10].iter().map(|m| m * step).find(|v| *v >= n).unwrap_or(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_match_the_dashboard_vocabulary() {
        assert_eq!(num(1_234_567), "1,234,567");
        assert_eq!(num(-12), "-12");
        assert_eq!(compact(9_999), "9,999");
        assert_eq!(compact(48_200), "48.2K");
        assert_eq!(compact(1_000_000), "1M");
        assert_eq!(duration(840), "840 ms");
        assert_eq!(duration(2_345), "2.35 s");
        assert_eq!(percent(1, 3), "33%");
        assert_eq!(percent(1, 0), "—");
        assert_eq!(span(45_000), "45s");
        assert_eq!(span(125 * 60_000), "2h 5m");
        assert_eq!(span(72 * 3_600_000), "3d");
        assert_eq!(mask("sk-1234567890abcd"), "sk-\u{2060}…\u{2060}abcd");
        assert_eq!(elapsed(30_000), "just now");
        assert_eq!(elapsed(10 * 60_000), "10 min ago");
        assert_eq!(elapsed(3 * 3_600_000), "3 h ago");
        assert_eq!(elapsed(72 * 3_600_000), "3 days ago");
        assert_eq!(go_duration_ms("6ms"), Some(6.0));
        assert_eq!(go_duration_ms("1.5s"), Some(1500.0));
        assert_eq!(go_duration_ms("2m3s"), Some(123_000.0));
        assert_eq!(go_duration_ms("512µs"), Some(0.512));
        assert_eq!(go_duration_ms("0s"), Some(0.0));
        assert_eq!(go_duration_ms("fast"), None);
        assert_eq!(go_duration("2.1ms"), "2 ms");
        assert_eq!(go_duration("512µs"), "under 1 ms");
        assert_eq!(go_duration("fast"), "fast");
        assert_eq!(mask("short"), "••••");
        assert_eq!(nice_max(37), 50);
        assert_eq!(plural_s(1, "request"), "1 request");
    }
}
