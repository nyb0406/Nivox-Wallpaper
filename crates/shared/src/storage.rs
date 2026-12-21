use std::{
    collections::hash_map::RandomState,
    fs::{self, File},
    hash::{BuildHasher, Hasher},
    io,
    os::windows::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};

use crate::{
    Kind, Wallpaper, config_dir, find_web_info_file, is_safe_syntactic_local_path,
    is_web_info_filename, regular_path, resolve_lively_source, shaders::MAX_SHADER_BYTES,
    validate_local_file, validate_safe_id,
};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
const MAX_VIDEO_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_MANAGED_FOLDER_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_MANAGED_FILES: usize = 2_000;
const DELETE_RETRIES: usize = 6;
const DELETE_RETRY_DELAY: Duration = Duration::from_millis(80);

static ID_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedCopy {
    pub id: String,
    pub root_dir: PathBuf,
    pub entry_path: PathBuf,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeleteOutcome {
    RemovedManaged,
    SkippedExternal,
    AlreadyMissing,
    SkippedSharedReference,
}

/// Managed root for auto-copied user & default wallpapers (`%LOCALAPPDATA%\Nivox\wallpapers`).
pub fn managed_wallpapers_dir() -> Result<PathBuf> {
    if let Some(override_dir) = std::env::var_os("NIVOX_WALLPAPERS_DIR") {
        anyhow::ensure!(
            !override_dir.is_empty() && !crate::has_control_or_nul(&override_dir),
            "Invalid NIVOX_WALLPAPERS_DIR"
        );
        return Ok(override_dir.into());
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA")
        && !local.is_empty()
        && !crate::has_control_or_nul(&local)
    {
        return Ok(PathBuf::from(local).join("Nivox").join("wallpapers"));
    }
    Ok(config_dir()?.join("wallpapers"))
}

/// Cache directory storing downscaled playback proxies (`%LOCALAPPDATA%\Nivox\playback-cache`).
pub fn playback_cache_dir() -> Result<PathBuf> {
    if let Some(override_dir) = std::env::var_os("NIVOX_PLAYBACK_CACHE_DIR") {
        anyhow::ensure!(
            !override_dir.is_empty() && !crate::has_control_or_nul(&override_dir),
            "Invalid NIVOX_PLAYBACK_CACHE_DIR"
        );
        return Ok(override_dir.into());
    }
    if std::env::var_os("NIVOX_CONFIG_DIR").is_some() {
        return Ok(config_dir()?.join("playback-cache"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA")
        && !local.is_empty()
        && !crate::has_control_or_nul(&local)
    {
        return Ok(PathBuf::from(local).join("Nivox").join("playback-cache"));
    }
    Ok(config_dir()?.join("playback-cache"))
}

fn legacy_playback_cache_dir() -> Option<PathBuf> {
    let local = playback_cache_dir().ok()?;
    let roaming = config_dir().ok()?.join("playback-cache");
    (!paths_eq_case_insensitive(&local, &roaming)).then_some(roaming)
}

pub fn is_reparse_point(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
}

fn generate_managed_id(managed_root: &Path) -> Result<String> {
    const ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    for _ in 0..32 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64,
        );
        h.write_u64(ID_SEQ.fetch_add(1, Ordering::Relaxed));
        h.write_u32(std::process::id());
        let mut val = h.finish();
        let mut suffix = String::with_capacity(8);
        for _ in 0..8 {
            suffix.push(ALPHABET[(val % 36) as usize] as char);
            val /= 36;
        }
        let id = format!("wall-{suffix}");
        if validate_safe_id(&id) && !managed_root.join(&id).exists() {
            return Ok(id);
        }
    }
    bail!("Could not allocate unique wallpaper directory ID")
}

fn copy_file_verified(src: &Path, dst: &Path) -> Result<u64> {
    if is_reparse_point(src) {
        bail!(
            "Symlinks and junctions are not supported in wallpaper imports: {}",
            src.display()
        );
    }
    let src_meta = fs::metadata(src).with_context(|| format!("Stat {}", src.display()))?;
    if !src_meta.is_file() {
        bail!("Not a regular file: {}", src.display());
    }
    let expected = src_meta.len();
    let mut reader = File::open(src).with_context(|| format!("Open {}", src.display()))?;
    let mut writer = File::create(dst).with_context(|| format!("Create {}", dst.display()))?;
    let copied = io::copy(&mut reader, &mut writer)
        .with_context(|| format!("Copy {} -> {}", src.display(), dst.display()))?;
    writer.sync_all()?;
    if copied != expected {
        bail!(
            "Incomplete file copy for {} ({copied} != {expected} bytes)",
            src.display()
        );
    }
    Ok(copied)
}

fn copy_dir_no_symlinks(
    src_dir: &Path,
    dst_dir: &Path,
    total_bytes: &mut u64,
    file_count: &mut usize,
) -> Result<()> {
    for entry in
        fs::read_dir(src_dir).with_context(|| format!("Read folder {}", src_dir.display()))?
    {
        let entry = entry?;
        let src_path = entry.path();
        if is_reparse_point(&src_path) {
            bail!(
                "Symlinks and junctions are not supported inside wallpaper folders: {}",
                src_path.display()
            );
        }
        let name = entry.file_name();
        let dst_path = dst_dir.join(&name);
        let meta = fs::symlink_metadata(&src_path)?;
        if meta.is_dir() {
            fs::create_dir(&dst_path)
                .with_context(|| format!("Create folder {}", dst_path.display()))?;
            copy_dir_no_symlinks(&src_path, &dst_path, total_bytes, file_count)?;
        } else if meta.is_file() {
            *file_count += 1;
            if *file_count > MAX_MANAGED_FILES {
                bail!("Wallpaper folder exceeds {MAX_MANAGED_FILES} files limit");
            }
            *total_bytes = total_bytes
                .checked_add(meta.len())
                .filter(|sum| *sum <= MAX_MANAGED_FOLDER_BYTES)
                .context("Wallpaper folder exceeds 2 GiB size limit")?;
            copy_file_verified(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

fn is_folder_web_source(path: &Path) -> bool {
    if path.is_dir() || is_web_info_filename(path) {
        return true;
    }
    if !Kind::from_path(path).is_ok_and(Kind::web) {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    if find_web_info_file(parent).is_some() {
        return true;
    }
    path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        n.eq_ignore_ascii_case("index.html") || n.eq_ignore_ascii_case("index.htm")
    })
}

/// Atomically copy a local wallpaper (single file or HTML/Lively folder) into
/// `%LOCALAPPDATA%\Nivox\wallpapers\<unique-id>\`.
pub fn copy_to_managed(source: &Path) -> Result<ManagedCopy> {
    if source.as_os_str().is_empty() {
        bail!("Wallpaper path is empty");
    }
    let managed_root = managed_wallpapers_dir()?;
    fs::create_dir_all(&managed_root)
        .with_context(|| format!("Create managed wallpapers dir {}", managed_root.display()))?;
    if is_reparse_point(&managed_root) {
        bail!("Managed wallpapers directory cannot be a symlink or junction");
    }
    let root_canon = regular_path(&fs::canonicalize(&managed_root)?);
    let id = generate_managed_id(&root_canon)?;
    let staging = tempfile::Builder::new()
        .prefix(".staging-")
        .tempdir_in(&root_canon)
        .context("Create managed import staging folder")?;

    let rel_entry = if is_folder_web_source(source) {
        let meta = resolve_lively_source(source)?;
        let folder = meta
            .entry
            .parent()
            .context("Web wallpaper must reside in a directory")?;
        let folder_canon = regular_path(&fs::canonicalize(folder)?);
        if is_reparse_point(&folder_canon) {
            bail!("Wallpaper folder cannot be a symlink or junction");
        }
        let mut total_bytes = 0u64;
        let mut file_count = 0usize;
        copy_dir_no_symlinks(
            &folder_canon,
            staging.path(),
            &mut total_bytes,
            &mut file_count,
        )?;
        meta.entry
            .strip_prefix(&folder_canon)
            .context("Web entry path escaped wallpaper folder")?
            .to_path_buf()
    } else {
        let kind = Kind::from_path(source)?;
        let max_bytes = if kind.shader() {
            MAX_SHADER_BYTES
        } else {
            MAX_VIDEO_BYTES
        };
        let validated = validate_local_file(source, Some(max_bytes))?;
        let file_name = validated
            .file_name()
            .context("Wallpaper file has no filename")?;
        let dst_file = staging.path().join(file_name);
        copy_file_verified(&validated, &dst_file)?;
        if kind == Kind::Hlsl {
            let spv_src = validated.with_extension("spv");
            if spv_src.is_file()
                && !is_reparse_point(&spv_src)
                && let Ok(valid_spv) = validate_local_file(&spv_src, Some(4 * 1024 * 1024))
                && let Some(spv_name) = valid_spv.file_name()
            {
                copy_file_verified(&valid_spv, &staging.path().join(spv_name))?;
            }
        }
        PathBuf::from(file_name)
    };

    let final_dir = root_canon.join(&id);
    let staging_path = staging.keep();
    if let Err(error) = fs::rename(&staging_path, &final_dir) {
        let _ = fs::remove_dir_all(&staging_path);
        return Err(error)
            .with_context(|| format!("Finalize managed copy {}", final_dir.display()));
    }
    let entry_path = regular_path(&final_dir.join(rel_entry));
    Ok(ManagedCopy {
        id,
        root_dir: final_dir,
        entry_path,
    })
}

fn has_reparse_ancestor_inside_root(root: &Path, target: &Path) -> bool {
    let mut cur = target;
    loop {
        if cur.exists() && is_reparse_point(cur) {
            return true;
        }
        if paths_eq_case_insensitive(cur, root) {
            break;
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent;
    }
    false
}

fn verify_tree_no_reparse_points(dir: &Path) -> Result<()> {
    if is_reparse_point(dir) {
        bail!(
            "Refusing to traverse symlink or junction: {}",
            dir.display()
        );
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if is_reparse_point(&p) {
            bail!(
                "Refusing to delete symlink or junction inside managed storage: {}",
                p.display()
            );
        }
        if p.is_dir() {
            verify_tree_no_reparse_points(&p)?;
        }
    }
    Ok(())
}

fn paths_eq_case_insensitive(a: &Path, b: &Path) -> bool {
    regular_path(a)
        .to_string_lossy()
        .eq_ignore_ascii_case(&regular_path(b).to_string_lossy())
}

fn path_starts_with_case_insensitive(path: &Path, prefix: &Path) -> bool {
    let mut path_it = path.components();
    for pref_comp in prefix.components() {
        let Some(p_comp) = path_it.next() else {
            return false;
        };
        let eq = match (pref_comp, p_comp) {
            (Component::Normal(a), Component::Normal(b)) => a
                .to_string_lossy()
                .eq_ignore_ascii_case(&b.to_string_lossy()),
            (Component::Prefix(a), Component::Prefix(b)) => a
                .as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy()),
            _ => pref_comp == p_comp,
        };
        if !eq {
            return false;
        }
    }
    true
}

fn remove_file_with_retry(path: &Path) -> Result<()> {
    let mut last_err = None;
    for attempt in 0..DELETE_RETRIES {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt + 1 < DELETE_RETRIES {
                    thread::sleep(DELETE_RETRY_DELAY);
                }
            }
        }
    }
    Err(last_err.unwrap()).with_context(|| format!("Delete file {}", path.display()))
}

fn remove_dir_with_retry(path: &Path) -> Result<()> {
    let mut last_err = None;
    for attempt in 0..DELETE_RETRIES {
        match fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt + 1 < DELETE_RETRIES {
                    thread::sleep(DELETE_RETRY_DELAY);
                }
            }
        }
    }
    Err(last_err.unwrap()).with_context(|| format!("Delete folder {}", path.display()))
}

/// Fail-closed deletion of a managed wallpaper path (file or `<unique-id>` folder).
/// Never deletes external files, paths with symlinks/junctions, or paths still referenced
/// by another entry in `remaining_library`.
pub fn delete_managed_wallpaper_path(
    path: &Path,
    remaining_library: &[Wallpaper],
) -> Result<DeleteOutcome> {
    if !is_safe_syntactic_local_path(path) {
        bail!("Refusing unsafe wallpaper path: {}", path.display());
    }
    let clean_input = regular_path(path);
    let managed_root = managed_wallpapers_dir()?;
    if !managed_root.exists() {
        return Ok(DeleteOutcome::AlreadyMissing);
    }
    if is_reparse_point(&managed_root) {
        bail!("Refusing deletion: managed wallpapers root is a symlink or junction");
    }
    let root_canon = regular_path(&fs::canonicalize(&managed_root)?);

    // Check syntactic boundary first so missing external paths return SkippedExternal.
    if !path_starts_with_case_insensitive(&clean_input, &root_canon) && !clean_input.exists() {
        return Ok(DeleteOutcome::SkippedExternal);
    }

    if clean_input.exists() {
        if has_reparse_ancestor_inside_root(&root_canon, &clean_input) {
            bail!(
                "Refusing deletion across symlink or junction: {}",
                clean_input.display()
            );
        }
        let target_canon = regular_path(&fs::canonicalize(&clean_input)?);
        if paths_eq_case_insensitive(&target_canon, &root_canon)
            || !path_starts_with_case_insensitive(&target_canon, &root_canon)
        {
            return Ok(DeleteOutcome::SkippedExternal);
        }

        let rel_count = target_canon
            .components()
            .count()
            .saturating_sub(root_canon.components().count());
        let first_child_comp = target_canon
            .components()
            .nth(root_canon.components().count())
            .context("Missing relative component inside managed root")?;
        let owned_target = if rel_count >= 2 {
            root_canon.join(first_child_comp)
        } else {
            target_canon.clone()
        };

        if paths_eq_case_insensitive(&owned_target, &root_canon) {
            bail!("Refusing to delete managed wallpapers root directory");
        }
        if is_reparse_point(&owned_target) {
            bail!(
                "Refusing deletion of symlink or junction: {}",
                owned_target.display()
            );
        }
        if owned_target.is_dir() {
            verify_tree_no_reparse_points(&owned_target)?;
        }

        if is_path_referenced(&owned_target, &target_canon, remaining_library) {
            return Ok(DeleteOutcome::SkippedSharedReference);
        }

        if owned_target.is_dir() {
            remove_dir_with_retry(&owned_target)?;
        } else {
            remove_file_with_retry(&owned_target)?;
        }
        return Ok(DeleteOutcome::RemovedManaged);
    }

    // Target file is already missing, but check if its managed `<id>` subfolder still exists.
    let rel_count = clean_input
        .components()
        .count()
        .saturating_sub(root_canon.components().count());
    if rel_count >= 2
        && let Some(first_comp) = clean_input
            .components()
            .nth(root_canon.components().count())
    {
        let owned_dir = root_canon.join(first_comp);
        if owned_dir.is_dir() && !paths_eq_case_insensitive(&owned_dir, &root_canon) {
            if is_reparse_point(&owned_dir) {
                bail!(
                    "Refusing deletion of symlink or junction: {}",
                    owned_dir.display()
                );
            }
            let dir_canon = regular_path(&fs::canonicalize(&owned_dir)?);
            if !path_starts_with_case_insensitive(&dir_canon, &root_canon)
                || paths_eq_case_insensitive(&dir_canon, &root_canon)
            {
                bail!("Managed folder escaped root boundary");
            }
            verify_tree_no_reparse_points(&dir_canon)?;
            if is_path_referenced(&dir_canon, &clean_input, remaining_library) {
                return Ok(DeleteOutcome::SkippedSharedReference);
            }
            remove_dir_with_retry(&dir_canon)?;
            return Ok(DeleteOutcome::RemovedManaged);
        }
    }
    Ok(DeleteOutcome::AlreadyMissing)
}

fn is_path_referenced(
    owned_target: &Path,
    target_canon: &Path,
    remaining_library: &[Wallpaper],
) -> bool {
    let owned_is_dir = owned_target.is_dir();
    remaining_library.iter().any(|item| {
        let Some(other) = item.path.as_deref() else {
            return false;
        };
        let other_canon = fs::canonicalize(other)
            .map(|p| regular_path(&p))
            .unwrap_or_else(|_| regular_path(other));
        paths_eq_case_insensitive(&other_canon, target_canon)
            || (owned_is_dir && path_starts_with_case_insensitive(&other_canon, owned_target))
    })
}

/// Compute unreferenced playback-cache proxy paths for `removed` BEFORE deleting `removed.path`
/// (because `proxy_path` hashes source file size + mtime).
pub fn collect_unreferenced_proxy_paths(
    removed: &Wallpaper,
    remaining_library: &[Wallpaper],
) -> Vec<PathBuf> {
    if !removed.kind.video() {
        return Vec::new();
    }
    let Some(src) = removed.path.as_deref() else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    if let Ok(local_root) = playback_cache_dir() {
        roots.push(local_root);
    }
    if let Some(legacy_root) = legacy_playback_cache_dir() {
        roots.push(legacy_root);
    }

    const PROXY_BOUNDS: [[u32; 2]; 2] = [[1920, 1080], [1280, 720]];
    let mut candidates: Vec<PathBuf> = Vec::new();
    for cache_root in roots {
        if !cache_root.exists() || is_reparse_point(&cache_root) {
            continue;
        }
        let Ok(cache_canon) = fs::canonicalize(&cache_root).map(|p| regular_path(&p)) else {
            continue;
        };
        for bounds in PROXY_BOUNDS {
            let Some((proxy, _, _)) = crate::playback_cache::proxy_path_in(
                &cache_canon,
                src,
                [removed.width, removed.height],
                bounds,
            ) else {
                continue;
            };
            if !proxy.is_file() || is_reparse_point(&proxy) {
                continue;
            }
            let Ok(proxy_canon) = fs::canonicalize(&proxy).map(|p| regular_path(&p)) else {
                continue;
            };
            if paths_eq_case_insensitive(&proxy_canon, &cache_canon)
                || !path_starts_with_case_insensitive(&proxy_canon, &cache_canon)
            {
                continue;
            }
            let still_referenced = remaining_library.iter().any(|other| {
                other.kind.video()
                    && other.path.as_deref().is_some_and(|op| {
                        PROXY_BOUNDS.iter().any(|ob| {
                            crate::playback_cache::proxy_path_in(
                                &cache_canon,
                                op,
                                [other.width, other.height],
                                *ob,
                            )
                            .is_some_and(|(other_proxy, _, _)| {
                                let other_canon = fs::canonicalize(&other_proxy)
                                    .map(|p| regular_path(&p))
                                    .unwrap_or(other_proxy);
                                paths_eq_case_insensitive(&other_canon, &proxy_canon)
                            })
                        })
                    })
            });
            if !still_referenced
                && !candidates
                    .iter()
                    .any(|p| paths_eq_case_insensitive(p.as_path(), &proxy_canon))
            {
                candidates.push(proxy_canon);
            }
        }
    }
    candidates
}

pub fn delete_proxy_files(paths: &[PathBuf]) -> Result<()> {
    let mut allowed_roots = Vec::new();
    if let Ok(local_root) = playback_cache_dir()
        && local_root.exists()
        && !is_reparse_point(&local_root)
        && let Ok(canon) = fs::canonicalize(&local_root).map(|p| regular_path(&p))
    {
        allowed_roots.push(canon);
    }
    if let Some(legacy_root) = legacy_playback_cache_dir()
        && legacy_root.exists()
        && !is_reparse_point(&legacy_root)
        && let Ok(canon) = fs::canonicalize(&legacy_root).map(|p| regular_path(&p))
    {
        allowed_roots.push(canon);
    }
    if allowed_roots.is_empty() {
        return Ok(());
    }
    for path in paths {
        if is_reparse_point(path) || !path.exists() {
            continue;
        }
        let canon = regular_path(&fs::canonicalize(path)?);
        let inside_allowed = allowed_roots.iter().any(|cache_canon| {
            !paths_eq_case_insensitive(&canon, cache_canon)
                && path_starts_with_case_insensitive(&canon, cache_canon)
        });
        if !inside_allowed {
            bail!(
                "Refusing to delete proxy outside cache directory: {}",
                canon.display()
            );
        }
        remove_file_with_retry(&canon)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn lock_env() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    struct EnvGuard {
        vars: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvGuard {
        fn enter(cfg: &Path, wall: &Path) -> Self {
            Self::with_overrides(&[
                ("NIVOX_CONFIG_DIR", Some(cfg.as_os_str())),
                ("NIVOX_WALLPAPERS_DIR", Some(wall.as_os_str())),
                ("NIVOX_PLAYBACK_CACHE_DIR", None),
            ])
        }

        fn with_overrides(overrides: &[(&'static str, Option<&std::ffi::OsStr>)]) -> Self {
            let mut vars = Vec::with_capacity(overrides.len());
            for (key, val) in overrides {
                vars.push((*key, std::env::var_os(key)));
                // SAFETY: Protected across tests by `ENV_LOCK`.
                unsafe {
                    match val {
                        Some(v) => std::env::set_var(key, v),
                        None => std::env::remove_var(key),
                    }
                }
            }
            Self { vars }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: Protected across tests by `ENV_LOCK`.
            unsafe {
                for (key, prev) in self.vars.iter().rev() {
                    match prev {
                        Some(v) => std::env::set_var(key, v),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    #[test]
    fn auto_copy_creates_unique_folders_and_survives_source_delete() {
        let _lock = lock_env();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("cfg");
        let managed = tmp.path().join("managed_walls");
        let _env = EnvGuard::enter(&cfg, &managed);

        let src_a = tmp.path().join("folder_a");
        let src_b = tmp.path().join("folder_b");
        fs::create_dir_all(&src_a).unwrap();
        fs::create_dir_all(&src_b).unwrap();
        let file_a = src_a.join("bg.mp4");
        let file_b = src_b.join("bg.mp4");
        fs::write(&file_a, b"video-alpha-bytes").unwrap();
        fs::write(&file_b, b"video-beta-bytes").unwrap();

        let copy_a = copy_to_managed(&file_a).unwrap();
        let copy_b = copy_to_managed(&file_b).unwrap();
        assert_ne!(copy_a.id, copy_b.id);
        assert_ne!(copy_a.root_dir, copy_b.root_dir);
        assert_ne!(copy_a.entry_path, copy_b.entry_path);

        // Removing/renaming external originals does not affect managed copies.
        fs::remove_file(&file_a).unwrap();
        fs::rename(&file_b, src_b.join("renamed.mp4")).unwrap();
        assert_eq!(fs::read(&copy_a.entry_path).unwrap(), b"video-alpha-bytes");
        assert_eq!(fs::read(&copy_b.entry_path).unwrap(), b"video-beta-bytes");
    }

    #[test]
    fn copy_folder_preserves_nivox_assets_and_nested_files() {
        let _lock = lock_env();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("cfg");
        let managed = tmp.path().join("managed_walls");
        let _env = EnvGuard::enter(&cfg, &managed);

        let src = tmp.path().join("sleepy-cat");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("index.html"), b"<html>hi</html>").unwrap();
        fs::write(
            src.join("NivoxInfo.json"),
            br#"{"Title":"Sleepy Cat","FileName":"index.html"}"#,
        )
        .unwrap();
        fs::write(src.join("sub").join("data.bin"), b"1234").unwrap();

        let copy = copy_to_managed(&src).unwrap();
        assert!(copy.entry_path.is_file());
        assert!(copy.root_dir.join("NivoxInfo.json").is_file());
        assert_eq!(
            fs::read(copy.root_dir.join("sub").join("data.bin")).unwrap(),
            b"1234"
        );
    }

    #[test]
    fn delete_removes_managed_folder_and_playback_cache_proxy() {
        let _lock = lock_env();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("cfg");
        let managed = tmp.path().join("managed_walls");
        let _env = EnvGuard::enter(&cfg, &managed);

        let ext = tmp.path().join("ext.mp4");
        fs::write(&ext, b"fake-4k-video").unwrap();
        let copy = copy_to_managed(&ext).unwrap();

        let item = Wallpaper {
            id: copy.id.clone(),
            title: "Ext".into(),
            kind: Kind::Mp4,
            path: Some(copy.entry_path.clone()),
            favorite: false,
            width: 3840,
            height: 2160,
            fps: Some(60.0),
            thumbnail: None,
        };
        let (proxy_path, _, _) =
            crate::playback_cache::proxy_path(&copy.entry_path, [3840, 2160], [1920, 1080])
                .unwrap();
        fs::create_dir_all(proxy_path.parent().unwrap()).unwrap();
        fs::write(&proxy_path, b"proxy-mp4-bytes").unwrap();
        assert!(proxy_path.is_file());

        let proxies = collect_unreferenced_proxy_paths(&item, &[]);
        assert_eq!(proxies.len(), 1);
        let outcome = delete_managed_wallpaper_path(&copy.entry_path, &[]).unwrap();
        assert_eq!(outcome, DeleteOutcome::RemovedManaged);
        delete_proxy_files(&proxies).unwrap();

        assert!(!copy.root_dir.exists());
        assert!(!proxy_path.exists());
        assert!(managed.is_dir());
    }

    #[test]
    fn delete_guard_refuses_external_and_traversal_paths() {
        let _lock = lock_env();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("cfg");
        let managed = tmp.path().join("managed_walls");
        fs::create_dir_all(&managed).unwrap();
        let _env = EnvGuard::enter(&cfg, &managed);

        let ext_file = tmp.path().join("keep_me.mp4");
        fs::write(&ext_file, b"important-user-file").unwrap();

        let outcome = delete_managed_wallpaper_path(&ext_file, &[]).unwrap();
        assert_eq!(outcome, DeleteOutcome::SkippedExternal);
        assert!(ext_file.is_file());

        let traversal = managed
            .join("wall-abc")
            .join("..")
            .join("..")
            .join("keep_me.mp4");
        assert!(delete_managed_wallpaper_path(&traversal, &[]).is_err());
        assert!(ext_file.is_file());
    }

    #[test]
    fn delete_skips_shared_reference_files() {
        let _lock = lock_env();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("cfg");
        let managed = tmp.path().join("managed_walls");
        let _env = EnvGuard::enter(&cfg, &managed);

        let src = tmp.path().join("shared.mp4");
        fs::write(&src, b"shared-video-bytes").unwrap();
        let copy = copy_to_managed(&src).unwrap();

        let remaining = vec![Wallpaper {
            id: "other-id".into(),
            title: "Shared Copy".into(),
            kind: Kind::Mp4,
            path: Some(copy.entry_path.clone()),
            favorite: false,
            width: 3840,
            height: 2160,
            fps: Some(30.0),
            thumbnail: None,
        }];
        let removed_item = Wallpaper {
            id: copy.id.clone(),
            title: "Shared".into(),
            kind: Kind::Mp4,
            path: Some(copy.entry_path.clone()),
            favorite: false,
            width: 3840,
            height: 2160,
            fps: Some(30.0),
            thumbnail: None,
        };
        let (proxy_path, _, _) =
            crate::playback_cache::proxy_path(&copy.entry_path, [3840, 2160], [1920, 1080])
                .unwrap();
        fs::create_dir_all(proxy_path.parent().unwrap()).unwrap();
        fs::write(&proxy_path, b"proxy").unwrap();

        assert!(collect_unreferenced_proxy_paths(&removed_item, &remaining).is_empty());
        let outcome = delete_managed_wallpaper_path(&copy.entry_path, &remaining).unwrap();
        assert_eq!(outcome, DeleteOutcome::SkippedSharedReference);
        assert!(copy.entry_path.is_file());
        assert!(proxy_path.is_file());
    }

    #[test]
    fn copy_hlsl_copies_optional_sibling_spv() {
        let _lock = lock_env();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("cfg");
        let managed = tmp.path().join("managed_walls");
        let _env = EnvGuard::enter(&cfg, &managed);

        let src = tmp.path().join("hlsl_src");
        fs::create_dir_all(&src).unwrap();
        let hlsl = src.join("glow.hlsl");
        let spv = src.join("glow.spv");
        fs::write(
            &hlsl,
            "float4 fs_main() : SV_Target { return float4(1,1,1,1); }",
        )
        .unwrap();
        fs::write(&spv, b"\x03\x02\x23\x07dummy-spv-bytes").unwrap();

        let copy = copy_to_managed(&hlsl).unwrap();
        assert!(copy.entry_path.is_file());
        assert_eq!(
            fs::read(copy.root_dir.join("glow.spv")).unwrap(),
            b"\x03\x02\x23\x07dummy-spv-bytes"
        );
    }

    #[test]
    fn playback_cache_prefers_localappdata_when_no_config_override() {
        let _lock = lock_env();
        let _env = EnvGuard::with_overrides(&[
            ("NIVOX_PLAYBACK_CACHE_DIR", None),
            ("NIVOX_CONFIG_DIR", None),
            (
                "LOCALAPPDATA",
                Some(std::ffi::OsStr::new(r"C:\Users\Test\AppData\Local")),
            ),
        ]);
        let resolved = playback_cache_dir().unwrap();
        assert_eq!(
            resolved,
            PathBuf::from(r"C:\Users\Test\AppData\Local\Nivox\playback-cache")
        );
    }

    #[test]
    fn collect_proxies_handles_non_canonical_cache_dir_aliases() {
        let _lock = lock_env();
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        let cfg_real = tmp.path().join("cfg");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&cfg_real).unwrap();
        let non_canon_cfg = sub.join("..").join("cfg");
        let managed = tmp.path().join("managed_walls");
        let _env = EnvGuard::enter(&non_canon_cfg, &managed);

        let src = tmp.path().join("shared.mp4");
        fs::write(&src, b"shared-video-bytes").unwrap();
        let copy = copy_to_managed(&src).unwrap();

        let remaining = vec![Wallpaper {
            id: "other-id".into(),
            title: "Shared Copy".into(),
            kind: Kind::Mp4,
            path: Some(copy.entry_path.clone()),
            favorite: false,
            width: 3840,
            height: 2160,
            fps: Some(30.0),
            thumbnail: None,
        }];
        let removed_item = Wallpaper {
            id: copy.id.clone(),
            title: "Shared".into(),
            kind: Kind::Mp4,
            path: Some(copy.entry_path.clone()),
            favorite: false,
            width: 3840,
            height: 2160,
            fps: Some(30.0),
            thumbnail: None,
        };
        let (proxy_path, _, _) =
            crate::playback_cache::proxy_path(&copy.entry_path, [3840, 2160], [1920, 1080])
                .unwrap();
        fs::create_dir_all(proxy_path.parent().unwrap()).unwrap();
        fs::write(&proxy_path, b"proxy").unwrap();

        assert!(collect_unreferenced_proxy_paths(&removed_item, &remaining).is_empty());
    }
}
