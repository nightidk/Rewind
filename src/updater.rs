use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::download_progress::{ProgressMeter, Transfer};
use crate::ffmpeg::system_directory;
use crate::installer;
use crate::recorder::{Process, command};

const RELEASES: &str = "https://github.com/nightidk/Rewind/releases";
const UPDATE_MANIFEST: &str = "manifest.json";
const MAX_MANIFEST: usize = 4096;
const MAX_INSTALLER: u64 = 128 * 1024 * 1024;
const MAX_PORTABLE: u64 = 256 * 1024 * 1024;
const INSTALLER: &str = "Rewind.exe";
const PORTABLE: &str = "Rewind-portable.zip";
const HELPER: &str = "Rewind-Update.exe";
const REQUEST: &str = "portable-update.json";

#[derive(Clone, Deserialize, Serialize)]
struct Asset {
    size: u64,
    sha256: String,
    asset: Option<String>,
}

#[derive(Deserialize)]
struct Manifest {
    #[serde(flatten)]
    installer: Asset,
    portable: Option<Asset>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PackageKind {
    Installer,
    Portable,
}

impl PackageKind {
    fn for_release(version: &Version) -> Self {
        if *version > Version::new(0, 7, 0) {
            Self::Portable
        } else {
            Self::Installer
        }
    }

    fn filename(self) -> &'static str {
        match self {
            Self::Installer => INSTALLER,
            Self::Portable => PORTABLE,
        }
    }

    fn limit(self) -> u64 {
        match self {
            Self::Installer => MAX_INSTALLER,
            Self::Portable => MAX_PORTABLE,
        }
    }
}

#[derive(Clone, Serialize)]
pub struct Update {
    pub version: String,
    #[serde(skip)]
    kind: PackageKind,
    #[serde(skip)]
    asset: Asset,
}

pub struct Download {
    folder: TempDir,
    update: Update,
}

