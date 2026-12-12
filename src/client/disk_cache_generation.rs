use log::info;
use std::path::Path;
use std::{fs, io};

/// Generation of the disk cache contents. Bump this in a release that must start from an empty
/// disk cache, e.g. because an earlier release could cache wrong bytes under an address, or
/// because the format of cached entries changed. This also deletes data which was only stored
/// with `x-store-type: disk`, so don't bump it without a reason, and mention it in the release
/// notes.
pub const CACHE_GENERATION: u32 = 1;

/// File in the cache directory holding the generation the cache was written with.
const MARKER_FILE_NAME: &str = ".anttp-cache-generation";

/// Prefix of the files created by foyer's `FsDevice`, which is followed by the partition number.
/// foyer doesn't expose it, so a test checks that it still matches.
const FOYER_FILE_PREFIX: &str = "foyer-storage-direct-fs-";

/// Deletes foyer's files from `cache_dir`, unless they were written with the given `generation`.
/// Other files are kept, as the user can choose a directory which holds more than the cache.
///
/// Must be called before foyer opens the directory. Returns the number of files deleted. On an
/// error the directory may still hold stale entries, so it must not be used as a cache.
pub fn wipe_if_stale(cache_dir: &Path, generation: u32) -> io::Result<usize> {
    let marker_path = cache_dir.join(MARKER_FILE_NAME);
    let cached_generation = match fs::read_to_string(&marker_path) {
        Ok(marker) => marker.trim().parse::<u32>().ok(),
        // a missing or corrupt marker is stale, which covers caches from before the marker existed
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::InvalidData) => None,
        // the cache may be current, so don't delete data which may have no other copy
        Err(e) => return Err(with_path("read", &marker_path, e)),
    };
    if cached_generation == Some(generation) {
        return Ok(0);
    }

    fs::create_dir_all(cache_dir)?;
    let mut deleted = 0;
    for entry in fs::read_dir(cache_dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file() && is_foyer_file(&entry.file_name().to_string_lossy()) {
            match fs::remove_file(entry.path()) {
                Ok(()) => deleted += 1,
                // another instance starting on the same directory got there first
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(with_path("delete", &entry.path(), e)),
            }
        }
    }
    // written last, so an interrupted wipe is repeated on the next start
    fs::write(&marker_path, generation.to_string()).map_err(|e| with_path("write", &marker_path, e))?;

    if deleted > 0 {
        let old_generation = cached_generation.map_or("unknown".to_string(), |g| g.to_string());
        info!("Wiped disk cache in {:?} ({} files): cache generation changed from [{}] to [{}]",
            cache_dir, deleted, old_generation, generation);
    }
    Ok(deleted)
}

fn with_path(action: &str, path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("failed to {} {:?}: {}", action, path, e))
}

