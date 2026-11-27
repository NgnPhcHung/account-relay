# account-relay

[![CI](https://github.com/NgnPhcHung/account-relay/actions/workflows/ci.yml/badge.svg)](https://github.com/NgnPhcHung/account-relay/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/NgnPhcHung/account-relay)](https://github.com/NgnPhcHung/account-relay/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Use your own personal and work Claude accounts in one Claude Code session.
When one account gets close to its usage limit, account-relay switches to the next one and resumes your session.

![account-relay demo: a session on one account is switched to the other account and resumes](assets/demo.gif)
<sub>Demo: the switch is forced with a signal to keep the recording short; a real switch happens near the usage limit.</sub>

## Why

- No manual `/login` when you hit the limit in the middle of a task.
- The session resumes on its own, with a prompt to continue the cut-off work.
- A status line that shows the 5-hour and weekly usage of the active account.
- Tokens stay in the macOS Keychain. They never appear in `ps`, logs or files.
- One prebuilt Rust binary. No Node or Python needed.

## Before you use it

account-relay is for accounts you own, such as one personal and one work account.
Read Anthropic's Consumer Terms and Usage Policy first. You are responsible for following them.

## Requirements

- macOS (no runtime needed: the plugin downloads one prebuilt binary)
- Claude Code

## Install

In Claude Code, run:

```
/plugin marketplace add NgnPhcHung/account-relay
/plugin install account-relay@account-relay
/account-relay:setup
```

Setup asks before it adds a link in `~/.local/bin`. Make sure that folder is in your PATH.
It also downloads the binary for the pinned release and checks its SHA-256.

## Add accounts

Run this in your own terminal, once for each account:

```
account-relay add <label>
```

This runs `claude setup-token`. Log in to the right account in the browser each time.

## Use

Run `account-relay` instead of `claude`. It takes the same arguments.
`account-relay status` shows the usage of all accounts.

## Status line for every session

The status line also works in plain `claude` sessions, without the launcher.
There it shows your login name and usage, and it does not change any relay state.
Add this to `~/.claude/settings.json`:

    "statusLine": { "type": "command", "command": "~/.local/bin/account-relay statusline" }

## How it works

- It starts `claude` with the token of one account.
- The status line reports your usage.
- At the threshold, it stops `claude` and picks the account with the most room.
- Hitting the limit (100%) before the threshold check also switches.
- If all accounts are at the limit, it waits for the nearest reset.
- After a switch, it stays on the new account, even when the old one resets.
- The reply that was cut off is lost.
- It starts `claude` again with `--resume` and asks it to continue.

Plain `claude` sessions are not changed. The hooks do nothing without the launcher.

## Config

- `RELAY_THRESHOLD`: percent from 1 to 100. The default is 95.

## Security

- Tokens are stored only in the macOS Keychain.
- The state file holds no secrets. It has usage numbers only.
- To remove an account, run `account-relay remove <label>`.
- To revoke a token, revoke it in your claude.ai account settings.
- See SECURITY.md for details and how to report a problem.

## Development

You need Rust stable. Run `cargo test`.
`npm install` only sets up the Husky pre-commit hook.
To run your own build through the plugin, set `RELAY_BIN=$PWD/target/debug/account-relay`.
Then nothing is downloaded.

## Feedback and contributing

Issues and ideas are welcome. Open an issue, even for a small question or a different use case.
Pull requests are welcome too: run `cargo test` before you open one.
For security problems, see `SECURITY.md`.

## License

MIT. See `LICENSE`.
