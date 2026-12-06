use crate::keychain::{Token, assert_label};
use crate::select::{is_limited, pick_account};
use crate::state::{AccountState, read_state, update_state};
use crate::warmup::WarmupResult;
use jiff::Timestamp;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Warms up one account and saves the result; `true` = use it.
pub fn try_account(
    state_dir: &Path,
    label: &str,
    t: u8,
    now: Timestamp,
    read_token: &dyn Fn(&str) -> io::Result<Option<Token>>,
    warm_up: &dyn Fn(&Token) -> WarmupResult,
) -> io::Result<bool> {
    let Some(token) = read_token(label)? else {
        mark_invalid(state_dir, label)?;
        return Ok(false);
    };
    match warm_up(&token) {
        WarmupResult::Unauthorized => {
            mark_invalid(state_dir, label)?;
            Ok(false)
        }
        WarmupResult::Ok(u) => {
            let fresh = AccountState {
                five_hour_pct: Some(u.five_hour_pct),
                five_hour_resets_at: Some(u.five_hour_resets_at),
                weekly_pct: Some(u.weekly_pct),
                weekly_resets_at: Some(u.weekly_resets_at),
                ..Default::default()
            };
            update_state(state_dir, |s| {
                let a = s.accounts.entry(label.to_string()).or_default();
                *a = AccountState {
                    last_used_at: a.last_used_at,
                    invalid: a.invalid,
                    ..fresh.clone()
                };
            })?;
            Ok(!is_limited(&fresh, now, t))
        }
        // no usage (network, timeout) is not proof of a limit, so the account is used as picked
        WarmupResult::NoUsage => Ok(true),
    }
}

fn mark_invalid(state_dir: &Path, label: &str) -> io::Result<()> {
    update_state(state_dir, |s| {
        s.accounts.entry(label.to_string()).or_default().invalid = Some(true)
    })
    .map(drop)
}

// -- Helper mode --
const REFRESH_EVERY_SECS: i64 = 5 * 60;
const LOCK_STALE: Duration = Duration::from_secs(3 * 60);
const NO_VALID_ACCOUNT: &str = "no valid account; run: account-relay add <label>";

#[derive(Debug, Clone, PartialEq)]
pub enum Refresh {
    Active,
    Switch,
    Label(String),
}

pub struct Deps<'a> {
    pub read_token: &'a dyn Fn(&str) -> io::Result<Option<Token>>,
    pub warm_up: &'a dyn Fn(&Token) -> WarmupResult,
    pub spawn_refresh: &'a dyn Fn(&Refresh),
    pub now: Timestamp,
}

fn is_due(a: Option<&AccountState>, now: Timestamp) -> bool {
    a.and_then(|a| a.last_used_at)
        .is_none_or(|at| now.as_second() - at.as_second() > REFRESH_EVERY_SECS)
}

/// The apiKeyHelper: returns a token at once; usage is refreshed by a detached `refresh`.
pub fn key(state_dir: &Path, relay_label: Option<&str>, t: u8, deps: &Deps) -> io::Result<Token> {
    let mut state = read_state(state_dir)?;
    // the launcher owns its account and its switch, so `active` is left alone
    if let Some(label) = relay_label {
        let token = (deps.read_token)(label)?.ok_or_else(|| {
            io::Error::other(format!(
                "no token for {label}; run: account-relay add {label}"
            ))
        })?;
        if is_due(state.accounts.get(label), deps.now) {
            (deps.spawn_refresh)(&Refresh::Label(label.to_string()));
        }
        return Ok(token);
    }
    loop {
        let saved = state.active.clone().filter(|l| {
            state
                .accounts
                .get(l)
                .is_some_and(|a| a.invalid != Some(true))
        });
        let label = saved
            .or_else(|| pick_account(&state.accounts, None, deps.now, t).map(|p| p.label))
            .ok_or_else(|| io::Error::other(NO_VALID_ACCOUNT))?;
        // a marked account drops out of the next pick, so this loop ends
        let Some(token) = (deps.read_token)(&label)? else {
            state = update_state(state_dir, |s| {
                s.accounts.entry(label.clone()).or_default().invalid = Some(true)
            })?;
            continue;
        };
        if state.active.as_deref() != Some(label.as_str()) {
            update_state(state_dir, |s| s.active = Some(label.clone()))?;
        }
        if is_due(state.accounts.get(&label), deps.now) {
            (deps.spawn_refresh)(&Refresh::Active);
        }
        return Ok(token);
    }
}

