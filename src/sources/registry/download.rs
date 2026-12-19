//! Shared download logic between [`HttpRegistry`] and [`GitRegistry`].
//!
//! [`HttpRegistry`]: super::http_remote::HttpRegistry
//! [`GitRegistry`]: super::git_remote::GitRegistry

use std::fs::{self, File, OpenOptions};
use std::io::SeekFrom;
use std::io::prelude::*;
use std::str;

use anyhow::Context as _;
use cargo_credential::Operation;
use cargo_util::Sha256;
use cargo_util::registry::crate_url;

use crate::sources::registry::MaybeLock;
use crate::sources::registry::RegistryConfig;
use crate::util::auth;
use crate::util::cache_lock::CacheLockMode;
use crate::util::errors::CargoResult;
use crate::util::interning::InternedString;
use crate::util::{Filesystem, GlobalContext};
use crate::workspace::PackageId;
use crate::workspace::global_cache_tracker;

/// Checks if `pkg` is downloaded and ready under the directory at `cache_path`.
/// If not, returns a URL to download it from.
///
/// This is primarily called by [`RegistryData::download`](super::RegistryData::download).
pub(super) fn download(
    cache_path: &Filesystem,
    gctx: &GlobalContext,
    encoded_registry_name: InternedString,
    pkg: PackageId,
    checksum: &str,
    registry_config: RegistryConfig,
) -> CargoResult<MaybeLock> {
    if let Some(file) = cached(cache_path, gctx, encoded_registry_name, pkg)? {
        return Ok(MaybeLock::Ready(file));
    }

    let url = crate_url(
        &registry_config.dl,
        &*pkg.name(),
        &pkg.version().to_string(),
        checksum,
    );

    let authorization = if registry_config.auth_required {
        Some(auth::auth_token(
            gctx,
            &pkg.source_id(),
            None,
            Operation::Read,
            vec![],
            true,
        )?)
    } else {
        None
    };

    Ok(MaybeLock::Download {
        url,
        descriptor: pkg.to_string(),
        authorization: authorization,
    })
}

/// Verifies the integrity of `data` with `checksum` and persists it under the
/// directory at `cache_path`.
///
/// This is primarily called by [`RegistryData::finish_download`](super::RegistryData::finish_download).
pub(super) fn finish_download(
    cache_path: &Filesystem,
    gctx: &GlobalContext,
    encoded_registry_name: InternedString,
    pkg: PackageId,
    checksum: &str,
    data: &[u8],
) -> CargoResult<File> {
    // Verify what we just downloaded
    let actual = Sha256::new().update(data).finish_hex();
    if actual != checksum {
        anyhow::bail!("failed to verify the checksum of `{}`", pkg)
    }
    gctx.deferred_global_last_use()?.mark_registry_crate_used(
        global_cache_tracker::RegistryCrate {
            encoded_registry_name,
            crate_filename: pkg.tarball_name().into(),
            size: data.len() as u64,
        },
    );

    cache_path.create_dir()?;
    let path = cache_path.join(&pkg.tarball_name());
    let path = gctx.assert_package_cache_locked(CacheLockMode::DownloadExclusive, &path);
    let mut dst = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("failed to open `{}`", path.display()))?;
    let meta = dst.metadata()?;
    if meta.len() > 0 {
        return Ok(dst);
    }

    dst.write_all(data)?;
    dst.seek(SeekFrom::Start(0))?;
    let source = pkg.source_id();
    if data.len() as u64 <= MAX_ARCHIVE
        && let Some(cache) = gctx.source_cache()
        && let Some(url) = crate::shared_storage::source::identity(&source)
    {
        let key =
            crate::shared_storage::source::key("archive", &[url, &pkg.tarball_name(), checksum]);
        cache.record(key, data);
    }
    Ok(dst)
}

/// Checks if a tarball of `pkg` has been already downloaded under the
/// directory at `cache_path`.
///
/// This is primarily called by [`RegistryData::is_crate_downloaded`](super::RegistryData::is_crate_downloaded).
pub(super) fn is_crate_downloaded(
    cache_path: &Filesystem,
    gctx: &GlobalContext,
    pkg: PackageId,
) -> bool {
    let path = cache_path.join(pkg.tarball_name());
    let path = gctx.assert_package_cache_locked(CacheLockMode::DownloadExclusive, &path);
    if let Ok(meta) = fs::metadata(path) {
        return meta.len() > 0;
    }
    false
}

