# Security Policy

llmedometer reads your usage with your **real provider credentials**, so its
core promise is narrow: those credentials are only ever sent to the metering
endpoints you configured, and never anywhere else.

## Supported versions

| Version | Supported |
|---------|-----------|
| `0.1.x` | ✅ |
| `< 0.1` | ❌ (pre-release) |

## The API guard

Every HTTP request the daemon makes is checked against a closed allowlist in
[`llmedometer-core/src/guard.rs`](crates/llmedometer-core/src/guard.rs)
**before** it leaves the process, and anything not on the list **panics** rather
than being sent, retried, or quietly downgraded. Three things must all match:

- **method** — `GET`, always. `POST`/`PUT`/`PATCH`/`DELETE` cannot be built.
- **path** — one of the metering endpoints in `guard::ENDPOINTS`. Query strings
  are ignored, so an allowlisted path cannot smuggle parameters.
- **host** — the documented host for that endpoint, compared as a whole
  hostname (so `api.deepseek.com.evil.tld` is not a match), plus loopback for
  the local fakes the tests use. `http` is accepted only to loopback.

A configured `base_url` widens the *host* set only — never the paths or methods.

## Where a key may go

- A key you **name** (`api_key` in config, an `*_API_KEY` env var, or a file
  from `credentials_path`) goes to the endpoint you configured.
- A key the meter **finds** in an agent login store (`~/.pi/agent/auth.json`,
  the OpenCode stores) is only ever carried to the metering host that key was
  issued for. Resolution fails with `refusing to send the … credential found in
  <file> to the non-default host <url>` rather than leaking it to a mistyped or
  planted `base_url`.

## What never happens

- No telemetry, analytics, or update pings — the binary makes provider requests
  and nothing else.
- The dashboard, waybar bar, activity-light poller, mako alert, and tray are
  pure readers of `~/.cache/llmedomed/latest.json` and make **zero** provider
  calls of their own.
- `--serve` binds `127.0.0.1` by default and never opens to the LAN unless you
  pass `--bind`.
- A systemd unit that ends up holding a credential is written `0600`.

## Reporting a vulnerability

Open a [GitHub security advisory](https://github.com/clothespin/llmedometer/security/advisories/new)
rather than a public issue. We aim to acknowledge within 5 business days.

Please include the version (`llmedomed --version`), your platform, and the
minimal reproduction. Do not post real credentials or state files — scrub
`latest.json` and config before attaching them.
