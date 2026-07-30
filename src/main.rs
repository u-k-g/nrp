use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use clap::{Args, Parser, Subcommand};
use regex::Regex;
use reqwest::blocking::{Client, Response};
use reqwest::header::{ACCEPT, AUTHORIZATION, ETAG, HeaderMap, HeaderValue, USER_AGENT};
use serde::{Deserialize, Serialize};

const DEFAULT_CONFIG: &str = "nrp.toml";
const DEFAULT_LOCK: &str = "release-lock.json";

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Pin GitHub release assets for reproducible Nix builds"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Resolve configured GitHub releases and update the generated lock file.
    Bump(BumpArgs),
}

#[derive(Args, Debug)]
struct BumpArgs {
    /// Target name to bump.
    name: Option<String>,

    /// Bump every configured target.
    #[arg(long)]
    all: bool,

    /// Path to the nrp TOML config.
    #[arg(short, long, default_value = DEFAULT_CONFIG)]
    config: PathBuf,

    /// Path to the generated lock file.
    #[arg(short, long, default_value = DEFAULT_LOCK)]
    lock: PathBuf,
}

#[derive(Debug, Deserialize)]
struct Config {
    #[serde(rename = "github_release", default)]
    github_releases: Vec<GithubReleaseConfig>,
}

#[derive(Debug, Deserialize)]
struct GithubReleaseConfig {
    name: String,
    repo: String,
    strategy: Strategy,
    #[serde(default)]
    include_prereleases: bool,
    #[serde(default)]
    include_drafts: bool,
    #[serde(default)]
    asset: Vec<AssetConfig>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Strategy {
    LatestMarked,
    NewestRelease,
}

#[derive(Debug, Deserialize)]
struct AssetConfig {
    key: String,
    pattern: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
struct LockFile {
    #[serde(flatten)]
    releases: BTreeMap<String, LockedRelease>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct LockedRelease {
    repo: String,
    strategy: Strategy,
    tag: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    release_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    published_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    release_api_etag: Option<String>,
    assets: BTreeMap<String, LockedAsset>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct LockedAsset {
    name: String,
    url: String,
    hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    asset_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    name: Option<String>,
    draft: bool,
    prerelease: bool,
    published_at: Option<DateTime<Utc>>,
    created_at: Option<DateTime<Utc>>,
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    id: u64,
    name: String,
    browser_download_url: String,
    updated_at: Option<DateTime<Utc>>,
    size: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct PrefetchOutput {
    hash: String,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Bump(args) => bump(args),
    }
}

fn bump(args: BumpArgs) -> Result<()> {
    if args.all && args.name.is_some() {
        bail!("pass either a target name or --all, not both");
    }

    let config = read_config(&args.config)?;
    let selected = select_targets(
        &config,
        args.name.as_deref(),
        args.all || args.name.is_none(),
    )?;
    let old_lock = read_lock(&args.lock)?;
    let mut new_lock = old_lock.clone();
    let client = github_client()?;
    let mut changed = false;

    for release_config in selected {
        let (release, release_api_etag) = resolve_release(&client, release_config)?;
        let previous = old_lock.releases.get(&release_config.name);
        let locked = lock_release(&client, release_config, release, release_api_etag, previous)?;

        if previous == Some(&locked) {
            println!("{}: unchanged at {}", release_config.name, locked.tag);
        } else {
            println!(
                "{}: pinned {} with {} asset(s)",
                release_config.name,
                locked.tag,
                locked.assets.len()
            );
            new_lock
                .releases
                .insert(release_config.name.clone(), locked);
            changed = true;
        }
    }

    if changed {
        write_lock(&args.lock, &new_lock)?;
        println!("wrote {}", args.lock.display());
    } else {
        println!("lock file unchanged");
    }

    Ok(())
}

fn read_config(path: &Path) -> Result<Config> {
    let text =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    let config: Config =
        toml::from_str(&text).with_context(|| format!("failed to parse {}", path.display()))?;

    if config.github_releases.is_empty() {
        bail!("config has no [[github_release]] entries");
    }

    for release in &config.github_releases {
        if release.asset.is_empty() {
            bail!("{} has no [[github_release.asset]] entries", release.name);
        }
    }

    Ok(config)
}

fn select_targets<'a>(
    config: &'a Config,
    selected_name: Option<&str>,
    all: bool,
) -> Result<Vec<&'a GithubReleaseConfig>> {
    if all {
        return Ok(config.github_releases.iter().collect());
    }

