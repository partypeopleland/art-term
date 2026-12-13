use futures_util::StreamExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(crate) const REPOSITORY: &str = "partypeopleland/art-term";
pub const LATEST_JSON_NAME: &str = "latest.json";
pub const SHA256SUMS_NAME: &str = "SHA256SUMS.txt";
const API_BASE: &str = "https://api.github.com";
const MAX_ASSET_BYTES: u64 = 512 * 1024 * 1024;
const MAX_METADATA_BYTES: usize = 1024 * 1024;
const USER_AGENT: &str = "art-term-updater";

#[derive(Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub struct ReleaseVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl ReleaseVersion {
    pub fn parse(input: &str) -> Result<Self, ReleaseError> {
        let value = input.trim();
        let value = value.strip_prefix('v').unwrap_or(value);
        let mut parts = value.split('.');
        let version = Self {
            major: version_part(parts.next(), "major", input)?,
            minor: version_part(parts.next(), "minor", input)?,
            patch: version_part(parts.next(), "patch", input)?,
        };
        if parts.next().is_some() {
            return Err(ReleaseError::InvalidVersion(format!(
                "too many components in {input}"
            )));
        }
        Ok(version)
    }
}

impl fmt::Display for ReleaseVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

fn version_part(part: Option<&str>, label: &str, input: &str) -> Result<u64, ReleaseError> {
    let part =
        part.ok_or_else(|| ReleaseError::InvalidVersion(format!("missing {label} in {input}")))?;
    if part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()) {
        return Err(ReleaseError::InvalidVersion(format!(
            "invalid {label} in {input}"
        )));
    }
    part.parse::<u64>()
        .map_err(|_| ReleaseError::InvalidVersion(format!("invalid {label} in {input}")))
}

#[derive(Clone, Debug)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
    pub size: u64,
}

#[derive(Clone, Debug)]
pub struct LatestRelease {
    pub tag: String,
    pub name: String,
    pub published_at: String,
    pub version: ReleaseVersion,
    pub assets: Vec<ReleaseAsset>,
}

impl LatestRelease {
    pub fn asset(&self, name: &str) -> Option<&ReleaseAsset> {
        self.assets.iter().find(|asset| asset.name == name)
    }
}

#[derive(Clone, Debug)]
pub enum UpdateStatus {
    UpToDate {
        current: ReleaseVersion,
        latest: ReleaseVersion,
    },
    Available {
        current: ReleaseVersion,
        latest: ReleaseVersion,
        release: LatestRelease,
    },
}

#[derive(Debug)]
pub enum ReleaseError {
    Network(String),
    Api(u16),
    NotFound,
    Decode(String),
    MissingAsset(String),
    InvalidVersion(String),
    InvalidChecksum(String),
    ChecksumMismatch { expected: String, actual: String },
    TooLarge { limit: u64 },
    Io(String),
}

impl fmt::Display for ReleaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Network(message) => write!(f, "network error: {message}"),
            Self::Api(status) => write!(f, "GitHub API returned HTTP {status}"),
            Self::NotFound => write!(f, "no published GitHub Release found"),
            Self::Decode(message) => write!(f, "could not decode release data: {message}"),
            Self::MissingAsset(name) => write!(f, "release is missing asset {name}"),
            Self::InvalidVersion(message) => write!(f, "invalid release version: {message}"),
            Self::InvalidChecksum(message) => write!(f, "invalid checksum: {message}"),
            Self::ChecksumMismatch { expected, actual } => {
                write!(f, "checksum mismatch: expected {expected}, got {actual}")
            }
            Self::TooLarge { limit } => write!(f, "release asset exceeds {limit} bytes"),
            Self::Io(message) => write!(f, "file error: {message}"),
        }
    }
}

impl std::error::Error for ReleaseError {}

impl From<reqwest::Error> for ReleaseError {
    fn from(error: reqwest::Error) -> Self {
        Self::Network(error.without_url().to_string())
    }
}

impl From<serde_json::Error> for ReleaseError {
    fn from(error: serde_json::Error) -> Self {
        Self::Decode(error.to_string())
    }
}

impl From<std::io::Error> for ReleaseError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

#[derive(Clone)]
pub struct ReleaseClient {
    http: reqwest::Client,
}

