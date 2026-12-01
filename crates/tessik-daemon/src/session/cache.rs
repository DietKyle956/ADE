//! Setup-cache identity.
//!
//! Provisioning runs a Workspace's setup command once and reuses its result
//! until the inputs that shape it change. This module derives the key those
//! inputs hash to, names the volumes that carry the result across Sessions, and
//! tracks a marker recording that setup completed for the current key.

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::config::{APP_IMAGE, ConfigError, ServiceConfig, ServiceRole, WorkspaceConfig};
use crate::runtime::{Runtime, RuntimeError};

/// Container label carrying the setup cache key.
pub const CACHE_KEY_LABEL: &str = "dev.tessik.cache-key";

/// Tag identifying the key format, hashed before every input.
const KEY_VERSION: &[u8] = b"tessik.setup-cache.v1";

/// Stand-in for the bytes of a declared lockfile the workspace does not have.
///
/// A real lockfile could only collide with this sentinel by containing these
/// exact NUL-delimited bytes, which no lockfile format produces in practice.
const MISSING_LOCKFILE: &[u8] = b"\0tessik:lockfile-missing\0";

/// One cache volume and the container path it backs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CacheVolume {
    /// Runtime volume name.
    pub(crate) name: String,
    /// Absolute container path the volume mounts at.
    pub(crate) target: String,
}

/// The identity of a Workspace's setup result.
#[derive(Debug)]
pub(crate) struct SetupCache {
    /// Lowercase hex digest of every input that shapes setup.
    key: String,
    /// Canonical workspace path.
    workspace: String,
    /// Cache volumes carrying setup state across Sessions.
    volumes: Vec<CacheVolume>,
    /// File recording that setup completed for the derived key.
    marker: PathBuf,
}

impl SetupCache {
    /// Resolves the workspace, reads every declared lockfile, and derives the key.
    ///
    /// Fails on field `workspace` when the path cannot be canonicalized, and on
    /// `setup.lockfiles[i]` when a lockfile exists but cannot be read. A
    /// lockfile that does not exist still contributes a distinct marker to the
    /// key.
    pub(crate) fn new(
        workspace: &str,
        config: &WorkspaceConfig,
        data_dir: &Path,
    ) -> Result<Self, ConfigError> {
        let canonical = fs::canonicalize(workspace).map_err(|error| {
            ConfigError::new(
                "workspace",
                format!("cannot resolve workspace `{workspace}`: {error}"),
            )
        })?;
        let workspace = canonical.to_string_lossy().into_owned();

        let mut hasher = Sha256::new();
        feed(&mut hasher, KEY_VERSION);
        feed(&mut hasher, workspace.as_bytes());
        feed(&mut hasher, app_image(config).as_bytes());
        for argument in &config.setup.command {
            feed(&mut hasher, argument.as_bytes());
        }
        feed(&mut hasher, config.setup.working_dir.as_bytes());
        for (index, lockfile) in config.setup.lockfiles.iter().enumerate() {
            let path = canonical.join(lockfile);
            let contents = match fs::read(&path) {
                Ok(contents) => contents,
                Err(error) if error.kind() == io::ErrorKind::NotFound => MISSING_LOCKFILE.to_vec(),
                Err(error) => {
                    return Err(ConfigError::new(
                        format!("setup.lockfiles[{index}]"),
                        format!("cannot read lockfile `{lockfile}`: {error}"),
                    ));
                }
            };
            feed(&mut hasher, lockfile.as_bytes());
            feed(&mut hasher, &contents);
        }

        let key = hex(&hasher.finalize());
        let volumes = config
            .setup
            .cache_dirs
            .iter()
            .enumerate()
            .map(|(index, cache_dir)| CacheVolume {
                name: format!("tessik-cache-{key}-{index}-{}", slug(cache_dir)),
                target: cache_dir.clone(),
            })
            .collect();
        let marker = data_dir.join("setup-cache").join(format!("{key}.complete"));

        Ok(Self {
            key,
            workspace,
            volumes,
            marker,
        })
    }

    /// Returns the derived key.
    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    /// Returns the canonical workspace path.
    pub(crate) fn workspace(&self) -> &str {
        &self.workspace
    }

