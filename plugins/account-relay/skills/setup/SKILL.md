---
description: Link account-relay into ~/.local/bin and set it as the apiKeyHelper in your Claude settings.json.
disable-model-invocation: true
---

Set up account-relay.

1. Ask the user to confirm two changes: a link at `~/.local/bin/account-relay`, and `apiKeyHelper` plus two `env` keys in their Claude `settings.json`. Setup refuses if they already have their own `apiKeyHelper`. Wait for a yes.
2. After a yes, run `account-relay setup --yes`. The plugin `bin/` folder is on the Bash tool PATH.
3. Tell the user to add accounts in their own terminal, one per account: `account-relay add <label>`. The command `claude setup-token` needs a TTY, so it cannot run here.

To undo, the user runs `account-relay setup --undo` (also before uninstalling the plugin).

Never run `account-relay add` yourself.
