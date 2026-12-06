//! Catalog path policy for the Host store: canonical catalog identity,
//! flat sidecar derivation, the shared per-directory writer lock and the
//! platform file checks (Win32 name normalization, unix permission
//! tightening, reparse-point rejection) that keep aliases and hostile
//! path shapes from touching the wrong file. Pure path logic — no store
//! state — extracted from `profiles.rs` so the catalog module stays
//! platform-neutral.
use crate::openab::api::ApiError;
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Win32 strips trailing dots and spaces from every path component, so
/// a catalog named `.art-term-lock.` resolves to `.art-term-lock` —
/// the reserved lock-directory name — while its literal spelling
/// fails a naive check. Normalize the final component the same way
/// Win32 does before sidecar derivation so `foo.` derives `foo`'s
/// sidecars (Windows cannot distinguish them anyway). Other platforms
/// keep names verbatim — trailing dots are legal there.
#[cfg(windows)]
fn normalized_component(name: &std::ffi::OsStr) -> std::ffi::OsString {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let mut units: Vec<u16> = name.encode_wide().collect();
    while matches!(units.last(), Some(0x2E | 0x20)) {
        units.pop();
    }
    std::ffi::OsString::from_wide(&units)
}
/// Non-Windows: names pass through unchanged.
#[cfg(not(windows))]
fn normalized_component(name: &std::ffi::OsStr) -> std::ffi::OsString {
    name.to_os_string()
}
/// Apply `normalized_component` to the path's final component —
/// EXCEPT for verbatim `\\?\`/`\\?\UNC\` paths, where Win32 preserves
/// trailing dots/spaces literally (`\\?\C:\dir\foo.` is a DIFFERENT
/// file from `foo`), so trimming would derive sidecars for a catalog
/// that does not exist. (`\\.\` device-namespace paths are out of
/// scope — exotic, and the private-directory/cooperating-writers
/// assumption already bounds the risk.)
fn normalized_identity(path: PathBuf, skip_normalize: bool) -> PathBuf {
    if skip_normalize {
        return path;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => parent.join(normalized_component(name)),
        _ => path,
    }
}
/// Whether the ORIGINAL catalog path uses a verbatim prefix that
/// bypasses Win32 name normalization. Only meaningful on Windows;
/// always false elsewhere.
#[cfg(windows)]
fn is_verbatim_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(
        path.components().next(),
        Some(Component::Prefix(prefix))
            if matches!(
                prefix.kind(),
                Prefix::Verbatim(_) | Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(_, _)
            )
    )
}
#[cfg(not(windows))]
fn is_verbatim_path(_path: &Path) -> bool {
    false
}
/// Canonical identity for sidecar derivation: resolves the catalog's
/// real parent directory and on-disk file name so alias spellings —
/// case differences on case-insensitive filesystems, `foo` vs `foo.`
/// normalization on Windows — converge whenever the file exists. The
/// shared writer lock lives at `<canonical-parent>/.art-term-lock`,
/// so parent aliases always share it. When the catalog does not exist
/// yet, the canonicalized parent is joined with the literal file
/// name; the first successful save then makes later `canonicalize`
/// calls converge — until then two alias spellings can derive
/// different backup names (accepted: at worst a duplicate untidy
/// backup, never corruption). `persist_bytes`'s `persist_noclobber`
/// on the absent-catalog path prevents a silent last-write-wins, and
/// `ensure_source`'s fingerprint check guards the catalog content
/// itself.
fn catalog_identity(path: &Path) -> PathBuf {
    let identity = if let Ok(canonical) = fs::canonicalize(path) {
        canonical
    } else {
        match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => fs::canonicalize(parent)
                .map(|dir| dir.join(name))
                .unwrap_or_else(|_| path.to_path_buf()),
            _ => path.to_path_buf(),
        }
    };
    normalized_identity(identity, is_verbatim_path(path))
}
/// `<canonical-parent>/.art-term-lock` — ONE writer-lock directory
/// shared by every catalog in the same parent directory. Per-parent
/// (not per-catalog) locking is deliberate: catalog saves are rare and
/// short, so over-serializing them is safe, and it eliminates ALL
/// per-catalog lock-name derivation — casefold aliases of the parent
/// resolve through the filesystem itself, so aliased spellings always
/// share this lock. The pre-desktops backup is NOT inside it: it stays
/// a flat `<stem>.pre-desktops<.ext>` sibling (see `backup_path`) to
/// preserve the released restore contract.
pub(super) fn lock_dir_path(path: &Path) -> PathBuf {
    match catalog_identity(path).parent() {
        Some(parent) => parent.join(".art-term-lock"),
        None => PathBuf::from(".art-term-lock"),
    }
}
/// Flat sidecar file name derived from a catalog path: `stem` +
/// `.<marker>` + `.<ext>` on the catalog's real file name, computed on
/// raw `OsStr` bytes via `file_stem`/`extension`/`with_file_name` —
/// never `to_string_lossy` — so non-UTF-8 names that differ only in
/// replaced bytes cannot collide, and the extension never contains a
/// dot so marker names stay distinct.
///
/// NAME_MAX fallback: when stem + marker + extension would exceed 255
/// bytes, the name becomes `<marker>-<16 hex of SHA-256(file_name)>.toml`
/// — bounded, unique per catalog name, and still marker-distinct. The
/// hash deliberately uses the EXACT file-name bytes: over-merging
/// would make two distinct long-named catalogs share one backup file —
/// harmful.
/// Accepted residual: case-aliased spellings of the same >255-byte
/// catalog on a casefold filesystem can produce two backup files —
/// untidy, not corrupting (each holds valid pre-desktop bytes, and the
/// names differ so nothing false-accepts).
fn derived_name(path: &Path, marker: &str) -> PathBuf {
    const MAX_NAME: usize = 255;
    let mut name = path.file_stem().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(marker);
    if let Some(ext) = path.extension() {
        name.push(".");
        name.push(ext);
    }
    if name.len() <= MAX_NAME {
        return path.with_file_name(name);
    }
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(path.file_name().unwrap_or_default().as_encoded_bytes());
    let hash = digest[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    path.with_file_name(format!("{marker}-{hash}.toml"))
}
/// One-time pre-desktop snapshot path — a FLAT sibling of the catalog,
/// derived from the same canonical identity as the lock directory so
/// alias spellings converge: `connections.toml` ->
/// `connections.pre-desktops.toml` (the released contract name),
/// `custom.toml` -> `custom.pre-desktops.toml`, extensionless `foo` ->
/// `foo.pre-desktops`, `foo.` -> `foo.pre-desktops.` (the empty
/// extension keeps its separator so the two never collide).
///
/// Accepted residual (released behavior, documented in
/// docs/refarch/connections.md): the flat backup name is derived from
/// the catalog name, so ANY user file that happens to sit at that
/// derived path — most notably a catalog literally named
/// `x.pre-desktops.toml` next to catalog `x.toml` — is treated as the
/// existing backup by first-writer-wins and never overwritten, exactly
/// as released versions did for `connections.pre-desktops.toml`. The
/// shared `.art-term-lock/` directory cannot collide with a backup:
/// only the exact name `.art-term-lock` is reserved, and no derived
/// backup name equals it.
pub(super) fn backup_path(path: &Path) -> PathBuf {
    derived_name(&catalog_identity(path), "pre-desktops")
}
/// Create (or validate) the shared per-directory lock directory: it
/// must be a real directory — creation refuses to touch anything else,
/// and a regular file squatting on the reserved name is a loud `Storage`
/// error rather than silent replacement. The parent already exists
/// (the catalog lives beside it), so no intermediates are created.
/// On unix the directory is created with mode 0700 up front so it is
/// never visible with loose permissions; a pre-existing directory with
/// loose permissions is tightened in place (it is our reserved
/// namespace, never a secrets file).
pub(super) fn ensure_lock_dir(dir: &Path) -> Result<(), ApiError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(ApiError::Storage),
        }
    }
    #[cfg(not(unix))]
    match fs::create_dir(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(ApiError::Storage),
    }
    let metadata = fs::symlink_metadata(dir).map_err(|_| ApiError::Storage)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(ApiError::Storage);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT: symlink_metadata does not follow
        // the final component, so ANY reparse point — junctions and
        // non-directory ones included — is rejected outright.
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(ApiError::Storage);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .map_err(|_| ApiError::Storage)?;
        }
    }
    Ok(())
}

