use crate::keychain::Token;
use crate::select::{is_limited, pick_account};
use crate::state::{AccountState, State, read_state, update_state};
use crate::statusline::SessionInfo;
use crate::sys::{Sig, send_signal};
use crate::warmup::{WarmupResult, clean_env};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

pub const RESUME_PROMPT: &str =
    "You were cut off by an account switch. Check what is already done, then continue.";

const KILL_GRACE: Duration = Duration::from_secs(5);
const MIN_WAIT_MS: i64 = 60_000;
const NO_ACCOUNTS: &str = r#"no accounts: run "account-relay add <label>""#;
const NO_VALID_ACCOUNTS: &str = r#"no valid accounts left: run "account-relay status""#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Signal(Sig),
    ChildExit(i32),
}

pub struct Opts {
    pub args: Vec<String>,
    pub claude_bin: PathBuf,
    pub self_exe: PathBuf,
    pub state_dir: PathBuf,
    pub cwd: PathBuf,
    /// The raw parent env; cleaned before it reaches the child.
    pub env: BTreeMap<String, String>,
    pub threshold: u8,
}

/// `Ok(None)`: no token stored (the account is marked invalid). `Err`: the Keychain failed;
/// the run stops with no state change. The message must never hold token text.
pub type ReadToken = Box<dyn Fn(&str) -> Result<Option<Token>, String>>;
/// Returns the stop signal that cut the wait short, if any.
pub type Wait = Box<dyn FnMut(Duration, &Receiver<Event>) -> Option<Sig>>;

pub struct Deps {
    pub read_token: ReadToken,
    pub warm_up: Box<dyn Fn(&Token) -> WarmupResult>,
    pub now: Box<dyn Fn() -> Timestamp>,
    pub wait: Wait,
    pub log: Box<dyn FnMut(&str)>,
}

// -- Resume arguments --
const VALUE_FLAGS: [&str; 4] = ["--model", "--permission-mode", "--effort", "--add-dir"];
const BARE_FLAGS: [&str; 1] = ["--dangerously-skip-permissions"];

pub fn resume_args(original: &[String], session_id: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = match session_id {
        Some(sid) => vec!["--resume".to_string(), sid.to_string()],
        None => vec!["-c".to_string()],
    };
    let mut it = original.iter();
    while let Some(arg) = it.next() {
        let is_flag_with_value = VALUE_FLAGS
            .iter()
            .any(|f| arg.strip_prefix(f).is_some_and(|r| r.starts_with('=')));
        if BARE_FLAGS.contains(&arg.as_str()) || is_flag_with_value {
            out.push(arg.clone());
        } else if VALUE_FLAGS.contains(&arg.as_str())
            && let Some(value) = it.next()
        {
            out.extend([arg.clone(), value.clone()]);
        }
    }
    out.push(RESUME_PROMPT.to_string());
    out
}

// -- Signals --
fn exit_code_for(sig: Sig) -> i32 {
    128 + sig.raw()
}

fn as_stop(event: Event) -> Option<Sig> {
    match event {
        Event::Signal(s @ (Sig::Term | Sig::Hup | Sig::Int)) => Some(s),
        _ => None,
    }
}

/// A stop signal that came while no child ran. Switch requests in the queue are dropped:
/// there was no child to switch.
fn pending_stop(rx: &Receiver<Event>) -> Option<Sig> {
    rx.try_iter().find_map(as_stop)
}

/// The default `Deps::wait`: sleeps on the channel so a stop signal ends the wait at once.
pub fn wait_for_stop(timeout: Duration, rx: &Receiver<Event>) -> Option<Sig> {
    let deadline = Instant::now() + timeout;
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(event) => {
                if let Some(sig) = as_stop(event) {
                    return Some(sig);
                }
            }
            Err(_) => return None,
        }
    }
}

// -- Supervisor --
enum Next {
    Label(String),
    Exit(i32),
}

enum ChildEnd {
    Exit(i32),
    Switch(Sig),
}

struct Supervisor {
    opts: Opts,
    deps: Deps,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    session_file: PathBuf,
}