fn cached(
    cache_path: &Filesystem,
    gctx: &GlobalContext,
    encoded_registry_name: InternedString,
    pkg: PackageId,
) -> CargoResult<Option<File>> {
    let path = cache_path.join(&pkg.tarball_name());
    let path = gctx.assert_package_cache_locked(CacheLockMode::DownloadExclusive, &path);

    // Attempt to open a read-only copy first to avoid an exclusive write
    // lock and also work with read-only filesystems. Note that we check the
    // length of the file like below to handle interrupted downloads.
    //
    // If this fails then we fall through to the exclusive path where we may
    // have to redownload the file.
    if let Ok(dst) = File::open(path) {
        let meta = dst.metadata()?;
        if meta.len() > 0 {
            gctx.deferred_global_last_use()?.mark_registry_crate_used(
                global_cache_tracker::RegistryCrate {
                    encoded_registry_name,
                    crate_filename: pkg.tarball_name().into(),
                    size: meta.len(),
                },
            );
            return Ok(Some(dst));
        }
    }

    Ok(None)
}

/// A restored archive needs no download URL or registry credentials. Use the
/// checksum supplied by the selected registry, including source replacement.
pub(super) fn from_storage(
    cache_path: &Filesystem,
    gctx: &GlobalContext,
    registry: InternedString,
    pkg: PackageId,
    checksum: &str,
) -> CargoResult<Option<File>> {
    let Some(cache) = gctx.source_cache() else {
        return Ok(None);
    };
    let source = pkg.source_id();
    let Some(url) = crate::shared_storage::source::identity(&source) else {
        return Ok(None);
    };
    let key = crate::shared_storage::source::key("archive", &[url, &pkg.tarball_name(), checksum]);
    if cache_path
        .as_path_unlocked()
        .symlink_metadata()
        .is_ok_and(|meta| !meta.is_dir())
    {
        return Ok(None);
    }
    let file = cache_path.join(pkg.tarball_name());
    let path = gctx.assert_package_cache_locked(CacheLockMode::DownloadExclusive, &file);
    if let Ok(meta) = path.symlink_metadata() {
        if meta.is_file() && meta.len() > 0 {
            let mut bytes = Vec::new();
            if meta.len() <= MAX_ARCHIVE
                && let Ok(file) = File::open(path)
                && let Ok(size) = file.take(MAX_ARCHIVE + 1).read_to_end(&mut bytes)
                && size as u64 <= MAX_ARCHIVE
                && Sha256::new().update(&bytes).finish_hex() == checksum
            {
                cache.record(key, &bytes);
            }
            return cached(cache_path, gctx, registry, pkg);
        }
        return Ok(None);
    }
    let Some(data) = cache.read(key, MAX_ARCHIVE) else {
        return Ok(None);
    };
    install_archive(path, &data, checksum)?;
    cached(cache_path, gctx, registry, pkg)
}

fn install_archive(path: &std::path::Path, data: &[u8], checksum: &str) -> CargoResult<()> {
    if Sha256::new().update(data).finish_hex() != checksum {
        anyhow::bail!("rejected source archive checksum");
    }
    let directory = path.parent().expect("archive has a cache directory");
    fs::create_dir_all(directory)?;
    let mut staged = tempfile::NamedTempFile::new_in(directory)?;
    staged.write_all(data)?;
    staged.persist_noclobber(path)?;
    Ok(())
}

const MAX_ARCHIVE: u64 = 128 << 20;

#[test]
fn source_cache_respects_registry_checksum_and_existing_archives() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("example.crate");
    let bytes = b"verified by registry";
    let checksum = Sha256::new().update(bytes).finish_hex();
    assert!(install_archive(&path, b"valid storage hash only", &checksum).is_err());
    assert!(!path.exists());
    fs::write(&path, b"already installed").unwrap();
    let mut permissions = path.metadata().unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&path, permissions).unwrap();
    assert!(install_archive(&path, bytes, &checksum).is_err());
    assert_eq!(fs::read(path).unwrap(), b"already installed");
}
