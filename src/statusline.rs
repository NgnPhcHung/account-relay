use crate::select::is_limited;
use crate::state::{AccountState, read_state, update_state};
use crate::sys::{Sig, send_signal};
use crate::usage::{from_status_payload, threshold};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session_id: String,
    pub cwd: PathBuf,
}

/// The RELAY_* / HOME values, passed in so tests never touch the process env.
#[derive(Debug, Clone, Default)]
pub struct RelayEnv {
    pub label: Option<String>,
    /// Fallback name from the Claude login, only set outside the launcher.
    pub login_label: Option<String>,
    pub pid: Option<i32>,
    pub session_file: Option<PathBuf>,
    pub threshold: Option<String>,
    pub home: Option<String>,
    /// Set when settings.json runs account-relay as apiKeyHelper.
    pub helper: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub output: String,
    pub signal: bool,
}

const ERROR_LINE: &str = "account-relay: status line error";

// -- Rendering --
fn fg(c: u8, s: &str) -> String {
    format!("\x1b[38;5;{c}m{s}\x1b[0m")
}

fn color_for(p: f64) -> u8 {
    if p > 85.0 {
        203
    } else if p > 60.0 {
        178
    } else {
        148
    }
}

fn bar(pct: f64, color: u8) -> String {
    let filled = (pct * 10.0 / 100.0).floor().clamp(0.0, 10.0) as usize;
    (0..10)
        .map(|i| format!("\x1b[38;5;{}m█", if i < filled { color } else { 58 }))
        .collect()
}

/// Time left as `Nd`, `Nh` or `Nm`, rounded down.
pub fn format_duration(seconds: i64) -> String {
    if seconds >= 86400 {
        format!("{}d", seconds / 86400)
    } else if seconds >= 3600 {
        format!("{}h", seconds / 3600)
    } else {
        format!("{}m", seconds / 60)
    }
}

pub struct Render<'a> {
    pub dir: &'a str,
    pub label: &'a str,
    pub model: &'a str,
    pub session_id: &'a str,
    pub usage: Option<&'a AccountState>,
    pub live: bool,
    pub now: Timestamp,
    pub home: Option<&'a str>,
}

pub fn render_status_line(r: &Render) -> String {
    let dir = match r.home.filter(|h| !h.is_empty()) {
        Some(h) if r.dir.starts_with(h) => format!("~{}", &r.dir[h.len()..]),
        _ => r.dir.to_string(),
    };
    let mark = if r.live { "" } else { "~" };
    let now = r.now.as_second();
    let secs = |t: Option<Timestamp>| t.map_or(0, |t| t.as_second());
    let u = r.usage;
    let wreset = secs(u.and_then(|u| u.weekly_resets_at));
    let r5 = secs(u.and_then(|u| u.five_hour_resets_at));

    let (mut bar5, mut five) = (bar(0.0, 58), fg(245, "5h --"));
    if let Some(p) = u
        .and_then(|u| u.five_hour_pct)
        .filter(|_| r.live || r5 > now)
    {
        let c = color_for(p);
        bar5 = bar(p, c);
        five = fg(c, &format!("5h {p}%{mark}"));
    }
    let (mut bar7, mut week) = (bar(0.0, 58), fg(245, "week --"));
    if let Some(p) = u
        .and_then(|u| u.weekly_pct)
        .filter(|_| r.live || wreset > now)
    {
        let c = color_for(p);
        bar7 = bar(p, c);
        week = fg(c, &format!("week {p}%{mark}"));
        let left = wreset - now;
        if left > 0 {
            let rem = format_duration(left);
            week += &format!(" {}", fg(245, &format!("· {rem} left")));
        }
    }
    let label = if r.label.is_empty() {
        String::new()
    } else {
        format!("{}  ", fg(108, r.label))
    };
    format!(
        "{}  {label}[{bar5}\x1b[0m] {five}  {} {}\n[{bar7}\x1b[0m] {week}",
        fg(245, &dir),
        r.model,
        fg(240, r.session_id),
    )
}

