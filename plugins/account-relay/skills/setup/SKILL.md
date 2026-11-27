---
description: Link the account-relay launcher into ~/.local/bin so you can run `account-relay` in a terminal.
disable-model-invocation: true
---

Set up account-relay.

1. Ask the user to confirm that you may create a link at `~/.local/bin/account-relay`. Wait for a yes.
2. After a yes, run `account-relay setup --yes`. The plugin `bin/` folder is on the Bash tool PATH.
3. Tell the user to add accounts in their own terminal, one per account: `account-relay add <label>`. The command `claude setup-token` needs a TTY, so it cannot run here.

Never run `account-relay add` yourself.