    let selected_name = selected_name.expect("validated by caller");
    let matches: Vec<_> = config
        .github_releases
        .iter()
        .filter(|release| release.name == selected_name)
        .collect();

    match matches.as_slice() {
        [] => bail!("target is not configured: {selected_name}"),
        [release] => Ok(vec![*release]),
        _ => bail!("target name appears more than once: {selected_name}"),
    }
}

fn github_client() -> Result<Client> {
    let mut headers = HeaderMap::new();
    headers.insert(
        USER_AGENT,
        HeaderValue::from_static("nrp/0.1 (+https://github.com/nix-community/nrp)"),
    );
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/vnd.github+json"),
    );

    if let Ok(token) = std::env::var("GITHUB_TOKEN")
        && !token.trim().is_empty()
    {
        let value = HeaderValue::from_str(&format!("Bearer {}", token.trim()))
            .context("GITHUB_TOKEN contains invalid header characters")?;
        headers.insert(AUTHORIZATION, value);
    }

    Client::builder()
        .default_headers(headers)
        .timeout(Duration::from_secs(60))
        .build()
        .context("failed to create GitHub client")
}

fn resolve_release(
    client: &Client,
    config: &GithubReleaseConfig,
) -> Result<(GithubRelease, Option<String>)> {
    match config.strategy {
        Strategy::LatestMarked => {
            let url = format!(
                "https://api.github.com/repos/{}/releases/latest",
                config.repo
            );
            let response = client
                .get(&url)
                .send()
                .with_context(|| {
                    format!("failed to query GitHub latest release for {}", config.repo)
                })?
                .error_for_status()
                .with_context(|| {
                    format!("GitHub latest release request failed for {}", config.repo)
                })?;
            decode_release_response(response)
        }
        Strategy::NewestRelease => {
            let url = format!(
                "https://api.github.com/repos/{}/releases?per_page=100",
                config.repo
            );
            let response = client
                .get(&url)
                .send()
                .with_context(|| format!("failed to query GitHub releases for {}", config.repo))?
                .error_for_status()
                .with_context(|| format!("GitHub releases request failed for {}", config.repo))?;
            let etag = response_etag(response.headers());
            let releases: Vec<GithubRelease> = response
                .json()
                .with_context(|| format!("failed to decode GitHub releases for {}", config.repo))?;

            releases
                .into_iter()
                .filter(|release| config.include_drafts || !release.draft)
                .filter(|release| config.include_prereleases || !release.prerelease)
                .max_by_key(release_sort_key)
                .map(|release| (release, etag))
                .ok_or_else(|| anyhow!("no matching releases found for {}", config.repo))
        }
    }
}

fn decode_release_response(response: Response) -> Result<(GithubRelease, Option<String>)> {
    let etag = response_etag(response.headers());
    let release = response.json().context("failed to decode GitHub release")?;
    Ok((release, etag))
}

fn lock_release(
    client: &Client,
    config: &GithubReleaseConfig,
    release: GithubRelease,
    release_api_etag: Option<String>,
    previous: Option<&LockedRelease>,
) -> Result<LockedRelease> {
    let mut assets = BTreeMap::new();

    for asset_config in &config.asset {
        let asset = match_asset(&release, asset_config)?;
        let previous_asset = previous
            .and_then(|locked| locked.assets.get(&asset_config.key))
            .filter(|locked_asset| {
                locked_asset.name == asset.name
                    && locked_asset.url == asset.browser_download_url
                    && locked_asset.asset_id == Some(asset.id)
                    && locked_asset.updated_at == asset.updated_at
            });

        let locked_asset = if let Some(locked_asset) = previous_asset {
            locked_asset.clone()
        } else {
            println!("prefetching {}", asset.browser_download_url);
            let hash = prefetch_hash(&asset.browser_download_url)?;
            let etag = head_etag(client, &asset.browser_download_url).unwrap_or_else(|error| {
                eprintln!("{}: could not read asset ETag: {error:#}", asset.name);
                None
            });

            LockedAsset {
                name: asset.name.clone(),
                url: asset.browser_download_url.clone(),
                hash,
                etag,
                asset_id: Some(asset.id),
                updated_at: asset.updated_at,
                size: asset.size,
            }
        };

        assets.insert(asset_config.key.clone(), locked_asset);
    }

    Ok(LockedRelease {
        repo: config.repo.clone(),
        strategy: config.strategy,
        tag: release.tag_name,
        release_name: release.name,
        published_at: release.published_at.or(release.created_at),
        release_api_etag,
        assets,
    })
}

fn match_asset<'a>(
    release: &'a GithubRelease,
    asset_config: &AssetConfig,
) -> Result<&'a GithubAsset> {
    let regex = asset_pattern_regex(&asset_config.pattern, &release.tag_name)?;
    let matches: Vec<&GithubAsset> = release
        .assets
        .iter()
        .filter(|asset| regex.is_match(&asset.name))
        .collect();

    match matches.as_slice() {
        [asset] => Ok(asset),
        [] => bail!(
            "no asset matched key '{}' pattern '{}' in release {}",
            asset_config.key,
            asset_config.pattern,
            release.tag_name
        ),
        _ => bail!(
            "multiple assets matched key '{}' pattern '{}' in release {}",
            asset_config.key,
            asset_config.pattern,
            release.tag_name
        ),
    }
}

