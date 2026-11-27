use jiff::Timestamp;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub struct Usage {
    pub five_hour_pct: f64,
    pub five_hour_resets_at: Timestamp,
    pub weekly_pct: f64,
    pub weekly_resets_at: Timestamp,
}

// -- Normalization --
fn num(v: &Value, k: &str) -> Option<f64> {
    v.get(k)?.as_f64().filter(|n| n.is_finite())
}

fn ts(sec: f64) -> Option<Timestamp> {
    Timestamp::from_second(sec as i64).ok()
}

fn build(w: &Value, pct: &str, reset: &str, scale: f64) -> Option<Usage> {
    let (f, s) = (w.get("five_hour")?, w.get("seven_day")?);
    Some(Usage {
        five_hour_pct: (num(f, pct)? * scale).round(),
        five_hour_resets_at: ts(num(f, reset)?)?,
        weekly_pct: (num(s, pct)? * scale).round(),
        weekly_resets_at: ts(num(s, reset)?)?,
    })
}

pub fn from_status_payload(rate_limits: &Value) -> Option<Usage> {
    build(rate_limits, "used_percentage", "resets_at", 1.0)
}

pub fn from_rate_limit_event(windows: &Value) -> Option<Usage> {
    build(windows, "utilization", "resetsAt", 100.0)
}

/// Takes the raw env value so tests never touch the process env.
pub fn threshold(raw: Option<&str>) -> u8 {
    match raw {
        Some(v) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => v
            .parse::<u8>()
            .ok()
            .filter(|n| (1..=100).contains(n))
            .unwrap_or(95),
        _ => 95,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn expected() -> Usage {
        Usage {
            five_hour_pct: 18.0,
            five_hour_resets_at: Timestamp::from_second(1795806000).unwrap(),
            weekly_pct: 1.0,
            weekly_resets_at: Timestamp::from_second(1796396400).unwrap(),
        }
    }

    #[test]
    fn from_status_payload_cases() {
        let ok = json!({"five_hour": {"used_percentage": 18, "resets_at": 1795806000},
            "seven_day": {"used_percentage": 1, "resets_at": 1796396400}});
        assert_eq!(from_status_payload(&ok), Some(expected()));
        assert_eq!(from_status_payload(&Value::Null), None);
        let partial = json!({"five_hour": {"used_percentage": 1, "resets_at": 1}});
        assert_eq!(from_status_payload(&partial), None);
    }

    #[test]
    fn from_rate_limit_event_cases() {
        let w = |u: f64| {
            json!({"five_hour": {"utilization": u, "resetsAt": 1795806000},
                "seven_day": {"utilization": 0.01, "resetsAt": 1796396400}})
        };
        assert_eq!(from_rate_limit_event(&w(0.18)), Some(expected()));
        assert_eq!(from_rate_limit_event(&w(0.29)).unwrap().five_hour_pct, 29.0);
        assert_eq!(from_rate_limit_event(&Value::Null), None);
    }

    #[test]
    fn threshold_cases() {
        assert_eq!(threshold(Some("1")), 1);
        for v in [Some("abc"), Some("0"), Some("101"), None] {
            assert_eq!(threshold(v), 95);
        }
    }
}