// -- Payload handling --
/// Local part of `oauthAccount.emailAddress`, for sessions outside the launcher.
pub fn login_label(config_json: &str) -> Option<String> {
    let v: Value = serde_json::from_str(config_json).ok()?;
    let email = v["oauthAccount"]["emailAddress"].as_str()?;
    let local = email.split('@').next()?;
    // control chars would let the config inject terminal escapes
    let l: String = local.chars().filter(|c| !c.is_control()).collect();
    (!l.is_empty()).then_some(l)
}

fn text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub fn handle_status_payload(
    payload: &Value,
    env: &RelayEnv,
    state_dir: &Path,
    now: Timestamp,
) -> std::io::Result<Outcome> {
    let launched = env.label.is_some();
    let fresh = from_status_payload(&payload["rate_limits"]).map(|u| AccountState {
        five_hour_pct: Some(u.five_hour_pct),
        five_hour_resets_at: Some(u.five_hour_resets_at),
        weekly_pct: Some(u.weekly_pct),
        weekly_resets_at: Some(u.weekly_resets_at),
        ..Default::default()
    });
    // helper mode: Claude's own login is not the relay's account, so show the relay's choice
    let helper_view = !launched && env.helper && fresh.is_none();
    let mut st = None;
    if launched || helper_view {
        st = Some(read_state(state_dir)?);
    }
    let label: String = if helper_view {
        st.as_ref()
            .and_then(|s| s.active.clone())
            .unwrap_or_default()
    } else {
        env.label
            .clone()
            .or_else(|| env.login_label.clone())
            .unwrap_or_default()
    };
    let label = label.as_str();
    let usage = match &fresh {
        // outside the launcher there is no account to track
        _ if !launched && !helper_view => fresh.clone(),
        Some(f) => {
            update_state(state_dir, |s| {
                let a = s.accounts.entry(label.to_string()).or_default();
                *a = AccountState {
                    last_used_at: Some(now),
                    invalid: a.invalid,
                    ..f.clone()
                };
            })?;
            Some(f.clone())
        }
        None => st.and_then(|s| s.accounts.get(label).cloned()),
    };
    let session_id = text(&payload["session_id"]);
    let dir = text(&payload["workspace"]["current_dir"]);
    if let Some(f) = &env.session_file {
        let info = SessionInfo {
            session_id: session_id.clone(),
            cwd: PathBuf::from(&dir),
        };
        std::fs::write(f, serde_json::to_string(&info)?)?;
    }
    let output = render_status_line(&Render {
        dir: &dir,
        label,
        model: &text(&payload["model"]["display_name"]),
        session_id: &session_id,
        usage: usage.as_ref(),
        live: fresh.is_some(),
        now,
        home: env.home.as_deref(),
    });
    // with the helper installed, launcher sessions get null rate_limits too, so saved usage
    // (refreshed by `refresh --label`) is the only source
    let signal = launched
        && usage
            .as_ref()
            .is_some_and(|u| is_limited(u, now, threshold(env.threshold.as_deref())));
    Ok(Outcome { output, signal })
}

