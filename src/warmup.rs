use crate::keychain::Token;
use crate::usage::{Usage, from_rate_limit_event};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::DirBuilder;
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const WARMUP_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, PartialEq)]
pub enum WarmupResult {
    Ok(Usage),
    Unauthorized,
    NoUsage,
}

// -- Parsing --
fn is_unauthorized(e: &Value) -> bool {
    let result = match &e["result"] {
        Value::String(s) => s.to_lowercase(),
        other => other.to_string().to_lowercase(),
    };
    e["type"] == "result"
        && e["is_error"] == true
        && (result.contains("401") || result.contains("auth"))
}

pub fn parse_warmup_output(stdout: &str) -> WarmupResult {
    // claude may print non-JSON noise between events, so unparsable lines are skipped
    let events: Vec<Value> = stdout
        .split('\n')
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(Value::is_object)
        .collect();
    if events.iter().any(is_unauthorized) {
        return WarmupResult::Unauthorized;
    }
    let last = events
        .iter()
        .rfind(|e| e["type"] == "rate_limit_event")
        .unwrap_or(&Value::Null);
    from_rate_limit_event(&last["rate_limit_info"]["unifiedWindows"])
        .map_or(WarmupResult::NoUsage, WarmupResult::Ok)
}

// -- Environment --
pub fn clean_env(env: impl IntoIterator<Item = (String, String)>) -> BTreeMap<String, String> {
    let env: BTreeMap<String, String> = env.into_iter().collect();
    // inherited CLAUDECODE / CLAUDE_CODE_* make a nested claude skip saving its transcript (F10)
    let is_nested = env.get("CLAUDECODE").is_some_and(|v| !v.is_empty());
    env.into_iter()
        .filter(|(k, _)| {
            k != "CLAUDE_CODE_OAUTH_TOKEN"
                && !(is_nested && (k == "CLAUDECODE" || k.starts_with("CLAUDE_CODE_")))
        })
        .collect()
}

// -- Warm-up call --
/// `env` is the raw parent env; it is cleaned here so no caller can leak a nested-session var.
/// A missing binary, a crash or the timeout all give `NoUsage`, so callers have one failure path.
pub fn warm_up(
    token: &Token,
    claude_bin: &Path,
    env: &BTreeMap<String, String>,
    config_dir: &Path,
) -> WarmupResult {
    warm_up_within(token, claude_bin, env, config_dir, WARMUP_TIMEOUT)
}

