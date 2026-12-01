//! Loading `tessik.toml` from a workspace directory.

use std::fs;
use std::io;
use std::path::Path;

use crate::config::{ConfigError, WorkspaceConfig, validate_workspace_config};

/// File name of the workspace configuration inside a workspace root.
pub const CONFIG_FILE: &str = "tessik.toml";

/// Decodes TOML source into the typed model, locating errors at their field.
///
/// Unknown fields are rejected at every level. A failure without a concrete
/// key path (a syntax error, for example) is reported against the config file
/// itself.
fn decode_workspace_config(source: &str) -> Result<WorkspaceConfig, ConfigError> {
    let deserializer = toml::de::Deserializer::new(source);
    serde_path_to_error::deserialize::<_, WorkspaceConfig>(deserializer).map_err(|error| {
        let path = error.path().to_string();
        let detail = error.into_inner().to_string().trim().to_owned();
        ConfigError::new(decode_error_field(&path, &detail), detail)
    })
}

/// Locates a decode failure, combining the serde path with a missing key.
///
/// Missing required keys are reported by serde as a `missing field` message,
/// not as a path that names the key. A missing root-level key has an empty
/// path (`""` or `"."`), so the key names the field on its own; elsewhere the
/// key is appended to the path (`setup` plus `command` becomes
/// `setup.command`). An error with neither a path nor a missing key belongs to
/// the config file itself.
fn decode_error_field(path: &str, message: &str) -> String {
    let path = if path.is_empty() || path == "." {
        None
    } else {
        Some(path)
    };

    match (path, missing_field_name(message)) {
        (Some(path), Some(name)) => format!("{path}.{name}"),
        (Some(path), None) => path.to_owned(),
        (None, Some(name)) => name.to_owned(),
        (None, None) => CONFIG_FILE.to_owned(),
    }
}

/// Returns the key named by a serde `missing field` message, if it is one.
fn missing_field_name(message: &str) -> Option<&str> {
    let marker = "missing field `";
    let start = message.find(marker)? + marker.len();
    let rest = &message[start..];
    let end = rest.find('`')?;
    Some(&rest[..end])
}

