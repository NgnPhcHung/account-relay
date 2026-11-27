use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

// -- Types (rev 1 JSON shape) --
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AccountState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub five_hour_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub five_hour_resets_at: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weekly_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weekly_resets_at: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invalid: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub version: u8,
    pub active: Option<String>,
    pub accounts: BTreeMap<String, AccountState>,
}

// -- Paths --
pub fn state_dir(xdg_state_home: Option<&str>, home: &Path) -> PathBuf {
    match xdg_state_home.filter(|x| !x.is_empty()) {
        Some(xdg) => Path::new(xdg).join("account-relay"),
        None => home.join(".local/state/account-relay"),
    }
}

fn empty_state() -> State {
    State {
        version: 1,
        active: None,
        accounts: BTreeMap::new(),
    }
}

// -- Read / write --
pub fn read_state(dir: &Path) -> io::Result<State> {
    let file = dir.join("state.json");
    let raw = match fs::read_to_string(&file) {
        Ok(raw) => raw,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(empty_state()),
        Err(e) => return Err(e),
    };
    // wrong shape is as dangerous to callers as bad JSON, so both are corrupt
    if let Ok(state) = serde_json::from_str::<State>(&raw) {
        return Ok(state);
    }
    // keep the corrupt file so the user can inspect it
    let epoch = jiff::Timestamp::now().as_millisecond();
    fs::rename(&file, dir.join(format!("state.json.corrupt-{epoch}")))?;
    Ok(empty_state())
}

pub fn write_state(dir: &Path, s: &State) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    // tmp + rename so a concurrent reader never sees a half-written file
    let tmp = dir.join(format!("state.json.{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(format!("{}\n", serde_json::to_string_pretty(s)?).as_bytes())?;
    fs::rename(&tmp, dir.join("state.json"))
}

// shortcut: read-modify-write without a lock, last writer wins; add a lock file if lost updates show up
pub fn update_state(dir: &Path, f: impl FnOnce(&mut State)) -> io::Result<State> {
    let mut state = read_state(dir)?;
    f(&mut state);
    write_state(dir, &state)?;
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn empty() -> State {
        State {
            version: 1,
            active: None,
            accounts: BTreeMap::new(),
        }
    }
    fn names(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }
    fn is_corrupt_name(name: &str) -> bool {
        name.strip_prefix("state.json.corrupt-")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    }
    fn write_raw(dir: &Path, raw: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("state.json"), raw).unwrap();
    }

    #[test]
    fn state_dir_xdg_state_home_else_home_local_state() {
        assert_eq!(
            state_dir(Some("/x"), Path::new("/h")),
            PathBuf::from("/x/account-relay")
        );
        assert_eq!(
            state_dir(None, Path::new("/h")),
            PathBuf::from("/h/.local/state/account-relay")
        );
    }

    #[test]
    fn read_state_missing_file_is_empty_state() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            read_state(&tmp.path().join("account-relay")).unwrap(),
            empty()
        );
    }

    #[test]
    fn write_state_then_read_state_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("account-relay");
        let s = State {
            version: 1,
            active: Some("work".into()),
            accounts: BTreeMap::from([(
                "work".to_string(),
                AccountState {
                    five_hour_pct: Some(5.0),
                    ..Default::default()
                },
            )]),
        };
        write_state(&dir, &s).unwrap();
        assert_eq!(read_state(&dir).unwrap(), s);
    }

    #[test]
    fn write_state_file_0600_dir_0700_no_tmp_left() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("account-relay");
        write_state(&dir, &empty()).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir.join("state.json")), 0o600);
        assert_eq!(mode(&dir), 0o700);
        assert!(!names(&dir).iter().any(|n| n.ends_with(".tmp")));
    }

    #[test]
    fn read_state_corrupt_file_moved_aside_empty_state_returned() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("account-relay");
        write_raw(&dir, "{not json");
        assert_eq!(read_state(&dir).unwrap(), empty());
        assert!(names(&dir).iter().any(|n| is_corrupt_name(n)));
        assert!(!names(&dir).contains(&"state.json".to_string()));
    }

    #[test]
    fn read_state_valid_json_wrong_shape_treated_as_corrupt() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("account-relay");
        write_raw(&dir, "null");
        assert_eq!(read_state(&dir).unwrap(), empty());
        assert!(names(&dir).iter().any(|n| is_corrupt_name(n)));
    }

    #[test]
    fn read_state_other_read_error_is_returned_not_hidden() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("account-relay");
        fs::create_dir_all(dir.join("state.json")).unwrap();
        assert!(read_state(&dir).is_err());
        assert!(dir.join("state.json").is_dir());
    }

    #[test]
    fn update_state_applies_fn_persists_and_returns_new_state() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("account-relay");
        let r = update_state(&dir, |s| s.active = Some("personal".into())).unwrap();
        assert_eq!(r.active.as_deref(), Some("personal"));
        assert_eq!(
            read_state(&dir).unwrap().active.as_deref(),
            Some("personal")
        );
    }
}
