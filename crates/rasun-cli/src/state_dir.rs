//! CLI-specific environment discovery; embedded hosts provide an explicit path.

use rasun_core::AppResult;
use std::fs;
use std::path::{Path, PathBuf};

fn nonempty_env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn default_state_paths(
    state_home: Option<PathBuf>,
    cache_home: Option<PathBuf>,
    home: Option<PathBuf>,
) -> (PathBuf, PathBuf) {
    let current = state_home
        .map(|path| path.join("rasun"))
        .or_else(|| home.as_ref().map(|path| path.join(".local/state/rasun")))
        .unwrap_or_else(|| PathBuf::from(".rasun-state"));
    let legacy = cache_home
        .map(|path| path.join("rasun"))
        .or_else(|| home.map(|path| path.join(".cache/rasun")))
        .unwrap_or_else(|| PathBuf::from(".rasun-cache"));
    (current, legacy)
}

/// Explicit configuration wins. Otherwise discover existing state without moving it.
pub fn resolve_state_dir(explicit: Option<&Path>) -> AppResult<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    let (current, legacy) = default_state_paths(
        nonempty_env_path("XDG_STATE_HOME"),
        nonempty_env_path("XDG_CACHE_HOME"),
        nonempty_env_path("HOME"),
    );
    discover_state_dir(&current, &legacy)
}

fn discover_state_dir(current: &Path, legacy: &Path) -> AppResult<PathBuf> {
    // Also recognize evidence of interrupted initialization/migration or missing state.
    // A broken symlink or permission error must not look like an unused directory.
    let has_state = |dir: &Path| -> std::io::Result<bool> {
        for name in [
            "state.json",
            "state.v1.backup.json",
            "state.v2.backup.json",
            "state.lock",
        ] {
            match fs::symlink_metadata(dir.join(name)) {
                Ok(_) => return Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    };
    match (has_state(current)?, has_state(legacy)?) {
        (true, true) if fs::canonicalize(current)? != fs::canonicalize(legacy)? => {
            Err(std::io::Error::other(format!(
                "state found in both {} and {}; preserve both directories and select the complete history explicitly with --cache-dir or RASUN_CACHE_DIR; histories are not merged automatically",
                current.display(), legacy.display(),
            )).into())
        }
        (false, true) => Ok(legacy.to_path_buf()),
        _ => Ok(current.to_path_buf()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TestCacheDir {
        path: PathBuf,
    }

    impl TestCacheDir {
        fn new(prefix: &str) -> Self {
            let suffix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!("{prefix}-{}-{suffix}", process::id()));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestCacheDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn discovery_preserves_legacy_location_and_rejects_two_histories() {
        let root = TestCacheDir::new("rasun-discovery");
        let current = root.path().join("current");
        let legacy = root.path().join("legacy");
        assert_eq!(
            super::discover_state_dir(&current, &legacy).unwrap(),
            current
        );
        fs::create_dir(&legacy).unwrap();
        // Even corrupt state is selected for diagnosis, never bypassed as a fresh wallet.
        fs::write(legacy.join("state.json"), b"corrupt").unwrap();
        assert_eq!(
            super::discover_state_dir(&current, &legacy).unwrap(),
            legacy
        );
        fs::create_dir(&current).unwrap();
        fs::write(current.join("state.json"), b"another history").unwrap();
        let error = super::discover_state_dir(&current, &legacy)
            .unwrap_err()
            .to_string();
        assert!(error.contains("--cache-dir"));
        assert!(error.contains(&current.display().to_string()));
        assert!(error.contains(&legacy.display().to_string()));
        assert_eq!(super::resolve_state_dir(Some(&legacy)).unwrap(), legacy);
        assert_eq!(super::discover_state_dir(&legacy, &legacy).unwrap(), legacy);
    }

    #[test]
    fn discovery_recognizes_interrupted_migration_without_state_file() {
        let root = TestCacheDir::new("rasun-discovery-backup");
        let current = root.path().join("current");
        fs::write(root.path().join("state.v1.backup.json"), b"history").unwrap();
        assert_eq!(
            super::discover_state_dir(&current, root.path()).unwrap(),
            root.path()
        );
        assert!(!current.exists());
    }

    #[test]
    fn default_locations_honor_xdg_home_and_local_fallbacks() {
        let (current, legacy) = super::default_state_paths(
            Some("/state".into()),
            Some("/cache".into()),
            Some("/home/test".into()),
        );
        assert_eq!(current, Path::new("/state/rasun"));
        assert_eq!(legacy, Path::new("/cache/rasun"));
        let (current, legacy) = super::default_state_paths(None, None, Some("/home/test".into()));
        assert_eq!(current, Path::new("/home/test/.local/state/rasun"));
        assert_eq!(legacy, Path::new("/home/test/.cache/rasun"));
        let (current, legacy) = super::default_state_paths(None, None, None);
        assert_eq!(current, Path::new(".rasun-state"));
        assert_eq!(legacy, Path::new(".rasun-cache"));
    }
}
