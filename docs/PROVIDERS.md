# Provider notes

Per-provider details the parsers actually depend on: the endpoint, the JSON
fields read, what an absent field means, and the fixture the parser is tested
against. Parsers must not fabricate — an absent field yields `None`/no window,
never a guess (see `README.md` §Guarantees).

Field lists were checked against the parsers on 2026-12-04. Providers change
without notice; when a reading starts showing `status: unknown`, diff the
fixture before touching the parser.

---

## Anthropic (Claude Max / Pro)

- **Endpoint:** `GET {base_url}/api/oauth/usage` —
  `https://api.anthropic.com/api/oauth/usage` by default. OAuth bearer read
  from `~/.claude/.credentials.json` (`claudeAiOauth.accessToken`), or
  `ANTHROPIC_OAUTH_TOKEN`.
- **Windows:** `limits[]` — `kind` (`session` → "5-hour session",
  `weekly_all` → "7-day week", `weekly_scoped` → "7-day week (scoped)",
  anything else → `window:<kind>`), `percent` (0–100), `resets_at` (RFC3339),
  `is_active` (marks the binding window), `severity` (`normal` / `warning` /
  `rate_limited`), and `locked_reason` on the `five_hour`/`seven_day`
  top-level fallback.
- **Absences:** `limits: []` falls back to top-level `five_hour`/`seven_day`
  (`utilization`); a missing `is_active` defaults to `false`; `{}` yields
  `Status::Unknown`; `severity` defaults to `"normal"`.
- **Status:** the worst `severity` across *active* limits via `Status::max`
  (`Unknown` is the identity, so a scan seeded with `Unknown` still reports a
  later `Warning`); with no severity info, a coarse read of the worst window.
- **Notes:** `spend.enabled` / `spend.disabled_reason` → "extra-usage credits"
  notes.
- **Tests:** `providers/src/anthropic.rs` `mod tests` — the `limits()` helper
  builds the envelope; covers binding, resets, `unknown_kind` labels, the
  fallback windows, and fractional seconds in `parse_iso`.
- **Quirk:** the usage endpoint stays `429` for long stretches after a limit
  hit — per-provider `next_due` deadlines exist so one 429 does not stall the
  other providers' polls.

## OpenAI (ChatGPT / Codex)

- **Endpoint:** `GET {base_url}/backend-api/wham/usage` —
  `https://chatgpt.com/backend-api/wham/usage` by default. OAuth from
  `~/.codex/auth.json` (`tokens.access_token` / `tokens.account_id`, or
  top-level `access_token`), or `OPENAI_ACCESS_TOKEN` + `OPENAI_ACCOUNT_ID`.
- **Windows:** `rate_limit.primary_window` (binding) and
  `rate_limit.secondary_window`, plus per-model caps in
  `additional_rate_limits[]` (`title`). Each window reads `used_percent`
  (0–100) or the legacy `percent_left` (0–100 remaining → `100 - p`), and
  `reset_at` (Unix **seconds**) or `reset_after_seconds` (relative to now).
- **Absences:** a window without a usable percent is dropped (`window_from`
  → `None`); a missing `reset_at` means no scheduled reset, so no countdown;
  `rate_limit: null` yields no windows.
- **Status:** `rate_limit.allowed == false` / `limit_reached == true` →
  `RateLimited`; merged across windows with `Status::max`.
- **Notes:** `plan_type` is reported as-is.
- **Money:** `parse_money` keeps a leading `-` before the first digit
  (`-$4.20` → `-4.20`); `""`, `"-"`, `"null"` → `None`.
- **Tests:** `providers/src/openai.rs` `mod tests` — window fixtures
  (`"used_percent": 27`), the severity merge in both argument orders, and the
  `parse_money` sign cases.
- **Quirk:** window labels come from the response's `title` or the fixed
  "primary window"/"secondary window" strings — the API does not say "5-hour".

## DeepSeek (pay-as-you-go)

- **Endpoint:** `GET {base_url}/user/balance` —
  `https://api.deepseek.com/user/balance` by default.
  `Authorization: Bearer <DEEPSEEK_API_KEY>` / config `api_key`.
- **Fields:** `is_available` (`"1"` = funded) and `balance_infos[]` —
  `currency` (USD entry preferred, else the first), `total_balance`,
  `granted_balance`, `topped_up_balance` (decimal strings, `parse_decimal`).
- **Absences:** a missing/unparsable `total_balance` leaves `balance: None`
  (never `0.0`, which would render as "spent everything"); `budget_usd` from
  config supplies the denominator for the headline fraction.
- **Status:** `is_available == "0"` → `Warning` with the note "balance
  unavailable for new API calls (top up on platform.deepseek.com)" and the
  balance kept.
- **Tests:** `providers/src/deepseek.rs` `mod tests` — balance fixtures for
  zero / positive / negative and the availability flag.

## OpenRouter (credits + per-key limit)

- **Endpoints:** `GET {base_url}/api/v1/auth/key` first (the key's own
  `limit` / `used`), falling back to `GET {base_url}/api/v1/credits`
  (`total_credits` / `total_usage`).
- **Fields:** `data.limit`, `data.used` on `/auth/key`; `total_credits`,
  `total_usage`, `remaining_credits` on `/credits`.
- **Absences:** `parse_key` returns `Ok(None)` — the explicit "unlimited key,
  use account credits" verdict — only when `limit` **and** `limit_remaining`
  are both absent-or-null; a payload without `data` is a `Parse` error
  (`/auth/key returned no data`), never silent unlimited.
- **Balance:** `max(total - used, 0.0)`, preferring `remaining_credits` when
  present.
- **Tests:** `providers/src/openrouter.rs` `mod tests` — `key()` /
  `credits()` fixtures, the null-limit triad, and the `max(0)` clamp.
- **Quirk:** the `from_limit` window carries `Unit::Balance` because the key
  limit is dollar-denominated, not a fraction of requests.

## Inco

- **Endpoint:** `GET {base_url}/v1/models` — `https://api.inco.ai/v1/models`
  by default. `Authorization: Bearer <INCO_API_KEY>` / config `api_key`.
- **Fields:** none — Inco has no usage/billing API, so a `200` is the whole
  answer: a status-only reading (`Status::Active`, note "account active")
  with no windows and no balance.
- **Status:** `401`/`403` → `Auth`; `402` → `RateLimited` ("balance empty
  (402 payment required)"); `429` → `RateLimited`; other non-2xx → `Http`
  with the body truncated to 200 chars.
- **Tests:** `providers/src/inco.rs` `mod tests` — key resolution from
  config, `missing_key_is_auth_error`, `empty_key_filter_treated_as_missing`,
  and `status_reading_is_status_only`.
- **Quirk:** the key lives in the same `~/.pi/agent/auth.json` store as the
  harness credentials; `--doctor` has no standalone env hint to suggest.

---

## Adding a provider

1. `ProviderCfg` variant in `core/config.rs` with `#[serde(rename = "<id>")]`.
2. `providers/src/<name>.rs`: `Provider` (`id` / `name` / `capabilities` /
   `fetch`) with a pure `parse_*` unit-tested on a captured fixture.
3. One `KINDS` row in `registry.rs` + one `kind_for` arm.
4. Add a section here: endpoint, fields read, absence semantics, tests,
   quirks.
