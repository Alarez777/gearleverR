//! GitHub releases, including `gh-releases-zsync|` embedded information.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::Deserialize;

use crate::error::{Error, Result};
use crate::hash::HashCache;

use super::http::{HttpClient, MAX_CONTROL_BYTES};
use super::{
    Asset, BypassedAuth, CheckOutcome, DownloadContext, ManagerKind, ProgressTracker,
    UpdateManager, UpdateStatus, boolean, delta, pick_asset, value,
};

const ACCEPT: &str = "application/vnd.github+json";
const RATE_LIMIT_URL: &str = "https://api.github.com/rate_limit";
const USER_URL: &str = "https://api.github.com/user";

/// A GitHub release.
pub struct Github {
    image: PathBuf,
    config: BTreeMap<String, String>,
    embedded: Option<String>,
    http: HttpClient,
    token: Option<String>,
    cache: super::TargetCache<Target>,
    bypassed_auth: Mutex<Option<BypassedAuth>>,
}

impl Clone for Github {
    fn clone(&self) -> Self {
        Self {
            image: self.image.clone(),
            config: self.config.clone(),
            embedded: self.embedded.clone(),
            http: self.http.clone(),
            token: self.token.clone(),
            cache: self.cache.clone(),
            // A clone starts a new check attempt and must not replay an old warning.
            bypassed_auth: Mutex::new(None),
        }
    }
}

impl fmt::Debug for Github {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Github")
            .field("image", &self.image)
            .field("config", &self.config)
            .field("embedded", &self.embedded)
            .field("http", &self.http)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("cache", &self.cache)
            .field("bypassed_auth", &self.bypassed_auth)
            .finish()
    }
}

/// Result of checking a GitHub token against the rate-limit endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TokenCheck {
    /// The token was accepted.
    Valid {
        /// Remaining requests in the current window, when GitHub reports them.
        remaining: Option<u64>,
        /// Total requests allowed in the window, when GitHub reports them.
        limit: Option<u64>,
        /// Expiration reported by the `GitHub-Authentication-Token-Expiration`
        /// header, when present.
        expires_at: Option<String>,
    },
    /// GitHub rejected the credentials.
    Invalid,
    /// GitHub accepted the credentials but the request was forbidden.
    Forbidden,
    /// The rate limit is exhausted and the server asked to wait.
    RateLimited,
    /// GitHub returned an unexpected status.
    Unexpected(u16),
    /// The request could not be completed.
    Network(String),
}

/// Checks a GitHub token with `GET /rate_limit`.
///
/// The request runs synchronously and is meant to be called from a worker
/// thread. The expiration header is read from that response; when GitHub does
/// not send it there, a single `/user` request retrieves it.
#[must_use]
pub fn test_token(token: &str) -> TokenCheck {
    let client = HttpClient::shared();
    let result = client.get_json_with_token_expiration::<RateLimit>(
        RATE_LIMIT_URL,
        Some(ACCEPT),
        Some(token),
    );

    match result {
        Ok((rate_limit, mut expires_at)) => {
            if expires_at.is_none() {
                expires_at = client
                    .get_json_with_token_expiration::<serde_json::Value>(
                        USER_URL,
                        Some(ACCEPT),
                        Some(token),
                    )
                    .ok()
                    .and_then(|(_, expiration)| expiration);
            }

            let core = rate_limit.resources.and_then(|resources| resources.core);
            TokenCheck::Valid {
                remaining: core.as_ref().and_then(|core| core.remaining),
                limit: core.as_ref().and_then(|core| core.limit),
                expires_at,
            }
        }
        Err(Error::HttpStatus(status)) => match status.status {
            401 => TokenCheck::Invalid,
            403 if status.rate_limit_remaining == Some(0) || status.retry_after.is_some() => {
                TokenCheck::RateLimited
            }
            403 => TokenCheck::Forbidden,
            429 => TokenCheck::RateLimited,
            status => TokenCheck::Unexpected(status),
        },
        Err(error) => TokenCheck::Network(error.to_string()),
    }
}

