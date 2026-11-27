use std::fmt;
use std::io::{self, Write};
use std::process::{Command, Output, Stdio};

// -- Validation --
const TOKEN_PREFIX: &str = "sk-ant-oat01-";
const TOKEN_MIN_LENGTH: usize = 100;
const NOT_FOUND: i32 = 44;
const SECURITY: &str = "/usr/bin/security";

// macOS short user names use this same charset, so one check covers label and account
fn is_plain_word(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn assert_label(label: &str) -> Result<(), KeychainError> {
    if is_plain_word(label) && label.len() <= 64 {
        return Ok(());
    }
    Err(KeychainError::InvalidLabel(label.to_string()))
}

pub fn service_name(label: &str) -> Result<String, KeychainError> {
    assert_label(label)?;
    Ok(format!("account-relay-{label}"))
}

// The account goes unquoted into the `security -i` command line, so it must be a plain word.
fn assert_account(account: &str) -> Result<(), KeychainError> {
    if account.is_empty() {
        return Err(KeychainError::UserNotSet);
    }
    if !is_plain_word(account) {
        return Err(KeychainError::InvalidUser(account.to_string()));
    }
    Ok(())
}

// -- Token --
pub struct Token(String);

impl Token {
    pub fn parse(raw: &str) -> Option<Token> {
        let rest = raw.strip_prefix(TOKEN_PREFIX)?;
        let is_valid = !rest.is_empty()
            && raw.len() >= TOKEN_MIN_LENGTH
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
        is_valid.then(|| Token(raw.to_string()))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(***)")
    }
}

// -- Errors --
#[derive(Debug)]
pub enum KeychainError {
    InvalidLabel(String),
    UserNotSet,
    InvalidUser(String),
    // only the exit code and stderr of `security`, never its input
    Security {
        command: &'static str,
        code: Option<i32>,
        stderr: String,
    },
}

impl fmt::Display for KeychainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLabel(label) => write!(f, "invalid label: {label:?}"),
            Self::UserNotSet => f.write_str("USER is not set"),
            Self::InvalidUser(user) => write!(f, "invalid user name: {user:?}"),
            Self::Security {
                command,
                code,
                stderr,
            } => {
                let code = code.map_or("signal".to_string(), |c| c.to_string());
                write!(f, "security {command} failed (exit {code}): {stderr}")
            }
        }
    }
}

impl std::error::Error for KeychainError {}

// -- Keychain --
// stdout/stderr always piped: the token must never reach the terminal
fn security(args: &[&str], input: Option<&str>) -> io::Result<Output> {
    let mut child = Command::new(SECURITY)
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin.write_all(input.as_bytes())?;
    }
    child.wait_with_output()
}

fn run(command: &'static str, args: &[&str], input: Option<&str>) -> Result<Output, KeychainError> {
    security(args, input).map_err(|e| KeychainError::Security {
        command,
        code: None,
        stderr: e.to_string(),
    })
}

fn fail(command: &'static str, out: &Output) -> KeychainError {
    KeychainError::Security {
        command,
        code: out.status.code(),
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    }
}

pub fn read_token(label: &str, account: &str) -> Result<Option<Token>, KeychainError> {
    let service = service_name(label)?;
    assert_account(account)?;
    let command = "find-generic-password";
    let out = run(
        command,
        &[command, "-a", account, "-s", &service, "-w"],
        None,
    )?;
    match out.status.code() {
        Some(0) => Ok(Some(Token(
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
        ))),
        Some(NOT_FOUND) => Ok(None),
        _ => Err(fail(command, &out)),
    }
}

pub fn store_token(label: &str, account: &str, token: &Token) -> Result<(), KeychainError> {
    let service = service_name(label)?;
    assert_account(account)?;
    let command = "add-generic-password";
    // `security -i` reads the command from stdin, so the token never shows up in argv / `ps`.
    // Label, account and token are charset-checked, so the security parser needs no quoting.
    let input = format!(
        "{command} -U -a {account} -s {service} -w {}\n",
        token.expose()
    );
    let out = run(command, &["-i"], Some(&input))?;
    if out.status.success() {
        return Ok(());
    }
    // defensive: `security` has not been seen to echo its input, but an error must never carry the token
    let stderr = String::from_utf8_lossy(&out.stderr)
        .trim()
        .replace(token.expose(), "***");
    Err(KeychainError::Security {
        command,
        code: out.status.code(),
        stderr,
    })
}

