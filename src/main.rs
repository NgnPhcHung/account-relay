#![deny(unsafe_code)]

mod accounts;
mod helper;
mod keychain;
mod select;
mod settings;
mod state;
mod statusline;
mod supervisor;
mod sys;
mod usage;
mod warmup;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use sys::Sig;

fn statusline() {
    use std::io::Read;
    let var = |k: &str| std::env::var(k).ok();
    let label = var("RELAY_LABEL");
    // only outside the launcher, so launcher sessions never read the config
    let login_label = label.is_none().then(|| {
        let dir = var("CLAUDE_CONFIG_DIR")
            .filter(|d| !d.is_empty())
            .or_else(|| var("HOME"))
            .unwrap_or_default();
        let json = std::fs::read_to_string(Path::new(&dir).join(".claude.json")).ok()?;
        statusline::login_label(&json)
    });
    let env = statusline::RelayEnv {
        label,
        login_label: login_label.flatten(),
        pid: var("RELAY_PID").and_then(|p| p.parse().ok()),
        session_file: var("RELAY_SESSION_FILE").map(Into::into),
        threshold: var("RELAY_THRESHOLD"),
        home: var("HOME"),
        helper: var("RELAY_HELPER").as_deref() == Some("1"),
    };
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let dir = state_dir();
    // silent hook: run() catches the panic and prints the error line
    std::panic::set_hook(Box::new(|_| {}));
    print!(
        "{}",
        statusline::run(&input, &env, &dir, jiff::Timestamp::now())
    );
}

// -- Account commands --
type CliResult = Result<(), Box<dyn std::error::Error>>;

fn state_dir() -> PathBuf {
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    state::state_dir(std::env::var("XDG_STATE_HOME").ok().as_deref(), &home)
}

fn require_label(rest: &[String]) -> Result<&str, &'static str> {
    rest.first()
        .map(String::as_str)
        .filter(|l| !l.is_empty())
        .ok_or("missing label")
}

// the Keychain account; read here once so the library code never touches the process env
fn current_user() -> Result<String, &'static str> {
    std::env::var("USER")
        .ok()
        .filter(|u| !u.is_empty())
        .ok_or("USER is not set")
}

// non-UTF-8 vars are dropped rather than panicking in std::env::vars()
fn process_env() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

fn add(rest: &[String]) -> CliResult {
    let label = require_label(rest)?;
    let user = current_user()?;
    let line = accounts::add_account(
        label,
        &user,
        &process_env(),
        &state_dir(),
        Path::new("claude"),
    )?;
    println!("{line}");
    Ok(())
}

fn remove(rest: &[String]) -> CliResult {
    let label = require_label(rest)?;
    let user = current_user()?;
    accounts::remove_account(label, &user, &state_dir())?;
    println!("removed {label}");
    Ok(())
}

fn status() -> CliResult {
    let state = state::read_state(&state_dir())?;
    println!(
        "{}",
        accounts::format_status(&state, jiff::Timestamp::now())
    );
    Ok(())
}

// tests and dev builds point this at a fake claude
fn claude_bin(env: &BTreeMap<String, String>) -> PathBuf {
    env.get("RELAY_CLAUDE_BIN")
        .map_or_else(|| PathBuf::from("claude"), PathBuf::from)
}

// -- Helper mode --
// a missed refresh is retried at the next `key`, so a spawn error must not fail the helper
fn spawn_refresh(r: &helper::Refresh) {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    // stdout must not hold Claude Code's helper pipe open, or it waits for the whole refresh
    let _ = Command::new(exe)
        .arg("refresh")
        .args(helper::refresh_args(r))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
}

fn with_helper_deps<R>(f: impl FnOnce(&helper::Deps) -> R) -> R {
    let env = process_env();
    let claude_bin = claude_bin(&env);
    let config_dir = state_dir().join("warmup-config");
    // USER is read here, not up front, so `limited` works without it
    let read_token = |label: &str| {
        let user = current_user().map_err(std::io::Error::other)?;
        // KeychainError's Display carries only the exit code and stderr, never the token
        keychain::read_token(label, &user).map_err(|e| std::io::Error::other(e.to_string()))
    };
    let warm_up = |token: &keychain::Token| warmup::warm_up(token, &claude_bin, &env, &config_dir);
    f(&helper::Deps {
        read_token: &read_token,
        warm_up: &warm_up,
        spawn_refresh: &spawn_refresh,
        now: jiff::Timestamp::now(),
    })
}

fn threshold() -> u8 {
    usage::threshold(std::env::var("RELAY_THRESHOLD").ok().as_deref())
}