fn warm_up_within(
    token: &Token,
    claude_bin: &Path,
    env: &BTreeMap<String, String>,
    config_dir: &Path,
    timeout: Duration,
) -> WarmupResult {
    let mut dirs = DirBuilder::new();
    dirs.recursive(true).mode(0o700);
    if dirs.create(config_dir).is_err() {
        return WarmupResult::NoUsage;
    }
    let spawned = Command::new(claude_bin)
        .args([
            "-p",
            ".",
            "--model",
            "haiku",
            "--output-format",
            "stream-json",
            "--verbose",
            "--no-session-persistence",
        ])
        .current_dir(std::env::temp_dir())
        .env_clear()
        .envs(clean_env(env.clone()))
        // the user's apiKeyHelper beats CLAUDE_CODE_OAUTH_TOKEN, so test the token in a private config dir
        .env("CLAUDE_CONFIG_DIR", config_dir)
        .env("CLAUDE_CODE_OAUTH_TOKEN", token.expose())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = spawned else {
        return WarmupResult::NoUsage;
    };
    let Some(mut stdout) = child.stdout.take() else {
        return WarmupResult::NoUsage;
    };
    // drain on a thread so a full pipe cannot stall claude while the loop polls for exit
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        let _ = tx.send(String::from_utf8_lossy(&out).into_owned());
    });
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            // a grandchild can hold stdout open after claude exits, so EOF is waited for only until the deadline
            Ok(Some(status)) if status.signal().is_none() => {
                return rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .map_or(WarmupResult::NoUsage, |out| parse_warmup_output(&out));
            }
            Ok(Some(_)) => return WarmupResult::NoUsage,
            Ok(None) if Instant::now() < deadline => thread::sleep(POLL_INTERVAL),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return WarmupResult::NoUsage;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::Timestamp;

    const RATE_LIMIT_LINE: &str = r#"{"type":"rate_limit_event","rate_limit_info":{"unifiedWindows":{"five_hour":{"utilization":0.02,"resetsAt":1795811400},"seven_day":{"utilization":0,"resetsAt":1796320800}}}}"#;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn parse_warmup_output_rate_limit_event_gives_usage() {
        let r = parse_warmup_output(&format!("{{\"type\":\"system\"}}\n{RATE_LIMIT_LINE}\n"));
        assert_eq!(
            r,
            WarmupResult::Ok(Usage {
                five_hour_pct: 2.0,
                five_hour_resets_at: Timestamp::from_second(1795811400).unwrap(),
                weekly_pct: 0.0,
                weekly_resets_at: Timestamp::from_second(1796320800).unwrap(),
            })
        );
    }

    #[test]
    fn parse_warmup_output_the_last_rate_limit_event_wins() {
        let later = RATE_LIMIT_LINE.replace("0.02", "0.5");
        let r = parse_warmup_output(&format!("{RATE_LIMIT_LINE}\n{later}"));
        let WarmupResult::Ok(usage) = r else {
            panic!("expected usage, got {r:?}");
        };
        assert_eq!(usage.five_hour_pct, 50.0);
    }

    #[test]
    fn parse_warmup_output_401_result_is_unauthorized_even_with_a_rate_limit_event() {
        let result = r#"{"type":"result","is_error":true,"result":"API Error: 401 {\"error\":\"invalid token\"}"}"#;
        assert_eq!(
            parse_warmup_output(&format!("{{\"type\":\"system\"}}\n{result}")),
            WarmupResult::Unauthorized
        );
        assert_eq!(
            parse_warmup_output(&format!("{RATE_LIMIT_LINE}\n{result}")),
            WarmupResult::Unauthorized
        );
    }

    #[test]
    fn parse_warmup_output_empty_non_json_or_incomplete_output_is_no_usage() {
        assert_eq!(parse_warmup_output(""), WarmupResult::NoUsage);
        assert_eq!(
            parse_warmup_output(
                "not json\n{\"type\":\"result\",\"is_error\":false,\"result\":\"ok\"}"
            ),
            WarmupResult::NoUsage
        );
        assert_eq!(
            parse_warmup_output(r#"{"type":"rate_limit_event","rate_limit_info":{}}"#),
            WarmupResult::NoUsage
        );
    }

    #[test]
    fn clean_env_inside_a_claude_session_drops_claudecode_and_claude_code_keeps_config_dir() {
        let input = env(&[
            ("CLAUDECODE", "1"),
            ("CLAUDE_CODE_CHILD_SESSION", "1"),
            ("CLAUDE_CONFIG_DIR", "/x"),
            ("PATH", "/bin"),
        ]);
        assert_eq!(
            clean_env(input),
            env(&[("CLAUDE_CONFIG_DIR", "/x"), ("PATH", "/bin")])
        );
    }

    #[test]
    fn clean_env_outside_a_claude_session_drops_only_the_oauth_token() {
        let input = env(&[("CLAUDE_CODE_USE_X", "1"), ("CLAUDE_CODE_OAUTH_TOKEN", "t")]);
        assert_eq!(clean_env(input), env(&[("CLAUDE_CODE_USE_X", "1")]));
    }

    #[test]
    fn warm_up_a_grandchild_holding_stdout_open_cannot_block_past_the_deadline() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("claude");
        // the background sleep inherits stdout, so EOF only comes when it ends
        std::fs::write(&bin, "#!/bin/sh\n/bin/sleep 3 &\nexit 0\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let token = Token::parse(&format!("sk-ant-oat01-{}", "a".repeat(90))).unwrap();
        let started = Instant::now();

        let cfg = dir.path().join("cfg");

        let r = warm_up_within(
            &token,
            &bin,
            &BTreeMap::new(),
            &cfg,
            Duration::from_millis(300),
        );

        assert_eq!(r, WarmupResult::NoUsage);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn warm_up_runs_claude_with_the_private_config_dir_not_the_users() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("claude");
        let script = format!(
            "#!/bin/sh\nprintf %s \"$CLAUDE_CONFIG_DIR\" > '{}'\nprintf '%s ' \"$@\" > '{}'\necho '{RATE_LIMIT_LINE}'\n",
            dir.path().join("seen").display(),
            dir.path().join("args").display()
        );
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let token = Token::parse(&format!("sk-ant-oat01-{}", "a".repeat(90))).unwrap();
        let cfg = dir.path().join("a").join("cfg");

        let r = warm_up_within(
            &token,
            &bin,
            &env(&[("CLAUDE_CONFIG_DIR", "/user/cfg")]),
            &cfg,
            Duration::from_secs(5),
        );

        assert!(matches!(r, WarmupResult::Ok(_)), "{r:?}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("seen")).unwrap(),
            cfg.to_str().unwrap()
        );
        // each run would otherwise leave a transcript under the config dir
        assert!(
            std::fs::read_to_string(dir.path().join("args"))
                .unwrap()
                .contains("--no-session-persistence")
        );
        assert_eq!(
            std::fs::metadata(&cfg).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn clean_env_does_not_mutate_its_input() {
        let input = env(&[("CLAUDECODE", "1"), ("CLAUDE_CODE_OAUTH_TOKEN", "t")]);
        clean_env(input.clone());
        assert_eq!(
            input,
            env(&[("CLAUDECODE", "1"), ("CLAUDE_CODE_OAUTH_TOKEN", "t")])
        );
    }
}
