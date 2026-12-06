use crate::keychain::{KeychainError, Token, assert_label, delete_token, store_token};
use crate::state::{AccountState, State, update_state};
use crate::statusline::format_duration;
use crate::warmup::{WarmupResult, clean_env, warm_up};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const TOKEN_PREFIX: &str = "sk-ant-oat01-";
const SCRIPT: &str = "/usr/bin/script";
const CLEAR_SCREEN_AND_SCROLLBACK: &str = "\x1b[3J\x1b[H\x1b[2J";

// -- Errors --
#[derive(Debug)]
pub enum AppError {
    Keychain(KeychainError),
    Io(io::Error),
    TokenNotFound,
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Keychain(e) => e.fmt(f),
            Self::Io(e) => e.fmt(f),
            Self::TokenNotFound => f.write_str("token not found; nothing stored"),
        }
    }
}

impl std::error::Error for AppError {}

impl From<KeychainError> for AppError {
    fn from(e: KeychainError) -> Self {
        Self::Keychain(e)
    }
}

impl From<io::Error> for AppError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

// -- Token extraction (port of the proven setup-token pipeline) --
/// Removes every match of `ESC [ [0-9;?<>=]* letter` (CSI sequences).
fn strip_csi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("\x1b[") {
        out.push_str(&rest[..i]);
        let body = &rest[i + 2..];
        let params = body
            .find(|c: char| !(c.is_ascii_digit() || ";?<>=".contains(c)))
            .unwrap_or(body.len());
        let is_csi = body[params..].starts_with(|c: char| c.is_ascii_alphabetic());
        if is_csi {
            rest = &body[params + 1..];
        } else {
            out.push('\x1b');
            rest = &rest[i + 1..];
        }
    }
    out.push_str(rest);
    out
}

