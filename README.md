# account-relay

## What it does

account-relay is a plugin for Claude Code. It switches between your Claude Pro accounts.
It switches when an account reaches 95% of the 5-hour or weekly limit.
Then it resumes your session on the next account.

## Requirements

- macOS (no runtime needed: the plugin downloads one prebuilt binary)
- Claude Code

## Install

In Claude Code, run:

```
/plugin marketplace add NgnPhcHung/claude_switch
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

## Note

Using more than one account may be against Anthropic's terms. Check the Consumer Terms and Usage Policy before you use this.

## Development

You need Rust stable. Run `cargo test`.
`npm install` only sets up the Husky pre-commit hook.
To run your own build through the plugin, set `RELAY_BIN=$PWD/target/debug/account-relay`.
Then nothing is downloaded.

## License

MIT. See `LICENSE`.
