# ClimaBot — plan

_Last updated 2026-12-22, based on `preprod` @ 3bf90a2._

## Branches and state

| Branch | State |
|---|---|
| `main` | **The deployed branch — always.** |
| `preprod` | Integration line: weather + radar map, football, price tracking, roles, CI image builds with rollback. PRs land here; `main` is fast-forwarded from it when deploying. |
| `grafana-runbooks` | Remote only — Grafana reads its runbooks, instructions and procedures from this branch. **Don't delete.** |

Cleaned up: `typescript-port` (2026-12-21, the old radar prototype), `rust` (2026-12-22, stale port line — took the deleted refactor with it, see below), `DeployThis` (2026-12-22, stale). `grafana-runbooks` went in the same sweep and was reinstated the same day: it isn't a stale branch, it's a documentation source. The `dependabot/*` PR branches stay; they manage themselves.

## Audit 2026-12 (efficiency / performance)

Already right: the radar rain-gate + 10 min data cache + 7-day OSM tile cache; `usage.rs` per-service quota observation; Mongo indexes + atomic lease claims; change-only price history; feature-minimised dependencies.

| # | Finding | Status |
|---|---|---|
| 1 | No response caching for geocoding / current / forecast | See caching decision below |
| 2 | OpenCage 402 (quota spent) surfaced as a generic error | **Fixed** — `QuotaExhausted` error with reset time, user-facing reply, `usage::report`, `geocoding/quota` metric |
| 3 | Open-Meteo 429 unhandled | **Fixed** — `send_open_meteo` retries once honouring `Retry-After` (capped at 30 s); used by every `/v1/forecast` call, including the radar grid |
| 4 | `update_gauges` runs 2 count queries every 15 s | Low — could run every 60 s |
| 5 | `/roles` re-fetches guild roles on every interaction | Low — optional ~60 s per-guild cache |
| 6 | `/pt history` loads the full history for min/max | Low — change-only inserts keep it small |
| 7 | `add_product` runs 2 count queries before insert | Micro — rare op |
| 8 | Release profile lacks `lto` | Micro — optional `lto = "fat"`, `codegen-units = 1` |
| 9 | Open-Meteo weights >10 variables as multiple calls | Note — keep ≤10 variables per request |

Still to do: a full audit of the `football/` module — it postdates the last audit baseline and was not covered.

## Dependabot & security sweep (2026-12-22)

GitHub's dependabot alerts API was empty and the notifications were only PR pings — but `cargo audit` (0.23.0) found **3 open vulnerabilities**, all `serde_json 1.0.154`: RUSTSEC-2026-0649 (RawValue map skips JSON validation), -0650 (untrusted-input stack overflow), -0659 (bool map key), all patched in 1.0.157. CI's `cargo audit` step never caught them: the advisories published 2026-12-06 and nothing was pushed to the default branch afterwards, so the lockfile was never re-scanned.

Resolved:

| PR | What | Outcome |
|---|---|---|
| #35 | cargo-minor group: serde_json → 1.0.157 (+tokio, serde, chrono, anyhow) | **Merged — fixes all 3 vulnerabilities** |
| #29 | scraper 0.27 → 0.29 | Merged (CI green) |
| #24, #26, #28 | buildx 3→4, setup-python 6→7, build-push-action 6→7 | Merged (CI green) |
| #25 | checkout 5→7 | Merged after resolving ci.yml neighbour-line conflicts |
| #27 | rust-toolchain 1.100 → 1.120 | **Merged by accident** (a `gh pr merge` fired before the intended close) — reverted: `1.120.0` 404s on static.rust-lang.org (phantom tag), 1.100 is the current release, already in ci.yml and the Dockerfile. Toolchain bumps are manual per dependabot.yml. |
| #30 | reqwest 0.12 → 0.13 | Fixed on the branch: 0.13 moved `RequestBuilder::query`/`form` behind crate features, disabled by default — both re-enabled. Merged when CI is green. |

Also: `pin-project-lite` 0.2.18 (yanked) → 0.2.19. `chrono` stays — RUSTSEC-2026-0543 is an *unmaintained* notice with no fixed upgrade; the CI audit step only fails on vulnerabilities. Verified after: `cargo test` 108 passing, `cargo audit` 0 vulnerabilities.

## Caching decision (2026-12-21)

Different people, locations and times are requested, so a **weather-response cache has a low hit rate**, and Open-Meteo's quota is generous (10,000/day). The expensive part — the 108-point radar grid — is already cached for 10 minutes. **Dropped.**

**Geocoding cache — optional, deferred.** OpenCage is the only hard cap (2,500/day, 1 req/s) and location strings repeat (popular cities; `/weather` and `/weather forecast` currently geocode the same place twice). If the 402 handling proves insufficient, add an in-memory map: normalised query → coordinates, 7-day TTL, misses cached 1 h, cap ~5,000 entries.

## API limits (verified 2026-12-21)

| Service | Limits |
|---|---|
| Open-Meteo (free) | 600/min, 5,000/h, 10,000/day, 300k/month, per IP. >10 variables or >2 weeks = multiple calls. Each location of a multi-location request counts as one call (108-point grid = 108 calls). |
| OpenCage (free trial) | 2,500/day, 1 req/s. Hard cap → HTTP 402; the `rate` field (limit/remaining/reset) is in every response. |
| OSM tiles | Fair use; cached per policy (radar.rs: 7 days). |

## Radar & forecast map

`src/commands/radar.rs`: OSM tiles (zoom 8, darkened) + a 12×9-point Open-Meteo grid (one multi-location POST = 108 calls) + Catmull-Rom interpolation + an animated GIF (now + 3 forecast hours). Gate: the grid is fetched only when rain is expected (`RADAR_RAIN_CHANCE`, default 20 %). Caches: data 10 min / 16 locations; tiles 7 days / 512.

- [ ] Extend the radar frames to +12 h (coarse: +4, +6, +8, +10, +12). **Free**: the grid's Open-Meteo weight scales with locations and variables, not with the time span — same single request, more hours.
- [ ] Optionally attach the map to `/weather forecast`, reusing the same cache.

## Price-tracker refactor (deleted 2026-12-22)

Commit `178696b` on the local-only `rust` branch: removed the per-shop scraping rules (`sites.rs`: amazon/aliexpress), dropped the Mercado Livre API module, and saved failed pages to `$LOG_DIR/debug` for `climabot extract` debugging. No longer needed — the branch was deleted. The commit stays recoverable (`git checkout -b <branch> 178696b`) until git gc prunes the unreachable objects.

## Done 2026-12-21 (uncommitted on `preprod`)

- OpenCage 402 → `QuotaExhausted` error carrying the reset time; friendly command reply; usage report and a `quota` metric value.
- Open-Meteo 429 → one retry honouring `Retry-After` (capped 30 s) for current/forecast **and** the radar grid; integration test against a mock 429 server.
- Tests: 108 passing, 0 failed.