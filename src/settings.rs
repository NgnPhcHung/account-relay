use serde_json::{Map, Value};
use std::ffi::OsString;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const HELPER_KEY: &str = "apiKeyHelper";
const TTL_KEY: &str = "CLAUDE_CODE_API_KEY_HELPER_TTL_MS";
const RELAY_HELPER_KEY: &str = "RELAY_HELPER";

// -- Paths --
pub fn settings_path(config_dir: Option<&str>, home: &Path) -> PathBuf {
    match config_dir.filter(|d| !d.is_empty()) {
        Some(dir) => Path::new(dir).join("settings.json"),
        None => home.join(".claude/settings.json"),
    }
}

// single quotes so a path with spaces survives the shell Claude Code runs the helper in
pub fn helper_command(link: &Path) -> io::Result<String> {
    match link.to_str() {
        Some(path) if !path.contains('\'') => Ok(format!("'{path}' key")),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "helper path must be UTF-8 and hold no single quote",
        )),
    }
}

// matches any install path, so a moved plugin dir is still recognised as ours
fn is_ours(helper: &Value) -> bool {
    helper
        .as_str()
        .is_some_and(|c| c.ends_with("account-relay' key") || c.ends_with("account-relay key"))
}

// -- Pure edits --
pub fn with_helper(mut settings: Value, command: &str) -> io::Result<Value> {
    let root = settings.as_object_mut().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "settings root is not an object")
    })?;
    if root.get(HELPER_KEY).is_some_and(|h| !is_ours(h)) {
        return Err(io::Error::other(
            "apiKeyHelper is already set to another command; not replaced",
        ));
    }
    root.insert(HELPER_KEY.into(), command.into());
    let env = root
        .entry("env")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "settings env is not an object")
        })?;
    env.insert(TTL_KEY.into(), "60000".into());
    env.insert(RELAY_HELPER_KEY.into(), "1".into());
    Ok(settings)
}

pub fn without_helper(mut settings: Value) -> Value {
    let Some(root) = settings.as_object_mut() else {
        return settings;
    };
    // the env keys belong to a foreign helper's setup too, so leave everything alone
    if root.get(HELPER_KEY).is_some_and(|h| !is_ours(h)) {
        return settings;
    }
    // shift_remove keeps the order of the remaining keys
    root.shift_remove(HELPER_KEY);
    if let Some(env) = root.get_mut("env").and_then(Value::as_object_mut) {
        let removed_ttl = env.shift_remove(TTL_KEY).is_some();
        let removed_flag = env.shift_remove(RELAY_HELPER_KEY).is_some();
        // a user's own empty env is not ours to drop
        if (removed_ttl || removed_flag) && env.is_empty() {
            root.shift_remove("env");
        }
    }
    settings
}

// -- File edit --
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    name.into()
}