impl ReleaseClient {
    pub fn new() -> Result<Self, ReleaseError> {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(60))
            .no_proxy()
            .https_only(true)
            .build()?;
        Ok(Self { http })
    }

    pub(crate) async fn latest_release(&self) -> Result<LatestRelease, ReleaseError> {
        let response = self
            .http
            .get(format!("{API_BASE}/repos/{REPOSITORY}/releases/latest"))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await?;
        let bytes = bounded_metadata(response).await?;
        let body: GitHubReleaseResponse = serde_json::from_slice(&bytes)?;
        LatestRelease::from_github(body)
    }

    /// `required_assets` names the release assets this build must find; the
    /// caller owns platform-specific asset naming.
    pub async fn check_for_update(
        &self,
        current_version: &str,
        required_assets: impl FnOnce(&ReleaseVersion) -> Vec<String>,
    ) -> Result<UpdateStatus, ReleaseError> {
        let current = ReleaseVersion::parse(current_version)?;
        let release = self.latest_release().await?;
        match release.version.cmp(&current) {
            Ordering::Less | Ordering::Equal => Ok(UpdateStatus::UpToDate {
                current,
                latest: release.version,
            }),
            Ordering::Greater => {
                // Every required asset must exist and fit the bound before
                // the update is offered; `check_for_update` callers fetch
                // them later through `release.asset(name)`.
                for name in required_assets(&release.version) {
                    let asset = release
                        .asset(&name)
                        .ok_or_else(|| ReleaseError::MissingAsset(name.clone()))?;
                    if asset.size > MAX_ASSET_BYTES {
                        return Err(ReleaseError::TooLarge {
                            limit: MAX_ASSET_BYTES,
                        });
                    }
                }
                Ok(UpdateStatus::Available {
                    current,
                    latest: release.version.clone(),
                    release,
                })
            }
        }
    }

    pub async fn sha256_sums(
        &self,
        release: &LatestRelease,
    ) -> Result<HashMap<String, String>, ReleaseError> {
        self.verified_sha256_sums(release, |_| Ok(())).await
    }

    pub async fn verified_sha256_sums(
        &self,
        release: &LatestRelease,
        verify: impl FnOnce(&[u8]) -> Result<(), ReleaseError>,
    ) -> Result<HashMap<String, String>, ReleaseError> {
        let bytes = self.release_metadata(release, SHA256SUMS_NAME).await?;
        verify(&bytes)?;
        let text = String::from_utf8(bytes)
            .map_err(|error| ReleaseError::Decode(format!("SHA256SUMS is not UTF-8: {error}")))?;
        parse_sha256_sums(&text)
    }

    pub async fn release_metadata(
        &self,
        release: &LatestRelease,
        name: &str,
    ) -> Result<Vec<u8>, ReleaseError> {
        let asset = release
            .asset(name)
            .ok_or_else(|| ReleaseError::MissingAsset(name.to_string()))?;
        self.metadata_bytes(asset).await
    }

    pub async fn download_verified_asset(
        &self,
        asset: &ReleaseAsset,
        dest: &Path,
        expected_sha256: &str,
    ) -> Result<(), ReleaseError> {
        let expected = normalize_hex(expected_sha256).ok_or_else(|| {
            ReleaseError::InvalidChecksum(
                "expected SHA-256 must be 64 hexadecimal characters".to_string(),
            )
        })?;
        let staging = staging_dir(dest).await?;
        let tmp = staging.path().join("asset");
        self.download_raw(asset, &tmp).await?;
        let actual = sha256_file(&tmp).await?;
        if actual != expected {
            return Err(ReleaseError::ChecksumMismatch { expected, actual });
        }
        tokio::fs::rename(&tmp, dest).await?;
        Ok(())
    }

    async fn metadata_bytes(&self, asset: &ReleaseAsset) -> Result<Vec<u8>, ReleaseError> {
        bounded_metadata(self.http.get(&asset.url).send().await?).await
    }

    async fn download_raw(&self, asset: &ReleaseAsset, dest: &Path) -> Result<(), ReleaseError> {
        let response = self.http.get(&asset.url).send().await?;
        validate_response(&response, MAX_ASSET_BYTES)?;
        let mut file = tokio::fs::File::create(dest).await?;
        let mut stream = response.bytes_stream();
        let mut total = 0u64;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            total = total.saturating_add(chunk.len() as u64);
            if total > MAX_ASSET_BYTES {
                return Err(ReleaseError::TooLarge {
                    limit: MAX_ASSET_BYTES,
                });
            }
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        file.sync_all().await?;
        Ok(())
    }
}

