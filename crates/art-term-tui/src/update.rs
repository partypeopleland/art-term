use art_term_core::release::{self, ReleaseClient, UpdateStatus};
use flate2::read::GzDecoder;
use serde::Deserialize;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

const MAX_TAR_BYTES: u64 = 512 * 1024 * 1024;

fn linux_archive_name(version: &release::ReleaseVersion) -> String {
    format!("art-term-{version}-linux-x86_64.tar.gz")
}

fn linux_manifest_name(version: &release::ReleaseVersion) -> String {
    format!("art-term-{version}-linux-x86_64.manifest.json")
}

fn required_assets(version: &release::ReleaseVersion) -> Vec<String> {
    vec![
        linux_archive_name(version),
        linux_manifest_name(version),
        release::SHA256SUMS_NAME.to_string(),
    ]
}

pub(crate) struct UpdateCheck {
    pub current: String,
    pub latest: Option<String>,
    pub available: bool,
}

pub(crate) struct UpdateInstall {
    pub version: String,
    pub backup: PathBuf,
}

static INSTALLED_VERSION: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn installed_version() -> Option<String> {
    INSTALLED_VERSION
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
}

#[derive(Deserialize)]
struct LinuxManifest {
    version: String,
    archive: String,
    binary_sha256: String,
}

pub(crate) async fn check() -> Result<UpdateCheck, String> {
    let current = env!("CARGO_PKG_VERSION");
    if let Some(installed) = installed_version() {
        return Ok(UpdateCheck {
            current: current.to_string(),
            latest: Some(installed),
            available: false,
        });
    }
    let client = ReleaseClient::new().map_err(|error| error.to_string())?;
    match client
        .check_for_update(current, required_assets)
        .await
        .map_err(|error| error.to_string())?
    {
        UpdateStatus::UpToDate { latest, .. } => Ok(UpdateCheck {
            current: current.to_string(),
            latest: Some(latest.to_string()),
            available: false,
        }),
        UpdateStatus::Available { latest, .. } => Ok(UpdateCheck {
            current: current.to_string(),
            latest: Some(latest.to_string()),
            available: true,
        }),
    }
}

pub(crate) async fn install() -> Result<UpdateInstall, String> {
    let current = env!("CARGO_PKG_VERSION");
    if let Some(installed) = installed_version() {
        return Err(format!(
            "已在本次執行中安裝 art-term {installed}，請重新啟動後再檢查更新。"
        ));
    }
    let client = ReleaseClient::new().map_err(|error| error.to_string())?;
    let status = client
        .check_for_update(current, required_assets)
        .await
        .map_err(|error| error.to_string())?;
    let UpdateStatus::Available { release, .. } = status else {
        return Err("目前已是最新版本，沒有可安裝的更新。".to_string());
    };
    let version = release.version.to_string();
    let archive_name = linux_archive_name(&release.version);
    let manifest_name = linux_manifest_name(&release.version);
    let sums = client
        .sha256_sums(&release)
        .await
        .map_err(|error| error.to_string())?;
    let archive = release
        .asset(&archive_name)
        .ok_or_else(|| format!("release is missing asset {archive_name}"))?;
    let manifest_asset = release
        .asset(&manifest_name)
        .ok_or_else(|| format!("release is missing asset {manifest_name}"))?;
    let expected = |name: &str| {
        sums.get(name)
            .cloned()
            .ok_or_else(|| format!("SHA256SUMS.txt has no entry for {name}"))
    };
    let staging = tempfile::tempdir().map_err(|error| error.to_string())?;
    let archive_path = staging.path().join(&archive_name);
    let manifest_path = staging.path().join(&manifest_name);
    client
        .download_verified_asset(archive, &archive_path, &expected(&archive_name)?)
        .await
        .map_err(|error| error.to_string())?;
    client
        .download_verified_asset(manifest_asset, &manifest_path, &expected(&manifest_name)?)
        .await
        .map_err(|error| error.to_string())?;
    let manifest_text = tokio::fs::read_to_string(&manifest_path)
        .await
        .map_err(|error| error.to_string())?;
    let manifest: LinuxManifest = serde_json::from_str(&manifest_text)
        .map_err(|error| format!("invalid linux manifest: {error}"))?;
    if manifest.version != version || manifest.archive != archive_name {
        return Err("linux manifest does not match the selected release".to_string());
    }
    let new_binary = staging.path().join("art-term");
    let archive_entry = format!("art-term-{version}-linux-x86_64/art-term");
    let destination = new_binary.clone();
    tokio::task::spawn_blocking(move || {
        extract_binary(&archive_path, &archive_entry, &destination)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| format!("無法讀取更新封裝：{error}"))?;
    let actual = release::sha256_file(&new_binary)
        .await
        .map_err(|error| error.to_string())?;
    if !actual.eq_ignore_ascii_case(manifest.binary_sha256.trim()) {
        return Err("更新後的執行檔 SHA-256 與 manifest 不符，已取消安裝。".to_string());
    }
    let install = replace_binary(&new_binary, current, &version).await?;
    if let Ok(mut guard) = INSTALLED_VERSION.lock() {
        *guard = Some(version);
    }
    Ok(install)
}

fn extract_binary(archive: &Path, expected_entry: &str, destination: &Path) -> io::Result<()> {
    let gzip = GzDecoder::new(File::open(archive)?);
    let mut archive = tar::Archive::new(gzip.take(MAX_TAR_BYTES));
    let mut found = false;
    for entry in archive.entries()? {
        let mut entry = entry?;
        if entry.path_bytes().as_ref() != expected_entry.as_bytes() {
            continue;
        }
        if found || !entry.header().entry_type().is_file() || entry.size() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid art-term binary entry",
            ));
        }
        let size = entry.size();
        let mut binary = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(destination)?;
        if io::copy(&mut entry, &mut binary)? != size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "incomplete art-term binary entry",
            ));
        }
        binary.sync_all()?;
        found = true;
    }
    if found {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "missing art-term binary entry",
        ))
    }
}