// shortcut: read-modify-write without a lock, a concurrent Claude Code write can be lost; add a lock if that shows up
pub fn edit_settings(path: &Path, f: impl FnOnce(Value) -> io::Result<Value>) -> io::Result<bool> {
    let old = match fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    // strict JSON: a file we cannot parse is never rewritten, so a comment or trailing comma is an error
    let before = match &old {
        Some(bytes) => serde_json::from_slice(bytes).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is not valid JSON: {e}", path.display()),
            )
        })?,
        None => Value::Object(Map::new()),
    };
    let after = f(before.clone())?;
    if after == before {
        return Ok(false);
    }
    // write through a symlink (dotfiles setups) instead of replacing the link with a file
    let target = match old {
        Some(_) => fs::canonicalize(path)?,
        None => path.to_path_buf(),
    };
    if old.is_some() {
        fs::copy(&target, with_suffix(&target, ".bak-account-relay"))?;
    }
    if let Some(dir) = target.parent() {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    // tmp + rename so Claude Code never reads a half-written file
    let tmp = with_suffix(&target, &format!(".{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(format!("{}\n", serde_json::to_string_pretty(&after)?).as_bytes())?;
    fs::rename(&tmp, &target)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    const OURS: &str = "'/Users/me/Library/Application Support/plugin/account-relay' key";
    const FOREIGN: &str = "/usr/local/bin/vault-key";

    fn backup(path: &Path) -> PathBuf {
        path.with_file_name("settings.json.bak-account-relay")
    }

    #[test]
    fn with_helper_adds_keys_and_keeps_others() {
        let before = json!({"model": "opus", "env": {"FOO": "1"}});

        let after = with_helper(before, OURS).unwrap();

        assert_eq!(
            after,
            json!({"model": "opus", "apiKeyHelper": OURS,
                "env": {"FOO": "1", "CLAUDE_CODE_API_KEY_HELPER_TTL_MS": "60000", "RELAY_HELPER": "1"}})
        );
        let keys: Vec<&String> = after.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["model", "env", "apiKeyHelper"]);
    }

    #[test]
    fn with_helper_twice_gives_the_same_value() {
        let once = with_helper(json!({"model": "opus"}), OURS).unwrap();

        let twice = with_helper(once.clone(), OURS).unwrap();

        assert_eq!(twice, once);
        assert_eq!(twice.to_string(), once.to_string());
    }

    #[test]
    fn with_helper_refuses_a_foreign_api_key_helper() {
        let before = json!({"apiKeyHelper": FOREIGN});

        let e = with_helper(before, OURS).unwrap_err();

        assert_eq!(
            e.to_string(),
            "apiKeyHelper is already set to another command; not replaced"
        );
    }

    #[test]
    fn with_helper_updates_our_old_path_and_rejects_bad_shapes() {
        let old = json!({"apiKeyHelper": "/old/bin/account-relay key", "model": "opus"});
        let after = with_helper(old, OURS).unwrap();
        assert_eq!(after["apiKeyHelper"], OURS);
        let keys: Vec<&String> = after.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["apiKeyHelper", "model", "env"]);

        assert!(with_helper(json!([]), OURS).is_err());
        assert!(with_helper(json!({"env": "x"}), OURS).is_err());
    }

    #[test]
    fn without_helper_removes_only_our_keys_and_empty_env() {
        let installed = with_helper(json!({"model": "opus", "env": {"FOO": "1"}}), OURS).unwrap();
        assert_eq!(
            without_helper(installed),
            json!({"model": "opus", "env": {"FOO": "1"}})
        );

        let only_ours = with_helper(json!({}), OURS).unwrap();
        assert_eq!(without_helper(only_ours), json!({}));

        let user_empty_env = json!({"env": {}});
        assert_eq!(without_helper(user_empty_env.clone()), user_empty_env);
    }

    #[test]
    fn without_helper_keeps_a_foreign_api_key_helper() {
        let before = json!({"apiKeyHelper": FOREIGN,
            "env": {"RELAY_HELPER": "1", "CLAUDE_CODE_API_KEY_HELPER_TTL_MS": "60000"}});

        assert_eq!(without_helper(before.clone()), before);
        assert_eq!(without_helper(json!([1])), json!([1]));
    }

    #[test]
    fn edit_settings_keeps_key_order() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("settings.json");
        fs::write(&path, r#"{"z":1,"a":2}"#).unwrap();

        assert!(edit_settings(&path, |s| with_helper(s, OURS)).unwrap());

        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("{\n  \"z\": 1,\n  \"a\": 2,"), "{text}");
        assert!(text.ends_with("}\n"));
    }

    #[test]
    fn edit_settings_invalid_json_is_an_error_and_file_untouched() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("settings.json");
        for raw in ["{ // c\n}", "{\"a\": 1,}\n"] {
            fs::write(&path, raw).unwrap();

            let e = edit_settings(&path, |s| with_helper(s, OURS)).unwrap_err();

            assert_eq!(e.kind(), io::ErrorKind::InvalidData);
            assert_eq!(fs::read(&path).unwrap(), raw.as_bytes());
            assert!(!backup(&path).exists());
        }
    }

    #[test]
    fn edit_settings_missing_file_is_created_without_backup() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("new-dir/settings.json");

        assert!(edit_settings(&path, |s| with_helper(s, OURS)).unwrap());

        let written: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(written, with_helper(json!({}), OURS).unwrap());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!backup(&path).exists());
        let names: Vec<_> = fs::read_dir(path.parent().unwrap()).unwrap().collect();
        assert_eq!(names.len(), 1);
    }

    #[test]
    fn edit_settings_change_backs_up_the_old_file() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("settings.json");
        let raw = "{ \"model\" : \"opus\" }";
        fs::write(&path, raw).unwrap();

        assert!(edit_settings(&path, |s| with_helper(s, OURS)).unwrap());

        assert_eq!(fs::read(backup(&path)).unwrap(), raw.as_bytes());
        let written: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(written["apiKeyHelper"], OURS);
    }

    #[test]
    fn edit_settings_no_change_does_not_write() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("settings.json");
        let raw = "{\"model\":\"opus\"}";
        fs::write(&path, raw).unwrap();
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();

        assert!(!edit_settings(&path, |s| Ok(without_helper(s))).unwrap());

        assert_eq!(fs::read(&path).unwrap(), raw.as_bytes());
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), mtime);
        assert!(!backup(&path).exists());
    }

    #[test]
    fn edit_settings_error_from_the_edit_does_not_write() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("settings.json");
        let raw = format!("{{\"apiKeyHelper\": \"{FOREIGN}\"}}");
        fs::write(&path, &raw).unwrap();

        assert!(edit_settings(&path, |s| with_helper(s, OURS)).is_err());

        assert_eq!(fs::read(&path).unwrap(), raw.as_bytes());
        assert!(!backup(&path).exists());
    }

    #[test]
    fn edit_settings_writes_through_a_symlink() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("dotfiles/settings.json");
        fs::create_dir(d.path().join("dotfiles")).unwrap();
        fs::write(&real, "{}").unwrap();
        let link = d.path().join("settings.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        assert!(edit_settings(&link, |s| with_helper(s, OURS)).unwrap());

        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        let written: Value = serde_json::from_slice(&fs::read(&real).unwrap()).unwrap();
        assert_eq!(written["apiKeyHelper"], OURS);
    }

    #[test]
    fn settings_path_uses_config_dir_else_home() {
        let home = Path::new("/Users/me");
        assert_eq!(
            settings_path(Some("/cfg"), home),
            PathBuf::from("/cfg/settings.json")
        );
        assert_eq!(
            settings_path(Some(""), home),
            PathBuf::from("/Users/me/.claude/settings.json")
        );
        assert_eq!(
            settings_path(None, home),
            PathBuf::from("/Users/me/.claude/settings.json")
        );
    }

    #[test]
    fn helper_command_quotes_the_path_and_refuses_a_quote() {
        let link = Path::new("/Users/me/Library/Application Support/plugin/account-relay");
        assert_eq!(
            helper_command(link).unwrap(),
            "'/Users/me/Library/Application Support/plugin/account-relay' key"
        );

        let e = helper_command(Path::new("/Users/me/it's/account-relay")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);

        use std::os::unix::ffi::OsStrExt;
        let not_utf8 = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/\xff/account-relay"));
        assert_eq!(
            helper_command(not_utf8).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
