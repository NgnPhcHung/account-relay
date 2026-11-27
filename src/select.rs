use crate::state::AccountState;
use jiff::Timestamp;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub struct Pick {
    pub label: String,
    pub wait_until: Option<Timestamp>,
}

// -- Limit rules --
/// Reset times of windows at/over threshold and not yet reset.
fn limiting(a: &AccountState, now: Timestamp, t: u8) -> Vec<Timestamp> {
    [
        (a.five_hour_pct, a.five_hour_resets_at),
        (a.weekly_pct, a.weekly_resets_at),
    ]
    .into_iter()
    .filter_map(|(p, r)| match (p, r) {
        (Some(p), Some(r)) if p >= f64::from(t) && r > now => Some(r),
        _ => None,
    })
    .collect()
}

pub fn is_limited(a: &AccountState, now: Timestamp, t: u8) -> bool {
    !limiting(a, now, t).is_empty()
}

pub fn blocking_reset_at(a: &AccountState, now: Timestamp, t: u8) -> Option<Timestamp> {
    limiting(a, now, t).into_iter().max()
}

// -- Selection --
pub fn pick_account(
    accounts: &BTreeMap<String, AccountState>,
    exclude: Option<&str>,
    now: Timestamp,
    t: u8,
) -> Option<Pick> {
    // BTreeMap iterates sorted, matching the Node `.sort()`
    let valid: Vec<&String> = accounts
        .iter()
        .filter(|(_, a)| a.invalid != Some(true))
        .map(|(l, _)| l)
        .collect();
    let free: Vec<&String> = valid
        .iter()
        .copied()
        .filter(|l| !is_limited(&accounts[*l], now, t) && Some(l.as_str()) != exclude)
        .collect();
    let eff = |l: &String| {
        let a = &accounts[l];
        match a.five_hour_resets_at {
            Some(r) if r <= now => 0.0,
            _ => a.five_hour_pct.unwrap_or(0.0),
        }
    };
    // strict < keeps the first label on ties
    if let Some(best) = free
        .iter()
        .copied()
        .reduce(|b, l| if eff(l) < eff(b) { l } else { b })
    {
        return Some(Pick {
            label: best.clone(),
            wait_until: None,
        });
    }
    // shortcut: an excluded-but-unlimited account (no reset date) is picked with no wait
    let at = |l: &String| blocking_reset_at(&accounts[l], now, t);
    let best = valid
        .iter()
        .copied()
        .reduce(|b, l| if at(l) < at(b) { l } else { b })?;
    Some(Pick {
        label: best.clone(),
        wait_until: at(best),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> Timestamp {
        "2026-11-27T12:00:00Z".parse().unwrap()
    }
    const T: u8 = 95;
    fn h(n: i64) -> Timestamp {
        Timestamp::from_second(now().as_second() + n * 3600).unwrap()
    }
    fn acc(pct: Option<f64>, reset: Option<Timestamp>) -> AccountState {
        AccountState {
            five_hour_pct: pct,
            five_hour_resets_at: reset,
            ..Default::default()
        }
    }
    fn invalid() -> AccountState {
        AccountState {
            invalid: Some(true),
            ..Default::default()
        }
    }
    fn map(v: Vec<(&str, AccountState)>) -> BTreeMap<String, AccountState> {
        v.into_iter().map(|(k, a)| (k.to_string(), a)).collect()
    }

    #[test]
    fn pick_lowest_five_hour_pct() {
        let m = map(vec![
            ("work", acc(Some(50.0), None)),
            ("personal", acc(Some(10.0), None)),
        ]);
        assert_eq!(
            pick_account(&m, None, now(), T),
            Some(Pick {
                label: "personal".into(),
                wait_until: None
            })
        );
    }

    #[test]
    fn limited_skipped() {
        let m = map(vec![
            ("work", acc(Some(96.0), Some(h(2)))),
            ("personal", acc(Some(10.0), None)),
        ]);
        assert_eq!(pick_account(&m, None, now(), T).unwrap().label, "personal");
    }

    #[test]
    fn expired_window_not_limited() {
        let a = AccountState {
            weekly_pct: Some(10.0),
            weekly_resets_at: Some(h(48)),
            ..acc(Some(99.0), Some(h(-1)))
        };
        assert!(!is_limited(&a, now(), T));
    }

    #[test]
    fn weekly_limits() {
        let a = AccountState {
            weekly_pct: Some(95.0),
            weekly_resets_at: Some(h(48)),
            ..acc(Some(10.0), Some(h(2)))
        };
        assert!(is_limited(&a, now(), T));
    }

    #[test]
    fn all_limited_earliest_reset() {
        let personal = AccountState {
            weekly_pct: Some(97.0),
            weekly_resets_at: Some(h(72)),
            ..acc(Some(20.0), Some(h(1)))
        };
        let m = map(vec![
            ("work", acc(Some(96.0), Some(h(2)))),
            ("personal", personal),
        ]);
        assert_eq!(
            pick_account(&m, None, now(), T),
            Some(Pick {
                label: "work".into(),
                wait_until: Some(h(2))
            })
        );
    }

    #[test]
    fn blocking_reset_at_later_window() {
        let a = AccountState {
            weekly_pct: Some(96.0),
            weekly_resets_at: Some(h(48)),
            ..acc(Some(96.0), Some(h(1)))
        };
        assert_eq!(blocking_reset_at(&a, now(), T), Some(h(48)));
    }

    #[test]
    fn exclude() {
        let m = map(vec![
            ("work", acc(Some(10.0), None)),
            ("personal", acc(Some(20.0), None)),
        ]);
        assert_eq!(
            pick_account(&m, Some("work"), now(), T).unwrap().label,
            "personal"
        );
    }

    #[test]
    fn invalid_skipped() {
        let m = map(vec![
            ("work", invalid()),
            ("personal", acc(Some(80.0), None)),
        ]);
        assert_eq!(pick_account(&m, None, now(), T).unwrap().label, "personal");
        let m = map(vec![("work", invalid()), ("personal", invalid())]);
        assert_eq!(pick_account(&m, None, now(), T), None);
        assert_eq!(pick_account(&BTreeMap::new(), None, now(), T), None);
    }

    #[test]
    fn tie_first_label() {
        let m = map(vec![
            ("work", acc(None, None)),
            ("personal", acc(None, None)),
        ]);
        assert_eq!(pick_account(&m, None, now(), T).unwrap().label, "personal");
    }
}
