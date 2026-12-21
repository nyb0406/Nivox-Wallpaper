use crate::storage::playback_cache_dir;
use std::{
    collections::hash_map::DefaultHasher,
    fs,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

pub fn proxy_path(
    source: &Path,
    source_dims: [u32; 2],
    target_dims: [u32; 2],
) -> Option<(PathBuf, u32, u32)> {
    let directory = playback_cache_dir().ok()?;
    proxy_path_in(&directory, source, source_dims, target_dims)
}

pub(crate) fn proxy_path_in(
    directory: &Path,
    source: &Path,
    [source_width, source_height]: [u32; 2],
    [target_width, target_height]: [u32; 2],
) -> Option<(PathBuf, u32, u32)> {
    if source_width == 0
        || source_height == 0
        || target_width == 0
        || target_height == 0
        || (source_width <= target_width && source_height <= target_height)
    {
        return None;
    }

    let metadata = fs::metadata(source).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let (width, height) = fit_dimensions(source_width, source_height, target_width, target_height);
    if width < 2 || height < 2 {
        return None;
    }

    let mut hasher = DefaultHasher::new();
    source.hash(&mut hasher);
    metadata.len().hash(&mut hasher);
    modified.hash(&mut hasher);
    width.hash(&mut hasher);
    height.hash(&mut hasher);
    let key = hasher.finish();
    let cache = directory.join(format!("{key:016x}-{width}x{height}.mp4"));
    Some((cache, width, height))
}

fn fit_dimensions(
    source_width: u32,
    source_height: u32,
    target_width: u32,
    target_height: u32,
) -> (u32, u32) {
    let scale = (target_width as f64 / source_width as f64)
        .min(target_height as f64 / source_height as f64)
        .min(1.0);
    let width = ((source_width as f64 * scale).floor() as u32) & !1;
    let height = ((source_height as f64 * scale).floor() as u32) & !1;
    (width, height)
}