    /// Returns the cache volumes in declaration order.
    pub(crate) fn volumes(&self) -> &[CacheVolume] {
        &self.volumes
    }

    /// Reports whether setup already completed for this key.
    pub(crate) fn has_marker(&self) -> bool {
        self.marker.is_file()
    }

    /// Records that setup completed for this key.
    pub(crate) fn record_complete(&self) -> io::Result<()> {
        if let Some(parent) = self.marker.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&self.marker, b"")
    }

    /// Reports whether a later Session can trust this setup result.
    ///
    /// A missing marker is a miss. A marker only counts when every cache
    /// volume still exists: a volume can disappear between Sessions (a manual
    /// `volume rm`, a pruned host), and trusting a marker whose result is gone
    /// would make the app run against an empty cache. When a volume is
    /// missing the marker is removed, so a failed rerun can never leave a
    /// marker a later Session trusts; a failure to remove it fails the call,
    /// because a marker left behind could otherwise be trusted against a
    /// cache volume that no longer holds the setup result.
    pub(crate) async fn completion_intact(
        &self,
        runtime: &Runtime,
    ) -> Result<bool, RuntimeError> {
        if !self.has_marker() {
            return Ok(false);
        }
        for volume in &self.volumes {
            if !runtime.volume_exists(&volume.name).await? {
                self.invalidate()
                    .map_err(|error| RuntimeError::io("cache invalidate", error))?;
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Removes the completion marker; a missing marker is not an error.
    pub(crate) fn invalidate(&self) -> io::Result<()> {
        match fs::remove_file(&self.marker) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// Turns a cache directory into a volume-name-safe slug.
///
/// The final path component is lowercased; anything outside ASCII
/// alphanumerics and underscores becomes a dash, and leading or trailing
/// dashes are trimmed. The cache index keeps names unique regardless.
fn slug(cache_dir: &str) -> String {
    let component = Path::new(cache_dir)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("cache");
    let mut slug = String::with_capacity(component.len());
    for character in component.chars() {
        let mapped = if character.is_ascii_alphanumeric() || character == '_' {
            character.to_ascii_lowercase()
        } else {
            '-'
        };
        if mapped == '-' && slug.ends_with('-') {
            continue;
        }
        slug.push(mapped);
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        "cache".to_owned()
    } else {
        slug.to_owned()
    }
}

/// Returns the image a Service runs, defaulting to [`APP_IMAGE`].
pub(crate) fn service_image(service: &ServiceConfig) -> String {
    service
        .image
        .clone()
        .unwrap_or_else(|| APP_IMAGE.to_owned())
}

/// Returns the image the app Service runs.
fn app_image(config: &WorkspaceConfig) -> String {
    config
        .services
        .iter()
        .find(|service| service.role == ServiceRole::App)
        .map(service_image)
        .unwrap_or_else(|| APP_IMAGE.to_owned())
}

/// Feeds one length-prefixed segment to the key hash.
fn feed(hasher: &mut Sha256, segment: &[u8]) {
    hasher.update((segment.len() as u64).to_le_bytes());
    hasher.update(segment);
}

/// Renders a digest as lowercase hex.
fn hex(digest: &[u8]) -> String {
    let mut rendered = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(&mut rendered, "{byte:02x}").expect("writing to a String cannot fail");
    }
    rendered
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};

    use tempfile::TempDir;

    use super::SetupCache;
    use crate::config::{ServiceConfig, ServiceRole, Setup, WorkspaceConfig};

    /// A valid configuration: one app Service and one lockfile.
    fn config() -> WorkspaceConfig {
        WorkspaceConfig {
            setup: Setup {
                command: vec!["npm".to_owned(), "install".to_owned()],
                working_dir: "/workspace".to_owned(),
                lockfiles: vec!["package-lock.json".to_owned()],
                cache_dirs: vec!["/workspace/node_modules".to_owned()],
            },
            app_url: "http://127.0.0.1:3000".to_owned(),
            services: vec![ServiceConfig {
                name: "web".to_owned(),
                role: ServiceRole::App,
                image: None,
                command: vec!["npm".to_owned(), "run".to_owned(), "dev".to_owned()],
                ports: vec![3000],
                env: BTreeMap::new(),
                depends_on: Vec::new(),
                readiness: None,
                health: None,
            }],
        }
    }

    /// Returns a temporary directory's path as a UTF-8 string.
    fn path_str(path: &Path) -> String {
        path.to_str().expect("temporary path is UTF-8").to_owned()
    }

    /// Writes `contents` to `workspace`'s `name`.
    fn write(workspace: &TempDir, name: &str, contents: &str) -> PathBuf {
        let path = workspace.path().join(name);
        fs::write(&path, contents).expect("write file");
        path
    }

    #[test]
    fn identical_inputs_produce_the_same_key() {
        let workspace = TempDir::new().expect("workspace");
        let data = TempDir::new().expect("data");
        write(&workspace, "package-lock.json", "lock-v1");
        let config = config();
        let workspace_path = path_str(workspace.path());

        let first = SetupCache::new(&workspace_path, &config, data.path()).expect("first");
        let second = SetupCache::new(&workspace_path, &config, data.path()).expect("second");

        assert_eq!(first.key(), second.key());
        assert_eq!(first.workspace(), second.workspace());
        let canonical = fs::canonicalize(workspace.path()).expect("canonicalize");
        assert_eq!(first.workspace(), canonical.to_str().expect("UTF-8"));
    }

    #[test]
    fn lockfile_content_changes_the_key() {
        let workspace = TempDir::new().expect("workspace");
        let data = TempDir::new().expect("data");
        let config = config();
        let workspace_path = path_str(workspace.path());
        let lockfile = write(&workspace, "package-lock.json", "lock-v1");

        let before = SetupCache::new(&workspace_path, &config, data.path()).expect("before");
        fs::write(&lockfile, "lock-v2").expect("rewrite lockfile");
        let after = SetupCache::new(&workspace_path, &config, data.path()).expect("after");

        assert_ne!(before.key(), after.key());
    }

    #[test]
    fn missing_lockfile_is_part_of_the_key() {
        let workspace = TempDir::new().expect("workspace");
        let data = TempDir::new().expect("data");
        let config = config();
        let workspace_path = path_str(workspace.path());

        let missing = SetupCache::new(&workspace_path, &config, data.path()).expect("missing");

        let lockfile = write(&workspace, "package-lock.json", "lock-v1");
        let present = SetupCache::new(&workspace_path, &config, data.path()).expect("present");
        assert_ne!(missing.key(), present.key());

        fs::remove_file(&lockfile).expect("remove lockfile");
        let missing_again =
            SetupCache::new(&workspace_path, &config, data.path()).expect("missing again");
        assert_eq!(missing.key(), missing_again.key());
    }

    #[test]
    fn setup_command_working_dir_and_image_change_the_key() {
        let workspace = TempDir::new().expect("workspace");
        let data = TempDir::new().expect("data");
        write(&workspace, "package-lock.json", "lock-v1");
        let workspace_path = path_str(workspace.path());

        let baseline = SetupCache::new(&workspace_path, &config(), data.path()).expect("baseline");

        let mut command = config();
        command.setup.command.push("--no-audit".to_owned());
        let command_key = SetupCache::new(&workspace_path, &command, data.path()).expect("command");

        let mut working_dir = config();
        working_dir.setup.working_dir = "/workspace/app".to_owned();
        let working_dir_key =
            SetupCache::new(&workspace_path, &working_dir, data.path()).expect("working dir");

        let mut image = config();
        image.services[0].image = Some("docker.io/library/node:20".to_owned());
        let image_key = SetupCache::new(&workspace_path, &image, data.path()).expect("image");

        assert_ne!(baseline.key(), command_key.key());
        assert_ne!(baseline.key(), working_dir_key.key());
        assert_ne!(baseline.key(), image_key.key());
    }

    #[test]
    fn unrelated_file_changes_do_not_change_the_key() {
        let workspace = TempDir::new().expect("workspace");
        let data = TempDir::new().expect("data");
        write(&workspace, "package-lock.json", "lock-v1");
        let other = write(&workspace, "index.js", "v1");
        let workspace_path = path_str(workspace.path());
        let config = config();

        let before = SetupCache::new(&workspace_path, &config, data.path()).expect("before");
        fs::write(&other, "v2").expect("rewrite other file");
        let after = SetupCache::new(&workspace_path, &config, data.path()).expect("after");

        assert_eq!(before.key(), after.key());
    }

    #[test]
    fn different_workspace_directories_have_different_keys() {
        let first_workspace = TempDir::new().expect("first workspace");
        let second_workspace = TempDir::new().expect("second workspace");
        let data = TempDir::new().expect("data");
        write(&first_workspace, "package-lock.json", "lock-v1");
        write(&second_workspace, "package-lock.json", "lock-v1");
        let config = config();

        let first = SetupCache::new(&path_str(first_workspace.path()), &config, data.path())
            .expect("first");
        let second = SetupCache::new(&path_str(second_workspace.path()), &config, data.path())
            .expect("second");

        assert_ne!(first.key(), second.key());
    }

    #[test]
    fn volumes_describe_each_cache_directory() {
        let workspace = TempDir::new().expect("workspace");
        let data = TempDir::new().expect("data");
        write(&workspace, "package-lock.json", "lock-v1");
        let mut config = config();
        config.setup.cache_dirs = vec![
            "/workspace/node_modules".to_owned(),
            "/workspace/.next".to_owned(),
        ];

        let cache =
            SetupCache::new(&path_str(workspace.path()), &config, data.path()).expect("cache");
        let volumes = cache.volumes();

        assert_eq!(volumes.len(), 2);
        for (volume, target) in volumes
            .iter()
            .zip(["/workspace/node_modules", "/workspace/.next"])
        {
            assert_eq!(volume.target, target);
            assert!(volume.name.starts_with("tessik-cache-"));
            assert!(volume.name.contains(cache.key()));
        }
        assert!(volumes[0].name.ends_with("-0-node_modules"));
        assert!(volumes[1].name.ends_with("-1-next"));
        assert_ne!(volumes[0].name, volumes[1].name);
    }

    #[test]
    fn marker_tracks_completion_for_the_current_key() {
        let workspace = TempDir::new().expect("workspace");
        let data = TempDir::new().expect("data");
        let lockfile = write(&workspace, "package-lock.json", "lock-v1");
        let workspace_path = path_str(workspace.path());
        let config = config();

        let cache = SetupCache::new(&workspace_path, &config, data.path()).expect("cache");
        assert!(!cache.has_marker());

        cache.record_complete().expect("record completion");
        assert!(cache.has_marker());
        assert!(data.path().join("setup-cache").is_dir());

        let reopened = SetupCache::new(&workspace_path, &config, data.path()).expect("reopened");
        assert!(reopened.has_marker());

        fs::write(&lockfile, "lock-v2").expect("rewrite lockfile");
        let changed = SetupCache::new(&workspace_path, &config, data.path()).expect("changed");
        assert_ne!(changed.key(), cache.key());
        assert!(!changed.has_marker());
        assert!(
            data.path()
                .join("setup-cache")
                .join(format!("{}.complete", cache.key()))
                .is_file()
        );

        cache.invalidate().expect("invalidate");
        assert!(!cache.has_marker());
        changed.invalidate().expect("invalidate a missing marker");
    }

    #[test]
    fn missing_workspace_is_a_config_error() {
        let data = TempDir::new().expect("data");
        let root = TempDir::new().expect("root");
        let missing_path = path_str(&root.path().join("absent"));

        let error = SetupCache::new(&missing_path, &config(), data.path())
            .expect_err("missing workspace fails");

        assert_eq!(error.field(), "workspace");
    }

    #[test]
    fn unreadable_lockfile_is_a_config_error() {
        let workspace = TempDir::new().expect("workspace");
        let data = TempDir::new().expect("data");
        fs::create_dir(workspace.path().join("package-lock.json")).expect("directory");

        let error = SetupCache::new(&path_str(workspace.path()), &config(), data.path())
            .expect_err("unreadable lockfile fails");

        assert_eq!(error.field(), "setup.lockfiles[0]");
    }
}