#[derive(Debug, Deserialize)]
struct RateLimit {
    resources: Option<Resources>,
}

#[derive(Debug, Deserialize)]
struct Resources {
    core: Option<Core>,
}

#[derive(Debug, Deserialize)]
struct Core {
    limit: Option<u64>,
    remaining: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct Release {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

#[derive(Clone)]
struct Target {
    asset: Asset,
    version: Option<String>,
    zsync_url: Option<String>,
    zsync_control: Option<Arc<[u8]>>,
}

impl fmt::Debug for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Target")
            .field("asset", &self.asset)
            .field("version", &self.version)
            .field("zsync_url", &self.zsync_url)
            .field(
                "control_bytes",
                &self.zsync_control.as_ref().map(|control| control.len()),
            )
            .finish()
    }
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "the helper mirrors the boolean state of an incomplete control fetch"
)]
fn status_for_size(
    local_size: u64,
    asset_size: Option<u64>,
    control_unavailable: bool,
) -> UpdateStatus {
    if asset_size == Some(local_size) {
        if control_unavailable {
            UpdateStatus::Unknown
        } else {
            UpdateStatus::UpToDate
        }
    } else {
        UpdateStatus::Available
    }
}

/// Pairs the `.zsync` asset selected by `pattern` with the AppImage it describes.
fn pick_zsync_target(assets: &[Asset], pattern: &str, version: Option<String>) -> Option<Target> {
    let zsync_asset = pick_asset(assets, pattern)?;
    let target_name = Path::new(&zsync_asset.name).file_stem()?.to_str()?;
    let asset = assets
        .iter()
        .find(|asset| asset.name == target_name)?
        .clone();

    Some(Target {
        asset,
        version,
        zsync_url: Some(zsync_asset.url),
        zsync_control: None,
    })
}

impl Github {
    /// Creates the manager.
    #[must_use]
    pub fn new(
        image: PathBuf,
        config: BTreeMap<String, String>,
        embedded: Option<String>,
        http: HttpClient,
        token: Option<&str>,
    ) -> Self {
        Self {
            image,
            config,
            embedded,
            http,
            token: token.map(str::to_owned),
            cache: super::TargetCache::new(),
            bypassed_auth: Mutex::new(None),
        }
    }

    fn embedded_data(&self) -> Option<(String, String, String)> {
        let raw = self
            .embedded
            .as_deref()?
            .strip_prefix("gh-releases-zsync|")?;
        let parts: Vec<&str> = raw.split('|').collect();
        if parts.len() != 4 {
            return None;
        }

        Some((
            format!("{}/{}", parts[0], parts[1]),
            parts[2].to_owned(),
            parts[3].to_owned(),
        ))
    }

    fn allow_prereleases(&self, embedded_release: Option<&str>) -> bool {
        if let Some(release) = embedded_release {
            return matches!(release, "latest-pre" | "latest-all");
        }

        boolean(&self.config, "allow_prereleases")
    }

    fn fetch_releases(&self, url: &str) -> Result<Vec<Release>> {
        self.fetch_json(url)
    }

    fn fetch_latest_release(&self, url: &str) -> Result<Release> {
        self.fetch_json(url)
    }

    fn fetch_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T> {
        let result = self
            .http
            .get_json_with_token(url, Some(ACCEPT), self.token.as_deref());
        let error = match result {
            Ok(value) => return Ok(value),
            Err(error) => self.map_api_error(error),
        };

        if self.token.is_none() {
            return Err(error);
        }

        let bypassed = if let Some(info) = error.rate_limit_info() {
            BypassedAuth::RateLimit(info)
        } else if matches!(&error, Error::GithubTokenInvalid) {
            BypassedAuth::TokenInvalid
        } else {
            return Err(error);
        };

        // Do not let an exhausted or rejected token hide the update check. The
        // fallback request uses the anonymous limit; the resolved target is
        // cached, so the later download does not need the API again.
        match self.http.get_json_with_token(url, Some(ACCEPT), None) {
            Ok(value) => {
                *self
                    .bypassed_auth
                    .lock()
                    .expect("GitHub authentication lock poisoned") = Some(bypassed);
                Ok(value)
            }
            Err(_) => Err(error),
        }
    }

