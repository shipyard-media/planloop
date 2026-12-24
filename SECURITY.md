# Security

## Reporting a vulnerability

Use GitHub private vulnerability reporting: open the [Security tab of shipyard-media/planloop](https://github.com/shipyard-media/planloop/security) and choose **Report a vulnerability**, or go straight to [security advisories](https://github.com/shipyard-media/planloop/security/advisories/new). Please do not open a public issue and do not send a key by email or in a report.

Say what you did, what you expected, and what happened. A reproduction against the mock servers in `crates/planloopd/tests` is ideal.

Only the latest commit on `main` is supported while planloop is at 0.x.

## Model

- planloopd listens on a Unix socket (mode 0600, in a 0700 directory) and speaks HTTP/1.1 with JSON and SSE. It has no TCP listener and no TLS client; local model aliases can reach only `http://127.0.0.1`.
- planloop holds no real keys. Frontier models go through exeat's egress with fixed placeholders, and exeat swaps in the key. planloop never opens `~/.exeat/secrets.env`.
- planloop never runs code itself. Coding work goes only through `exeat.run`, only on folders listed under `exeat.projects` (empty by default), one run at a time.
- planloop never approves anything. Tool approvals (`tc_…`) are answered by you; exeat approvals are forwarded to exeat.
- `mac.run` asks to run one command on your own Mac. planloopd only passes it along: Kip for Mac runs it in your login, and only when it can confirm by itself that you allowed exactly that command (SPEC.md §2 says how, and what it can't prevent). Getting a command to run without that, in another person's login, or different from the one on the card is in scope.
- Text that looks like a key is replaced with `[redacted]` before it reaches a trace, a plan or the model. This is a pattern match, not a guarantee.
- Output from tools and from exeat reaches the model marked as untrusted text. A prompt injection that talks a model into asking for a risky tool call still has to pass the approval policy.

In scope: bypassing approvals, getting a key into a trace or plan, reaching a non-loopback host from a local alias, escaping the project list, or writing outside `~/Planloop` and the cache and socket folders.