/// Open the writer-lock sidecar without following a final-component
/// symlink, then validate the OPEN HANDLE (fstat cannot be swapped):
/// regular file, single link. On unix, loose permissions are tightened
/// to owner-only in place — only when `nlink == 1`, so chmod can never
/// reach a hardlinked inode shared with another name. It is our own
/// sidecar, never a secrets file.
#[cfg(unix)]
pub(super) fn open_lock_sidecar(path: &Path) -> Result<fs::File, ApiError> {
    use rustix::fs::{open, Mode, OFlags};
    let fd = open(
        path,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|_| ApiError::Storage)?;
    let file = fs::File::from(fd);
    let metadata = file.metadata().map_err(|_| ApiError::Storage)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(ApiError::Storage);
    }
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if metadata.nlink() != 1 {
            return Err(ApiError::Storage);
        }
        if metadata.permissions().mode() & 0o077 != 0 {
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|_| ApiError::Storage)?;
        }
    }
    Ok(file)
}
/// Portable fallback (Windows, WASI, ...): plain open plus handle
/// metadata checks; Windows additionally opens the reparse point
/// itself and rejects ANY reparse-point attribute so junctions and
/// non-symlink reparse points cannot slip through.
#[cfg(not(unix))]
pub(super) fn open_lock_sidecar(path: &Path) -> Result<fs::File, ApiError> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path).map_err(|_| ApiError::Storage)?;
    let metadata = file.metadata().map_err(|_| ApiError::Storage)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(ApiError::Storage);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT: with OPEN_REPARSE_POINT the
        // opened object IS the reparse point, so any such attribute
        // means the sidecar path is not a plain file.
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(ApiError::Storage);
        }
    }
    Ok(file)
}
/// Is one path component exactly the reserved lock-directory name
/// `.art-term-lock`? With the per-PARENT lock scheme the reserved name
/// is a single fixed directory per catalog directory — `foo.art-term-lock`
/// or `MixedCase.ArT-Term-lOcK` are just ordinary filenames now, NOT
/// reserved. The compare must still defeat filesystem case folding:
/// ext4 casefold dirs and case-insensitive volumes resolve
/// `.ART-TERM-LOCK` into our lock dir, and casefold also REMOVES
/// default-ignorable code points (ZWJ/ZWNJ, soft hyphen), so
/// `.art-term-loc<ZWJ>k` lands inside the namespace too.
///
/// For UTF-8-decodable components: Win32 trailing dot/space
/// normalization first (`.art-term-lock.` resolves to
/// `.art-term-lock` on Windows), then `to_lowercase`, then retain only
/// ASCII chars, then compare for EQUALITY with `.art-term-lock`.
/// Stripping non-ASCII after lowercasing catches the Kelvin fold
/// (U+212A -> `k`) and ignorable-removal folds in one step; false
/// positives are harmless conservative rejects in a private config
/// dir. Non-UTF-8 components get an ASCII-insensitive byte equality —
/// they cannot spell the ASCII name any other way.
fn is_lock_component(name: &std::ffi::OsStr) -> bool {
    const NAME: &str = ".art-term-lock";
    let normalized = normalized_component(name);
    if let Some(text) = normalized.to_str() {
        let folded: String = text
            .to_lowercase()
            .chars()
            .filter(|c| c.is_ascii())
            .collect();
        return folded == NAME;
    }
    normalized
        .as_encoded_bytes()
        .eq_ignore_ascii_case(NAME.as_bytes())
}
fn has_lock_component(path: &Path) -> bool {
    path.components().any(|c| is_lock_component(c.as_os_str()))
}
pub(super) fn check_path(path: &Path) -> Result<(), ApiError> {
    // Catalog paths may not live inside the reserved per-directory
    // lock namespace: a component that IS `.art-term-lock` (under any
    // filesystem case/ignorable fold) is our shared lock directory, and
    // files beneath it (including one literally named `lock`) are
    // sidecars, never catalogs. A catalog file literally AT that name
    // is rejected too — it would squat on the directory. Both the
    // literal spelling AND the canonicalized identity are checked —
    // on case-insensitive or casefolded volumes an alias like
    // `.ART-TERM-LOCK` resolves into the real lock dir even when the
    // literal component bytes differ, and Win32 trailing dot/space
    // normalization is applied per component.
    if has_lock_component(path) || has_lock_component(&catalog_identity(path)) {
        return Err(ApiError::Protocol);
    }
    // Reject symlinks at every existing ancestor and final component.
    for part in path.ancestors() {
        match fs::symlink_metadata(part) {
            // A symlinked catalog path is an OS-level hazard, not a state
            // conflict — same classification as Windows reparse points.
            Ok(meta) if meta.file_type().is_symlink() => return Err(ApiError::Storage),
            Ok(meta) => {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if meta.file_attributes() & 0x400 != 0 {
                        return Err(ApiError::Storage); // junction/reparse point
                    }
                }
                #[cfg(not(windows))]
                let _ = meta;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(_) => return Err(ApiError::Storage),
        }
    }
    Ok(())
}
