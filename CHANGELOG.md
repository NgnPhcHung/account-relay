# Changelog

## 0.2.0
- Plain `claude` sessions switch accounts in place, with no restart, through `apiKeyHelper`.
- `/account-relay:setup` writes `settings.json`; `account-relay setup --undo` removes it.
- The StopFailure hook marks the limited account and switches in helper mode.
- Warm-up uses a private config dir.
- The status line shows the relay account in helper mode.

## 0.1.1
- The status line works in plain `claude` sessions: it shows your login name and does not write relay state.
- Fixed a race in a test fixture that made tests fail at random.

## 0.1.0
- First release: account switching, resume, status line, warm-up, macOS Keychain storage.
