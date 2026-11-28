#[path = "connection_order.rs"]
mod connection_order;
#[path = "import.rs"]
mod import;
#[path = "instance_profiles.rs"]
mod instance_profiles;
use super::api::ApiError;
pub use crate::model::{HostProfile, HostSnapshot};
use crate::{
    model::{
        canonical_origin, is_canonical_uuid, is_legacy_slug, validate_profile_name, Category,
        CodingCli, ConnectionMetadata, DesktopTransport,
    },
    secret::{CredentialCipher, CredentialContext, Secret},
};
pub use import::{
    ExportSelection, ImportAction, ImportDetails, ImportEntry, ImportPreview, ImportResult,
    ImportSelection, TransferKind,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const SCHEMA: u32 = 1;
/// On-disk document versions; schema 6 adds the strict `desktops` extension.
const DOC_SCHEMA_HOSTS: u32 = 5;
const DOC_SCHEMA_DESKTOPS: u32 = 6;
const DOC_SCHEMA_VERSIONS: [i64; 2] = [DOC_SCHEMA_HOSTS as i64, DOC_SCHEMA_DESKTOPS as i64];
const MAX_FILE: u64 = 1024 * 1024;
const MAX_HOSTS: usize = 64;
fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone)]
struct Record {
    profile: HostProfile,
    ciphertext: Vec<u8>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema_version: u32,
    #[serde(default, skip_serializing_if = "is_false")]
    development_mode: bool,
    connections: Vec<DiskConnection>,
    // Schema-6 desktops decode into their strict DTO at load; the
    // in-memory StoreState owns the validated records from then on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    desktops: Option<Vec<instance_profiles::DiskDesktop>>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiskConnection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    id: String,
    revision: u64,
    name: String,
    openab_pty_url: String,
    category: Category,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    desktop_transport: Option<DesktopTransport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    coding_cli: Option<CodingCli>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    credential_ciphertext: Option<Vec<u8>>,
}
/// Fully decoded on-disk state: Host records, schema-6 desktop records
/// and the development flag. Secrets stay sealed until `HostStore::load`
/// authenticates every ciphertext against its context.
struct Decoded {
    hosts: Vec<Record>,
    desktops: Vec<instance_profiles::DesktopRecord>,
    development_mode: bool,
}
fn decode(bytes: &[u8]) -> Result<Decoded, ApiError> {
    let text = std::str::from_utf8(bytes).map_err(|_| ApiError::Protocol)?;
    let value: toml::Value = toml::from_str(text).map_err(|_| ApiError::Protocol)?;
    let table = value.as_table().ok_or(ApiError::Protocol)?;
    if table.is_empty()
        || (table.len() == 1
            && table
                .get("connections")
                .and_then(toml::Value::as_array)
                .is_some_and(Vec::is_empty))
    {
        return Ok(Decoded {
            hosts: Vec::new(),
            desktops: Vec::new(),
            development_mode: false,
        });
    }
    if table
        .get("schema_version")
        .and_then(toml::Value::as_integer)
        .is_some_and(|version| DOC_SCHEMA_VERSIONS.contains(&version))
    {
        let doc: Document = toml::from_str(text).map_err(|_| ApiError::Protocol)?;
        if doc.desktops.is_some() && doc.schema_version != DOC_SCHEMA_DESKTOPS {
            return Err(ApiError::Protocol);
        }
        let desktops = doc
            .desktops
            .unwrap_or_default()
            .into_iter()
            .map(instance_profiles::DiskDesktop::into_record)
            .collect::<Result<Vec<_>, _>>()?;
        instance_profiles::validate(&desktops)?;
        let hosts = doc
            .connections
            .into_iter()
            .map(|c| {
                if c.credential_ciphertext.as_ref().is_some_and(Vec::is_empty) {
                    return Err(ApiError::Protocol);
                }
                Ok(Record {
                    profile: HostProfile {
                        id: c.id,
                        revision: c.revision,
                        name: c.name,
                        base_url: c.openab_pty_url,
                        credential_present: c.credential_ciphertext.is_some(),
                        metadata: Some(ConnectionMetadata {
                            display_name: c.display_name,
                            category: c.category,
                            desktop_transport: c.desktop_transport,
                            coding_cli: c.coding_cli,
                        }),
                    },
                    ciphertext: c.credential_ciphertext.unwrap_or_default(),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(Decoded {
            hosts,
            desktops,
            development_mode: doc.development_mode,
        });
    }
    let legacy = crate::legacy_connections::parse(text).map_err(|_| ApiError::Protocol)?;
    Ok(Decoded {
        hosts: legacy
            .connections
            .into_iter()
            .map(|c| Record {
                profile: HostProfile {
                    id: c.id,
                    revision: 1,
                    name: c.name,
                    base_url: c.openab_pty_url,
                    credential_present: false,
                    metadata: Some(c.metadata),
                },
                ciphertext: Vec::new(),
            })
            .collect(),
        desktops: Vec::new(),
        development_mode: false,
    })
}
/// One canonical serialization of the whole validated state — schema 6
/// iff at least one desktop is stored, schema 5 otherwise.
fn encode_state(state: &StoreState) -> Result<Vec<u8>, ApiError> {
    let connections = state
        .hosts
        .iter()
        .map(|r| {
            let m = r.profile.metadata.clone().unwrap_or_default();
            DiskConnection {
                id: r.profile.id.clone(),
                revision: r.profile.revision,
                name: r.profile.name.clone(),
                openab_pty_url: r.profile.base_url.clone(),
                display_name: m.display_name,
                category: m.category,
                desktop_transport: m.desktop_transport,
                coding_cli: m.coding_cli,
                credential_ciphertext: (!r.ciphertext.is_empty()).then(|| r.ciphertext.clone()),
            }
        })
        .collect();
    let desktops = if state.desktops.is_empty() {
        None
    } else {
        Some(
            state
                .desktops
                .iter()
                .map(instance_profiles::DiskDesktop::from_record)
                .collect(),
        )
    };
    toml::to_string(&Document {
        schema_version: if desktops.is_none() {
            DOC_SCHEMA_HOSTS
        } else {
            DOC_SCHEMA_DESKTOPS
        },
        development_mode: state.development_mode,
        connections,
        desktops,
    })
    .map(String::into_bytes)
    .map_err(|_| ApiError::Protocol)
}
fn validate_records(records: &[Record]) -> Result<(), ApiError> {
    if records.len() > MAX_HOSTS {
        return Err(ApiError::Capacity);
    }
    let mut ids = std::collections::HashSet::new();
    let mut origins = std::collections::HashSet::new();
    for r in records {
        validate_profile_name(&r.profile.name).map_err(|_| ApiError::Protocol)?;
        // Load path validates the retained raw value — normalization is
        // a write-path concern only.
        if let Some(m) = &r.profile.metadata {
            m.validate().map_err(|_| ApiError::Protocol)?;
        }
        let id = &r.profile.id;
        if (!is_legacy_slug(id) && !is_canonical_uuid(id))
            || !ids.insert(id)
            || r.profile.revision == 0
            || canonical_origin(&r.profile.base_url)? != r.profile.base_url
            || !origins.insert(&r.profile.base_url)
            || r.ciphertext.len() > 32768
            || r.profile.credential_present == r.ciphertext.is_empty()
        {
            return Err(ApiError::Protocol);
        }
    }
    Ok(())
}
fn read_source(path: &Path) -> Result<Option<Vec<u8>>, ApiError> {
    check_path(path)?;
    match fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(ApiError::Storage),
        Ok(meta) => {
            if !meta.is_file() || meta.len() > MAX_FILE {
                return Err(ApiError::Protocol);
            }
            use std::io::Read;
            let mut bytes = Vec::new();
            fs::File::open(path)
                .map_err(|_| ApiError::Storage)?
                .take(MAX_FILE + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| ApiError::Storage)?;
            if bytes.len() as u64 > MAX_FILE {
                return Err(ApiError::Protocol);
            }
            Ok(Some(bytes))
        }
    }
}
/// Bounded read for the just-published migration backup during
/// rollback: at most `MAX_FILE + 1` bytes are ever allocated, and an
/// oversized file is an error rather than a silent truncation. Used
/// only after `created_backup` proves this attempt published it, in a
/// private directory under the writer lock.
fn bounded_read(path: &Path) -> Result<Vec<u8>, ApiError> {
    use std::io::Read;
    let mut bytes = Vec::new();
    fs::File::open(path)
        .map_err(|_| ApiError::Storage)?
        .take(MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ApiError::Storage)?;
    if bytes.len() as u64 > MAX_FILE {
        return Err(ApiError::Storage);
    }
    Ok(bytes)
}
fn fingerprint(source: Option<&[u8]>) -> Option<Vec<u8>> {
    use sha2::{Digest, Sha256};
    source.map(|bytes| Sha256::digest(bytes).to_vec())
}
/// Win32 strips trailing dots and spaces from every path component, so
/// a catalog named `x.art-term-lock.` resolves to `x.art-term-lock` —
/// inside the reserved namespace — while its literal spelling fails a
/// naive suffix check. Normalize the final component the same way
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
/// normalization on Windows — converge on ONE lock directory whenever
/// the file exists. When the catalog does not exist yet, the
/// canonicalized parent is joined with the literal file name; the
/// first successful save then makes later `canonicalize` calls
/// converge. Residual micro-race: two stores creating the same catalog
/// under different alias spellings before either file exists derive
/// different lock dirs — `persist_bytes`'s `persist_noclobber` on the
/// absent-catalog path still prevents a silent last-write-wins, and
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
/// Case-normalized file name for LOCK sidecar derivation:
/// Unicode-aware `to_lowercase` for UTF-8 names (covers folds like
/// U+212A KELVIN SIGN -> `k` and the default-ignorable removals
/// casefold filesystems apply), ASCII-lowercase bytes for non-UTF-8
/// unix names. Only the LOCK namespace is normalized — never the
/// backup (`derived_name` keeps exact bytes): over-merging locks on a
/// case-sensitive fs merely serializes saves (safe), while over-merging
/// backups would make distinct catalogs share one snapshot (harmful).
/// Accepted residual: case-aliased spellings of the same catalog can
/// still produce duplicate untidy backup files on casefold fs — each
/// holds valid pre-desktop bytes and the names differ, so nothing
/// false-accepts.
fn normalized_file_name(name: &std::ffi::OsStr) -> std::ffi::OsString {
    if let Some(text) = name.to_str() {
        return std::ffi::OsString::from(text.to_lowercase());
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::ffi::OsStringExt;
        let lowered: Vec<u8> = name
            .as_bytes()
            .iter()
            .map(|b| b.to_ascii_lowercase())
            .collect();
        std::ffi::OsString::from_vec(lowered)
    }
    #[cfg(not(unix))]
    {
        // Non-UTF-8 names outside unix (Windows WTF-8 with unpaired
        // surrogates) cannot be safely rebuilt into an OsString; keep
        // the verbatim name — an exotic residual where the hash input
        // stays case-sensitive.
        name.to_os_string()
    }
}
/// Per-catalog sidecar directory name from a (canonical) file name:
/// the case-normalized name plus `.art-term-lock` (`connections.toml`
/// -> `connections.toml.art-term-lock/`). Normalizing BEFORE measuring
/// length, truncating and hashing makes every case/length alias of the
/// same catalog converge on ONE lock dir — `aaa…k` (255B) and
/// `aaa…K`-fold variants can no longer split into flat vs hashed
/// sidecars. A directory path cannot be atomically replaced by a
/// catalog file save the way a flat sidecar file could, so no catalog
/// filename can impersonate the lock — and `check_path` reserves the
/// `.art-term-lock` suffix for catalog paths entirely. Overlong names
/// fall back to `<truncated>-<sha256-16>.art-term-lock` computed on the
/// NORMALIZED name so the hash and the visible prefix agree.
fn lock_dir_name(file_name: &std::ffi::OsStr) -> std::ffi::OsString {
    const MAX_NAME: usize = 255;
    const SUFFIX: &str = ".art-term-lock";
    let normalized = normalized_file_name(file_name);
    let mut name = normalized.clone();
    name.push(SUFFIX);
    if name.len() <= MAX_NAME {
        return name;
    }
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(normalized.as_encoded_bytes());
    let hash = digest[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let lossy = normalized.to_string_lossy();
    let budget = MAX_NAME - SUFFIX.len() - 1 - hash.len();
    let mut end = 0;
    for (i, c) in lossy.char_indices() {
        if i + c.len_utf8() > budget {
            break;
        }
        end = i + c.len_utf8();
    }
    std::ffi::OsString::from(format!("{}-{hash}{SUFFIX}", &lossy[..end]))
}
/// `<canonical-parent>/<file-name>.art-term-lock` — the per-catalog
/// writer-lock directory. The pre-desktops backup is NOT inside it:
/// it stays a flat `<stem>.pre-desktops<.ext>` sibling (see
/// `backup_path`) to preserve the released restore contract.
fn lock_dir_path(path: &Path) -> PathBuf {
    let identity = catalog_identity(path);
    let name = lock_dir_name(identity.file_name().unwrap_or_default());
    match identity.parent() {
        Some(parent) => parent.join(name),
        None => PathBuf::from(name),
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
/// hash deliberately uses the EXACT file-name bytes (unlike the lock
/// dir's case-normalized hash): over-merging here would make two
/// distinct long-named catalogs share one backup file — harmful.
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
/// docs/refarch/connections.md): a flat backup name can only end in
/// `.art-term-lock` when the catalog's own file name does — which
/// `check_path` rejects — so a legal catalog's backup can never collide
/// with a lock DIRECTORY path. The real residual is a user catalog
/// literally AT a `*.pre-desktops.*` path (e.g. `x.pre-desktops.toml`
/// alongside catalog `x.toml`): first-writer-wins treats that file as
/// the existing backup and never overwrites it, exactly as released
/// versions did for `connections.pre-desktops.toml`.
pub(super) fn backup_path(path: &Path) -> PathBuf {
    derived_name(&catalog_identity(path), "pre-desktops")
}
/// Create (or validate) the per-catalog lock directory: it must be a
/// real directory — creation refuses to touch anything else, and a
/// regular file squatting on the reserved name is a loud `Storage`
/// error rather than silent replacement. The parent already exists
/// (the catalog lives beside it), so no intermediates are created.
/// On unix the directory is created with mode 0700 up front so it is
/// never visible with loose permissions; a pre-existing directory with
/// loose permissions is tightened in place (it is our reserved
/// namespace, never a secrets file).
fn ensure_lock_dir(dir: &Path) -> Result<(), ApiError> {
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
fn open_lock_sidecar(path: &Path) -> Result<fs::File, ApiError> {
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
fn open_lock_sidecar(path: &Path) -> Result<fs::File, ApiError> {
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
fn context(profile: &HostProfile) -> CredentialContext {
    CredentialContext {
        schema: SCHEMA,
        host_id: profile.id.clone(),
        origin: profile.base_url.clone(),
        revision: profile.revision,
    }
}
/// `.art-term-lock` suffix test on one path component. The compare is
/// ASCII case-insensitive on EVERY platform: ext4 supports per-directory
/// casefold on Linux (where `X.ART-TERM-LOCK` can resolve into our lock
/// dir) and glibc `realpath` preserves the supplied spelling, so an
/// exact-byte check would let a case alias slip through anywhere.
/// Over-rejecting a bizarre user directory like `Foo.Art-Term-Lock`
/// is harmless — it sits inside our reserved-ish namespace anyway.
/// On Windows the component is first normalized for Win32's trailing
/// dot/space stripping (`x.art-term-lock.` resolves to
/// `x.art-term-lock`). Non-UTF-8 names are compared on raw bytes —
/// the ASCII suffix has no defined casefold there.
///
/// The compare goes further than `to_lowercase`: after lowercasing,
/// only ASCII chars are RETAINED before the suffix test. ext4
/// casefold also REMOVES default-ignorable code points (ZWJ/ZWNJ,
/// soft hyphen, etc.), so `.art-term-loc<ZWJ>k` resolves into the
/// reserved directory while any plain lowercase compare would pass it.
/// Stripping non-ASCII after `to_lowercase` catches both the Kelvin
/// fold and ignorable-removal folds in one step. False positives —
/// rejecting names that merely look like the suffix once non-ASCII is
/// stripped — are harmless conservative rejects inside a private
/// config directory. Non-UTF-8 components fall back to
/// ASCII-insensitive byte compare.
fn is_lock_component(name: &std::ffi::OsStr) -> bool {
    const SUFFIX: &str = ".art-term-lock";
    let normalized = normalized_component(name);
    if let Some(text) = normalized.to_str() {
        let folded: String = text
            .to_lowercase()
            .chars()
            .filter(|c| c.is_ascii())
            .collect();
        return folded.ends_with(SUFFIX);
    }
    let bytes = normalized.as_encoded_bytes();
    bytes.len() >= SUFFIX.len()
        && bytes[bytes.len() - SUFFIX.len()..].eq_ignore_ascii_case(SUFFIX.as_bytes())
}
fn has_lock_component(path: &Path) -> bool {
    path.components().any(|c| is_lock_component(c.as_os_str()))
}
fn check_path(path: &Path) -> Result<(), ApiError> {
    // Catalog paths may not live inside the reserved per-catalog
    // sidecar namespace: any component ending `.art-term-lock` is our
    // lock directory, and files beneath it (including one literally
    // named `lock`) are sidecars, never catalogs. The suffix is also
    // reserved for catalog file names themselves so a catalog can
    // never squat on another catalog's lock directory name. Both the
    // literal spelling AND the canonicalized identity are checked —
    // on case-insensitive or casefolded volumes an alias like
    // `X.ART-TERM-LOCK` resolves into the real lock dir even when the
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
/// Single in-memory snapshot under one lock: Host records, schema-6
/// desktop records, the development flag and the on-disk fingerprint
/// always move together, so readers never observe a torn state.
#[derive(Clone)]
struct StoreState {
    hosts: Vec<Record>,
    desktops: Vec<instance_profiles::DesktopRecord>,
    development_mode: bool,
    fingerprint: Option<Vec<u8>>,
}
pub struct HostStore {
    path: PathBuf,
    cipher: Arc<dyn CredentialCipher>,
    state: Mutex<StoreState>,
    /// Test-only one-shot fault injected into the next `persist_bytes`
    /// call; consumed on use so later saves persist normally.
    #[cfg(test)]
    persist_fault: Mutex<Option<PersistFault>>,
}
#[cfg(test)]
type PersistFault = Box<dyn FnOnce() -> Result<(), ApiError> + Send>;
impl HostStore {
    pub fn development_mode(&self) -> Result<bool, ApiError> {
        let state = self.state.lock().map_err(|_| ApiError::StateChanged)?;
        self.ensure_source(&state)?;
        Ok(state.development_mode)
    }
    pub fn set_development_mode(&self, enabled: bool) -> Result<(), ApiError> {
        let mut guard = self.state.lock().map_err(|_| ApiError::StateChanged)?;
        self.ensure_source(&guard)?;
        let mut candidate = guard.clone();
        candidate.development_mode = enabled;
        self.save(&mut guard, candidate)
    }
    /// Startup is fail-fast: every Host credential AND every schema-6
    /// desktop token is decoded, validated and unsealed here, so a
    /// corrupt catalog surfaces at load instead of at first use.
    pub fn load(path: PathBuf, cipher: Arc<dyn CredentialCipher>) -> Result<Self, ApiError> {
        if !path.is_absolute() {
            return Err(ApiError::Protocol);
        }
        let bytes = read_source(&path)?;
        let decoded = match &bytes {
            Some(bytes) => decode(bytes)?,
            None => Decoded {
                hosts: Vec::new(),
                desktops: Vec::new(),
                development_mode: false,
            },
        };
        validate_records(&decoded.hosts)?;
        for r in &decoded.hosts {
            if !r.ciphertext.is_empty() {
                cipher.unseal(&r.ciphertext, &context(&r.profile))?;
            }
        }
        for d in &decoded.desktops {
            let token = cipher.unseal(
                &d.token_ciphertext,
                &instance_profiles::desktop_context(&d.profile),
            )?;
            if !token.expose().is_ascii() {
                return Err(ApiError::Protocol);
            }
        }
        Ok(Self {
            path,
            cipher,
            state: Mutex::new(StoreState {
                hosts: decoded.hosts,
                desktops: decoded.desktops,
                development_mode: decoded.development_mode,
                fingerprint: fingerprint(bytes.as_deref()),
            }),
            #[cfg(test)]
            persist_fault: Mutex::new(None),
        })
    }
    /// `state` is the caller-held snapshot: IO/permission failures surface
    /// as `Storage`/`Protocol`, only a fingerprint mismatch is `StateChanged`.
    fn ensure_source(&self, state: &StoreState) -> Result<(), ApiError> {
        let current = read_source(&self.path)?;
        if fingerprint(current.as_deref()) != state.fingerprint {
            return Err(ApiError::StateChanged);
        }
        Ok(())
    }
    pub fn list(&self) -> Result<Vec<HostProfile>, ApiError> {
        let state = self.state.lock().map_err(|_| ApiError::StateChanged)?;
        self.ensure_source(&state)?;
        Ok(state.hosts.iter().map(|r| r.profile.clone()).collect())
    }
    pub fn snapshot(&self, id: &str) -> Result<HostSnapshot, ApiError> {
        let state = self.state.lock().map_err(|_| ApiError::StateChanged)?;
        self.ensure_source(&state)?;
        let r = state
            .hosts
            .iter()
            .find(|r| r.profile.id == id)
            .ok_or(ApiError::StateChanged)?;
        if r.ciphertext.is_empty() {
            return Err(ApiError::Protocol);
        }
        Ok(HostSnapshot {
            profile: r.profile.clone(),
            credential: self.cipher.unseal(&r.ciphertext, &context(&r.profile))?,
        })
    }
    pub fn is_current(&self, profile: &HostProfile) -> Result<bool, ApiError> {
        let state = self.state.lock().map_err(|_| ApiError::StateChanged)?;
        self.ensure_source(&state)?;
        Ok(state.hosts.iter().any(|r| r.profile == *profile))
    }
    pub fn add(
        &self,
        name: String,
        base_url: String,
        credential: Secret,
    ) -> Result<HostProfile, ApiError> {
        self.add_with_metadata(name, base_url, credential, None)
    }
    pub fn add_with_metadata(
        &self,
        name: String,
        base_url: String,
        credential: Secret,
        mut metadata: Option<ConnectionMetadata>,
    ) -> Result<HostProfile, ApiError> {
        if let Some(m) = &mut metadata {
            m.normalize_and_validate().map_err(|_| ApiError::Protocol)?;
        }
        validate_profile_name(&name).map_err(|_| ApiError::Protocol)?;
        let profile = HostProfile {
            id: uuid::Uuid::new_v4().to_string(),
            revision: 1,
            name,
            base_url: canonical_origin(&base_url)?,
            credential_present: true,
            metadata: Some(metadata.unwrap_or_default()),
        };
        let mut guard = self.state.lock().map_err(|_| ApiError::StateChanged)?;
        self.ensure_source(&guard)?;
        if guard.hosts.len() >= MAX_HOSTS {
            return Err(ApiError::Capacity);
        }
        let mut candidate = guard.clone();
        candidate.hosts.push(Record {
            ciphertext: self.cipher.seal(&credential, &context(&profile))?,
            profile: profile.clone(),
        });
        self.save(&mut guard, candidate)?;
        Ok(profile)
    }
    /// Missing credential retains the old secret only at the same canonical origin.
    pub fn update(
        &self,
        id: &str,
        revision: u64,
        name: String,
        base_url: String,
        credential: Option<Secret>,
    ) -> Result<HostProfile, ApiError> {
        self.update_with_metadata(id, revision, name, base_url, credential, None)
    }
    /// Omitted metadata preserves the prior value; explicit metadata can disable capabilities.
    pub fn update_with_metadata(
        &self,
        id: &str,
        revision: u64,
        name: String,
        base_url: String,
        credential: Option<Secret>,
        mut metadata: Option<ConnectionMetadata>,
    ) -> Result<HostProfile, ApiError> {
        if let Some(m) = &mut metadata {
            m.normalize_and_validate().map_err(|_| ApiError::Protocol)?;
        }
        validate_profile_name(&name).map_err(|_| ApiError::Protocol)?;
        let origin = canonical_origin(&base_url).map_err(|_| ApiError::Protocol)?;
        let mut guard = self.state.lock().map_err(|_| ApiError::StateChanged)?;
        self.ensure_source(&guard)?;
        let index = guard
            .hosts
            .iter()
            .position(|r| r.profile.id == id && r.profile.revision == revision)
            .ok_or(ApiError::StateChanged)?;
        let old = &guard.hosts[index];
        let secret = match credential {
            Some(secret) => Some(secret),
            None if origin == old.profile.base_url => {
                if old.ciphertext.is_empty() {
                    None
                } else {
                    Some(
                        self.cipher
                            .unseal(&old.ciphertext, &context(&old.profile))?,
                    )
                }
            }
            None => return Err(ApiError::StateChanged),
        };
        let profile = HostProfile {
            id: id.into(),
            revision: revision.checked_add(1).ok_or(ApiError::StateChanged)?,
            name,
            base_url: origin,
            credential_present: secret.is_some(),
            metadata: metadata.or_else(|| old.profile.metadata.clone()),
        };
        let mut candidate = guard.clone();
        candidate.hosts[index] = Record {
            ciphertext: secret
                .as_ref()
                .map(|s| self.cipher.seal(s, &context(&profile)))
                .transpose()?
                .unwrap_or_default(),
            profile: profile.clone(),
        };
        self.save(&mut guard, candidate)?;
        Ok(profile)
    }
    /// Local removal only; does not issue DELETE or terminate any remote PTY.
    pub fn delete(&self, id: &str, revision: u64) -> Result<(), ApiError> {
        let mut guard = self.state.lock().map_err(|_| ApiError::StateChanged)?;
        self.ensure_source(&guard)?;
        let index = guard
            .hosts
            .iter()
            .position(|r| r.profile.id == id && r.profile.revision == revision)
            .ok_or(ApiError::StateChanged)?;
        let mut candidate = guard.clone();
        candidate.hosts.remove(index);
        self.save(&mut guard, candidate)
    }
    /// Validate + serialize + atomically replace, then swap the snapshot.
    /// `guard` is the locked current state; `candidate` the full next one.
    /// The backup→persist→rollback sequence runs under a per-path
    /// advisory writer lock so cooperating `HostStore` instances — in
    /// this process or any other — cannot interleave a commit between
    /// our backup snapshot and our rollback decision.
    fn save(&self, guard: &mut StoreState, candidate: StoreState) -> Result<(), ApiError> {
        check_path(&self.path)?;
        self.ensure_source(guard)?;
        validate_records(&candidate.hosts)?;
        instance_profiles::validate(&candidate.desktops)?;
        let bytes = encode_state(&candidate)?;
        if bytes.len() as u64 > MAX_FILE {
            return Err(ApiError::Capacity);
        }
        // Cross-process writer coordination: held until `save` returns,
        // covering backup creation, the catalog persist and any
        // rollback. Callers must never hold it across store calls.
        let _writer_lock = self.writer_lock()?;
        // The one-time pre-desktop migration snapshot is written only
        // after the candidate fully validated, serialized and passed the
        // size check. persist_bytes still re-checks the path and
        // fingerprint before replacing; if the persist fails, the backup
        // this attempt created is rolled back so it can never outlive a
        // catalog that did not actually migrate.
        let mut created_backup = false;
        if guard.desktops.is_empty() && !candidate.desktops.is_empty() {
            created_backup = self.backup_before_desktops(&guard.fingerprint)?;
        }
        if let Err(error) = self.persist_bytes(&bytes, guard) {
            // Roll back only a snapshot THIS attempt created, and only
            // while the catalog on disk is still the pre-migration bytes
            // it captured AND the backup still holds exactly those
            // bytes. The predicate runs ONLY behind the created_backup +
            // Storage gates, so an ordinary save failure never performs
            // extra filesystem reads while holding both locks; the
            // backup read itself is bounded to MAX_FILE+1. It follows
            // symlinks, which is acceptable: the directory is private
            // and the file was published by this attempt moments ago.
            // Guarantee scope: cooperating writers hold the same flock,
            // so a fingerprint change means another instance may have
            // committed the migration and still needs the backup, and a
            // content change means a non-cooperating writer swapped it —
            // both are kept. `remove_file` cannot be made atomic against
            // a hostile local writer; that is accepted for a private
            // directory.
            let mut rollback = false;
            if created_backup && matches!(error, ApiError::Storage) {
                rollback = read_source(&self.path)
                    .ok()
                    .flatten()
                    .is_some_and(|current| {
                        fingerprint(Some(&current)) == guard.fingerprint
                            && bounded_read(&backup_path(&self.path))
                                .is_ok_and(|backup| backup == current)
                    });
            }
            if rollback {
                let _ = fs::remove_file(backup_path(&self.path));
            }
            return Err(error);
        }
        let mut next = candidate;
        next.fingerprint = fingerprint(Some(&bytes));
        *guard = next;
        Ok(())
    }
    /// Advisory writer lock for this catalog path: a per-catalog
    /// directory `<file-name>.art-term-lock/` containing an empty `lock`
    /// file, flock'd for the whole backup→persist→rollback critical
    /// section in `save`. A directory cannot be atomically replaced by
    /// a catalog save, so no catalog filename can collide with or
    /// impersonate the lock; if a regular file squats on the reserved
    /// directory name the save fails loudly with `Storage`. Contents
    /// are never written — no secrets.
    fn writer_lock(&self) -> Result<std::fs::File, ApiError> {
        let dir = lock_dir_path(&self.path);
        ensure_lock_dir(&dir)?;
        let file = open_lock_sidecar(&dir.join("lock"))?;
        // Blocking acquire: catalog saves are rare and short, so waiting
        // on another writer is correct; only real IO failures are
        // Storage errors.
        file.lock().map_err(|_| ApiError::Storage)?;
        Ok(file)
    }
    /// Arms a one-shot fault for the next `persist_bytes` call. The
    /// closure runs inside the persist attempt while the caller still
    /// holds the store state lock AND the writer lock — it must not
    /// call back into THIS store, and must not run `save` on another
    /// `HostStore` for the SAME catalog path (it would block on the
    /// writer lock forever). Simulate external writers with plain file
    /// writes instead.
    #[cfg(test)]
    pub(crate) fn arm_persist_fault(
        &self,
        fault: impl FnOnce() -> Result<(), ApiError> + Send + 'static,
    ) {
        *self.persist_fault.lock().unwrap() = Some(Box::new(fault));
    }
    /// OS-level failures (permissions, missing directory, replace errors)
    /// are `Storage`; only an external fingerprint change is `StateChanged`.
    fn persist_bytes(&self, bytes: &[u8], state: &StoreState) -> Result<(), ApiError> {
        // Take the callback into a local first so the fault mutex is
        // released before the closure runs.
        #[cfg(test)]
        let fault = self.persist_fault.lock().unwrap().take();
        #[cfg(test)]
        if let Some(fault) = fault {
            fault()?;
        }
        if bytes.len() as u64 > MAX_FILE {
            return Err(ApiError::Capacity);
        }
        let parent = self.path.parent().ok_or(ApiError::Storage)?;
        // Caller creates a private application data directory; never change ACLs here.
        let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|_| ApiError::Storage)?;
        temp.write_all(bytes).map_err(|_| ApiError::Storage)?;
        temp.as_file().sync_all().map_err(|_| ApiError::Storage)?;
        check_path(&self.path)?;
        self.ensure_source(state)?;
        // tempfile persist uses atomic replace (MoveFileExW on Windows), never remove-first.
        //
        // When the catalog did NOT exist at fingerprint-check time
        // (`state.fingerprint` is `None`), publish with no-clobber
        // instead: two stores racing to create the same absent catalog
        // under case-aliased spellings (which derive different lock
        // dirs on case-insensitive volumes for >255-byte names) would
        // otherwise both pass `ensure_source` and the later save would
        // silently overwrite the earlier one. `AlreadyExists` means a
        // competing creator won — our snapshot is stale, so this is a
        // `StateChanged`, not a storage failure. `tempfile`'s
        // `persist_noclobber` atomically publishes the destination
        // without overwriting an existing file, per-platform (MoveFileEx
        // semantics on Windows; rename/hardlink primitives on unix —
        // tempfile may leave a temp-name residue on the hardlink
        // fallback). It never does remove-first on any platform.
        if state.fingerprint.is_none() {
            match temp.persist_noclobber(&self.path) {
                Ok(_) => Ok(()),
                Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    Err(ApiError::StateChanged)
                }
                Err(_) => Err(ApiError::Storage),
            }
        } else {
            temp.persist(&self.path)
                .map(|_| ())
                .map_err(|_| ApiError::Storage)
        }
    }
}