    fn take_bypassed_auth(&self) -> Option<BypassedAuth> {
        self.bypassed_auth
            .lock()
            .expect("GitHub authentication lock poisoned")
            .take()
    }

    fn map_api_error(&self, error: Error) -> Error {
        if self.token.is_some()
            && matches!(&error, Error::HttpStatus(status) if status.status == 401)
        {
            Error::GithubTokenInvalid
        } else {
            error
        }
    }

    fn target(&self) -> Result<Option<Target>> {
        if let Some(target) = self.cache.get() {
            return Ok(Some(target));
        }

        let target = self.resolve_target()?;
        if let Some(target) = &target {
            self.cache.set(target.clone());
        }

        Ok(target)
    }

    fn resolve_target(&self) -> Result<Option<Target>> {
        let (repo, pattern, allow_prereleases) =
            if let Some((repo, release, pattern)) = self.embedded_data() {
                (repo, pattern, self.allow_prereleases(Some(&release)))
            } else {
                let repo = value(&self.config, "repo")
                    .ok_or_else(|| Error::UpdateConfig("missing repo".to_owned()))?
                    .to_owned();
                let pattern = value(&self.config, "repo_filename")
                    .ok_or_else(|| Error::UpdateConfig("missing repo_filename".to_owned()))?
                    .to_owned();
                (repo, pattern, self.allow_prereleases(None))
            };

        if !repo.contains('/') {
            return Err(Error::UpdateConfig(format!(
                "invalid GitHub repo {repo}, expected owner/name"
            )));
        }

        let base = format!("https://api.github.com/repos/{repo}/releases");
        let releases: Vec<Release> = if allow_prereleases {
            self.fetch_releases(&base)?
        } else {
            vec![self.fetch_latest_release(&format!("{base}/latest"))?]
        };

        let release = releases
            .into_iter()
            .find(|release| !release.draft && (allow_prereleases || !release.prerelease));

        let Some(release) = release else {
            return Ok(None);
        };

        let version = super::version_from_tag(&release.tag_name);
        let assets: Vec<Asset> = release
            .assets
            .into_iter()
            .map(|asset| Asset {
                name: asset.name,
                url: asset.browser_download_url,
                size: Some(asset.size),
                digest: asset.digest,
            })
            .collect();

        if Path::new(&pattern)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("zsync"))
        {
            return Ok(pick_zsync_target(&assets, &pattern, version));
        }

        Ok(pick_asset(&assets, &pattern).map(|asset| Target {
            asset,
            version,
            zsync_url: None,
            zsync_control: None,
        }))
    }
}

impl UpdateManager for Github {
    fn kind(&self) -> ManagerKind {
        ManagerKind::Github
    }

    fn embedded(&self) -> Option<&str> {
        self.embedded.as_deref()
    }

    fn config(&self) -> &BTreeMap<String, String> {
        &self.config
    }

