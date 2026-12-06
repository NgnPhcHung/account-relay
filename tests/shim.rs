// Tests for the POSIX sh shim `plugins/account-relay/bin/account-relay` and `scripts/pin-release.sh`.
// Every run uses a temp HOME, temp XDG dirs, a temp copy of the shim with its own `release.env`,
// and a `file://` release dir, so nothing touches ~/.local or the network.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const REPO: &str = env!("CARGO_MANIFEST_DIR");
const VERSION: &str = "1.2.3";
const ASSET: &str = "account-relay-macos-universal";
const FAKE_BINARY: &str = "#!/bin/sh\ncase $1 in install-helper|uninstall-helper) exit 0;; esac\necho \"fake $*\"\nexit 7\n";
const WRONG_SHA: &str = "0000000000000000000000000000000000000000000000000000000000000000";

// -- Harness --
struct Sandbox {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // canonical, because the shim links to its own resolved path (/var -> /private/var)
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("plugin/bin")).unwrap();
        fs::copy(
            Path::new(REPO).join("plugins/account-relay/bin/account-relay"),
            root.join("plugin/bin/account-relay"),
        )
        .unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        Self { _dir: dir, root }
    }

    fn shim(&self) -> PathBuf {
        self.root.join("plugin/bin/account-relay")
    }

    fn link(&self) -> PathBuf {
        self.root.join("home/.local/bin/account-relay")
    }

    fn install_root(&self) -> PathBuf {
        self.root.join("data/account-relay")
    }

    fn installed(&self) -> PathBuf {
        self.install_root().join(VERSION).join("account-relay")
    }

    fn release_dir(&self) -> PathBuf {
        self.root.join("releases")
    }

    fn pin(&self, release_env: &str) {
        fs::write(self.root.join("plugin/release.env"), release_env).unwrap();
    }

    // Publishes the fake binary as the release asset and returns its sha256.
    fn publish(&self) -> String {
        let dir = self.release_dir().join(format!("v{VERSION}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(ASSET), FAKE_BINARY).unwrap();
        sha256(&dir.join(ASSET))
    }

    fn publish_and_pin(&self) {
        let sha = self.publish();
        self.pin(&format!("version={VERSION}\nsha256={sha}\n"));
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_for(&self.shim(), args)
    }

    fn command_for(&self, script: &Path, args: &[&str]) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .arg(script)
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.root.join("home"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env(
                "RELAY_DOWNLOAD_BASE",
                format!("file://{}", self.release_dir().display()),
            )
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn run_with_input(&self, args: &[&str], input: &str) -> Output {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }
}

fn sha256(path: &Path) -> String {
    let out = Command::new("shasum")
        .args(["-a", "256"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap()[..64].to_string()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn entries(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .map(|it| {
            it.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

// -- Download and exec --
#[test]
fn good_hash_installs_under_version_and_passes_args_and_exit_code() {
    let sb = Sandbox::new();
    sb.publish_and_pin();

    let out = sb.run(&["--model", "opus"]);

    assert_eq!(out.status.code(), Some(7), "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "fake --model opus\n");
    assert_eq!(fs::read_to_string(sb.installed()).unwrap(), FAKE_BINARY);
    let mode = fs::metadata(sb.installed()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
    assert_eq!(
        entries(&sb.install_root().join(VERSION)),
        vec!["account-relay"]
    );
}

#[test]
fn good_install_keeps_previous_version_and_removes_older_dirs() {
    let sb = Sandbox::new();
    sb.publish_and_pin();
    // explicit mtimes: the shim ranks version dirs by age
    for (name, stamp) in [("0.8.0", "202001010000"), ("0.9.0", "202101010000")] {
        let dir = sb.install_root().join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("account-relay"), "old").unwrap();
        let status = Command::new("touch")
            .args(["-t", stamp])
            .arg(&dir)
            .status()
            .unwrap();
        assert!(status.success());
    }

    let out = sb.run(&["status"]);

    assert_eq!(out.status.code(), Some(7), "stderr: {}", stderr(&out));
    assert_eq!(entries(&sb.install_root()), vec!["0.9.0", VERSION]);
}

#[test]
fn installed_binary_is_reused_without_download() {
    let sb = Sandbox::new();
    sb.publish_and_pin();
    sb.run(&[]);
    fs::remove_dir_all(sb.release_dir()).unwrap();

    let out = sb.run(&["again"]);

    assert_eq!(out.status.code(), Some(7), "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "fake again\n");
}

#[test]
fn bad_hash_exits_1_and_leaves_no_binary_or_temp_file() {
    let sb = Sandbox::new();
    sb.publish();
    sb.pin(&format!("version={VERSION}\nsha256={WRONG_SHA}\n"));

    let out = sb.run(&["status"]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stderr(&out), "account-relay: checksum mismatch\n");
    assert_eq!(stdout(&out), "", "the binary must never run");
    assert_eq!(
        entries(&sb.install_root().join(VERSION)),
        Vec::<String>::new()
    );
}

#[test]
fn failed_download_exits_1_and_leaves_no_file() {
    let sb = Sandbox::new();
    sb.pin(&format!("version={VERSION}\nsha256={WRONG_SHA}\n"));

    let out = sb.run(&["status"]);

    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).starts_with("account-relay: download failed (curl exit "),
        "{}",
        stderr(&out)
    );
    assert_eq!(stderr(&out).lines().count(), 1);
    assert_eq!(
        entries(&sb.install_root().join(VERSION)),
        Vec::<String>::new()
    );
}

#[test]
fn missing_release_env_says_no_release_pinned() {
    let sb = Sandbox::new();
    sb.publish();

    let out = sb.run(&["status"]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stderr(&out),
        "account-relay: no release pinned; set RELAY_BIN\n"
    );
    assert!(!sb.install_root().exists());
}

#[test]
fn placeholder_release_env_with_empty_sha_says_no_release_pinned() {
    let sb = Sandbox::new();
    sb.publish();
    sb.pin("version=0.0.0\nsha256=\n");

    let out = sb.run(&["status"]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stderr(&out),
        "account-relay: no release pinned; set RELAY_BIN\n"
    );
    assert!(!sb.install_root().exists());
}

#[test]
fn unsafe_version_in_release_env_is_refused() {
    let sb = Sandbox::new();
    sb.pin(&format!("version=../../escape\nsha256={WRONG_SHA}\n"));

    let out = sb.run(&["status"]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stderr(&out), "account-relay: invalid release.env\n");
    assert!(!sb.root.join("data").exists());
}

#[test]
fn non_https_download_base_is_refused() {
    let sb = Sandbox::new();
    sb.publish_and_pin();

    let out = sb
        .command(&["status"])
        .env("RELAY_DOWNLOAD_BASE", "http://127.0.0.1:9/releases")
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stderr(&out),
        "account-relay: RELAY_DOWNLOAD_BASE must start with https:// or file://\n"
    );
    assert!(!sb.installed().exists());
}

#[test]
fn relay_bin_is_executed_without_a_release_pin() {
    let sb = Sandbox::new();

    let out = sb
        .command(&["--version"])
        .env("RELAY_BIN", env!("CARGO_BIN_EXE_account-relay"))
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    assert_eq!(
        stdout(&out),
        format!("account-relay {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert!(!sb.root.join("data").exists());
}

// -- setup --
#[test]
fn setup_yes_creates_then_keeps_then_updates_the_link_and_fetches_the_binary() {
    let sb = Sandbox::new();
    sb.publish_and_pin();
    let link = sb.link().display().to_string();

    let created = sb.run(&["setup", "--yes"]);
    assert_eq!(
        created.status.code(),
        Some(0),
        "stderr: {}",
        stderr(&created)
    );
    assert!(stdout(&created).starts_with(&format!("created: {link}\n")));
    assert_eq!(fs::read_link(sb.link()).unwrap(), sb.shim());
    assert!(sb.installed().exists());

    let unchanged = sb.run(&["setup", "--yes"]);
    assert!(stdout(&unchanged).starts_with(&format!("unchanged: {link}\n")));

    fs::remove_file(sb.link()).unwrap();
    symlink("/old/plugins/x/bin/account-relay", sb.link()).unwrap();
    let updated = sb.run(&["setup", "--yes"]);
    assert!(stdout(&updated).starts_with(&format!("updated: {link}\n")));
    assert_eq!(fs::read_link(sb.link()).unwrap(), sb.shim());
}

#[test]
fn setup_never_replaces_a_real_file() {
    let sb = Sandbox::new();
    sb.publish_and_pin();
    fs::create_dir_all(sb.link().parent().unwrap()).unwrap();
    fs::write(sb.link(), "mine").unwrap();

    let out = sb.run(&["setup", "--yes"]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stderr(&out),
        format!(
            "account-relay: {} exists and is not a link; not replaced\n",
            sb.link().display()
        )
    );
    assert_eq!(fs::read_to_string(sb.link()).unwrap(), "mine");
    assert!(!sb.installed().exists());
}

#[test]
fn setup_without_yes_asks_and_links_only_on_yes() {
    let sb = Sandbox::new();
    sb.publish_and_pin();
    let prompt = format!(
        "Create link {} and set apiKeyHelper in your Claude settings.json? [y/N] ",
        sb.link().display()
    );

    let declined = sb.run_with_input(&["setup"], "n\n");
    assert_eq!(declined.status.code(), Some(0));
    assert_eq!(stdout(&declined), format!("{prompt}cancelled\n"));
    assert!(fs::symlink_metadata(sb.link()).is_err());

    let accepted = sb.run_with_input(&["setup"], " Yes \n");
    assert_eq!(
        accepted.status.code(),
        Some(0),
        "stderr: {}",
        stderr(&accepted)
    );
    assert!(stdout(&accepted).starts_with(&format!("{prompt}created: ")));
    assert_eq!(fs::read_link(sb.link()).unwrap(), sb.shim());
}

#[test]
fn setup_warns_only_when_local_bin_is_not_on_path() {
    let sb = Sandbox::new();
    sb.publish_and_pin();
    let warning = "warning: ~/.local/bin is not in your PATH\n";

    let off_path = sb.run(&["setup", "--yes"]);
    assert!(stdout(&off_path).contains(warning));

    let on_path = sb
        .command(&["setup", "--yes"])
        .env(
            "PATH",
            format!("/usr/bin:{}:/bin", sb.link().parent().unwrap().display()),
        )
        .output()
        .unwrap();
    assert_eq!(on_path.status.code(), Some(0));
    assert!(!stdout(&on_path).contains(warning));
}

#[test]
fn shim_run_through_the_setup_link_finds_its_release_env() {
    let sb = Sandbox::new();
    sb.publish_and_pin();
    sb.run(&["setup", "--yes"]);

    let out = sb.command_for(&sb.link(), &["via-link"]).output().unwrap();

    assert_eq!(out.status.code(), Some(7), "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "fake via-link\n");
}

fn logging_bin(sb: &Sandbox) -> (PathBuf, PathBuf) {
    let bin = sb.root.join("fake-relay");
    let log = sb.root.join("calls.log");
    fs::write(
        &bin,
        format!("#!/bin/sh\necho \"$*\" >> {}\n", log.display()),
    )
    .unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log)
}

fn run_bin(sb: &Sandbox, bin: &Path, args: &[&str], input: &str) -> Output {
    let mut child = sb
        .command(args)
        .env("RELAY_BIN", bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn setup_yes_links_and_runs_install_helper_with_the_link_path() {
    let sb = Sandbox::new();
    let (bin, log) = logging_bin(&sb);
    let out = run_bin(&sb, &bin, &["setup", "--yes"], "");
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    assert_eq!(
        fs::read_to_string(log).unwrap(),
        format!("install-helper {}\n", sb.link().display())
    );
}

#[test]
fn setup_undo_runs_uninstall_helper_and_keeps_the_link() {
    let sb = Sandbox::new();
    let (bin, log) = logging_bin(&sb);
    run_bin(&sb, &bin, &["setup", "--yes"], "");
    let out = run_bin(&sb, &bin, &["setup", "--undo"], "");
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    let text = fs::read_to_string(log).unwrap();
    assert_eq!(text.lines().last(), Some("uninstall-helper"));
    assert!(fs::symlink_metadata(sb.link()).is_ok());
}

#[test]
fn setup_answer_no_runs_nothing() {
    let sb = Sandbox::new();
    let (bin, log) = logging_bin(&sb);
    run_bin(&sb, &bin, &["setup"], "n\n");
    assert!(!log.exists());
}

// -- relink --
#[test]
fn relink_repoints_a_stale_link_without_download() {
    let sb = Sandbox::new();
    sb.publish_and_pin();
    fs::create_dir_all(sb.link().parent().unwrap()).unwrap();
    symlink("/old/plugins/x/bin/account-relay", sb.link()).unwrap();

    let out = sb.run(&["relink"]);

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "");
    assert_eq!(fs::read_link(sb.link()).unwrap(), sb.shim());
    assert!(!sb.root.join("data").exists());
}

#[test]
fn relink_leaves_missing_link_other_link_and_real_file_alone() {
    let sb = Sandbox::new();

    let missing = sb.run(&["relink"]);
    assert_eq!(missing.status.code(), Some(0));
    assert!(fs::symlink_metadata(sb.link()).is_err());

    fs::create_dir_all(sb.link().parent().unwrap()).unwrap();
    symlink("/usr/bin/other", sb.link()).unwrap();
    let other = sb.run(&["relink"]);
    assert_eq!(other.status.code(), Some(0));
    assert_eq!(
        fs::read_link(sb.link()).unwrap(),
        PathBuf::from("/usr/bin/other")
    );

    fs::remove_file(sb.link()).unwrap();
    fs::write(sb.link(), "mine").unwrap();
    let real = sb.run(&["relink"]);
    assert_eq!(real.status.code(), Some(0));
    assert_eq!(stderr(&real), "");
    assert_eq!(fs::read_to_string(sb.link()).unwrap(), "mine");
}

// -- Plugin wiring --
#[test]
fn hooks_json_runs_shim_relink_and_guards_stop_failure() {
    let raw =
        fs::read_to_string(Path::new(REPO).join("plugins/account-relay/hooks/hooks.json")).unwrap();
    let hooks: serde_json::Value = serde_json::from_str(&raw).unwrap();

    let stop = &hooks["hooks"]["StopFailure"][0];
    assert_eq!(stop["matcher"], "rate_limit");
    assert!(
        stop["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains(r#"[ -n "$RELAY_PID" ]"#)
    );
    assert_eq!(
        hooks["hooks"]["SessionStart"][0]["hooks"][0]["command"],
        r#""${CLAUDE_PLUGIN_ROOT}/bin/account-relay" relink"#
    );
}

#[test]
fn shim_is_executable() {
    let shim = Path::new(REPO).join("plugins/account-relay/bin/account-relay");

    let mode = fs::metadata(shim).unwrap().permissions().mode();

    assert_eq!(mode & 0o777, 0o755);
}

// -- pin-release.sh --
struct PinSandbox {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl PinSandbox {
    fn new(sha_file: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir_all(root.join("scripts")).unwrap();
        fs::copy(
            Path::new(REPO).join("scripts/pin-release.sh"),
            root.join("scripts/pin-release.sh"),
        )
        .unwrap();
        fs::create_dir_all(root.join("plugins/account-relay/.claude-plugin")).unwrap();
        fs::copy(
            Path::new(REPO).join("plugins/account-relay/.claude-plugin/plugin.json"),
            root.join("plugins/account-relay/.claude-plugin/plugin.json"),
        )
        .unwrap();
        let release = root.join(format!("releases/v{VERSION}"));
        fs::create_dir_all(&release).unwrap();
        fs::write(release.join(format!("{ASSET}.sha256")), sha_file).unwrap();
        Self { _dir: dir, root }
    }

    fn run(&self, version: &str) -> Output {
        Command::new("/bin/sh")
            .arg(self.root.join("scripts/pin-release.sh"))
            .arg(version)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env(
                "RELAY_DOWNLOAD_BASE",
                format!("file://{}", self.root.join("releases").display()),
            )
            .output()
            .unwrap()
    }

    fn release_env(&self) -> Option<String> {
        fs::read_to_string(self.root.join("plugins/account-relay/release.env")).ok()
    }

    fn plugin_version(&self) -> serde_json::Value {
        let raw = fs::read_to_string(
            self.root
                .join("plugins/account-relay/.claude-plugin/plugin.json"),
        )
        .unwrap();
        serde_json::from_str::<serde_json::Value>(&raw).unwrap()["version"].clone()
    }
}

#[test]
fn pin_release_writes_release_env_and_plugin_version() {
    let sha = "ab".repeat(32);
    let pin = PinSandbox::new(&format!("{sha}  {ASSET}\n"));

    let out = pin.run(VERSION);

    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    assert_eq!(
        pin.release_env().unwrap(),
        format!("version={VERSION}\nsha256={sha}\n")
    );
    assert_eq!(pin.plugin_version(), VERSION);
}

#[test]
fn pin_release_refuses_a_bad_version() {
    let pin = PinSandbox::new(&format!("{}  {ASSET}\n", "ab".repeat(32)));
    let before = pin.plugin_version();

    let out = pin.run("1.2");

    assert_eq!(out.status.code(), Some(1));
    assert!(pin.release_env().is_none());
    assert_eq!(pin.plugin_version(), before);
}

#[test]
fn pin_release_refuses_a_sha_file_that_is_not_64_hex() {
    let pin = PinSandbox::new("not-a-hash  account-relay-macos-universal\n");
    let before = pin.plugin_version();

    let out = pin.run(VERSION);

    assert_eq!(out.status.code(), Some(1));
    assert!(pin.release_env().is_none());
    assert_eq!(pin.plugin_version(), before);
}