/// Detached warm-up and switch; one at a time across all sessions.
pub fn refresh(state_dir: &Path, what: &Refresh, t: u8, deps: &Deps) -> io::Result<()> {
    let Some(_lock) = take_lock(state_dir)? else {
        return Ok(());
    };
    match what {
        Refresh::Active => {
            let Some(active) = read_state(state_dir)?.active else {
                return Ok(());
            };
            if !warm_up_and_stamp(state_dir, &active, t, deps)? {
                switch(state_dir, t, deps)?;
            }
            Ok(())
        }
        // `limited` marked active 100%; a warm-up could overwrite that with stale usage
        Refresh::Switch => switch(state_dir, t, deps),
        Refresh::Label(label) => warm_up_and_stamp(state_dir, label, t, deps).map(drop),
    }
}

// stamped also on no usage, so a network failure does not spawn a refresh at every `key`
fn warm_up_and_stamp(state_dir: &Path, label: &str, t: u8, deps: &Deps) -> io::Result<bool> {
    let ok = try_account(state_dir, label, t, deps.now, deps.read_token, deps.warm_up)?;
    update_state(state_dir, |s| {
        s.accounts
            .entry(label.to_string())
            .or_default()
            .last_used_at = Some(deps.now)
    })?;
    Ok(ok)
}

fn switch(state_dir: &Path, t: u8, deps: &Deps) -> io::Result<()> {
    loop {
        let state = read_state(state_dir)?;
        let Some(active) = state.active else {
            return Ok(());
        };
        let Some(pick) = pick_account(&state.accounts, Some(&active), deps.now, t) else {
            return Ok(());
        };
        // pick_account falls back to the excluded account; warming it here would undo `limited`
        if pick.label == active {
            return Ok(());
        }
        // all limited: a helper cannot wait, so the nearest reset is used as is
        if pick.wait_until.is_some() {
            return update_state(state_dir, |s| s.active = Some(pick.label)).map(drop);
        }
        if try_account(
            state_dir,
            &pick.label,
            t,
            deps.now,
            deps.read_token,
            deps.warm_up,
        )? {
            // just warmed up, so the next `key` need not spawn another refresh
            return update_state(state_dir, |s| {
                s.accounts
                    .entry(pick.label.clone())
                    .or_default()
                    .last_used_at = Some(deps.now);
                s.active = Some(pick.label);
            })
            .map(drop);
        }
    }
}

/// Sets the active account's 5h usage to at least 100% and spawns a switch.
pub fn limited(state_dir: &Path, deps: &Deps) -> io::Result<()> {
    let Some(active) = read_state(state_dir)?.active else {
        return Ok(());
    };
    update_state(state_dir, |s| {
        let a = s.accounts.entry(active).or_default();
        a.five_hour_pct = Some(a.five_hour_pct.unwrap_or(0.0).max(100.0));
    })?;
    (deps.spawn_refresh)(&Refresh::Switch);
    Ok(())
}

// -- Refresh lock --
struct RefreshLock(PathBuf);

impl Drop for RefreshLock {
    fn drop(&mut self) {
        // NotFound or a failed remove only delays the next refresh until the lock is stale
        let _ = fs::remove_file(&self.0);
    }
}

fn create_lock(path: &Path) -> io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map(drop)
}