// -- Entry --
/// Never panics and never fails: any problem becomes the error line.
pub fn run(input: &str, env: &RelayEnv, state_dir: &Path, now: Timestamp) -> String {
    let res = catch_unwind(AssertUnwindSafe(|| {
        let payload: Value = serde_json::from_str(input).ok()?;
        handle_status_payload(&payload, env, state_dir, now).ok()
    }));
    match res {
        Ok(Some(o)) => {
            if let (true, Some(pid)) = (o.signal, env.pid) {
                let _ = send_signal(pid, Sig::Usr1);
            }
            o.output
        }
        _ => ERROR_LINE.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn now() -> Timestamp {
        Timestamp::from_second(1796396400 - 6 * 86400 - 43200).unwrap()
    }
    fn strip(s: &str) -> String {
        let mut out = String::new();
        let mut it = s.chars();
        while let Some(c) = it.next() {
            if c == '\x1b' {
                for c in it.by_ref() {
                    if c == 'm' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }
    fn payload(pct: i64, rl: Option<Value>) -> Value {
        let rl = rl.unwrap_or_else(|| {
            json!({"five_hour":{"used_percentage":pct,"resets_at":1795806000},
                   "seven_day":{"used_percentage":1,"resets_at":1796396400}})
        });
        json!({"workspace":{"current_dir":"/tmp/p"},"model":{"display_name":"Haiku 5.5"},
               "session_id":"sid-1","rate_limits":rl})
    }
    // the default 5h reset is before `now`; this variant keeps the 5h window open
    fn open(pct: i64) -> Value {
        payload(
            pct,
            Some(
                json!({"five_hour":{"used_percentage":pct,"resets_at":now().as_second()+3600},
                        "seven_day":{"used_percentage":1,"resets_at":1796396400}}),
            ),
        )
    }
    fn env(label: &str) -> RelayEnv {
        RelayEnv {
            label: Some(label.into()),
            ..Default::default()
        }
    }
    fn go(p: &Value, e: &RelayEnv, d: &Path) -> Outcome {
        handle_status_payload(p, e, d, now()).unwrap()
    }
    fn null_rl() -> Value {
        payload(0, Some(Value::Null))
    }

    #[test]
    fn login_label_parses() {
        let j = r#"{"oauthAccount":{"emailAddress":"user.name@example.com"}}"#;
        assert_eq!(login_label(j), Some("user.name".into()));
        for bad in [
            "nope",
            "{}",
            r#"{"oauthAccount":{"emailAddress":5}}"#,
            r#"{"oauthAccount":{"emailAddress":"@example.com"}}"#,
        ] {
            assert_eq!(login_label(bad), None);
        }
        let esc = r#"{"oauthAccount":{"emailAddress":"a\u001b[31mb@example.com"}}"#;
        assert_eq!(login_label(esc), Some("a[31mb".into()));
    }

    #[test]
    fn no_launcher_skips_state_and_signal() {
        let d = tempfile::tempdir().unwrap();
        let e = RelayEnv {
            login_label: Some("user.name".into()),
            ..Default::default()
        };
        let r = go(&open(96), &e, d.path());
        assert!(strip(&r.output).contains("user.name") && strip(&r.output).contains("5h 96%"));
        assert!(!r.signal);
        assert!(!d.path().join("state.json").exists());
    }

    #[test]
    fn no_launcher_ignores_state_usage() {
        let d = tempfile::tempdir().unwrap();
        go(&open(18), &env("work"), d.path());
        let o = strip(&go(&null_rl(), &RelayEnv::default(), d.path()).output);
        assert!(o.contains("5h --") && !o.contains("18%") && !o.contains("  \u{20}"));
        assert!(o.starts_with("/tmp/p  ["));
    }

    #[test]
    fn live_render_and_state() {
        let d = tempfile::tempdir().unwrap();
        let r = go(&payload(18, None), &env("work"), d.path());
        let s = strip(&r.output);
        let (l1, l2) = s.split_once('\n').unwrap();
        assert!(l1.contains("work") && l1.contains("5h 18%") && l1.contains("sid-1"));
        assert!(l2.contains("week 1%") && l2.contains("6d left"));
        assert!(!r.signal);
        let st = read_state(d.path()).unwrap();
        assert_eq!(st.accounts["work"].five_hour_pct, Some(18.0));
    }

    #[test]
    fn signal_over_threshold() {
        let d = tempfile::tempdir().unwrap();
        assert!(go(&open(96), &env("work"), d.path()).signal);
    }

    #[test]
    fn custom_threshold() {
        let d = tempfile::tempdir().unwrap();
        let e = RelayEnv {
            threshold: Some("10".into()),
            ..env("work")
        };
        assert!(go(&open(18), &e, d.path()).signal);
    }

    #[test]
    fn null_rate_limits_uses_cache_with_tilde() {
        let d = tempfile::tempdir().unwrap();
        go(&open(18), &env("work"), d.path());
        let f = d.path().join("state.json");
        let before = std::fs::read_to_string(&f).unwrap();
        let e = RelayEnv {
            threshold: Some("1".into()),
            ..env("work")
        };
        let r = go(&null_rl(), &e, d.path());
        assert!(strip(&r.output).contains("5h 18%~"));
        // saved usage now drives the signal (helper mode gives launcher sessions null rate_limits)
        assert!(r.signal);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), before);
    }

    #[test]
    fn cached_5h_window_in_the_past_shows_dashes() {
        let d = tempfile::tempdir().unwrap();
        go(&payload(18, None), &env("work"), d.path());
        let r = go(&null_rl(), &env("work"), d.path());
        assert!(strip(&r.output).contains("5h --"));
    }

    #[test]
    fn null_rate_limits_no_cache() {
        let d = tempfile::tempdir().unwrap();
        let o = strip(&go(&null_rl(), &env("work"), d.path()).output);
        assert!(o.contains("5h --") && o.contains("week --"));
    }

    #[test]
    fn session_file_written() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("sess.json");
        let e = RelayEnv {
            session_file: Some(f.clone()),
            ..env("work")
        };
        go(&payload(18, None), &e, d.path());
        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            r#"{"session_id":"sid-1","cwd":"/tmp/p"}"#
        );
    }

    #[test]
    fn label_only_from_env() {
        let d = tempfile::tempdir().unwrap();
        let o = strip(&go(&payload(18, None), &env("work"), d.path()).output);
        assert!(o.contains("work"));
        let o = strip(&go(&payload(18, None), &RelayEnv::default(), d.path()).output);
        assert!(!o.contains("work"));
    }

    #[test]
    fn run_garbage_returns_error_line() {
        let d = tempfile::tempdir().unwrap();
        let out = run("garbage", &env("work"), d.path(), now());
        assert_eq!(out, "account-relay: status line error");
    }

    #[test]
    fn run_unwritable_state_returns_error_line() {
        let out = run(
            &payload(18, None).to_string(),
            &env("work"),
            Path::new("/dev/null/x"),
            now(),
        );
        assert_eq!(out, "account-relay: status line error");
    }

    #[test]
    fn colours_and_home_tilde() {
        let d = tempfile::tempdir().unwrap();
        let e = RelayEnv {
            home: Some("/tmp".into()),
            ..env("work")
        };
        let r = go(&open(90), &e, d.path());
        assert!(r.output.contains("38;5;203m5h 90%"));
        assert!(strip(&r.output).starts_with("~/p"));
    }

    // -- Helper mode --
    fn seed(d: &Path, active: &str, pct: i64) {
        go(&open(pct), &env(active), d);
        update_state(d, |s| s.active = Some(active.into())).unwrap();
    }

    #[test]
    fn helper_mode_without_rate_limits_shows_active_label_and_saved_usage() {
        let d = tempfile::tempdir().unwrap();
        seed(d.path(), "work", 40);
        let f = d.path().join("state.json");
        let before = std::fs::read(&f).unwrap();
        let e = RelayEnv {
            helper: true,
            login_label: Some("me".into()),
            ..Default::default()
        };
        let r = go(&null_rl(), &e, d.path());
        let o = strip(&r.output);
        assert!(o.contains("work") && o.contains("5h 40%~") && !o.contains("me"));
        assert!(!r.signal);
        assert_eq!(std::fs::read(&f).unwrap(), before);
    }

    #[test]
    fn helper_mode_with_rate_limits_keeps_plain_session_output() {
        let d = tempfile::tempdir().unwrap();
        seed(d.path(), "work", 40);
        let e = RelayEnv {
            helper: true,
            login_label: Some("me".into()),
            ..Default::default()
        };
        let o = strip(&go(&open(30), &e, d.path()).output);
        assert!(o.contains("me") && o.contains("5h 30%"));
    }

    #[test]
    fn launched_without_rate_limits_signals_on_saved_limited_usage() {
        let d = tempfile::tempdir().unwrap();
        go(&open(96), &env("personal"), d.path());
        assert!(go(&null_rl(), &env("personal"), d.path()).signal);
    }

    #[test]
    fn launched_without_rate_limits_below_threshold_does_not_signal() {
        let d = tempfile::tempdir().unwrap();
        go(&open(40), &env("personal"), d.path());
        assert!(!go(&null_rl(), &env("personal"), d.path()).signal);
    }
}