async fn replace_binary(
    new_binary: &Path,
    current: &str,
    version: &str,
) -> Result<UpdateInstall, String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let parent = exe
        .parent()
        .ok_or_else(|| "無法判斷執行檔目錄。".to_string())?;
    let file_name = exe
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "art-term".to_string());
    let backup = parent.join(format!("{file_name}.bak-{current}"));
    std::fs::copy(&exe, &backup)
        .map_err(|error| format!("無法建立舊版備份 {}：{error}", backup.display()))?;
    let install_dir = tempfile::tempdir_in(parent).map_err(|error| error.to_string())?;
    let staged = install_dir.path().join(&file_name);
    std::fs::copy(new_binary, &staged).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))
            .map_err(|error| error.to_string())?;
    }
    std::fs::File::open(&staged)
        .and_then(|file| file.sync_all())
        .map_err(|error| error.to_string())?;
    std::fs::rename(&staged, &exe).map_err(|error| {
        format!(
            "無法替換執行檔（目錄可能不可寫）：{error}。舊版仍保留在 {}。",
            backup.display()
        )
    })?;
    let _ = std::fs::File::open(parent).and_then(|dir| dir.sync_all());
    Ok(UpdateInstall {
        version: version.to_string(),
        backup,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};

    #[test]
    fn update_archive_writes_only_the_selected_regular_binary() {
        let root = tempfile::tempdir().unwrap();
        let tar_path = root.path().join("update.tar.gz");
        let output = root.path().join("candidate");
        let path = "art-term-0.1.41-linux-x86_64/art-term";
        let gzip = GzEncoder::new(File::create(&tar_path).unwrap(), Compression::default());
        let mut archive = tar::Builder::new(gzip);
        for (name, body) in [("README", b"info".as_slice()), (path, b"binary".as_slice())] {
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o755);
            header.set_size(body.len() as u64);
            archive.append_data(&mut header, name, body).unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap();
        extract_binary(&tar_path, path, &output).unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), b"binary");
        assert!(!root.path().join("README").exists());
        assert!(extract_binary(&tar_path, path, &output).is_err());
        assert_eq!(std::fs::read(&output).unwrap(), b"binary");
        assert_eq!(
            extract_binary(&tar_path, "missing", &root.path().join("other"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }
}