// shortcut: two refreshes that find the same stale lock can both take it, and a refresh that
// runs past LOCK_STALE can remove a newer lock; both need a crash or a 3+ min run, use flock if seen
fn take_lock(state_dir: &Path) -> io::Result<Option<RefreshLock>> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state_dir)?;
    let path = state_dir.join("refresh.lock");
    match create_lock(&path) {
        Ok(()) => return Ok(Some(RefreshLock(path))),
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        Err(_) => {}
    }
    let modified = match fs::metadata(&path) {
        Ok(m) => Some(m.modified()?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    // an mtime in the future counts as fresh
    let is_fresh = modified.is_some_and(|m| m.elapsed().unwrap_or_default() < LOCK_STALE);
    if is_fresh {
        return Ok(None);
    }
    match fs::remove_file(&path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    match create_lock(&path) {
        Ok(()) => Ok(Some(RefreshLock(path))),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(None),
        Err(e) => Err(e),
    }
}

// -- CLI args --
pub fn refresh_args(r: &Refresh) -> Vec<String> {
    match r {
        Refresh::Active => vec![],
        Refresh::Switch => vec!["--switch".into()],
        Refresh::Label(l) => vec!["--label".into(), l.clone()],
    }
}

pub fn parse_refresh_args(args: &[String]) -> Option<Refresh> {
    match args {
        [] => Some(Refresh::Active),
        [s] if s == "--switch" => Some(Refresh::Switch),
        [f, l] if f == "--label" && assert_label(l).is_ok() => Some(Refresh::Label(l.clone())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{State, write_state};
    use crate::usage::Usage;
    use std::cell::{Cell, RefCell};
    use std::fs::File;
    use std::time::SystemTime;

    fn token() -> Token {
        Token::parse(&format!("sk-ant-oat01-{}", "a".repeat(90))).unwrap()
    }

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn now() -> Timestamp {
        ts("2026-01-01T00:00:00Z")
    }

    fn usage(five: f64) -> Usage {
        Usage {
            five_hour_pct: five,
            five_hour_resets_at: ts("2026-01-01T03:00:00Z"),
            weekly_pct: 10.0,
            weekly_resets_at: ts("2026-01-05T00:00:00Z"),
        }
    }

    fn seed(dir: &Path) {
        let mut s = State {
            version: 1,
            active: None,
            accounts: Default::default(),
        };
        s.accounts.insert(
            "work".into(),
            AccountState {
                last_used_at: Some(ts("2025-12-31T00:00:00Z")),
                ..Default::default()
            },
        );
        write_state(dir, &s).unwrap();
    }

    fn run(dir: &Path, warm: WarmupResult, t: u8) -> bool {
        try_account(dir, "work", t, now(), &|_| Ok(Some(token())), &|_| {
            warm.clone()
        })
        .unwrap()
    }

    #[test]
    fn try_account_unauthorized_marks_invalid_and_is_false() {
        let d = tempfile::tempdir().unwrap();
        seed(d.path());
        assert!(!run(d.path(), WarmupResult::Unauthorized, 95));
        let s = read_state(d.path()).unwrap();
        assert_eq!(s.accounts["work"].invalid, Some(true));
    }

    #[test]
    fn try_account_missing_token_marks_invalid_and_is_false() {
        let d = tempfile::tempdir().unwrap();
        seed(d.path());
        let called = Cell::new(false);
        let ok = try_account(d.path(), "work", 95, now(), &|_| Ok(None), &|_| {
            called.set(true);
            WarmupResult::NoUsage
        })
        .unwrap();
        assert!(!ok);
        assert!(!called.get());
        let s = read_state(d.path()).unwrap();
        assert_eq!(s.accounts["work"].invalid, Some(true));
    }

    #[test]
    fn try_account_usage_below_threshold_is_saved_and_true() {
        let d = tempfile::tempdir().unwrap();
        seed(d.path());
        assert!(run(d.path(), WarmupResult::Ok(usage(40.0)), 95));
        let a = &read_state(d.path()).unwrap().accounts["work"];
        assert_eq!(a.five_hour_pct, Some(40.0));
        assert_eq!(a.last_used_at, Some(ts("2025-12-31T00:00:00Z")));
    }

    #[test]
    fn try_account_usage_at_threshold_is_saved_and_false() {
        let d = tempfile::tempdir().unwrap();
        seed(d.path());
        assert!(!run(d.path(), WarmupResult::Ok(usage(96.0)), 95));
        let a = &read_state(d.path()).unwrap().accounts["work"];
        assert_eq!(a.five_hour_pct, Some(96.0));
    }

    #[test]
    fn try_account_no_usage_is_true_and_state_unchanged() {
        let d = tempfile::tempdir().unwrap();
        seed(d.path());
        let before = std::fs::read(d.path().join("state.json")).unwrap();
        assert!(run(d.path(), WarmupResult::NoUsage, 95));
        assert_eq!(before, std::fs::read(d.path().join("state.json")).unwrap());
    }

    #[test]
    fn try_account_keychain_error_is_err_and_state_unchanged() {
        let d = tempfile::tempdir().unwrap();
        seed(d.path());
        let before = std::fs::read(d.path().join("state.json")).unwrap();
        let r = try_account(
            d.path(),
            "work",
            95,
            now(),
            &|_| Err(io::Error::other("keychain")),
            &|_| WarmupResult::NoUsage,
        );
        assert!(r.is_err());
        assert_eq!(before, std::fs::read(d.path().join("state.json")).unwrap());
    }

    // -- Helper mode --
    fn fake_token(label: &str) -> io::Result<Option<Token>> {
        let c = match label {
            "work" => "a",
            "personal" => "b",
            _ => return Ok(None),
        };
        Ok(Token::parse(&format!("sk-ant-oat01-{}", c.repeat(90))))
    }

    fn is_work(t: &Token) -> bool {
        t.expose().ends_with('a')
    }

    fn mins(n: i64) -> Timestamp {
        Timestamp::from_second(now().as_second() + n * 60).unwrap()
    }

    fn acc(five: f64, last_used: Option<Timestamp>) -> AccountState {
        AccountState {
            five_hour_pct: Some(five),
            five_hour_resets_at: Some(mins(120)),
            last_used_at: last_used,
            ..Default::default()
        }
    }

    fn write(dir: &Path, active: Option<&str>, accounts: Vec<(&str, AccountState)>) {
        let s = State {
            version: 1,
            active: active.map(Into::into),
            accounts: accounts
                .into_iter()
                .map(|(l, a)| (l.to_string(), a))
                .collect(),
        };
        write_state(dir, &s).unwrap();
    }

    fn state_bytes(dir: &Path) -> Vec<u8> {
        std::fs::read(dir.join("state.json")).unwrap()
    }

    fn by_account(work: WarmupResult, personal: WarmupResult) -> impl Fn(&Token) -> WarmupResult {
        move |t| {
            if is_work(t) {
                work.clone()
            } else {
                personal.clone()
            }
        }
    }

    /// Runs `f` with fake deps; returns its result, the spawned refreshes and the warm-up count.
    fn with_deps<R>(
        read_token: &dyn Fn(&str) -> io::Result<Option<Token>>,
        warm: &dyn Fn(&Token) -> WarmupResult,
        f: impl FnOnce(&Deps) -> R,
    ) -> (R, Vec<Refresh>, u32) {
        let spawned = RefCell::new(Vec::new());
        let warm_ups = Cell::new(0);
        let warm_up = |t: &Token| {
            warm_ups.set(warm_ups.get() + 1);
            warm(t)
        };
        let spawn = |r: &Refresh| spawned.borrow_mut().push(r.clone());
        let deps = Deps {
            read_token,
            warm_up: &warm_up,
            spawn_refresh: &spawn,
            now: now(),
        };
        let r = f(&deps);
        (r, spawned.into_inner(), warm_ups.get())
    }

    fn no_warm_up(_: &Token) -> WarmupResult {
        WarmupResult::NoUsage
    }

    fn run_key(dir: &Path, relay_label: Option<&str>) -> (io::Result<Token>, Vec<Refresh>) {
        let (r, spawned, warm_ups) =
            with_deps(&fake_token, &no_warm_up, |d| key(dir, relay_label, 95, d));
        assert_eq!(warm_ups, 0, "key must never warm up inline");
        (r, spawned)
    }

    fn run_refresh(
        dir: &Path,
        what: Refresh,
        warm: &dyn Fn(&Token) -> WarmupResult,
    ) -> (io::Result<()>, Vec<Refresh>, u32) {
        with_deps(&fake_token, warm, |d| refresh(dir, &what, 95, d))
    }

    #[test]
    fn key_returns_active_token_and_spawns_nothing_when_fresh() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            Some("work"),
            vec![("work", acc(10.0, Some(mins(-1))))],
        );
        let (r, spawned) = run_key(d.path(), None);
        assert!(is_work(&r.unwrap()));
        assert!(spawned.is_empty());
    }

    #[test]
    fn key_spawns_active_refresh_when_usage_is_older_than_5_min() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            Some("work"),
            vec![("work", acc(10.0, Some(mins(-6))))],
        );
        let (r, spawned) = run_key(d.path(), None);
        assert!(is_work(&r.unwrap()));
        assert_eq!(spawned, vec![Refresh::Active]);
    }

    #[test]
    fn key_with_relay_label_returns_that_token_and_spawns_label_refresh() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            Some("work"),
            vec![
                ("work", acc(10.0, Some(mins(-1)))),
                ("personal", acc(10.0, None)),
            ],
        );
        let (r, spawned) = run_key(d.path(), Some("personal"));
        assert!(!is_work(&r.unwrap()));
        assert_eq!(spawned, vec![Refresh::Label("personal".into())]);
        assert_eq!(
            read_state(d.path()).unwrap().active.as_deref(),
            Some("work")
        );
    }

    #[test]
    fn key_with_no_active_picks_the_lowest_usage_and_saves_it() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            None,
            vec![("work", acc(50.0, None)), ("personal", acc(10.0, None))],
        );
        let (r, spawned) = run_key(d.path(), None);
        assert!(!is_work(&r.unwrap()));
        assert_eq!(spawned, vec![Refresh::Active]);
        assert_eq!(
            read_state(d.path()).unwrap().active.as_deref(),
            Some("personal")
        );
    }

    #[test]
    fn key_with_a_missing_token_marks_invalid_and_uses_the_next() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            Some("old"),
            vec![
                ("old", acc(10.0, None)),
                ("work", acc(50.0, Some(mins(-1)))),
            ],
        );
        let (r, _) = run_key(d.path(), None);
        assert!(is_work(&r.unwrap()));
        let s = read_state(d.path()).unwrap();
        assert_eq!(s.accounts["old"].invalid, Some(true));
        assert_eq!(s.active.as_deref(), Some("work"));
    }

    #[test]
    fn key_with_no_valid_account_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), Some("old"), vec![("old", acc(10.0, None))]);
        let (r, spawned) = run_key(d.path(), None);
        let e = r.unwrap_err();
        assert_eq!(
            e.to_string(),
            "no valid account; run: account-relay add <label>"
        );
        assert!(spawned.is_empty());
    }

    #[test]
    fn key_keychain_error_is_an_error_and_state_file_is_unchanged() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            Some("work"),
            vec![("work", acc(10.0, Some(mins(-6))))],
        );
        let before = state_bytes(d.path());
        let (r, spawned, _) =
            with_deps(&|_| Err(io::Error::other("keychain")), &no_warm_up, |dp| {
                key(d.path(), None, 95, dp)
            });
        assert!(r.is_err());
        assert!(spawned.is_empty());
        assert_eq!(before, state_bytes(d.path()));
    }

    #[test]
    fn refresh_active_below_threshold_saves_usage_and_stamps() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            Some("work"),
            vec![("work", acc(10.0, Some(mins(-10))))],
        );
        let (r, _, warm_ups) = run_refresh(d.path(), Refresh::Active, &|_| {
            WarmupResult::Ok(usage(40.0))
        });
        r.unwrap();
        assert_eq!(warm_ups, 1);
        let s = read_state(d.path()).unwrap();
        assert_eq!(s.active.as_deref(), Some("work"));
        assert_eq!(s.accounts["work"].five_hour_pct, Some(40.0));
        assert_eq!(s.accounts["work"].last_used_at, Some(now()));
    }

    #[test]
    fn refresh_active_at_threshold_switches_to_the_free_account() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            Some("work"),
            vec![
                ("work", acc(10.0, Some(mins(-10)))),
                ("personal", acc(10.0, None)),
            ],
        );
        let warm = by_account(WarmupResult::Ok(usage(96.0)), WarmupResult::Ok(usage(20.0)));
        let (r, _, warm_ups) = run_refresh(d.path(), Refresh::Active, &warm);
        r.unwrap();
        assert_eq!(warm_ups, 2);
        let s = read_state(d.path()).unwrap();
        assert_eq!(s.active.as_deref(), Some("personal"));
        assert_eq!(s.accounts["work"].five_hour_pct, Some(96.0));
        assert_eq!(s.accounts["personal"].five_hour_pct, Some(20.0));
    }

    #[test]
    fn refresh_active_unauthorized_marks_invalid_and_switches() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            Some("work"),
            vec![
                ("work", acc(10.0, Some(mins(-10)))),
                ("personal", acc(10.0, None)),
            ],
        );
        let warm = by_account(WarmupResult::Unauthorized, WarmupResult::Ok(usage(20.0)));
        let (r, _, _) = run_refresh(d.path(), Refresh::Active, &warm);
        r.unwrap();
        let s = read_state(d.path()).unwrap();
        assert_eq!(s.accounts["work"].invalid, Some(true));
        assert_eq!(s.active.as_deref(), Some("personal"));
    }

    #[test]
    fn refresh_all_limited_sets_nearest_reset_without_warming_it() {
        let d = tempfile::tempdir().unwrap();
        let personal = AccountState {
            five_hour_resets_at: Some(mins(60)),
            ..acc(97.0, None)
        };
        write(
            d.path(),
            Some("work"),
            vec![("work", acc(10.0, Some(mins(-10)))), ("personal", personal)],
        );
        // work resets at 03:00, personal at 01:00
        let (r, _, warm_ups) = run_refresh(d.path(), Refresh::Active, &|_| {
            WarmupResult::Ok(usage(96.0))
        });
        r.unwrap();
        assert_eq!(warm_ups, 1);
        assert_eq!(
            read_state(d.path()).unwrap().active.as_deref(),
            Some("personal")
        );
    }

    #[test]
    fn refresh_no_usage_stamps_and_keeps_active() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            Some("work"),
            vec![
                ("work", acc(10.0, Some(mins(-10)))),
                ("personal", acc(5.0, None)),
            ],
        );
        let (r, _, _) = run_refresh(d.path(), Refresh::Active, &no_warm_up);
        r.unwrap();
        let s = read_state(d.path()).unwrap();
        assert_eq!(s.active.as_deref(), Some("work"));
        assert_eq!(s.accounts["work"].last_used_at, Some(now()));
        assert_eq!(s.accounts["work"].five_hour_pct, Some(10.0));
    }

    #[test]
    fn refresh_label_saves_that_label_and_never_changes_active() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            Some("work"),
            vec![
                ("work", acc(10.0, Some(mins(-10)))),
                ("personal", acc(10.0, None)),
            ],
        );
        let warm = by_account(WarmupResult::Ok(usage(20.0)), WarmupResult::Ok(usage(99.0)));
        let (r, _, warm_ups) = run_refresh(d.path(), Refresh::Label("personal".into()), &warm);
        r.unwrap();
        assert_eq!(warm_ups, 1);
        let s = read_state(d.path()).unwrap();
        assert_eq!(s.active.as_deref(), Some("work"));
        assert_eq!(s.accounts["personal"].five_hour_pct, Some(99.0));
        assert_eq!(s.accounts["personal"].last_used_at, Some(now()));
        assert_eq!(s.accounts["work"].last_used_at, Some(mins(-10)));
    }

    #[test]
    fn refresh_switch_does_not_warm_up_active() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            Some("work"),
            vec![("work", acc(100.0, None)), ("personal", acc(10.0, None))],
        );
        let warm = by_account(WarmupResult::Ok(usage(20.0)), WarmupResult::Ok(usage(30.0)));
        let (r, _, warm_ups) = run_refresh(d.path(), Refresh::Switch, &warm);
        r.unwrap();
        assert_eq!(warm_ups, 1);
        let s = read_state(d.path()).unwrap();
        assert_eq!(s.active.as_deref(), Some("personal"));
        assert_eq!(s.accounts["work"].five_hour_pct, Some(100.0));
    }

    #[test]
    fn refresh_switch_stamps_the_new_active() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            Some("work"),
            vec![("work", acc(100.0, None)), ("personal", acc(10.0, None))],
        );
        let (r, _, _) = run_refresh(d.path(), Refresh::Switch, &|_| {
            WarmupResult::Ok(usage(30.0))
        });
        r.unwrap();
        let s = read_state(d.path()).unwrap();
        assert_eq!(s.active.as_deref(), Some("personal"));
        assert_eq!(s.accounts["personal"].last_used_at, Some(now()));
    }

    #[test]
    fn refresh_switch_keeps_active_when_it_is_the_only_valid_account() {
        let d = tempfile::tempdir().unwrap();
        let personal = AccountState {
            invalid: Some(true),
            ..acc(10.0, None)
        };
        // 100% with a past reset is not limited, so pick_account falls back to the excluded active
        let work = AccountState {
            five_hour_resets_at: Some(mins(-1)),
            ..acc(100.0, None)
        };
        write(
            d.path(),
            Some("work"),
            vec![("work", work), ("personal", personal)],
        );
        let before = state_bytes(d.path());
        let (r, _, warm_ups) = run_refresh(d.path(), Refresh::Switch, &no_warm_up);
        r.unwrap();
        assert_eq!(warm_ups, 0);
        assert_eq!(before, state_bytes(d.path()));
    }

    #[test]
    fn refresh_with_a_fresh_lock_does_nothing() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            Some("work"),
            vec![("work", acc(10.0, Some(mins(-10))))],
        );
        let lock = d.path().join("refresh.lock");
        File::create(&lock).unwrap();
        let before = state_bytes(d.path());
        let (r, _, warm_ups) = run_refresh(d.path(), Refresh::Active, &no_warm_up);
        r.unwrap();
        assert_eq!(warm_ups, 0);
        assert_eq!(before, state_bytes(d.path()));
        assert!(lock.exists());
    }

    #[test]
    fn refresh_takes_over_a_lock_older_than_3_min() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            Some("work"),
            vec![("work", acc(10.0, Some(mins(-10))))],
        );
        let lock = d.path().join("refresh.lock");
        File::create(&lock)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(4 * 60))
            .unwrap();
        let (r, _, warm_ups) = run_refresh(d.path(), Refresh::Active, &no_warm_up);
        r.unwrap();
        assert_eq!(warm_ups, 1);
        assert!(!lock.exists());
    }

    #[test]
    fn refresh_removes_the_lock_when_done() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("account-relay");
        write(
            &dir,
            Some("work"),
            vec![("work", acc(10.0, Some(mins(-10))))],
        );
        let (r, _, warm_ups) = run_refresh(&dir, Refresh::Active, &no_warm_up);
        r.unwrap();
        assert_eq!(warm_ups, 1);
        assert!(!dir.join("refresh.lock").exists());
    }

    #[test]
    fn refresh_removes_the_lock_on_a_keychain_error() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            Some("work"),
            vec![("work", acc(10.0, Some(mins(-10))))],
        );
        let (r, _, _) = with_deps(&|_| Err(io::Error::other("keychain")), &no_warm_up, |dp| {
            refresh(d.path(), &Refresh::Active, 95, dp)
        });
        assert!(r.is_err());
        assert!(!d.path().join("refresh.lock").exists());
    }

    #[test]
    fn refresh_with_no_state_dir_creates_it_and_leaves_no_lock() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("account-relay");
        let (r, _, warm_ups) = run_refresh(&dir, Refresh::Switch, &no_warm_up);
        r.unwrap();
        assert_eq!(warm_ups, 0);
        assert!(dir.is_dir());
        assert!(!dir.join("refresh.lock").exists());
    }

    #[test]
    fn limited_sets_active_5h_to_100_and_spawns_switch() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), Some("work"), vec![("work", acc(40.0, None))]);
        let (r, spawned, _) = with_deps(&fake_token, &no_warm_up, |dp| limited(d.path(), dp));
        r.unwrap();
        assert_eq!(spawned, vec![Refresh::Switch]);
        let s = read_state(d.path()).unwrap();
        assert_eq!(s.accounts["work"].five_hour_pct, Some(100.0));
    }

    #[test]
    fn limited_without_active_does_nothing() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), None, vec![("work", acc(40.0, None))]);
        let before = state_bytes(d.path());
        let (r, spawned, _) = with_deps(&fake_token, &no_warm_up, |dp| limited(d.path(), dp));
        r.unwrap();
        assert!(spawned.is_empty());
        assert_eq!(before, state_bytes(d.path()));
    }

    #[test]
    fn refresh_args_round_trip() {
        for r in [
            Refresh::Active,
            Refresh::Switch,
            Refresh::Label("work".into()),
        ] {
            assert_eq!(parse_refresh_args(&refresh_args(&r)), Some(r));
        }
        let args = |v: &[&str]| v.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(parse_refresh_args(&args(&["--label"])), None);
        assert_eq!(parse_refresh_args(&args(&["x"])), None);
        assert_eq!(parse_refresh_args(&args(&["--label", "a b"])), None);
        assert_eq!(parse_refresh_args(&args(&["--switch", "x"])), None);
    }
}