fn key() -> CliResult {
    use std::io::Write;
    let relay_label = std::env::var("RELAY_LABEL").ok().filter(|l| !l.is_empty());
    let token =
        with_helper_deps(|d| helper::key(&state_dir(), relay_label.as_deref(), threshold(), d))?;
    writeln!(std::io::stdout(), "{}", token.expose())?;
    Ok(())
}

fn refresh(rest: &[String]) -> CliResult {
    let what = helper::parse_refresh_args(rest)
        .ok_or("usage: account-relay refresh [--switch | --label <label>]")?;
    with_helper_deps(|d| helper::refresh(&state_dir(), &what, threshold(), d))?;
    Ok(())
}

fn limited() -> CliResult {
    with_helper_deps(|d| helper::limited(&state_dir(), d))?;
    Ok(())
}

// -- Settings --
fn edit_claude_settings(
    f: impl FnOnce(serde_json::Value) -> std::io::Result<serde_json::Value>,
) -> CliResult {
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let path = settings::settings_path(std::env::var("CLAUDE_CONFIG_DIR").ok().as_deref(), &home);
    let outcome = if settings::edit_settings(&path, f)? {
        "updated"
    } else {
        "unchanged"
    };
    println!("settings: {outcome} {}", path.display());
    Ok(())
}

fn install_helper(rest: &[String]) -> CliResult {
    let link = rest
        .first()
        .filter(|l| !l.is_empty())
        .ok_or("usage: account-relay install-helper <link>")?;
    let command = settings::helper_command(Path::new(link))?;
    edit_claude_settings(|s| settings::with_helper(s, &command))
}

fn uninstall_helper() -> CliResult {
    edit_claude_settings(|s| Ok(settings::without_helper(s)))
}

// -- Supervisor --
fn forward_signals(tx: mpsc::Sender<supervisor::Event>) -> std::io::Result<()> {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM, SIGUSR1, SIGUSR2};
    let mut signals =
        signal_hook::iterator::Signals::new([SIGUSR1, SIGUSR2, SIGTERM, SIGHUP, SIGINT])?;
    std::thread::spawn(move || {
        for raw in signals.forever() {
            let sig = match raw {
                SIGUSR1 => Sig::Usr1,
                SIGUSR2 => Sig::Usr2,
                SIGTERM => Sig::Term,
                SIGHUP => Sig::Hup,
                SIGINT => Sig::Int,
                _ => continue,
            };
            if tx.send(supervisor::Event::Signal(sig)).is_err() {
                break;
            }
        }
    });
    Ok(())
}

fn run_supervisor(args: Vec<String>) -> Result<i32, Box<dyn std::error::Error>> {
    let user = current_user()?;
    let env = process_env();
    let claude_bin = claude_bin(&env);
    let opts = supervisor::Opts {
        args,
        claude_bin: claude_bin.clone(),
        self_exe: std::env::current_exe()?,
        state_dir: state_dir(),
        cwd: std::env::current_dir()?,
        env: env.clone(),
        threshold: usage::threshold(env.get("RELAY_THRESHOLD").map(String::as_str)),
    };
    let deps = supervisor::Deps {
        // KeychainError's Display carries only the exit code and stderr, never the token
        read_token: Box::new(move |label| {
            keychain::read_token(label, &user).map_err(|e| e.to_string())
        }),
        warm_up: Box::new(move |token| {
            warmup::warm_up(token, &claude_bin, &env, &state_dir().join("warmup-config"))
        }),
        now: Box::new(jiff::Timestamp::now),
        wait: Box::new(supervisor::wait_for_stop),
        log: Box::new(|m| eprintln!("account-relay: {m}")),
    };
    let (tx, rx) = mpsc::channel();
    forward_signals(tx.clone())?;
    Ok(supervisor::run(opts, deps, (tx, rx)))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or_default();
    let result = match args.first().map(String::as_str) {
        Some("--version") => {
            println!("account-relay {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("statusline") => {
            statusline();
            Ok(())
        }
        Some("add") => add(rest),
        Some("remove") => remove(rest),
        Some("status") => status(),
        Some("key") => key(),
        Some("refresh") => refresh(rest),
        Some("limited") => limited(),
        Some("install-helper") => install_helper(rest),
        Some("uninstall-helper") => uninstall_helper(),
        // anything else is a claude invocation
        _ => match run_supervisor(args.clone()) {
            Ok(code) => std::process::exit(code),
            Err(e) => Err(e),
        },
    };
    if let Err(e) = result {
        eprintln!("account-relay: {e}");
        std::process::exit(1);
    }
}