#[derive(Deserialize, Serialize)]
struct PortableRequest {
    target: PathBuf,
    version: String,
    parent: u32,
    asset: Asset,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum Progress {
    Connecting,
    Downloading {
        #[serde(flatten)]
        transfer: Transfer,
    },
    Checking,
}

fn curl(url: &str, timeout: &str) -> Result<Command> {
    let mut cmd = command(&system_directory()?.join("curl.exe"));
    cmd.args([
        "--disable",
        "--silent",
        "--show-error",
        "--fail",
        "--location",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--connect-timeout",
        "10",
        "--max-time",
        timeout,
        "--max-redirs",
        "5",
        "--user-agent",
        "Rewind",
    ])
    .arg(url);
    Ok(cmd)
}

pub fn check() -> Result<Option<Update>> {
    let output = curl(&format!("{RELEASES}/latest"), "30")?
        .args([
            "--head",
            "--output",
            "NUL",
            "--write-out",
            "%{url_effective}",
        ])
        .output()?;
    ensure!(
        output.status.success(),
        "GitHub Releases: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let Some(version) = newer_release(
        std::str::from_utf8(&output.stdout)?,
        &Version::parse(env!("CARGO_PKG_VERSION"))?,
    )?
    else {
        return Ok(None);
    };
    let output = curl(&asset_url(&version, UPDATE_MANIFEST), "30")?
        .arg("--max-filesize")
        .arg(MAX_MANIFEST.to_string())
        .output()?;
    ensure!(
        output.status.success(),
        "Could not download {UPDATE_MANIFEST}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    parse_manifest(version, &output.stdout).map(Some)
}

fn newer_release(url: &str, current: &Version) -> Result<Option<Version>> {
    let version = url
        .trim()
        .strip_prefix(RELEASES)
        .and_then(|path| path.strip_prefix("/tag/v"))
        .context("Unexpected GitHub release URL")?;
    let version = Version::parse(version).context("Invalid release tag")?;
    if !version.pre.is_empty() || !version.build.is_empty() || &version <= current {
        return Ok(None);
    }
    Ok(Some(version))
}

fn asset_url(version: impl std::fmt::Display, asset: &str) -> String {
    format!("{RELEASES}/download/v{version}/{asset}")
}

fn parse_manifest(version: Version, bytes: &[u8]) -> Result<Update> {
    ensure!(bytes.len() <= MAX_MANIFEST, "Update manifest is too large");
    let manifest: Manifest = serde_json::from_slice(bytes).context("Invalid update manifest")?;
    let kind = PackageKind::for_release(&version);
    let asset = match kind {
        PackageKind::Installer => manifest.installer,
        PackageKind::Portable => manifest
            .portable
            .context("This release does not include a Rewind portable archive")?,
    };
    let asset = validate_asset(kind, asset)?;
    Ok(Update {
        version: version.to_string(),
        kind,
        asset,
    })
}

fn validate_asset(kind: PackageKind, mut asset: Asset) -> Result<Asset> {
    let name = kind.filename();
    ensure!(
        asset.asset.as_deref() == Some(name),
        "Expected {name} in the update manifest"
    );
    ensure!(
        asset.sha256.len() == 64 && asset.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Invalid {name} SHA-256"
    );
    ensure!(
        (1..=kind.limit()).contains(&asset.size),
        "Invalid {name} size"
    );
    asset.sha256.make_ascii_lowercase();
    Ok(asset)
}

pub fn download(update: &Update, mut report: impl FnMut(Progress)) -> Result<Download> {
    let folder = tempfile::Builder::new()
        .prefix(".rewind-update-")
        .tempdir()?;
    let filename = update.kind.filename();
    let path = folder.path().join(filename);
    let url = asset_url(&update.version, filename);
    let log = folder.path().join("download.log");
    let mut transfer = ProgressMeter::new(update.asset.size);
    let mut process = Process::start(
        curl(&url, "300")?
            .args([
                "--speed-limit",
                "1024",
                "--speed-time",
                "25",
                "--max-filesize",
            ])
            .arg(update.asset.size.to_string())
            .arg("--output")
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&log)?),
    )?;
    let status = loop {
        if let Some(transfer) = transfer.sample(&path) {
            report(Progress::Downloading { transfer });
        }
        if let Some(status) = process.child.try_wait()? {
            break status;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    ensure!(
        status.success(),
        "{}",
        fs::read_to_string(&log).unwrap_or_default().trim()
    );
    fs::remove_file(log)?;
    report(Progress::Checking);
    verify(&path, update.asset.size, &update.asset.sha256)?;
    if update.kind == PackageKind::Installer {
        ensure!(
            crate::setup_package::Package::open(&path)?.is_some(),
            "Invalid Rewind update package"
        );
    }
    Ok(Download {
        folder,
        update: update.clone(),
    })
}

pub(crate) fn verify(path: &Path, size: u64, digest: &str) -> Result<()> {
    ensure!(
        fs::metadata(path)?.len() == size,
        "Rewind update size does not match GitHub Releases"
    );
    let mut hash = Sha256::new();
    io::copy(&mut File::open(path)?, &mut hash)?;
    ensure!(
        format!("{:x}", hash.finalize()) == digest,
        "Rewind update SHA-256 does not match GitHub Releases"
    );
    Ok(())
}

impl Download {
    pub fn install(self) -> Result<()> {
        let directory = self.folder.path();
        let (helper, arguments) = match self.update.kind {
            PackageKind::Installer => (
                directory.join(INSTALLER),
                format!(
                    "--apply-update {} {} {}",
                    std::process::id(),
                    self.update.asset.size,
                    self.update.asset.sha256
                ),
            ),
            PackageKind::Portable => {
                let target = std::env::current_exe()?;
                let helper = directory.join(HELPER);
                fs::copy(&target, &helper)?;
                let request = PortableRequest {
                    target,
                    version: self.update.version,
                    parent: std::process::id(),
                    asset: self.update.asset,
                };
                serde_json::to_writer(File::create_new(directory.join(REQUEST))?, &request)?;
                (helper, "--apply-portable-update".into())
            }
        };
        installer::run_helper(&helper, &arguments, true)
            .context("Could not launch the Rewind updater")?;
        let _ = self.folder.into_path();
        Ok(())
    }
}

pub(crate) fn apply_portable(helper: &Path) -> Result<()> {
    ensure!(
        helper
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(HELPER)),
        "Run the portable update from its temporary helper"
    );
    let directory = helper.parent().context("Missing update workspace")?;
    let request = directory.join(REQUEST);
    let archive = directory.join(PORTABLE);
    let result = (|| {
        let request: PortableRequest = serde_json::from_reader(File::open(&request)?)?;
        let version = Version::parse(&request.version)?;
        ensure!(
            PackageKind::for_release(&version) == PackageKind::Portable
                && version > Version::parse(env!("CARGO_PKG_VERSION"))?
                && version.pre.is_empty()
                && version.build.is_empty(),
            "Invalid portable update version"
        );
        let asset = validate_asset(PackageKind::Portable, request.asset)?;
        verify(&archive, asset.size, &asset.sha256)?;
        installer::wait_for_exit(request.parent)?;
        installer::replace_from_archive(&request.target, &archive, &version)
    })();
    let _ = fs::remove_file(archive);
    let _ = fs::remove_file(request);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_release_requires_a_newer_stable_tag_from_the_rewind_repo() -> Result<()> {
        let current = Version::new(0, 9, 0);
        for tag in ["v0.8.0", "v0.9.0", "v1.0.0-beta.1", "v1.0.0+build"] {
            assert!(newer_release(&format!("{RELEASES}/tag/{tag}"), &current)?.is_none());
        }
        assert_eq!(
            newer_release(&format!("{RELEASES}/tag/v0.10.0"), &current)?,
            Some(Version::new(0, 10, 0))
        );
        for url in [
            format!("{RELEASES}/latest"),
            format!("{RELEASES}/tag/v0.10.0/extra"),
            "https://github.com/another/Rewind/releases/tag/v0.10.0".into(),
        ] {
            assert!(newer_release(&url, &current).is_err());
        }
        Ok(())
    }

    #[test]
    fn manifest_requires_a_valid_size_and_sha256() -> Result<()> {
        let version = Version::new(0, 7, 0);
        let digest = "AB".repeat(32);
        let json = |size, digest: &str| serde_json::json!({ "size": size, "sha256": digest, "asset": "Rewind.exe" });
        let update = parse_manifest(version.clone(), &serde_json::to_vec(&json(42, &digest))?)?;
        assert_eq!(update.asset.size, 42);
        assert_eq!(update.asset.sha256, digest.to_ascii_lowercase());
        assert_eq!(update.kind, PackageKind::Installer);
        assert_eq!(
            asset_url(&update.version, UPDATE_MANIFEST),
            format!("{RELEASES}/download/v0.7.0/manifest.json")
        );
        for invalid in [
            json(0, &digest),
            json(MAX_INSTALLER + 1, &digest),
            json(42, &"g".repeat(64)),
        ] {
            assert!(parse_manifest(version.clone(), &serde_json::to_vec(&invalid)?).is_err());
        }
        assert!(parse_manifest(version, &vec![b' '; MAX_MANIFEST + 1]).is_err());
        Ok(())
    }

    #[test]
    fn updates_newer_than_0_7_0_select_the_portable_asset() -> Result<()> {
        let mut manifest = serde_json::json!({
            "asset": INSTALLER,
            "size": 42,
            "sha256": "ab".repeat(32),
        });
        let version = Version::new(0, 7, 1);
        assert!(parse_manifest(version.clone(), &serde_json::to_vec(&manifest)?).is_err());
        manifest["portable"] = serde_json::json!({
            "asset": PORTABLE,
            "size": 99,
            "sha256": "cd".repeat(32),
        });
        let update = parse_manifest(version, &serde_json::to_vec(&manifest)?)?;
        assert_eq!(update.kind, PackageKind::Portable);
        assert_eq!(update.asset.size, 99);
        assert_eq!(update.asset.sha256, "cd".repeat(32));
        assert_eq!(
            asset_url(&update.version, update.kind.filename()),
            format!("{RELEASES}/download/v0.7.1/{PORTABLE}")
        );
        Ok(())
    }
}