fn is_foyer_file(file_name: &str) -> bool {
    file_name.strip_prefix(FOYER_FILE_PREFIX)
        .is_some_and(|partition| !partition.is_empty() && partition.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::{tempdir, TempDir};

    const FOYER_FILES: [&str; 2] = ["foyer-storage-direct-fs-00000000", "foyer-storage-direct-fs-00000001"];

    /// Creates a directory with foyer files and, optionally, a marker.
    fn cache_dir(marker: Option<&[u8]>) -> TempDir {
        let dir = tempdir().unwrap();
        for name in FOYER_FILES {
            fs::write(dir.path().join(name), "cached").unwrap();
        }
        if let Some(marker) = marker {
            fs::write(dir.path().join(MARKER_FILE_NAME), marker).unwrap();
        }
        dir
    }

    fn marker(dir: &TempDir) -> String {
        fs::read_to_string(dir.path().join(MARKER_FILE_NAME)).unwrap()
    }

    fn assert_wiped(marker_before: Option<&[u8]>) {
        let dir = cache_dir(marker_before);
        assert_eq!(wipe_if_stale(dir.path(), 2).unwrap(), FOYER_FILES.len());
        assert!(FOYER_FILES.iter().all(|name| !dir.path().join(name).exists()));
        assert_eq!(marker(&dir), "2");
        // the next start keeps the cache
        assert_eq!(wipe_if_stale(dir.path(), 2).unwrap(), 0);
    }

    #[test]
    fn test_missing_marker_wipes_cache() {
        assert_wiped(None);
    }

    #[test]
    fn test_older_marker_wipes_cache() {
        assert_wiped(Some(b"1"));
    }

    #[test]
    fn test_newer_marker_wipes_cache() {
        assert_wiped(Some(b"3"));
    }

    #[test]
    fn test_corrupt_marker_wipes_cache() {
        assert_wiped(Some(b""));
        assert_wiped(Some(b"two"));
        assert_wiped(Some(&[0xff, 0xfe]));
    }

    #[test]
    fn test_failed_marker_read_keeps_cache() {
        let dir = cache_dir(None);
        // reading a directory fails with an error other than "not found", even as root
        fs::create_dir(dir.path().join(MARKER_FILE_NAME)).unwrap();

        let error = wipe_if_stale(dir.path(), 2).unwrap_err();
        assert!(error.to_string().contains(MARKER_FILE_NAME), "{}", error);
        assert!(FOYER_FILES.iter().all(|name| dir.path().join(name).exists()));
    }

    #[test]
    fn test_current_marker_keeps_cache() {
        let dir = cache_dir(Some(b"2\n"));
        assert_eq!(wipe_if_stale(dir.path(), 2).unwrap(), 0);
        assert!(FOYER_FILES.iter().all(|name| dir.path().join(name).exists()));
    }

    #[test]
    fn test_wipe_keeps_files_foyer_did_not_create() {
        let dir = cache_dir(None);
        let unrelated = ["notes.txt", "foyer-storage-direct-fs-", "foyer-storage-direct-fs-00000000.bak", "my-foyer-storage-direct-fs-00000000"];
        for name in unrelated {
            fs::write(dir.path().join(name), "mine").unwrap();
        }
        let sub_dir = dir.path().join("foyer-storage-direct-fs-00000002");
        fs::create_dir(&sub_dir).unwrap();

        assert_eq!(wipe_if_stale(dir.path(), 2).unwrap(), FOYER_FILES.len());
        for name in unrelated {
            assert_eq!(fs::read_to_string(dir.path().join(name)).unwrap(), "mine");
        }
        assert!(sub_dir.is_dir());
    }

    #[test]
    fn test_missing_directory_is_created_with_marker() {
        let parent = tempdir().unwrap();
        let dir = parent.path().join("anttp/cache");
        assert_eq!(wipe_if_stale(&dir, 2).unwrap(), 0);
        assert_eq!(fs::read_to_string(dir.join(MARKER_FILE_NAME)).unwrap(), "2");
    }

    #[test]
    fn test_failed_wipe_returns_error() {
        // a file in place of the cache directory
        let parent = tempdir().unwrap();
        let path = parent.path().join("cache");
        fs::write(&path, "").unwrap();
        assert!(wipe_if_stale(&path, 2).is_err());
    }

    #[tokio::test]
    async fn test_foyer_file_names_match() {
        use foyer::{BlockEngineConfig, DeviceBuilder, FsDeviceBuilder, HybridCache, HybridCacheBuilder};

        let dir = tempdir().unwrap();
        let device = FsDeviceBuilder::new(dir.path()).with_capacity(64 * 1024 * 1024).build().unwrap();
        let _cache: HybridCache<String, Vec<u8>> = HybridCacheBuilder::new().memory(1).storage()
            .with_engine_config(BlockEngineConfig::new(device))
            .build().await.unwrap();

        let names: Vec<String> = fs::read_dir(dir.path()).unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(!names.is_empty());
        assert!(names.iter().all(|name| is_foyer_file(name)), "foyer created files a wipe would miss: {:?}", names);
    }
}