/// Runs claude, switching accounts on SIGUSR1/SIGUSR2. Returns the exit code.
pub fn run(opts: Opts, deps: Deps, events: (Sender<Event>, Receiver<Event>)) -> i32 {
    let (tx, rx) = events;
    let mut sup = Supervisor {
        opts,
        deps,
        tx,
        rx,
        session_file: PathBuf::new(),
    };
    sup.start().unwrap_or_else(|e| {
        (sup.deps.log)(&e.to_string());
        1
    })
}

impl Supervisor {
    fn now(&self) -> Timestamp {
        (self.deps.now)()
    }

    fn update(&self, f: impl FnOnce(&mut State)) -> io::Result<()> {
        update_state(&self.opts.state_dir, f).map(drop)
    }

    // a Keychain failure ends the run through the io::Error path: logged, exit 1, state untouched
    fn read_token(&self, label: &str) -> io::Result<Option<Token>> {
        (self.deps.read_token)(label).map_err(io::Error::other)
    }

    fn mark_invalid(&self, label: &str) -> io::Result<()> {
        self.update(|s| s.accounts.entry(label.to_string()).or_default().invalid = Some(true))
    }

    fn start(&mut self) -> io::Result<i32> {
        let Some(first) = self.first_account()? else {
            (self.deps.log)(NO_ACCOUNTS);
            return Ok(1);
        };
        let sessions = self.opts.state_dir.join("sessions");
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&sessions)?;
        self.session_file = sessions.join(format!("{}.json", std::process::id()));
        let result = self.supervise(first);
        // NotFound is normal: claude may never have rendered a status line
        let _ = fs::remove_file(&self.session_file);
        result
    }

    fn first_account(&self) -> io::Result<Option<String>> {
        let state = read_state(&self.opts.state_dir)?;
        let saved = state.active.filter(|l| {
            state
                .accounts
                .get(l)
                .is_some_and(|a| a.invalid != Some(true))
        });
        Ok(saved.or_else(|| {
            pick_account(&state.accounts, None, self.now(), self.opts.threshold).map(|p| p.label)
        }))
    }

    fn supervise(&mut self, first: String) -> io::Result<i32> {
        let mut active = first;
        let mut args = self.opts.args.clone();
        let mut cwd = self.opts.cwd.clone();
        loop {
            let Some(token) = self.read_token(&active)? else {
                self.mark_invalid(&active)?;
                active = match self.switch_from(&active)? {
                    Next::Label(l) => l,
                    Next::Exit(code) => return Ok(code),
                };
                continue;
            };
            let reason = match self.run_child(&active, &token, &args, &cwd)? {
                ChildEnd::Exit(code) => return Ok(code),
                ChildEnd::Switch(reason) => reason,
            };
            if reason == Sig::Usr2 {
                // the StopFailure hook saw a hard limit the status line may not have reported yet
                self.update(|s| {
                    let a = s.accounts.entry(active.clone()).or_default();
                    a.five_hour_pct = Some(a.five_hour_pct.unwrap_or(0.0).max(100.0));
                })?;
            }
            let next = match self.switch_from(&active)? {
                Next::Label(l) => l,
                Next::Exit(code) => return Ok(code),
            };
            let session = self.read_session();
            let session_id = session.as_ref().map(|s| s.session_id.as_str());
            args = resume_args(&self.opts.args, session_id.filter(|s| !s.is_empty()));
            if let Some(c) = session.map(|s| s.cwd).filter(|c| !c.as_os_str().is_empty()) {
                cwd = c;
            }
            (self.deps.log)(&format!("switched from {active} to {next}"));
            active = next;
        }
    }

    // missing until the first status line render; a partial write is treated the same
    fn read_session(&self) -> Option<SessionInfo> {
        let raw = fs::read_to_string(&self.session_file).ok()?;
        serde_json::from_str(&raw).ok()
    }

    /// Picks the next account, waiting for a reset if all are limited and warming each one up.
    fn switch_from(&mut self, exclude: &str) -> io::Result<Next> {
        let t = self.opts.threshold;
        loop {
            if let Some(sig) = pending_stop(&self.rx) {
                return Ok(Next::Exit(exit_code_for(sig)));
            }
            let state = read_state(&self.opts.state_dir)?;
            let Some(pick) = pick_account(&state.accounts, Some(exclude), self.now(), t) else {
                (self.deps.log)(NO_VALID_ACCOUNTS);
                return Ok(Next::Exit(1));
            };
            if let Some(until) = pick.wait_until {
                self.log_wait(until);
                let ms = (until.as_millisecond() - self.now().as_millisecond()).max(MIN_WAIT_MS);
                let wait = Duration::from_millis(ms.unsigned_abs());
                if let Some(sig) = (self.deps.wait)(wait, &self.rx) {
                    return Ok(Next::Exit(exit_code_for(sig)));
                }
            }
            let warm = match self.read_token(&pick.label)? {
                Some(token) => (self.deps.warm_up)(&token),
                None => WarmupResult::Unauthorized,
            };
            match warm {
                WarmupResult::Unauthorized => {
                    self.mark_invalid(&pick.label)?;
                    continue;
                }
                WarmupResult::Ok(u) => {
                    let fresh = AccountState {
                        five_hour_pct: Some(u.five_hour_pct),
                        five_hour_resets_at: Some(u.five_hour_resets_at),
                        weekly_pct: Some(u.weekly_pct),
                        weekly_resets_at: Some(u.weekly_resets_at),
                        ..Default::default()
                    };
                    self.update(|s| {
                        let a = s.accounts.entry(pick.label.clone()).or_default();
                        *a = AccountState {
                            last_used_at: a.last_used_at,
                            invalid: a.invalid,
                            ..fresh.clone()
                        };
                    })?;
                    if is_limited(&fresh, self.now(), t) {
                        continue;
                    }
                }
                // no usage (network, timeout) is not proof of a limit, so the account is used as picked
                WarmupResult::NoUsage => {}
            }
            return Ok(Next::Label(pick.label));
        }
    }

    fn log_wait(&mut self, until: Timestamp) {
        let local = until
            .to_zoned_datetime(TimeZone::system())
            .strftime("%Y-%m-%d %H:%M");
        (self.deps.log)(&format!("all accounts at limit; waiting until {local}"));
    }

    fn spawn_child(
        &self,
        label: &str,
        token: &Token,
        args: &[String],
        cwd: &Path,
    ) -> io::Result<i32> {
        let command = format!("\"{}\" statusline", self.opts.self_exe.display());
        let settings =
            serde_json::json!({"statusLine": {"type": "command", "command": command}}).to_string();
        let mut child = Command::new(&self.opts.claude_bin)
            .args(args)
            .args(["--settings", &settings])
            .current_dir(cwd)
            .env_clear()
            .envs(clean_env(self.opts.env.clone()))
            .env("CLAUDE_CODE_OAUTH_TOKEN", token.expose())
            .env("RELAY_LABEL", label)
            .env("RELAY_PID", std::process::id().to_string())
            .env("RELAY_SESSION_FILE", &self.session_file)
            .spawn()
            .map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("cannot start {}: {e}", self.opts.claude_bin.display()),
                )
            })?;
        let pid = i32::try_from(child.id()).map_err(io::Error::other)?;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let code = child.wait().map_or(1, |s| {
                s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0))
            });
            let _ = tx.send(Event::ChildExit(code));
        });
        Ok(pid)
    }

    fn run_child(
        &mut self,
        label: &str,
        token: &Token,
        args: &[String],
        cwd: &Path,
    ) -> io::Result<ChildEnd> {
        // a stop that came during a warm-up must not start claude again
        if let Some(sig) = pending_stop(&self.rx) {
            return Ok(ChildEnd::Exit(exit_code_for(sig)));
        }
        self.update(|s| s.active = Some(label.to_string()))?;
        let pid = self.spawn_child(label, token, args, cwd)?;
        let mut switching: Option<Sig> = None;
        let mut stopping = false;
        let mut kill_at: Option<Instant> = None;
        // shortcut: the pid is signalled until ChildExit is read, so a reap-then-reuse race is possible
        // in that short window; move to pidfd-style handles if it ever matters
        loop {
            let timeout = kill_at.map_or(Duration::MAX, |at| {
                at.saturating_duration_since(Instant::now())
            });
            let event = match self.rx.recv_timeout(timeout) {
                Ok(event) => event,
                Err(RecvTimeoutError::Timeout) => {
                    let _ = send_signal(pid, Sig::Kill);
                    kill_at = None;
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    unreachable!("self.tx keeps the channel open")
                }
            };
            match event {
                // only the first switch per child counts: the status line and the StopFailure hook can both fire
                Event::Signal(s @ (Sig::Usr1 | Sig::Usr2)) if switching.is_none() && !stopping => {
                    switching = Some(s);
                    let _ = send_signal(pid, Sig::Term);
                    kill_at = Some(Instant::now() + KILL_GRACE);
                }
                Event::Signal(s @ (Sig::Term | Sig::Hup)) => {
                    stopping = true;
                    let _ = send_signal(pid, s);
                }
                // claude owns Ctrl-C (raw mode) while it runs
                Event::Signal(_) => {}
                Event::ChildExit(code) => {
                    return Ok(match switching {
                        Some(reason) if !stopping => ChildEnd::Switch(reason),
                        _ => ChildEnd::Exit(code),
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{AccountState, State, read_state, write_state};
    use crate::usage::Usage;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};

    const FAKE_CLAUDE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-claude.sh");
    const SELF_EXE: &str = "/opt/relay dir/account-relay";
    const HOUR: i64 = 3600;
    const KEYCHAIN_ERROR: &str =
        "security find-generic-password failed (exit 51): user denied access";

    fn now() -> Timestamp {
        Timestamp::from_second(1_795_000_000).unwrap()
    }
    fn in_hours(h: f64) -> Timestamp {
        Timestamp::from_second(now().as_second() + (h * HOUR as f64) as i64).unwrap()
    }
    fn fresh_usage() -> Usage {
        Usage {
            five_hour_pct: 5.0,
            five_hour_resets_at: in_hours(5.0),
            weekly_pct: 5.0,
            weekly_resets_at: in_hours(120.0),
        }
    }
    fn pct(p: f64) -> AccountState {
        AccountState {
            five_hour_pct: Some(p),
            ..Default::default()
        }
    }
    fn limited(p: f64, reset_in_hours: f64) -> AccountState {
        AccountState {
            five_hour_resets_at: Some(in_hours(reset_in_hours)),
            ..pct(p)
        }
    }
    fn accounts(list: Vec<(&str, AccountState)>) -> BTreeMap<String, AccountState> {
        list.into_iter().map(|(l, a)| (l.to_string(), a)).collect()
    }
    // fake tokens: the prefix plus a/b only, one per label so a warm-up stub can tell them apart
    fn token_for(label: &str) -> Token {
        let fill = match label {
            "work" => "a".repeat(90),
            "personal" => "b".repeat(90),
            _ => "ab".repeat(45),
        };
        Token::parse(&format!("sk-ant-oat01-{fill}")).unwrap()
    }

    // -- Harness --
    enum WaitMode {
        Immediate,
        UntilStop,
    }

    struct Setup {
        accounts: BTreeMap<String, AccountState>,
        env: Vec<(&'static str, String)>,
        unauthorized: Option<&'static str>,
        keychain_error: bool,
        wait: WaitMode,
    }

    impl Default for Setup {
        fn default() -> Self {
            Setup {
                accounts: accounts(vec![("work", pct(10.0)), ("personal", pct(5.0))]),
                env: vec![],
                unauthorized: None,
                keychain_error: false,
                wait: WaitMode::Immediate,
            }
        }
    }

    #[derive(Debug)]
    struct Launch {
        label: String,
        tokenlen: String,
        pid: String,
        session: String,
        claudecode: String,
        cwd: String,
        args: Vec<String>,
    }

    /// Runs the supervisor on a thread against the fake claude. Dropping it sends TERM and joins,
    /// so no fake claude outlives its test.
    struct Harness {
        dir: tempfile::TempDir,
        fake_log: PathBuf,
        tx: Sender<Event>,
        handle: Option<JoinHandle<i32>>,
        waits: Arc<Mutex<Vec<Duration>>>,
        logs: Arc<Mutex<Vec<String>>>,
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            if let Some(h) = self.handle.take() {
                let _ = self.tx.send(Event::Signal(Sig::Term));
                let _ = h.join();
            }
        }
    }

    impl Harness {
        fn state_dir(&self) -> PathBuf {
            self.dir.path().join("account-relay")
        }
        fn send(&self, sig: Sig) {
            self.tx.send(Event::Signal(sig)).unwrap();
        }
        fn finish(&mut self) -> i32 {
            self.handle.take().unwrap().join().unwrap()
        }
        fn state(&self) -> State {
            read_state(&self.state_dir()).unwrap()
        }
        fn logs(&self) -> Vec<String> {
            self.logs.lock().unwrap().clone()
        }
        fn launches(&self) -> Vec<Launch> {
            let raw = std::fs::read_to_string(&self.fake_log).unwrap_or_default();
            raw.lines().map(parse_launch).collect()
        }
        fn wait_for_launches(&self, n: usize) -> Vec<Launch> {
            for _ in 0..250 {
                let found = self.launches();
                if found.len() >= n {
                    return found;
                }
                thread::sleep(Duration::from_millis(20));
            }
            panic!(
                "timed out waiting for {n} launches; got {}",
                self.launches().len()
            );
        }
        fn wait_for_first_wait(&self) {
            for _ in 0..250 {
                if !self.waits.lock().unwrap().is_empty() {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            panic!("the supervisor never started waiting");
        }
    }

    fn parse_launch(line: &str) -> Launch {
        let fields: BTreeMap<&str, &str> = line
            .split('\x1e')
            .filter_map(|f| f.split_once('='))
            .collect();
        let get = |k: &str| fields.get(k).copied().unwrap_or_default().to_string();
        Launch {
            label: get("label"),
            tokenlen: get("tokenlen"),
            pid: get("pid"),
            session: get("session"),
            claudecode: get("claudecode"),
            cwd: get("cwd"),
            args: get("args").split('\x1f').map(String::from).collect(),
        }
    }

    fn start(setup: Setup) -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("account-relay");
        let fake_log = dir.path().join("fake.log");
        write_state(
            &state_dir,
            &State {
                version: 1,
                active: Some("work".to_string()),
                accounts: setup.accounts,
            },
        )
        .unwrap();
        let env: BTreeMap<String, String> = [
            ("PATH", "/usr/bin:/bin".to_string()),
            ("FAKE_LOG", fake_log.display().to_string()),
        ]
        .into_iter()
        .chain(setup.env)
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let opts = Opts {
            args: ["--model", "opus", "fix the bug"]
                .map(String::from)
                .to_vec(),
            claude_bin: PathBuf::from(FAKE_CLAUDE),
            self_exe: PathBuf::from(SELF_EXE),
            state_dir,
            cwd: dir.path().to_path_buf(),
            env,
            threshold: 95,
        };
        let (tx, rx) = mpsc::channel();
        let waits = Arc::new(Mutex::new(Vec::new()));
        let logs = Arc::new(Mutex::new(Vec::new()));
        let (waits_in, logs_in, unauthorized, keychain_error, wait_mode) = (
            waits.clone(),
            logs.clone(),
            setup.unauthorized,
            setup.keychain_error,
            setup.wait,
        );
        let events = (tx.clone(), rx);
        // Deps are built on the supervisor thread because boxed closures are not Send
        let handle = thread::spawn(move || {
            let deps = Deps {
                read_token: Box::new(move |l| {
                    if keychain_error {
                        Err(KEYCHAIN_ERROR.to_string())
                    } else {
                        Ok(Some(token_for(l)))
                    }
                }),
                warm_up: Box::new(move |t| {
                    let is_unauthorized =
                        unauthorized.is_some_and(|l| t.expose() == token_for(l).expose());
                    if is_unauthorized {
                        WarmupResult::Unauthorized
                    } else {
                        WarmupResult::Ok(fresh_usage())
                    }
                }),
                now: Box::new(now),
                wait: Box::new(move |d, rx| {
                    waits_in.lock().unwrap().push(d);
                    match wait_mode {
                        WaitMode::Immediate => None,
                        // capped so a broken test cannot hang
                        WaitMode::UntilStop => wait_for_stop(Duration::from_secs(10), rx),
                    }
                }),
                log: Box::new(move |m| logs_in.lock().unwrap().push(m.to_string())),
            };
            run(opts, deps, events)
        });
        Harness {
            dir,
            fake_log,
            tx,
            handle: Some(handle),
            waits,
            logs,
        }
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    // -- resume_args --
    #[test]
    fn resume_args_keeps_only_the_allowed_flags_and_resumes_the_session() {
        let original = strings(&[
            "--model",
            "opus",
            "--dangerously-skip-permissions",
            "fix the bug",
            "-c",
            "--verbose",
        ]);

        assert_eq!(
            resume_args(&original, Some("sid")),
            strings(&[
                "--resume",
                "sid",
                "--model",
                "opus",
                "--dangerously-skip-permissions",
                RESUME_PROMPT
            ])
        );
        assert_eq!(resume_args(&original, None)[0], "-c");
    }

    #[test]
    fn resume_args_keeps_permission_mode_effort_add_dir_values_and_the_flag_equals_value_form() {
        let original = strings(&[
            "--permission-mode",
            "plan",
            "--effort=high",
            "--add-dir",
            "../lib",
            "-p",
            "x",
        ]);

        assert_eq!(
            resume_args(&original, None),
            strings(&[
                "-c",
                "--permission-mode",
                "plan",
                "--effort=high",
                "--add-dir",
                "../lib",
                RESUME_PROMPT
            ])
        );
    }

    #[test]
    fn resume_prompt_is_an_exact_copy() {
        assert_eq!(
            RESUME_PROMPT,
            "You were cut off by an account switch. Check what is already done, then continue."
        );
    }

    // -- run --
    #[test]
    fn run_child_exit_code_is_returned_and_the_session_file_is_removed() {
        let mut h = start(Setup {
            env: vec![("FAKE_EXIT", "3".to_string())],
            ..Default::default()
        });

        assert_eq!(h.finish(), 3);

        let lines = h.launches();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].label, "work");
        assert_eq!(
            lines[0].args[..3],
            strings(&["--model", "opus", "fix the bug"])
        );
        assert_eq!(lines[0].args[3], "--settings");
        let settings: serde_json::Value = serde_json::from_str(&lines[0].args[4]).unwrap();
        assert_eq!(
            settings["statusLine"],
            serde_json::json!({"type": "command", "command": format!("\"{SELF_EXE}\" statusline")})
        );
        assert!(!PathBuf::from(&lines[0].session).exists());
    }

    #[test]
    fn run_usr1_switches_to_the_next_account_and_resumes_then_term_ends_the_run() {
        let mut h = start(Setup::default());
        h.wait_for_launches(1);

        h.send(Sig::Usr1);
        let lines = h.wait_for_launches(2);

        assert_eq!(lines[1].label, "personal");
        assert_eq!(lines[1].args[..2], strings(&["--resume", "sid-1"]));
        assert!(lines[1].args.iter().any(|a| a == RESUME_PROMPT));
        assert!(!lines[1].args.iter().any(|a| a == "fix the bug"));
        assert_eq!(lines[1].cwd, lines[0].cwd);
        assert_eq!(h.state().active.as_deref(), Some("personal"));
        assert!(
            h.logs()
                .contains(&"switched from work to personal".to_string())
        );
        h.send(Sig::Term);
        assert_eq!(h.finish(), 0);
        assert_eq!(h.launches().len(), 2);
    }

    #[test]
    fn run_two_switch_signals_in_a_row_cause_exactly_one_switch() {
        let mut h = start(Setup::default());
        h.wait_for_launches(1);

        h.send(Sig::Usr1);
        h.send(Sig::Usr2);
        h.wait_for_launches(2);
        h.send(Sig::Term);
        let work_pct = h.state().accounts["work"].five_hour_pct;
        assert_eq!(h.finish(), 0);
        assert_eq!(h.launches().len(), 2);
        assert_eq!(work_pct, Some(10.0));
    }

    #[test]
    fn run_usr2_marks_the_active_account_at_100_and_switches() {
        let h = start(Setup::default());
        h.wait_for_launches(1);

        h.send(Sig::Usr2);
        let lines = h.wait_for_launches(2);

        assert!(h.state().accounts["work"].five_hour_pct.unwrap_or(0.0) >= 100.0);
        assert_eq!(lines[1].label, "personal");
    }

    #[test]
    fn run_an_unauthorized_warm_up_marks_the_account_invalid_and_tries_the_next_one() {
        let h = start(Setup {
            accounts: accounts(vec![
                ("work", pct(10.0)),
                ("personal", pct(5.0)),
                ("spare", pct(20.0)),
            ]),
            unauthorized: Some("personal"),
            ..Default::default()
        });
        h.wait_for_launches(1);

        h.send(Sig::Usr1);
        let lines = h.wait_for_launches(2);

        assert_eq!(lines[1].label, "spare");
        let state = h.state();
        assert_eq!(state.accounts["personal"].invalid, Some(true));
        assert_eq!(state.active.as_deref(), Some("spare"));
    }

    #[test]
    fn run_all_accounts_limited_waits_until_the_earliest_reset_then_resumes_there() {
        let h = start(Setup {
            accounts: accounts(vec![
                ("work", limited(99.0, 2.5)),
                ("personal", limited(99.0, 2.0)),
            ]),
            ..Default::default()
        });
        h.wait_for_launches(1);

        h.send(Sig::Usr1);
        let lines = h.wait_for_launches(2);

        assert_eq!(
            *h.waits.lock().unwrap(),
            vec![Duration::from_secs(2 * HOUR as u64)]
        );
        assert!(
            h.logs()
                .iter()
                .any(|m| m.starts_with("all accounts at limit; waiting until"))
        );
        assert_eq!(lines[1].label, "personal");
    }

    #[test]
    fn run_term_during_the_wait_ends_the_run_with_143_and_no_relaunch() {
        let mut h = start(Setup {
            accounts: accounts(vec![
                ("work", limited(99.0, 2.0)),
                ("personal", limited(99.0, 3.0)),
            ]),
            wait: WaitMode::UntilStop,
            ..Default::default()
        });
        h.wait_for_launches(1);
        h.send(Sig::Usr1);
        h.wait_for_first_wait();

        h.send(Sig::Term);
        assert_eq!(h.finish(), 143);
        assert_eq!(h.launches().len(), 1);
    }

    #[test]
    fn run_int_during_the_wait_ends_the_run_with_130_and_no_relaunch() {
        let mut h = start(Setup {
            accounts: accounts(vec![
                ("work", limited(99.0, 2.0)),
                ("personal", limited(99.0, 3.0)),
            ]),
            wait: WaitMode::UntilStop,
            ..Default::default()
        });
        h.wait_for_launches(1);
        h.send(Sig::Int); // ignored: a child is running
        h.send(Sig::Usr1);
        h.wait_for_first_wait();

        h.send(Sig::Int);
        assert_eq!(h.finish(), 130);
        assert_eq!(h.launches().len(), 1);
    }

    #[test]
    fn run_no_accounts_returns_1_without_starting_claude() {
        let mut h = start(Setup {
            accounts: BTreeMap::new(),
            ..Default::default()
        });

        assert_eq!(h.finish(), 1);

        assert!(!h.fake_log.exists());
        assert!(h.logs().iter().any(|m| m.contains("no accounts")));
    }

    #[test]
    fn run_child_env_has_the_token_and_relay_vars_but_no_inherited_claudecode() {
        let mut h = start(Setup {
            env: vec![
                ("CLAUDECODE", "1".to_string()),
                ("CLAUDE_CODE_CHILD_SESSION", "1".to_string()),
                ("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat01-ab".to_string()),
                ("FAKE_EXIT", "0".to_string()),
            ],
            ..Default::default()
        });

        h.finish();

        let line = &h.launches()[0];
        assert_eq!(line.tokenlen, token_for("work").expose().len().to_string());
        assert_eq!(line.claudecode, "-");
        assert_eq!(line.pid, std::process::id().to_string());
        let session = line
            .session
            .strip_suffix(".json")
            .and_then(|s| s.split_once("account-relay/sessions/"))
            .map(|(_, pid)| pid);
        assert!(
            session.is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())),
            "session file {}",
            line.session
        );
    }

    #[test]
    fn run_a_keychain_error_returns_1_leaves_the_state_unchanged_and_starts_no_child() {
        let setup = Setup {
            keychain_error: true,
            ..Default::default()
        };
        let before = State {
            version: 1,
            active: Some("work".to_string()),
            accounts: setup.accounts.clone(),
        };
        let mut h = start(setup);

        assert_eq!(h.finish(), 1);

        assert!(!h.fake_log.exists());
        assert_eq!(h.state(), before);
        assert_eq!(h.logs(), vec![KEYCHAIN_ERROR.to_string()]);
    }
}
