# Design

## Goal

`nrp` generalizes the common "update versions.json from GitHub releases" pattern for Nix projects.

It deliberately does not put moving GitHub release URLs in `flake.lock`. GitHub release assets are resolved only during an explicit bump, then written as exact `releases/download/<tag>/<asset>` URLs with Nix SRI hashes.

## Data Flow

1. Read `nrp.toml`.
2. Select one target or all targets.
3. Resolve the configured GitHub release:
   - `latest-marked` uses `GET /repos/{owner}/{repo}/releases/latest`.
   - `newest-release` uses `GET /repos/{owner}/{repo}/releases?per_page=100` and sorts by release timestamps.
4. Match configured assets by expanded name pattern.
5. Reuse old locked hashes when tag, URL, asset id, and asset update time are unchanged.
6. Prefetch changed assets with `nix store prefetch-file --json <url>`.
7. Write `release-lock.json`.

## Lock Format

The lock file is intentionally simple JSON so Nix can read it with `builtins.fromJSON`.

Each target records:

- `repo`
- `strategy`
- selected `tag`
- release timestamp
- GitHub API ETag when available
- assets keyed by config key

Each asset records:

- release asset name
- exact browser download URL
- Nix SRI hash
- HTTP ETag when available
- GitHub asset id and update timestamp

## Rebuild Behavior

Nix builds should only read `release-lock.json`. They should not query GitHub and should not use `/latest/download`.

`nrp bump` is the only dynamic step.