    fn check(&self, hashes: &HashCache) -> Result<CheckOutcome> {
        let target = self.target()?;
        let Some(mut target) = target else {
            let status = if value(&self.config, "repo_filename").is_some() {
                UpdateStatus::Unknown
            } else {
                UpdateStatus::UpToDate
            };
            return Ok(
                CheckOutcome::without_version(status).with_bypassed_auth(self.take_bypassed_auth())
            );
        };

        let local_size = fs::metadata(&self.image).map(|metadata| metadata.len())?;
        if target.asset.size.is_some_and(|size| size != local_size) {
            return Ok(CheckOutcome::new(UpdateStatus::Available, target.version)
                .with_bypassed_auth(self.take_bypassed_auth()));
        }

        let mut control_unavailable = false;
        if let Some(zsync_url) = target.zsync_url.clone() {
            let control = if let Some(control) = &target.zsync_control {
                Some(Arc::clone(control))
            } else if let Some(bytes) =
                self.http.get_bytes_limited(&zsync_url, MAX_CONTROL_BYTES)?
            {
                let control: Arc<[u8]> = bytes.into();
                target.zsync_control = Some(Arc::clone(&control));
                self.cache.set(target.clone());
                Some(control)
            } else {
                tracing::debug!("zsync control file is too large, skipping its checksum");
                control_unavailable = true;
                None
            };

            if let Some(control) = control {
                let info = super::zsync::parse_bytes(&control);
                if let Some(expected) = info.sha1 {
                    let actual = hashes.sha1(&self.image)?;
                    let status = if expected == actual {
                        UpdateStatus::UpToDate
                    } else {
                        UpdateStatus::Available
                    };
                    return Ok(CheckOutcome::new(status, target.version)
                        .with_bypassed_auth(self.take_bypassed_auth()));
                }
            }
        }

        if let Some(digest) = target.asset.digest.as_deref()
            && let Some(expected) = digest.strip_prefix("sha256:")
        {
            let actual = hashes.sha256(&self.image)?;
            let status = if expected.eq_ignore_ascii_case(&actual) {
                UpdateStatus::UpToDate
            } else {
                UpdateStatus::Available
            };
            return Ok(CheckOutcome::new(status, target.version.clone())
                .with_bypassed_auth(self.take_bypassed_auth()));
        }

        let status = status_for_size(local_size, target.asset.size, control_unavailable);
        Ok(CheckOutcome::new(status, target.version).with_bypassed_auth(self.take_bypassed_auth()))
    }

    fn download(&self, context: &mut DownloadContext<'_>) -> Result<PathBuf> {
        if context.is_cancelled() {
            return Err(Error::Cancelled);
        }

        let Some(target) = self.target()? else {
            return Err(Error::NoMatchingAsset(
                "no matching GitHub release".to_owned(),
            ));
        };

        self.download_target(&target, context)
    }
}

