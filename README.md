# account-relay

[![CI](https://github.com/NgnPhcHung/account-relay/actions/workflows/ci.yml/badge.svg)](https://github.com/NgnPhcHung/account-relay/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/NgnPhcHung/account-relay)](https://github.com/NgnPhcHung/account-relay/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Use your own personal and work Claude accounts in one Claude Code session.
When one account gets close to its usage limit, account-relay switches to the next one in the same session.

![account-relay demo: a session on one account is switched to the other account and resumes](assets/demo.gif)
<sub>Demo: the switch is forced with a signal to keep the recording short; a real switch happens near the usage limit.</sub>

## Why

- No manual `/login` when you hit the limit in the middle of a task.
- The session resumes on its own, with a prompt to continue the cut-off work.
- A status line that shows the 5-hour and weekly usage of the active account.
- Tokens stay in the macOS Keychain. They never appear in `ps`, logs or files. Claude Code reads the token from the helper output.
- One prebuilt Rust binary. No Node or Python needed.

## Before you use it

account-relay is for accounts you own, such as one personal and one work account.
Read Anthropic's Consumer Terms and Usage Policy first. You are responsible for following them.

## Requirements

- Claude Code

## Install

In Claude Code, run:

```
/plugin marketplace add NgnPhcHung/account-relay
/plugin install account-relay@account-relay
/account-relay:setup
```

Setup asks before it adds a link in `~/.local/bin` and sets `apiKeyHelper` in your Claude `settings.json`.
It refuses if you already have your own `apiKeyHelper`.
Make sure `~/.local/bin` is in your PATH.
It also downloads the binary for the pinned release and checks its SHA-256.

## Add accounts

Run this in your own terminal, once for each account:

```
account-relay add <label>
```

This runs `claude setup-token`. Log in to the right account in the browser each time.

## Use

There are two ways to use it. Pick one.

| | Launcher | Helper |
|---|---|---|
| Start a session | `account-relay` instead of `claude` | plain `claude` |
| Switch near the limit | restarts `claude` with `--resume` and resends the cut-off reply | same session, new token within 60 seconds |
| claude.ai connectors | off only in relay sessions | off in every session |
| Needs `apiKeyHelper` in `settings.json` | no | yes |

### Launcher

Type `account-relay` where you would type `claude`. It takes the same arguments:

```
account-relay
account-relay --continue
account-relay --resume <session-id>
```

Plain `claude` sessions keep your normal claude.ai login and its connectors.
If you only use the launcher, you can remove the `apiKeyHelper` line that setup added to `settings.json`.

### Helper

Keep typing `claude`. After setup, every plain `claude` session uses the active relay account.
Near the usage limit, the relay moves to the account with the most room. The same session picks up the new token within 60 seconds. You do not restart.
At a hard limit, the session stops with an error. Wait up to 60 seconds, then send your message again.

### Check it

- In Claude Code, `/status` shows `Auth token: CLAUDE_CODE_OAUTH_TOKEN` in a launcher session. If it shows your claude.ai login, the session is not on the relay.
- `account-relay status` shows the usage of all accounts. `*` marks the active one.
- To read live usage for one account: `account-relay refresh --label <label>`.
- These are shell commands, not slash commands. From the Claude Code prompt, type `! account-relay status`.

## Status line for every session

Add this to `~/.claude/settings.json`:

    "statusLine": { "type": "command", "command": "~/.local/bin/account-relay statusline" }

After setup, it shows the relay account and its saved usage. `~` means the number is saved, not live.
Without setup, it shows your login name and usage, and it does not change any relay state.

## How it works

- It starts `claude` with the token of one account.
- The status line reports your usage.
- At the threshold, it stops `claude` and picks the account with the most room.
- Hitting the limit (100%) before the threshold check also switches.
- If all accounts are at the limit, it waits for the nearest reset.
- After a switch, it stays on the new account, even when the old one resets.
- The reply that was cut off is lost.
- It starts `claude` again with `--resume` and asks it to continue.

With the helper (after setup):

- Claude Code runs `account-relay key` as its `apiKeyHelper` and reads the token from its output.
- A background refresh checks usage at most every 5 minutes.
- Near the threshold, it moves the active account to the one with the most room.
- Claude Code asks the helper again within 60 seconds, so the same session gets the new token.
- At a hard limit, the StopFailure hook marks the account and switches. You resend the message.

## Uninstall

Run `account-relay setup --undo` before you uninstall the plugin.
If you do not, every session fails with an apiKeyHelper error.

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
