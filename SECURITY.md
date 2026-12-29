# Security

goshview is a fork of TailRemote and is early software. It has had no security
audit.

## Reporting a problem

Use **Report a vulnerability** on this repository's Security tab, if it is
offered. If it is not, there is no private channel yet, so please do not post the
details publicly.

Report problems with goshview here, not to TailRemote's author. Report problems
with a TailRemote host to the
[TailRemote project](https://github.com/LewisOrton/tailremote).

Only the latest `main` is maintained.

## Who can control a shared computer

- **Tailscale mode:** anyone your tailnet's access rules let reach port 7443.
  Nothing asks you to approve a connection.
- **Direct mode** (`--direct`): anyone holding the token. It is unencrypted HTTP,
  so someone watching or altering the network can take the token or tamper with
  the connection's setup. Use it only on a network you trust, and never expose it
  to the internet.

## Known gaps

- `goshview-host` does not notice a locked screen, so it does not turn viewers
  away then.
- The viewer keeps the tokens of hosts it remembers unencrypted in
  `~/.config/goshview/viewer.json`, readable only by its owner.
- Session keys are not wiped from memory when a session ends.