/// Loads and validates `<workspace>/tessik.toml`.
///
/// `workspace` must be an absolute path to an existing workspace directory;
/// the configuration is read from `tessik.toml` directly beneath it. The file
/// is parsed with unknown fields rejected at every level and then validated.
/// Loading never invokes a container runtime or any other process.
pub fn load_workspace_config(workspace: &Path) -> Result<WorkspaceConfig, ConfigError> {
    if !workspace.is_absolute() {
        return Err(ConfigError::new(
            "workspace",
            "workspace path must be absolute",
        ));
    }

    match fs::metadata(workspace) {
        Ok(metadata) => {
            if !metadata.is_dir() {
                return Err(ConfigError::new(
                    "workspace",
                    "workspace path is not a directory",
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(ConfigError::new(
                "workspace",
                "workspace directory does not exist",
            ));
        }
        Err(error) => {
            return Err(ConfigError::new(
                "workspace",
                format!("workspace path could not be inspected: {error}"),
            ));
        }
    }

    let config_path = workspace.join(CONFIG_FILE);
    let source = match fs::read_to_string(&config_path) {
        Ok(source) => source,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(ConfigError::new(
                CONFIG_FILE,
                "workspace config file does not exist",
            ));
        }
        Err(error) => {
            return Err(ConfigError::new(
                CONFIG_FILE,
                format!("workspace config file could not be read: {error}"),
            ));
        }
    };

    parse_workspace_config(&source)
}

/// Parses configuration from TOML source text and returns it validated.
///
/// Unknown fields are rejected at every level. This is the in-memory entry
/// point used by unit tests, so it returns the same validated configuration a
/// file load would.
pub fn parse_workspace_config(source: &str) -> Result<WorkspaceConfig, ConfigError> {
    let config = decode_workspace_config(source)?;
    validate_workspace_config(config)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;
    use crate::config::{APP_IMAGE, Health, Readiness, ServiceRole, WORKSPACE_MOUNT};

    /// A configuration that satisfies decoding and validation.
    const VALID_CONFIG: &str = r#"
app_url = "http://localhost:3000"

[setup]
command = ["npm", "ci"]
lockfiles = ["package-lock.json"]
cache_dirs = ["/workspace/node_modules", "/workspace/.next"]

[[services]]
name = "web"
role = "app"
command = ["npm", "run", "dev"]
ports = [3000]
env = { NODE_ENV = "development" }
depends_on = ["db"]
readiness = { http_path = "/" }
health = { interval_seconds = 10, http_path = "/healthz" }

[[services]]
name = "db"
role = "backing"
image = "postgres:16"
command = ["postgres", "-c", "listen_addresses=*"]
ports = [5432]
env = { POSTGRES_PASSWORD = "dev" }
readiness = { tcp_port = 5432 }
"#;

    #[test]
    fn relative_workspace_path_is_rejected() {
        let error = load_workspace_config(Path::new("relative/workspace"))
            .expect_err("relative workspace paths must be rejected");

        assert_eq!(error.field(), "workspace");
        assert_eq!(error.detail(), "workspace path must be absolute");
    }

    #[test]
    fn missing_workspace_directory_is_rejected() {
        let temp = TempDir::new().expect("temp dir");
        let missing = temp.path().join("absent");

        let error =
            load_workspace_config(&missing).expect_err("missing workspace must be rejected");

        assert_eq!(error.field(), "workspace");
        assert_eq!(error.detail(), "workspace directory does not exist");
    }

    #[test]
    fn workspace_path_that_is_a_file_is_rejected() {
        let temp = TempDir::new().expect("temp dir");
        let file = temp.path().join("not-a-directory");
        std::fs::write(&file, "not a workspace").expect("write file");

        let error = load_workspace_config(&file).expect_err("file workspace must be rejected");

        assert_eq!(error.field(), "workspace");
        assert_eq!(error.detail(), "workspace path is not a directory");
    }

    #[test]
    fn missing_config_file_is_rejected() {
        let temp = TempDir::new().expect("temp dir");

        let error =
            load_workspace_config(temp.path()).expect_err("missing config file must be rejected");

        assert_eq!(error.field(), "tessik.toml");
        assert_eq!(error.detail(), "workspace config file does not exist");
    }

    #[test]
    fn config_file_that_is_a_directory_is_rejected() {
        let temp = TempDir::new().expect("temp dir");
        std::fs::create_dir(temp.path().join(CONFIG_FILE)).expect("create config directory");

        let error =
            load_workspace_config(temp.path()).expect_err("directory config must be rejected");

        assert_eq!(error.field(), "tessik.toml");
        assert!(
            error
                .detail()
                .starts_with("workspace config file could not be read: "),
            "unexpected detail: {}",
            error.detail()
        );
    }

    #[test]
    fn malformed_toml_is_reported_against_the_config_file() {
        let error = parse_workspace_config("[setup").expect_err("malformed TOML must be rejected");

        assert_eq!(error.field(), "tessik.toml");
        assert!(!error.detail().is_empty());
    }

    #[test]
    fn unknown_top_level_field_is_rejected() {
        let source = format!("egress = \"open\"\n{VALID_CONFIG}");

        let error = parse_workspace_config(&source).expect_err("unknown field must be rejected");

        assert_eq!(error.field(), "egress");
    }

    #[test]
    fn unknown_top_level_section_is_rejected() {
        let source = format!("{VALID_CONFIG}\n[policy]\nmode = \"strict\"\n");

        let error = parse_workspace_config(&source).expect_err("unknown section must be rejected");

        assert_eq!(error.field(), "policy");
    }

    #[test]
    fn unknown_service_field_is_rejected() {
        let source = VALID_CONFIG.replace("name = \"web\"", "name = \"web\"\ngpu = true");

        let error = parse_workspace_config(&source).expect_err("unknown field must be rejected");

        assert_eq!(error.field(), "services[0].gpu");
    }

    #[test]
    fn unknown_service_role_is_rejected() {
        let source = VALID_CONFIG.replace("role = \"app\"", "role = \"sidecar\"");

        let error = parse_workspace_config(&source).expect_err("unknown role must be rejected");

        assert_eq!(error.field(), "services[0].role");
    }

    #[test]
    fn unknown_setup_field_is_rejected() {
        let source = VALID_CONFIG.replace(
            "lockfiles = [\"package-lock.json\"]",
            "lockfiles = [\"package-lock.json\"]\ngpu = 1",
        );

        let error = parse_workspace_config(&source).expect_err("unknown field must be rejected");

        assert_eq!(error.field(), "setup.gpu");
    }

    #[test]
    fn unknown_readiness_field_is_rejected() {
        let source = VALID_CONFIG.replace(
            "readiness = { http_path = \"/\" }",
            "readiness = { http_path = \"/\", gpu = 1 }",
        );

        let error = parse_workspace_config(&source).expect_err("unknown field must be rejected");

        assert_eq!(error.field(), "services[0].readiness.gpu");
    }

    #[test]
    fn unknown_health_field_is_rejected() {
        let source = VALID_CONFIG.replace(
            "health = { interval_seconds = 10, http_path = \"/healthz\" }",
            "health = { interval_seconds = 10, http_path = \"/healthz\", gpu = 1 }",
        );

        let error = parse_workspace_config(&source).expect_err("unknown field must be rejected");

        assert_eq!(error.field(), "services[0].health.gpu");
    }

    #[test]
    fn missing_setup_is_located_at_the_setup_field() {
        let source = r#"
app_url = "http://localhost:3000"

[[services]]
name = "web"
role = "app"
"#;

        let error = parse_workspace_config(source).expect_err("missing setup must be rejected");

        assert_eq!(error.field(), "setup");
    }

    #[test]
    fn missing_setup_command_is_located_at_the_setup_command_field() {
        let source = r#"
app_url = "http://localhost:3000"

[setup]
lockfiles = ["package-lock.json"]

[[services]]
name = "web"
role = "app"
"#;

        let error =
            parse_workspace_config(source).expect_err("missing setup command must be rejected");

        assert_eq!(error.field(), "setup.command");
    }

    #[test]
    fn missing_app_url_is_located_at_the_app_url_field() {
        let source = r#"
[setup]
command = ["npm", "ci"]

[[services]]
name = "web"
role = "app"
"#;

        let error = parse_workspace_config(source).expect_err("missing app_url must be rejected");

        assert_eq!(error.field(), "app_url");
    }

    #[test]
    fn missing_service_name_is_located_at_the_service_name_field() {
        let source = r#"
app_url = "http://localhost:3000"

[setup]
command = ["npm", "ci"]

[[services]]
role = "app"
"#;

        let error =
            parse_workspace_config(source).expect_err("missing service name must be rejected");

        assert_eq!(error.field(), "services[0].name");
    }

    #[test]
    fn decode_parses_the_valid_configuration() {
        let config = decode_workspace_config(VALID_CONFIG).expect("valid config decodes");

        assert_eq!(config.app_url, "http://localhost:3000");
        assert_eq!(config.setup.command, ["npm", "ci"]);
        assert_eq!(config.setup.working_dir, WORKSPACE_MOUNT);
        assert_eq!(config.setup.lockfiles, ["package-lock.json"]);
        assert_eq!(
            config.setup.cache_dirs,
            ["/workspace/node_modules", "/workspace/.next"]
        );

        assert_eq!(config.services.len(), 2);

        let web = &config.services[0];
        assert_eq!(web.name, "web");
        assert_eq!(web.role, ServiceRole::App);
        assert_eq!(web.image, None);
        assert_eq!(web.command, ["npm", "run", "dev"]);
        assert_eq!(web.ports, [3000]);
        assert_eq!(
            web.env.get("NODE_ENV").map(String::as_str),
            Some("development")
        );
        assert_eq!(web.depends_on, ["db"]);
        assert_eq!(
            web.readiness,
            Some(Readiness {
                tcp_port: None,
                http_path: Some("/".to_owned()),
                log_pattern: None,
            })
        );
        assert_eq!(
            web.health,
            Some(Health {
                interval_seconds: 10,
                http_path: Some("/healthz".to_owned()),
            })
        );

        let db = &config.services[1];
        assert_eq!(db.name, "db");
        assert_eq!(db.role, ServiceRole::Backing);
        assert_eq!(db.image.as_deref(), Some("postgres:16"));
        assert_eq!(db.command, ["postgres", "-c", "listen_addresses=*"]);
        assert_eq!(db.ports, [5432]);
        assert_eq!(
            db.env.get("POSTGRES_PASSWORD").map(String::as_str),
            Some("dev")
        );
        assert!(db.depends_on.is_empty());
        assert_eq!(
            db.readiness,
            Some(Readiness {
                tcp_port: Some(5432),
                http_path: None,
                log_pattern: None,
            })
        );
        assert_eq!(db.health, None);
    }

    #[test]
    fn loads_valid_workspace_file() {
        let temp = TempDir::new().expect("temp dir");
        std::fs::write(temp.path().join(CONFIG_FILE), VALID_CONFIG).expect("write config");

        let config = load_workspace_config(temp.path()).expect("valid workspace loads");

        // Decoding is covered by `decode_parses_the_valid_configuration`; here
        // only the defaults that validation applies are asserted.
        assert_eq!(config.services.len(), 2);
        assert_eq!(config.services[0].image.as_deref(), Some(APP_IMAGE));
        assert_eq!(config.services[1].image.as_deref(), Some("postgres:16"));
    }

    #[test]
    fn parse_workspace_config_applies_validation() {
        let source = r#"
app_url = "http://localhost:3000"

[setup]
command = ["npm", "ci"]

[[services]]
name = "web"
role = "app"
ports = [3000]

[[services]]
name = "web"
role = "backing"
image = "postgres:16"
ports = [5432]
"#;

        let error = parse_workspace_config(source).expect_err("duplicate names must be rejected");

        assert_eq!(error.field(), "services[1].name");
    }

    /// Restores `PATH` even when the owning test panics.
    struct PathGuard {
        original: Option<std::ffi::OsString>,
    }

    impl Drop for PathGuard {
        fn drop(&mut self) {
            // SAFETY: the owning test holds `ENV_LOCK` until after this drop
            // runs, so no other test mutates the environment concurrently.
            unsafe {
                match &self.original {
                    Some(path) => std::env::set_var("PATH", path),
                    None => std::env::remove_var("PATH"),
                }
            }
        }
    }

    #[test]
    fn validation_does_not_invoke_a_container_runtime() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Mutex;

        static ENV_LOCK: Mutex<()> = Mutex::new(());

        let _lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let temp = TempDir::new().expect("temp dir");
        let marker = temp.path().join("runtime-invocation.log");

        for runtime in ["podman", "docker"] {
            let script = temp.path().join(runtime);
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nexit 1\n",
                    marker.display()
                ),
            )
            .expect("write runtime stub");
            let mut permissions = std::fs::metadata(&script)
                .expect("stub metadata")
                .permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&script, permissions).expect("make stub executable");
        }

        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).expect("create workspace");
        std::fs::write(workspace.join(CONFIG_FILE), VALID_CONFIG).expect("write config");

        let original = std::env::var_os("PATH");
        let mut stubbed = std::ffi::OsString::from(temp.path());
        if let Some(path) = &original {
            stubbed.push(":");
            stubbed.push(path);
        }
        // SAFETY: `ENV_LOCK` serializes every PATH mutation in this binary.
        unsafe { std::env::set_var("PATH", &stubbed) };
        let _path = PathGuard { original };

        load_workspace_config(&workspace).expect("valid workspace loads");
        parse_workspace_config(VALID_CONFIG).expect("valid source parses");

        assert!(!marker.exists(), "validation spawned a container runtime");
    }
}
