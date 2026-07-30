# nrp

`nrp` is a small Nix companion CLI for pinning GitHub release assets.

The model is:

- dynamic at bump time
- static at build time

`nrp bump` resolves GitHub release metadata, downloads each selected asset through `nix store prefetch-file --json`, and writes exact URLs plus Nix SRI hashes to `release-lock.json`. Nix expressions then consume only that generated lock data.

## Install

For local development:

```sh
cargo run -- bump --all --config nrp.toml
```

## Config

Create `nrp.toml`:

```toml
[[github_release]]
name = "opencode"
repo = "anomalyco/opencode"
strategy = "latest-marked"

[[github_release.asset]]
key = "linux-x64"
pattern = "opencode-linux-x64.tar.gz"

[[github_release]]
name = "t3-code"
repo = "pingdotgg/t3code"
strategy = "newest-release"
include_prereleases = true

[[github_release.asset]]
key = "darwin-arm64"
pattern = "T3-Code-{version_no_v}-arm64.zip"
```

Supported strategies:

- `latest-marked`: calls GitHub's `/releases/latest` API endpoint, matching the release GitHub marks as latest.
- `newest-release`: lists releases and chooses the newest release by `published_at`, falling back to `created_at`. Prereleases and drafts are excluded unless `include_prereleases` or `include_drafts` is enabled.

Asset patterns support `{version}`, `{version_no_v}`, `*`, and `?`.

## Usage

```sh
nrp bump
nrp bump opencode
nrp bump --all
nrp bump --all --config nrp.toml --lock release-lock.json
```

When the selected tag and asset metadata match the existing lock, `nrp` reuses the old hash instead of prefetching again.

## Nix Consumption

```nix
let
  pins = builtins.fromJSON (builtins.readFile ./release-lock.json);
in
pkgs.fetchurl {
  inherit (pins.opencode.assets.linux-x64) url hash;
}
```

## Authentication

Set `GITHUB_TOKEN` to raise GitHub API rate limits:

```sh
GITHUB_TOKEN=github_pat_... nrp bump --all
```

## Current Scope

This first version writes JSON only. A generated Nix attrset can be added later without changing the lock format.