pub fn delete_token(label: &str, account: &str) -> Result<bool, KeychainError> {
    let service = service_name(label)?;
    assert_account(account)?;
    let command = "delete-generic-password";
    let out = run(command, &[command, "-a", account, "-s", &service], None)?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(NOT_FOUND) => Ok(false),
        _ => Err(fail(command, &out)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCOUNT: &str = "relayuser";

    fn fake_token(len: usize) -> String {
        format!("sk-ant-oat01-{}", "a".repeat(len - "sk-ant-oat01-".len()))
    }

    #[test]
    fn assert_label_accepts_valid_labels() {
        assert!(assert_label("work").is_ok());
        assert!(assert_label("a.b-c_1").is_ok());
    }

    #[test]
    fn assert_label_rejects_invalid_labels() {
        for l in ["", "a b", "../x", &"a".repeat(65)] {
            let e = assert_label(l).unwrap_err();
            assert!(e.to_string().starts_with("invalid label"), "{e}");
        }
    }

    #[test]
    fn service_name_prefixes_label_and_rejects_invalid() {
        assert_eq!(service_name("work").unwrap(), "account-relay-work");
        let e = service_name("a b").unwrap_err();
        assert!(e.to_string().contains("invalid label"));
    }

    #[test]
    fn token_parse_rejects_a_bad_token() {
        assert!(Token::parse("short").is_none());
        assert!(Token::parse("sk-ant-oat01-tooShort").is_none());
        assert!(Token::parse(&fake_token(99)).is_none());
        assert!(Token::parse(&format!("{}!", fake_token(100))).is_none());
        assert!(Token::parse(&format!("{} ", fake_token(100))).is_none());
        assert!(Token::parse(&fake_token(100).replace("oat01", "oat02")).is_none());
    }

    #[test]
    fn token_parse_accepts_prefix_plus_allowed_chars_from_100_chars() {
        let raw = format!("{}-_B9", fake_token(100));
        assert_eq!(Token::parse(&raw).unwrap().expose(), raw);
        assert!(Token::parse(&fake_token(100)).is_some());
    }

    #[test]
    fn token_debug_hides_the_token_text() {
        let raw = fake_token(100);
        let shown = format!("{:?}", Token::parse(&raw).unwrap());
        assert_eq!(shown, "Token(***)");
        assert!(!shown.contains("aaaa"));
    }

    #[test]
    fn store_token_rejects_an_unsafe_account_before_calling_security() {
        let token = Token::parse(&fake_token(100)).unwrap();
        let e = store_token("work", "a b\nadd-generic-password", &token).unwrap_err();
        assert!(e.to_string().starts_with("invalid user name"), "{e}");
        assert!(!e.to_string().contains("aaaa"));
        assert_eq!(
            read_token("work", "").unwrap_err().to_string(),
            "USER is not set"
        );
    }

    #[test]
    fn invalid_label_errors_before_calling_security() {
        let token = Token::parse(&fake_token(100)).unwrap();
        assert!(read_token("a b", ACCOUNT).is_err());
        assert!(store_token("../x", ACCOUNT, &token).is_err());
        assert!(delete_token("", ACCOUNT).is_err());
    }

    // -- Real Keychain (RELAY_KEYCHAIN_TEST=1 cargo test -- --ignored keychain) --
    struct DeleteOnDrop<'a> {
        label: &'a str,
        account: &'a str,
    }
    impl Drop for DeleteOnDrop<'_> {
        fn drop(&mut self) {
            let _ = delete_token(self.label, self.account);
        }
    }

    #[test]
    #[ignore = "touches the real Keychain; run with RELAY_KEYCHAIN_TEST=1 and --ignored"]
    fn keychain_round_trip_store_read_delete() {
        if std::env::var("RELAY_KEYCHAIN_TEST").as_deref() != Ok("1") {
            return;
        }
        let account = std::env::var("USER").expect("USER is not set");
        let label = format!("test-{}", std::process::id());
        let _guard = DeleteOnDrop {
            label: &label,
            account: &account,
        };
        let first = fake_token(108);
        let second = format!("{}b", &first[..first.len() - 1]);

        store_token(&label, &account, &Token::parse(&first).unwrap()).unwrap();
        assert_eq!(
            read_token(&label, &account).unwrap().unwrap().expose(),
            first
        );
        // -U updates in place
        store_token(&label, &account, &Token::parse(&second).unwrap()).unwrap();
        assert_eq!(
            read_token(&label, &account).unwrap().unwrap().expose(),
            second
        );
        assert!(delete_token(&label, &account).unwrap());
        assert!(read_token(&label, &account).unwrap().is_none());
        assert!(!delete_token(&label, &account).unwrap());
    }
}