fn asset_pattern_regex(pattern: &str, tag: &str) -> Result<Regex> {
    let version_no_v = tag.strip_prefix('v').unwrap_or(tag);
    let mut regex = String::from("^");
    let mut rest = pattern;

    while let Some(start) = rest.find('{') {
        let (literal, after_literal) = rest.split_at(start);
        regex.push_str(&wildcard_literal_regex(literal));

        let Some(end) = after_literal.find('}') else {
            bail!("unterminated placeholder in asset pattern: {pattern}");
        };

        let key = &after_literal[1..end];
        match key {
            "version" => regex.push_str(&regex::escape(tag)),
            "version_no_v" => regex.push_str(&regex::escape(version_no_v)),
            _ => bail!("unknown asset pattern placeholder {{{key}}}"),
        }

        rest = &after_literal[end + 1..];
    }

    regex.push_str(&wildcard_literal_regex(rest));
    regex.push('$');
    Regex::new(&regex).context("failed to compile asset pattern regex")
}

fn wildcard_literal_regex(literal: &str) -> String {
    regex::escape(literal)
        .replace("\\*", ".*")
        .replace("\\?", ".")
}

fn prefetch_hash(url: &str) -> Result<String> {
    let output = Command::new("nix")
        .args(["store", "prefetch-file", "--json", url])
        .output()
        .with_context(|| format!("failed to execute nix store prefetch-file for {url}"))?;

    if !output.status.success() {
        bail!(
            "nix store prefetch-file failed for {url}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let output: PrefetchOutput = serde_json::from_slice(&output.stdout)
        .context("failed to decode nix store prefetch-file JSON")?;
    Ok(output.hash)
}

fn head_etag(client: &Client, url: &str) -> Result<Option<String>> {
    let response = client
        .head(url)
        .send()
        .with_context(|| format!("failed to request asset headers for {url}"))?
        .error_for_status()
        .with_context(|| format!("asset header request failed for {url}"))?;
    Ok(response_etag(response.headers()))
}

fn response_etag(headers: &HeaderMap) -> Option<String> {
    headers
        .get(ETAG)
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned)
}

fn release_sort_key(release: &GithubRelease) -> Option<DateTime<Utc>> {
    release.published_at.or(release.created_at)
}

fn read_lock(path: &Path) -> Result<LockFile> {
    if !path.exists() {
        return Ok(LockFile::default());
    }

    let text =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("failed to parse {}", path.display()))
}

fn write_lock(path: &Path, lock: &LockFile) -> Result<()> {
    let text = serde_json::to_string_pretty(lock).context("failed to serialize lock file")?;
    fs::write(path, format!("{text}\n"))
        .with_context(|| format!("failed to write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_pattern_supports_version_placeholders_and_wildcards() {
        let regex = asset_pattern_regex("T3-Code-{version_no_v}-*-arm64.z?p", "v1.2.3")
            .expect("pattern should compile");

        assert!(regex.is_match("T3-Code-1.2.3-darwin-arm64.zip"));
        assert!(!regex.is_match("T3-Code-v1.2.3-darwin-arm64.zip"));
    }

    #[test]
    fn release_sort_key_falls_back_to_created_at() {
        let release = GithubRelease {
            tag_name: "v1".to_owned(),
            name: None,
            draft: false,
            prerelease: false,
            published_at: None,
            created_at: Some("2026-07-29T12:34:56Z".parse().unwrap()),
            assets: Vec::new(),
        };

        assert_eq!(release_sort_key(&release), release.created_at);
    }
}