fn validate_response(response: &reqwest::Response, limit: u64) -> Result<(), ReleaseError> {
    let status = response.status();
    if status.as_u16() == 404 {
        return Err(ReleaseError::NotFound);
    }
    if !status.is_success() {
        return Err(ReleaseError::Api(status.as_u16()));
    }
    if response
        .content_length()
        .is_some_and(|length| length > limit)
    {
        return Err(ReleaseError::TooLarge { limit });
    }
    Ok(())
}

async fn bounded_metadata(response: reqwest::Response) -> Result<Vec<u8>, ReleaseError> {
    validate_response(&response, MAX_METADATA_BYTES as u64)?;
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if chunk.len() > MAX_METADATA_BYTES - bytes.len() {
            return Err(ReleaseError::TooLarge {
                limit: MAX_METADATA_BYTES as u64,
            });
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn staging_dir(dest: &Path) -> Result<tempfile::TempDir, ReleaseError> {
    let file_name = dest
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "asset".to_string());
    let parent = dest
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    tokio::fs::create_dir_all(&parent).await?;
    Ok(tempfile::Builder::new()
        .prefix(&format!(".{file_name}."))
        .tempdir_in(parent)?)
}

#[derive(Debug, Deserialize)]
struct GitHubReleaseResponse {
    tag_name: String,
    name: Option<String>,
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubAssetResponse>,
}

#[derive(Debug, Deserialize)]
struct GitHubAssetResponse {
    name: String,
    browser_download_url: String,
    size: Option<u64>,
}

impl LatestRelease {
    fn from_github(response: GitHubReleaseResponse) -> Result<Self, ReleaseError> {
        let tag = response.tag_name;
        let version = ReleaseVersion::parse(&tag)?;
        let name = response.name.unwrap_or_else(|| tag.clone());
        let assets = response
            .assets
            .into_iter()
            .filter_map(|asset| {
                if valid_download_url(&asset.browser_download_url) {
                    Some(ReleaseAsset {
                        name: asset.name,
                        url: asset.browser_download_url,
                        size: asset.size.unwrap_or(0),
                    })
                } else {
                    None
                }
            })
            .collect();
        Ok(Self {
            tag,
            name,
            published_at: response.published_at.unwrap_or_default(),
            version,
            assets,
        })
    }
}

fn valid_download_url(raw: &str) -> bool {
    let Ok(url) = url::Url::parse(raw) else {
        return false;
    };
    url.scheme() == "https"
        && url.host_str() == Some("github.com")
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url
            .path()
            .starts_with(&format!("/{REPOSITORY}/releases/download/"))
}

fn parse_sha256_sums(text: &str) -> Result<HashMap<String, String>, ReleaseError> {
    let mut sums = HashMap::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim_end();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(split) = line.find(char::is_whitespace) else {
            return Err(ReleaseError::Decode(format!(
                "malformed SHA256SUMS line {}",
                index + 1
            )));
        };
        let (sum, rest) = line.split_at(split);
        let name = rest.trim_start().trim_start_matches('*').trim();
        if name.is_empty() {
            return Err(ReleaseError::Decode(format!(
                "missing filename on SHA256SUMS line {}",
                index + 1
            )));
        }
        let sum = normalize_hex(sum).ok_or_else(|| {
            ReleaseError::Decode(format!("invalid SHA-256 on line {}", index + 1))
        })?;
        sums.insert(name.to_string(), sum);
    }
    if sums.is_empty() {
        return Err(ReleaseError::Decode("SHA256SUMS is empty".to_string()));
    }
    Ok(sums)
}

fn normalize_hex(input: &str) -> Option<String> {
    let value = input.trim().to_ascii_lowercase();
    if value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(value)
    } else {
        None
    }
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