impl Github {
    /// Downloads `target`, trying its zsync asset first when delta is enabled.
    fn download_target(
        &self,
        target: &Target,
        context: &mut DownloadContext<'_>,
    ) -> Result<PathBuf> {
        if context.is_cancelled() {
            return Err(Error::Cancelled);
        }

        let output = context.output_path();
        let use_zsync_delta = context.use_zsync_delta;
        let directory = context.directory.clone();
        let cancel = Arc::clone(&context.cancel);
        let mut tracker = ProgressTracker::new(context.progress);

        if use_zsync_delta && let Some(zsync_url) = target.zsync_url.as_deref() {
            let control = match &target.zsync_control {
                Some(control) => Some(Arc::clone(control)),
                None => match self.http.get_bytes_limited(zsync_url, MAX_CONTROL_BYTES) {
                    Ok(Some(bytes)) => Some(bytes.into()),
                    Ok(None) => {
                        tracing::debug!(
                            image = %self.image.display(),
                            "zsync control file is too large, downloading the full GitHub asset"
                        );
                        None
                    }
                    Err(error) => {
                        tracing::debug!(
                            image = %self.image.display(),
                            %error,
                            "cannot fetch the zsync control file, downloading the full GitHub asset"
                        );
                        None
                    }
                },
            };

            if let Some(control) = control {
                let delta_result = {
                    let mut progress = |fraction| tracker.report(fraction);
                    let mut delta_context = DownloadContext {
                        directory: directory.clone(),
                        progress: &mut progress,
                        cancel: Arc::clone(&cancel),
                        use_zsync_delta: true,
                    };
                    delta::download(
                        zsync_url,
                        &control,
                        &self.image,
                        &mut delta_context,
                        &self.http,
                    )
                };

                match delta_result {
                    Ok(path) => return Ok(path),
                    Err(Error::Cancelled) => return Err(Error::Cancelled),
                    Err(error) => {
                        tracing::debug!(
                            image = %self.image.display(),
                            %error,
                            "zsync delta failed, downloading the full GitHub asset"
                        );
                    }
                }
            }
        }

        fs::create_dir_all(&directory)?;
        let mut progress = |fraction| tracker.report(fraction);
        self.http
            .download(&target.asset.url, &output, &mut progress, &cancel)?;

        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    use super::*;
    use crate::error::RateLimitInfo;
    use crate::update::test_fixtures::{
        FILE_SIZE, changed_copy, control_bytes, delta_server, pattern,
    };
    use crate::update::test_server::{Route, TestServer};

    fn serve(body: String) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0_u8; 4096];
            let _ = stream.read(&mut buffer).unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });

        (format!("http://{address}/releases/latest"), server)
    }

    fn manager() -> Github {
        Github::new(
            PathBuf::new(),
            BTreeMap::new(),
            None,
            HttpClient::new(),
            None,
        )
    }

    fn asset(name: &str) -> Asset {
        Asset {
            name: name.to_owned(),
            url: format!("https://example.com/{name}"),
            size: Some(1),
            digest: None,
        }
    }

    #[test]
    fn reports_unknown_when_the_control_was_too_large_and_sizes_match() {
        assert_eq!(status_for_size(10, Some(10), true), UpdateStatus::Unknown);
        assert_eq!(status_for_size(10, Some(10), false), UpdateStatus::UpToDate);
        assert_eq!(status_for_size(10, Some(11), true), UpdateStatus::Available);
    }

    #[test]
    fn pairs_a_wildcard_zsync_with_its_appimage() {
        let assets = [
            "kdiskmark-3.3.0-1.aarch64.rpm",
            "kdiskmark-3.3.0-1.x86_64.rpm",
            "KDiskMark-3.3.0-fio-3.42-x86_64.AppImage",
            "KDiskMark-3.3.0-fio-3.42-x86_64.AppImage.sig",
            "KDiskMark-3.3.0-fio-3.42-x86_64.AppImage.zsync",
            "kdiskmark-3.3.0-source.tar.gz",
            "kdiskmark_3.3.0_amd64.deb",
            "kdiskmark_3.3.0_arm64.deb",
            "package-signing-key.pub",
        ]
        .map(asset);

        let target = pick_zsync_target(&assets, "*.zsync", Some("3.3.0".to_owned())).unwrap();

        assert_eq!(
            target.asset.name,
            "KDiskMark-3.3.0-fio-3.42-x86_64.AppImage"
        );
        assert_eq!(
            target.asset.url,
            "https://example.com/KDiskMark-3.3.0-fio-3.42-x86_64.AppImage"
        );
        assert_eq!(
            target.zsync_url.as_deref(),
            Some("https://example.com/KDiskMark-3.3.0-fio-3.42-x86_64.AppImage.zsync")
        );
    }

    #[test]
    fn fetches_a_single_latest_release() {
        let (url, server) = serve(
            r#"{"tag_name":"v0.7.0","draft":false,"prerelease":false,"assets":[]}"#.to_owned(),
        );
        let release = manager().fetch_latest_release(&url).unwrap();

        assert_eq!(release.tag_name, "v0.7.0");
        assert!(release.assets.is_empty());
        server.join().unwrap();
    }

    #[test]
    fn fetches_a_release_list() {
        let (url, server) = serve(
            r#"[{"tag_name":"v0.7.0","draft":false,"prerelease":false,"assets":[]}]"#.to_owned(),
        );
        let releases = manager().fetch_releases(&url).unwrap();

        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].tag_name, "v0.7.0");
        server.join().unwrap();
    }

    #[test]
    fn retries_without_the_token_after_a_rate_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut buffer = [0_u8; 4096];

            let (mut stream, _) = listener.accept().unwrap();
            let read = stream.read(&mut buffer).unwrap();
            let request = String::from_utf8_lossy(&buffer[..read]).to_ascii_lowercase();
            assert!(
                request.contains("authorization: bearer test-token"),
                "request had no bearer token: {request}"
            );
            let body = "rate limited";
            let response = format!(
                "HTTP/1.1 403 Forbidden\r\ncontent-length: {}\r\nx-ratelimit-remaining: 0\r\nx-ratelimit-reset: 1700000000\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();

            let (mut stream, _) = listener.accept().unwrap();
            let read = stream.read(&mut buffer).unwrap();
            let request = String::from_utf8_lossy(&buffer[..read]).to_ascii_lowercase();
            assert!(
                !request.contains("authorization:"),
                "fallback request still had a token: {request}"
            );
            let body = r#"{"tag_name":"v0.7.0","draft":false,"prerelease":false,"assets":[]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        let manager = Github::new(
            PathBuf::new(),
            BTreeMap::new(),
            None,
            HttpClient::new(),
            Some("test-token"),
        );

        let release = manager
            .fetch_latest_release(&format!("http://{address}/releases/latest"))
            .unwrap();

        assert_eq!(release.tag_name, "v0.7.0");
        let bypassed = manager
            .take_bypassed_auth()
            .expect("the fallback should record the rate limit");
        assert!(matches!(
            bypassed,
            BypassedAuth::RateLimit(info) if info.reset == Some(1_700_000_000)
        ));
        server.join().unwrap();
    }

    #[test]
    fn retries_without_the_token_after_a_401() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut buffer = [0_u8; 4096];

            let (mut stream, _) = listener.accept().unwrap();
            let read = stream.read(&mut buffer).unwrap();
            let request = String::from_utf8_lossy(&buffer[..read]).to_ascii_lowercase();
            assert!(
                request.contains("authorization: bearer test-token"),
                "request had no bearer token: {request}"
            );
            let body = "unauthorized";
            let response = format!(
                "HTTP/1.1 401 Unauthorized\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();

            let (mut stream, _) = listener.accept().unwrap();
            let read = stream.read(&mut buffer).unwrap();
            let request = String::from_utf8_lossy(&buffer[..read]).to_ascii_lowercase();
            assert!(
                !request.contains("authorization:"),
                "fallback request still had a token: {request}"
            );
            let body = r#"{"tag_name":"v0.7.0","draft":false,"prerelease":false,"assets":[]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        let manager = Github::new(
            PathBuf::new(),
            BTreeMap::new(),
            None,
            HttpClient::new(),
            Some("test-token"),
        );

        let release = manager
            .fetch_latest_release(&format!("http://{address}/releases/latest"))
            .unwrap();

        assert_eq!(release.tag_name, "v0.7.0");
        assert_eq!(
            manager.take_bypassed_auth(),
            Some(BypassedAuth::TokenInvalid)
        );
        server.join().unwrap();
    }

    #[test]
    fn keeps_the_original_401_when_the_tokenless_request_also_fails() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut buffer = [0_u8; 4096];

            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.read(&mut buffer).unwrap();
                let body = "unauthorized";
                let response = format!(
                    "HTTP/1.1 401 Unauthorized\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        let manager = Github::new(
            PathBuf::new(),
            BTreeMap::new(),
            None,
            HttpClient::new(),
            Some("test-token"),
        );

        let error = manager
            .fetch_latest_release(&format!("http://{address}/releases/latest"))
            .unwrap_err();

        assert!(matches!(error, Error::GithubTokenInvalid));
        assert!(manager.take_bypassed_auth().is_none());
        server.join().unwrap();
    }

    #[test]
    fn keeps_the_original_error_when_the_tokenless_request_also_fails() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut buffer = [0_u8; 4096];

            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.read(&mut buffer).unwrap();
                let body = "rate limited";
                let response = format!(
                    "HTTP/1.1 403 Forbidden\r\ncontent-length: {}\r\nx-ratelimit-remaining: 0\r\nx-ratelimit-reset: 1700000000\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        let manager = Github::new(
            PathBuf::new(),
            BTreeMap::new(),
            None,
            HttpClient::new(),
            Some("test-token"),
        );

        let error = manager
            .fetch_latest_release(&format!("http://{address}/releases/latest"))
            .unwrap_err();

        assert!(error.rate_limit_info().is_some());
        assert!(manager.take_bypassed_auth().is_none());
        server.join().unwrap();
    }

    #[test]
    fn check_reports_a_bypassed_rate_limit() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("App.AppImage");
        fs::write(&image, b"x").unwrap();
        let manager = Github::new(
            image,
            BTreeMap::new(),
            None,
            HttpClient::new(),
            Some("test-token"),
        );
        manager.cache.set(Target {
            asset: asset("App.AppImage"),
            version: Some("0.7.0".to_owned()),
            zsync_url: None,
            zsync_control: None,
        });
        let info = RateLimitInfo {
            reset: Some(1_700_000_000),
            retry_after: None,
        };
        *manager.bypassed_auth.lock().expect("authentication lock") =
            Some(BypassedAuth::RateLimit(info));

        let outcome = manager
            .check(&HashCache::new(directory.path().join("hashes")))
            .unwrap();

        assert_eq!(outcome.status, UpdateStatus::UpToDate);
        assert_eq!(outcome.version.as_deref(), Some("0.7.0"));
        assert_eq!(outcome.bypassed_auth, Some(BypassedAuth::RateLimit(info)));
    }

    #[test]
    fn keeps_the_bypassed_auth_when_a_later_step_fails() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("App.AppImage");
        let manager = Github::new(
            image.clone(),
            BTreeMap::new(),
            None,
            HttpClient::new(),
            Some("test-token"),
        );
        manager.cache.set(Target {
            asset: asset("App.AppImage"),
            version: Some("0.7.0".to_owned()),
            zsync_url: None,
            zsync_control: None,
        });
        *manager.bypassed_auth.lock().expect("authentication lock") =
            Some(BypassedAuth::TokenInvalid);
        let hashes = HashCache::new(directory.path().join("hashes"));

        assert!(
            manager.check(&hashes).is_err(),
            "the check should fail before the image exists"
        );
        assert_eq!(
            manager
                .bypassed_auth
                .lock()
                .expect("authentication lock")
                .as_ref(),
            Some(&BypassedAuth::TokenInvalid),
            "a later failure must not discard the authentication warning"
        );

        fs::write(&image, b"x").unwrap();
        let outcome = manager.check(&hashes).unwrap();

        assert_eq!(outcome.bypassed_auth, Some(BypassedAuth::TokenInvalid));
    }

    #[test]
    fn parses_the_rate_limit_resource() {
        let json = r#"{"resources":{"core":{"limit":5000,"remaining":4999}}}"#;
        let rate: RateLimit = serde_json::from_str(json).unwrap();
        let core = rate.resources.and_then(|resources| resources.core).unwrap();

        assert_eq!(core.limit, Some(5000));
        assert_eq!(core.remaining, Some(4999));
    }

    #[test]
    fn tolerates_an_empty_rate_limit_body() {
        let rate: RateLimit = serde_json::from_str("{}").unwrap();
        assert!(rate.resources.is_none());
    }

    #[test]
    fn downloads_through_the_zsync_asset_when_enabled() {
        let directory = tempfile::tempdir().unwrap();
        let old = pattern(FILE_SIZE);
        let new = changed_copy(&old);
        let image = directory.path().join("App.AppImage");
        fs::write(&image, &old).unwrap();

        let control = control_bytes(&new, "new.AppImage");
        let server = delta_server(&control, Route::new(new.clone()));
        let manager = Github::new(image, BTreeMap::new(), None, HttpClient::new(), None);
        let target = target(&server);
        let mut progress = |_fraction: f64| {};
        let mut context = DownloadContext::new(directory.path().join("downloads"), &mut progress);
        context.use_zsync_delta = true;

        let downloaded = manager.download_target(&target, &mut context).unwrap();

        assert_eq!(fs::read(downloaded).unwrap(), new);
        assert!(server.range_requests() > 0);
    }

    #[test]
    fn skips_the_zsync_asset_when_delta_is_disabled() {
        let directory = tempfile::tempdir().unwrap();
        let old = pattern(FILE_SIZE);
        let new = changed_copy(&old);
        let image = directory.path().join("App.AppImage");
        fs::write(&image, &old).unwrap();

        let control = control_bytes(&new, "new.AppImage");
        let server = delta_server(&control, Route::new(new.clone()));
        let manager = Github::new(image, BTreeMap::new(), None, HttpClient::new(), None);
        let target = target(&server);
        let mut progress = |_fraction: f64| {};
        let mut context = DownloadContext::new(directory.path().join("downloads"), &mut progress);

        let downloaded = manager.download_target(&target, &mut context).unwrap();

        assert_eq!(fs::read(downloaded).unwrap(), new);
        assert_eq!(server.range_requests(), 0);
        assert!(server.full_requests("/new.AppImage") >= 1);
    }

    #[test]
    fn falls_back_to_the_asset_when_delta_fails() {
        let directory = tempfile::tempdir().unwrap();
        let old = pattern(FILE_SIZE);
        let new = changed_copy(&old);
        let image = directory.path().join("App.AppImage");
        fs::write(&image, &old).unwrap();

        let control = control_bytes(&new, "new.AppImage");
        let server = delta_server(&control, Route::new(new.clone()).ignore_range());
        let manager = Github::new(image, BTreeMap::new(), None, HttpClient::new(), None);
        let target = target(&server);
        let mut progress = |_fraction: f64| {};
        let mut context = DownloadContext::new(directory.path().join("downloads"), &mut progress);
        context.use_zsync_delta = true;

        let downloaded = manager.download_target(&target, &mut context).unwrap();

        assert_eq!(fs::read(downloaded).unwrap(), new);
        assert!(server.range_requests() > 0);
        assert!(server.full_requests("/new.AppImage") >= 1);
    }

    fn target(server: &TestServer) -> Target {
        Target {
            asset: Asset {
                name: "App.AppImage".to_owned(),
                url: server.url("/new.AppImage"),
                size: Some(u64::try_from(FILE_SIZE).unwrap()),
                digest: None,
            },
            version: Some("0.7.0".to_owned()),
            zsync_url: Some(server.url("/new.AppImage.zsync")),
            zsync_control: None,
        }
    }

    #[test]
    fn does_not_fetch_the_control_file_after_cancellation() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("App.AppImage");
        fs::write(&image, pattern(FILE_SIZE)).unwrap();
        let server = delta_server(
            &control_bytes(&pattern(FILE_SIZE), "new.AppImage"),
            Route::new(pattern(FILE_SIZE)),
        );
        let manager = Github::new(image, BTreeMap::new(), None, HttpClient::new(), None);
        let target = target(&server);
        let mut progress = |_fraction: f64| {};
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut context =
            DownloadContext::with_cancel(directory.path().join("downloads"), &mut progress, cancel);
        context.use_zsync_delta = true;

        let error = manager.download_target(&target, &mut context).unwrap_err();

        assert!(matches!(error, Error::Cancelled));
        assert_eq!(server.request_count("/new.AppImage.zsync"), 0);
        assert_eq!(server.full_requests("/new.AppImage"), 0);
    }

    #[test]
    fn uses_the_control_file_cached_by_check() {
        let directory = tempfile::tempdir().unwrap();
        let old = pattern(FILE_SIZE);
        let new = changed_copy(&old);
        let image = directory.path().join("App.AppImage");
        fs::write(&image, &old).unwrap();

        let control = control_bytes(&new, "new.AppImage");
        let server = delta_server(&control, Route::new(new.clone()));
        let manager = Github::new(image, BTreeMap::new(), None, HttpClient::new(), None);
        let mut target = target(&server);
        target.zsync_control = Some(control.into());
        let mut progress = |_fraction: f64| {};
        let mut context = DownloadContext::new(directory.path().join("downloads"), &mut progress);
        context.use_zsync_delta = true;

        let downloaded = manager.download_target(&target, &mut context).unwrap();

        assert_eq!(fs::read(downloaded).unwrap(), new);
        assert_eq!(server.request_count("/new.AppImage.zsync"), 0);
        assert!(server.range_requests() > 0);
    }
}
