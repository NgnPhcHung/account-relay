# Security

## How tokens are handled

- Tokens come from `claude setup-token` and are stored only in the macOS Keychain, through `/usr/bin/security`.
- A token is written through stdin, never as a command argument, so it does not show in `ps`.
- `claude` gets the token in the `CLAUDE_CODE_OAUTH_TOKEN` environment variable of its own process only. In helper mode, Claude Code reads the token from the stdout of `account-relay key`.
- The state file (`~/.local/state/account-relay/state.json`, mode 0600) holds usage numbers only.
- The binary is downloaded from GitHub Releases and checked against a SHA-256 that is pinned in this repository.

## Reporting a problem

Please do not open a public issue for a security problem.
Use GitHub's private vulnerability reporting: Security tab, then "Report a vulnerability".