pub async fn sha256_file(path: &Path) -> Result<String, ReleaseError> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn fixture_reply(reply: String) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/fixture", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            socket.write_all(reply.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        });
        (url, task)
    }

    #[tokio::test]
    async fn production_release_client_refuses_plain_http() {
        let (url, server) =
            fixture_reply("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into()).await;
        let result = ReleaseClient::new().unwrap().http.get(url).send().await;
        server.abort();
        assert!(
            result.is_err(),
            "production update client accepted plain HTTP"
        );
    }

    #[tokio::test]
    async fn metadata_limits_apply_to_announced_and_streamed_lengths() {
        let oversized = MAX_METADATA_BYTES + 1;
        let body = "x".repeat(oversized);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for reply in [
            format!("HTTP/1.1 200 OK\r\nContent-Length: {oversized}\r\n\r\n"),
            format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{oversized:x}\r\n{body}\r\n0\r\n\r\n"),
        ] {
            let (url, server) = fixture_reply(reply).await;
            let response = client.get(url).send().await.unwrap();
            assert!(matches!(
                bounded_metadata(response).await,
                Err(ReleaseError::TooLarge { limit }) if limit == MAX_METADATA_BYTES as u64
            ));
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn asset_failures_keep_existing_destination_and_remove_staging() {
        let destination = tempfile::tempdir().unwrap();
        let path = destination.path().join("download");
        tokio::fs::write(&path, b"original").await.unwrap();
        let client = ReleaseClient {
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
        };
        let checksum = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        for (reply, expected) in [
            (
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
                "status",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc",
                "truncated",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nxyz",
                "checksum",
            ),
        ] {
            let (url, server) = fixture_reply(reply.into()).await;
            let asset = ReleaseAsset {
                name: "download".into(),
                url,
                size: 3,
            };
            let error = client
                .download_verified_asset(&asset, &path, checksum)
                .await
                .unwrap_err();
            match expected {
                "status" => assert!(matches!(error, ReleaseError::Api(503))),
                "truncated" => assert!(matches!(error, ReleaseError::Network(_))),
                _ => assert!(matches!(error, ReleaseError::ChecksumMismatch { .. })),
            }
            server.await.unwrap();
            assert_eq!(tokio::fs::read(&path).await.unwrap(), b"original");
            assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 1);
        }
        let (url, server) =
            fixture_reply("HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc".into()).await;
        let asset = ReleaseAsset {
            name: "download".into(),
            url,
            size: 3,
        };
        client
            .download_verified_asset(&asset, &path, checksum)
            .await
            .unwrap();
        server.await.unwrap();
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"abc");
        assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 1);
    }

    #[test]
    fn parses_stable_versions() {
        assert_eq!(
            ReleaseVersion::parse("v1.2.3").unwrap(),
            ReleaseVersion {
                major: 1,
                minor: 2,
                patch: 3
            }
        );
        assert!(ReleaseVersion::parse("1.2").is_err());
        assert!(ReleaseVersion::parse("1.2.3-rc.1").is_err());
        assert!(ReleaseVersion::parse("v1.2.3.4").is_err());
    }

    #[test]
    fn orders_versions_numerically() {
        assert!(ReleaseVersion::parse("0.1.10").unwrap() > ReleaseVersion::parse("0.1.9").unwrap());
        assert!(
            ReleaseVersion::parse("1.0.0").unwrap() > ReleaseVersion::parse("0.99.99").unwrap()
        );
    }

    #[test]
    fn parses_github_release_json() {
        let response: GitHubReleaseResponse = serde_json::from_str(
            r#"{
                "tag_name":"v0.1.38",
                "name":"art-term v0.1.38",
                "published_at":"2026-11-17T00:00:00Z",
                "assets":[
                    {"name":"art-term-0.1.38-android-arm64.apk","browser_download_url":"https://github.com/partypeopleland/art-term/releases/download/v0.1.38/art-term-0.1.38-android-arm64.apk","size":123},
                    {"name":"evil","browser_download_url":"https://example.com/evil","size":1}
                ]
            }"#,
        )
        .unwrap();
        let release = LatestRelease::from_github(response).unwrap();
        assert_eq!(release.version, ReleaseVersion::parse("0.1.38").unwrap());
        assert_eq!(release.assets.len(), 1);
        assert_eq!(release.assets[0].size, 123);
    }

    #[test]
    fn parses_sha256_sums() {
        let sums = parse_sha256_sums(
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  art-term-0.1.38-android-arm64.apk\n\
             # comment\n\
             3a6eb0790f39ac87c94f3856b2dd2c5d110e6811602261a9a923d3bb50adc1dd *latest.json\n",
        )
        .unwrap();
        assert_eq!(sums.len(), 2);
        assert_eq!(
            sums["art-term-0.1.38-android-arm64.apk"],
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sums["latest.json"],
            "3a6eb0790f39ac87c94f3856b2dd2c5d110e6811602261a9a923d3bb50adc1dd"
        );
    }

    #[tokio::test]
    async fn hashes_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("abc");
        tokio::fs::write(&path, b"abc").await.unwrap();
        assert_eq!(
            sha256_file(&path).await.unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