/// Removes every match of `ESC ] [^BEL]* BEL` (OSC sequences such as window titles).
fn strip_osc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("\x1b]") {
        out.push_str(&rest[..i]);
        match rest[i + 2..].find('\x07') {
            Some(end) => rest = &rest[i + 2 + end + 1..],
            None => {
                out.push('\x1b');
                rest = &rest[i + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Last non-overlapping match of `sk-ant-oat01-[A-Za-z0-9_-]+`.
fn last_token_match(s: &str) -> Option<&str> {
    let mut last = None;
    let mut from = 0;
    while let Some(i) = s[from..].find(TOKEN_PREFIX).map(|i| from + i) {
        let body = &s[i + TOKEN_PREFIX.len()..];
        let len = body.find(|c| !is_token_char(c)).unwrap_or(body.len());
        if len == 0 {
            from = i + 1;
            continue;
        }
        let end = i + TOKEN_PREFIX.len() + len;
        last = Some(&s[i..end]);
        from = end;
    }
    last
}

/// Only text between a token line and the next `Store` line counts, so a
/// token-like string elsewhere in the log is never picked up.
pub fn extract_token(raw_log: &str) -> Option<Token> {
    let text = strip_osc(&strip_csi(raw_log)).replace('\r', "");
    let mut buffer: Option<Vec<&str>> = None;
    let mut kept = String::new();
    for line in text.split('\n') {
        if line.contains(TOKEN_PREFIX) {
            buffer = Some(Vec::new());
        }
        let Some(lines) = buffer.as_mut() else {
            continue;
        };
        if line.contains("Store") {
            kept = lines.concat();
            buffer = None;
            continue;
        }
        lines.push(line);
    }
    let joined: String = kept.chars().filter(|c| !c.is_whitespace()).collect();
    Token::parse(last_token_match(&joined)?)
}

// -- Setup-token capture --
/// Zero-fills and deletes the log, removes its dir and clears the screen on
/// every exit path, including errors and panics: the log and the screen hold the token.
struct ScrubOnDrop {
    dir: PathBuf,
    log: PathBuf,
}

impl Drop for ScrubOnDrop {
    fn drop(&mut self) {
        // each step runs even if the one before failed
        let _ = zero_fill(&self.log);
        let _ = fs::remove_file(&self.log);
        let _ = fs::remove_dir_all(&self.dir);
        let mut stdout = io::stdout();
        let _ = stdout.write_all(CLEAR_SCREEN_AND_SCROLLBACK.as_bytes());
        let _ = stdout.flush();
    }
}

fn zero_fill(file: &Path) -> io::Result<()> {
    let mut f = OpenOptions::new().write(true).open(file)?;
    let size = f.metadata()?.len();
    io::copy(&mut io::repeat(0).take(size), &mut f)?;
    f.sync_all()
}

/// `create` (not recursive) fails if the path exists, so a pre-planted dir is never reused.
fn create_private_dir() -> io::Result<PathBuf> {
    let name = format!(
        "account-relay-{}-{}",
        std::process::id(),
        Timestamp::now().as_nanosecond()
    );
    let dir = std::env::temp_dir().join(name);
    DirBuilder::new().mode(0o700).create(&dir)?;
    Ok(dir)
}

/// Returns the raw setup-token terminal log.
fn capture_setup_token(
    claude_bin: &Path,
    env: &BTreeMap<String, String>,
) -> Result<String, AppError> {
    let dir = create_private_dir()?;
    let log = dir.join("setup-token.log");
    let _scrub = ScrubOnDrop {
        dir,
        log: log.clone(),
    };
    // `script` records the TTY session, so the token printed by setup-token can be read back without a pipe
    Command::new(SCRIPT)
        .arg("-q")
        .arg(&log)
        .arg(claude_bin)
        .arg("setup-token")
        .env_clear()
        .envs(clean_env(env.clone()))
        .status()?;
    match fs::read(&log) {
        Ok(raw) => Ok(String::from_utf8_lossy(&raw).into_owned()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e.into()),
    }
}

// -- Commands --
/// `env` is the raw parent env; `user` is `$USER`, the Keychain account. Returns the `added …` line.
pub fn add_account(
    label: &str,
    user: &str,
    env: &BTreeMap<String, String>,
    state_dir: &Path,
    claude_bin: &Path,
) -> Result<String, AppError> {
    assert_label(label)?;
    let raw_log = capture_setup_token(claude_bin, env)?;
    let token = extract_token(&raw_log).ok_or(AppError::TokenNotFound)?;
    store_token(label, user, &token)?;
    let warm = warm_up(&token, claude_bin, env, &state_dir.join("warmup-config"));
    update_state(state_dir, |s| {
        let a = s.accounts.entry(label.to_string()).or_default();
        if let WarmupResult::Ok(u) = &warm {
            *a = AccountState {
                five_hour_pct: Some(u.five_hour_pct),
                five_hour_resets_at: Some(u.five_hour_resets_at),
                weekly_pct: Some(u.weekly_pct),
                weekly_resets_at: Some(u.weekly_resets_at),
                ..a.clone()
            };
        }
        a.invalid = Some(warm == WarmupResult::Unauthorized);
        s.active.get_or_insert_with(|| label.to_string());
    })?;
    let summary = match warm {
        WarmupResult::Ok(u) => format!("5h {}% · week {}%", u.five_hour_pct, u.weekly_pct),
        WarmupResult::Unauthorized => "warm-up failed (unauthorized)".to_string(),
        WarmupResult::NoUsage => "warm-up failed (no_usage)".to_string(),
    };
    Ok(format!("added {label}: {summary}"))
}

/// Returns whether a Keychain item existed. The state entry is removed either way.
pub fn remove_account(label: &str, user: &str, state_dir: &Path) -> Result<bool, AppError> {
    // validates the label before touching the Keychain
    let existed = delete_token(label, user)?;
    update_state(state_dir, |s| {
        s.accounts.remove(label);
        if s.active.as_deref() == Some(label) {
            s.active = None;
        }
    })?;
    Ok(existed)
}

// -- Status --
fn hhmm(t: Timestamp) -> String {
    t.to_zoned_datetime(TimeZone::system())
        .strftime("%H:%M")
        .to_string()
}

fn format_usage(a: &AccountState, now: Timestamp) -> String {
    // a closed window means the stored figure is stale, so show it as unknown
    let five = match (a.five_hour_pct, a.five_hour_resets_at) {
        (Some(p), Some(r)) if r > now => format!("5h {p}% (resets {})", hhmm(r)),
        _ => "5h --".to_string(),
    };
    let week_left_ms = a
        .weekly_resets_at
        .map(|r| r.as_millisecond() - now.as_millisecond());
    let week = match (a.weekly_pct, week_left_ms) {
        (Some(p), Some(ms)) if ms > 0 => format!("week {p}% ({} left)", format_duration(ms / 1000)),
        _ => "week --".to_string(),
    };
    format!("{five}  {week}")
}

pub fn format_status(state: &State, now: Timestamp) -> String {
    if state.accounts.is_empty() {
        return r#"no accounts: run "account-relay add <label>""#.to_string();
    }
    let width = state.accounts.keys().map(String::len).max().unwrap_or(0);
    state
        .accounts
        .iter()
        .map(|(label, a)| {
            let mark = if state.active.as_deref() == Some(label) {
                "* "
            } else {
                "  "
            };
            let invalid = if a.invalid == Some(true) {
                "  invalid"
            } else {
                ""
            };
            format!("{mark}{label:<width$}  {}{invalid}", format_usage(a, now))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AccountState;
    use std::collections::BTreeMap;

    const FIXTURE: &str = include_str!("../tests/fixtures/setup-token.log");

    fn token() -> String {
        format!("sk-ant-oat01-{}{}", "a".repeat(60), "b".repeat(50))
    }

    fn extracted(log: &str) -> Option<String> {
        extract_token(log).map(|t| t.expose().to_string())
    }

    #[test]
    fn extract_token_joins_a_wrapped_token_from_the_setup_token_log() {
        assert_eq!(extracted(FIXTURE), Some(token()));
    }

    #[test]
    fn extract_token_no_token_or_a_short_token_gives_none() {
        assert_eq!(extracted("no token here"), None);
        let short = format!("sk-ant-oat01-{}\r\nStore this token", "a".repeat(37));
        assert_eq!(extracted(&short), None);
    }

    #[test]
    fn extract_token_a_later_token_line_resets_the_buffer() {
        let log = format!(
            "sk-ant-oat01-{}\r\nStore\r\nagain:\r\n{}\r\nStore this token",
            "b".repeat(90),
            token()
        );
        assert_eq!(extracted(&log), Some(token()));
    }

    #[test]
    fn extract_token_without_the_store_line_gives_none() {
        assert_eq!(extracted(&format!("{}\r\n", token())), None);
    }

    fn now() -> Timestamp {
        "2026-11-27T12:00:00Z".parse().unwrap()
    }

    fn at(hours: f64) -> Option<Timestamp> {
        Some(Timestamp::from_second(now().as_second() + (hours * 3600.0) as i64).unwrap())
    }

    fn line<'a>(out: &'a str, label: &str) -> &'a str {
        out.lines()
            .find(|l| l[2..].starts_with(label))
            .unwrap_or_else(|| panic!("no line for {label} in {out:?}"))
    }

    // shape of "5h 18% (resets HH:MM)"; the clock time depends on the local time zone
    fn has_reset_clock(l: &str, prefix: &str) -> bool {
        l.split_once(prefix).is_some_and(|(_, rest)| {
            let b = rest.as_bytes();
            b.len() >= 6
                && b[0].is_ascii_digit()
                && b[1].is_ascii_digit()
                && b[2] == b':'
                && b[3].is_ascii_digit()
                && b[4].is_ascii_digit()
                && b[5] == b')'
        })
    }

    #[test]
    fn format_status_marks_the_active_account_shows_usage_and_the_invalid_flag() {
        let state = State {
            version: 1,
            active: Some("work".into()),
            accounts: BTreeMap::from([
                (
                    "work".to_string(),
                    AccountState {
                        five_hour_pct: Some(18.0),
                        five_hour_resets_at: at(2.0),
                        weekly_pct: Some(1.0),
                        weekly_resets_at: at(6.5 * 24.0),
                        ..Default::default()
                    },
                ),
                (
                    "personal".to_string(),
                    AccountState {
                        invalid: Some(true),
                        ..Default::default()
                    },
                ),
            ]),
        };

        let out = format_status(&state, now());

        let (work, personal) = (line(&out, "work"), line(&out, "personal"));
        assert!(work.starts_with("* work"), "{work}");
        assert!(has_reset_clock(work, "5h 18% (resets "), "{work}");
        assert!(work.contains("week 1% (6d left)"), "{work}");
        assert!(personal.starts_with("  personal"), "{personal}");
        assert!(personal.contains("5h --"), "{personal}");
        assert!(personal.ends_with("invalid"), "{personal}");
        assert!(!work.contains("invalid"), "{work}");
    }

    #[test]
    fn format_status_a_closed_window_shows_dashes_instead_of_stale_usage() {
        let state = State {
            version: 1,
            active: None,
            accounts: BTreeMap::from([(
                "work".to_string(),
                AccountState {
                    five_hour_pct: Some(90.0),
                    five_hour_resets_at: at(-1.0),
                    weekly_pct: Some(40.0),
                    weekly_resets_at: at(3.0),
                    ..Default::default()
                },
            )]),
        };

        let out = format_status(&state, now());

        assert!(out.contains("5h --"), "{out}");
        assert!(out.contains("week 40% (3h left)"), "{out}");
    }

    #[test]
    fn format_status_no_accounts() {
        let state = State {
            version: 1,
            active: None,
            accounts: BTreeMap::new(),
        };
        assert_eq!(
            format_status(&state, now()),
            r#"no accounts: run "account-relay add <label>""#
        );
    }
}
