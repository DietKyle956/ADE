//! Validation of a parsed workspace configuration.

use std::collections::BTreeMap;
use std::path::{Component, Path};

use url::{Host, Url};

use crate::config::{
    APP_IMAGE, ConfigError, ServiceConfig, ServiceRole, Setup, WORKSPACE_MOUNT, WorkspaceConfig,
};

/// Validates every workspace configuration rule and applies defaults.
///
/// The app service's image defaults to [`crate::config::APP_IMAGE`] when it is
/// unset. Every rule is checked here, before any container runtime is
/// involved, and the validated configuration is returned.
pub fn validate_workspace_config(
    mut config: WorkspaceConfig,
) -> Result<WorkspaceConfig, ConfigError> {
    validate_setup(&config.setup)?;
    validate_service_names(&config.services)?;
    let app_index = app_service_index(&config.services)?;
    validate_and_default_images(&mut config.services)?;
    validate_app_url(&config, app_index)?;
    validate_dependencies(&config.services)?;
    validate_port_or_probe(&config.services)?;
    Ok(config)
}

/// Rejects an empty setup command and setup paths that leave the workspace.
fn validate_setup(setup: &Setup) -> Result<(), ConfigError> {
    if setup.command.is_empty() {
        return Err(ConfigError::new(
            "setup.command",
            "setup command must not be empty",
        ));
    }

    if !is_inside_workspace(&setup.working_dir) {
        return Err(ConfigError::new(
            "setup.working_dir",
            "setup working directory must stay inside /workspace",
        ));
    }

    for (index, lockfile) in setup.lockfiles.iter().enumerate() {
        if !is_relative_without_escape(lockfile) {
            return Err(ConfigError::new(
                format!("setup.lockfiles[{index}]"),
                "lockfile path must stay inside the workspace",
            ));
        }
    }

    for (index, cache_dir) in setup.cache_dirs.iter().enumerate() {
        if !is_inside_workspace(cache_dir) {
            return Err(ConfigError::new(
                format!("setup.cache_dirs[{index}]"),
                "cache directory must stay inside /workspace",
            ));
        }
    }

    Ok(())
}

/// Reports whether `path` is relative and contains no escaping component.
fn is_relative_without_escape(path: &str) -> bool {
    let path = Path::new(path);
    !path.is_absolute()
        && !path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
}

/// Reports whether `path` is an absolute path inside `/workspace`.
///
/// The boundary check keeps `/workspace-other` and friends out, and a
/// [`Component::ParentDir`] anywhere rejects lexical escapes such as
/// `/workspace/../etc`.
fn is_inside_workspace(path: &str) -> bool {
    let parsed = Path::new(path);
    let prefix = format!("{WORKSPACE_MOUNT}/");
    parsed.is_absolute()
        && (path == WORKSPACE_MOUNT || path.starts_with(&prefix))
        && !parsed
            .components()
            .any(|component| matches!(component, Component::ParentDir))
}

/// Rejects blank service names and names declared more than once.
fn validate_service_names(services: &[ServiceConfig]) -> Result<(), ConfigError> {
    let mut seen = BTreeMap::new();
    for (index, service) in services.iter().enumerate() {
        if service.name.trim().is_empty() {
            return Err(ConfigError::new(
                format!("services[{index}].name"),
                "service name must not be empty",
            ));
        }
        if seen.insert(service.name.as_str(), index).is_some() {
            return Err(ConfigError::new(
                format!("services[{index}].name"),
                format!("duplicate service name `{}`", service.name),
            ));
        }
    }
    Ok(())
}

/// Returns the index of the single app-role service.
fn app_service_index(services: &[ServiceConfig]) -> Result<usize, ConfigError> {
    let mut app = None;
    for (index, service) in services.iter().enumerate() {
        if service.role != ServiceRole::App {
            continue;
        }
        if app.is_some() {
            return Err(ConfigError::new(
                format!("services[{index}].role"),
                "exactly one app-role service is allowed",
            ));
        }
        app = Some(index);
    }
    app.ok_or_else(|| {
        ConfigError::new(
            "services",
            "exactly one app-role service is required; found none",
        )
    })
}

/// Defaults the app image and requires every backing service to name one.
fn validate_and_default_images(services: &mut [ServiceConfig]) -> Result<(), ConfigError> {
    for (index, service) in services.iter_mut().enumerate() {
        match service.role {
            ServiceRole::App => match service.image.as_deref() {
                None => service.image = Some(APP_IMAGE.to_owned()),
                Some(image) if image != APP_IMAGE => {
                    return Err(ConfigError::new(
                        format!("services[{index}].image"),
                        format!("app image must be `{APP_IMAGE}`"),
                    ));
                }
                Some(_) => {}
            },
            ServiceRole::Backing => {
                if service
                    .image
                    .as_deref()
                    .is_none_or(|image| image.trim().is_empty())
                {
                    return Err(ConfigError::new(
                        format!("services[{index}].image"),
                        "backing service must declare an image",
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Checks that the app URL names a loopback or declared-service host and a
/// port declared by the app service.
fn validate_app_url(config: &WorkspaceConfig, app_index: usize) -> Result<(), ConfigError> {
    let app = &config.services[app_index];
    let url = Url::parse(&config.app_url).map_err(|_| {
        ConfigError::new("app_url", "app URL must be an absolute http or https URL")
    })?;

    if !matches!(url.scheme(), "http" | "https") {
        return Err(ConfigError::new(
            "app_url",
            "app URL scheme must be http or https",
        ));
    }

    let host = url
        .host_str()
        .ok_or_else(|| ConfigError::new("app_url", "app URL must name a host"))?;
    let is_declared_service = config.services.iter().any(|service| service.name == host);
    if !is_loopback_host(&url) && !is_declared_service {
        return Err(ConfigError::new(
            "app_url",
            format!("app URL host `{host}` is neither loopback nor a declared service"),
        ));
    }

    let port = url.port_or_known_default();
    if !matches!(port, Some(port) if app.ports.contains(&port)) {
        return Err(ConfigError::new(
            "app_url",
            "app URL port must be a port declared by the app service",
        ));
    }

    Ok(())
}

/// Reports whether the URL's host is a loopback name or address.
fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(domain)) => {
            domain.eq_ignore_ascii_case("localhost") || domain.eq_ignore_ascii_case("localhost.")
        }
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Rejects unknown dependencies and dependency cycles.
fn validate_dependencies(services: &[ServiceConfig]) -> Result<(), ConfigError> {
    let index: BTreeMap<&str, usize> = services
        .iter()
        .enumerate()
        .map(|(index, service)| (service.name.as_str(), index))
        .collect();

    for (service_index, service) in services.iter().enumerate() {
        for dependency in &service.depends_on {
            if !index.contains_key(dependency.as_str()) {
                return Err(ConfigError::new(
                    format!("services[{service_index}].depends_on"),
                    format!("unknown dependency `{dependency}`"),
                ));
            }
        }
    }

    if let Some((service_index, cycle)) = find_cycle(services, &index) {
        let path = cycle
            .iter()
            .map(|&node| services[node].name.as_str())
            .collect::<Vec<_>>()
            .join(" -> ");
        return Err(ConfigError::new(
            format!("services[{service_index}].depends_on"),
            format!("dependency cycle: {path}"),
        ));
    }

    Ok(())
}

/// Depth-first search in declaration order, returning the closing service and
/// the cycle path it closes.
fn find_cycle(
    services: &[ServiceConfig],
    index: &BTreeMap<&str, usize>,
) -> Option<(usize, Vec<usize>)> {
    let adjacency: Vec<Vec<usize>> = services
        .iter()
        .map(|service| {
            service
                .depends_on
                .iter()
                .map(|dependency| index[dependency.as_str()])
                .collect()
        })
        .collect();

    let mut visit = vec![Visit::Unvisited; services.len()];
    let mut path = Vec::new();
    for start in 0..services.len() {
        if visit[start] == Visit::Unvisited
            && let Some(cycle) = depth_first(start, &adjacency, &mut visit, &mut path)
        {
            return Some(cycle);
        }
    }
    None
}

/// Visit state of a node during cycle detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Visit {
    /// Not reached yet.
    Unvisited,
    /// On the current path.
    Active,
    /// Fully explored.
    Done,
}

/// Recursive half of [`find_cycle`].
fn depth_first(
    node: usize,
    adjacency: &[Vec<usize>],
    visit: &mut [Visit],
    path: &mut Vec<usize>,
) -> Option<(usize, Vec<usize>)> {
    visit[node] = Visit::Active;
    path.push(node);

    for &next in &adjacency[node] {
        match visit[next] {
            Visit::Unvisited => {
                if let Some(cycle) = depth_first(next, adjacency, visit, path) {
                    return Some(cycle);
                }
            }
            Visit::Active => {
                let start = path
                    .iter()
                    .position(|&member| member == next)
                    .expect("an active node is on the current path");
                let mut cycle = path[start..].to_vec();
                cycle.push(next);
                return Some((node, cycle));
            }
            Visit::Done => {}
        }
    }

    path.pop();
    visit[node] = Visit::Done;
    None
}

/// Requires every service to declare a port or a configured readiness probe.
///
/// A probe present but empty is rejected here rather than counted as one.
fn validate_port_or_probe(services: &[ServiceConfig]) -> Result<(), ConfigError> {
    for (index, service) in services.iter().enumerate() {
        if let Some(readiness) = &service.readiness
            && readiness.tcp_port.is_none()
            && readiness.http_path.is_none()
            && readiness.log_pattern.is_none()
        {
            return Err(ConfigError::new(
                format!("services[{index}].readiness"),
                "readiness probe must configure a tcp_port, http_path, or log_pattern",
            ));
        }
        if service.ports.is_empty() && service.readiness.is_none() {
            return Err(ConfigError::new(
                format!("services[{index}].ports"),
                "service must declare at least one port or a readiness probe",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::validate_workspace_config;
    use crate::config::{
        APP_IMAGE, ConfigError, Readiness, ServiceConfig, ServiceRole, Setup, WORKSPACE_MOUNT,
        WorkspaceConfig,
    };

    fn setup() -> Setup {
        Setup {
            command: vec!["npm".to_owned(), "install".to_owned()],
            working_dir: WORKSPACE_MOUNT.to_owned(),
            lockfiles: vec!["package-lock.json".to_owned()],
            cache_dirs: vec![format!("{WORKSPACE_MOUNT}/node_modules")],
        }
    }

    fn readiness(port: u16) -> Option<Readiness> {
        Some(Readiness {
            tcp_port: Some(port),
            http_path: None,
            log_pattern: None,
        })
    }

    fn app_service() -> ServiceConfig {
        ServiceConfig {
            name: "app".to_owned(),
            role: ServiceRole::App,
            image: None,
            command: vec!["npm".to_owned(), "run".to_owned(), "dev".to_owned()],
            ports: vec![3000],
            env: BTreeMap::new(),
            depends_on: vec!["db".to_owned()],
            readiness: readiness(3000),
            health: None,
        }
    }

    fn db_service() -> ServiceConfig {
        ServiceConfig {
            name: "db".to_owned(),
            role: ServiceRole::Backing,
            image: Some("postgres:16".to_owned()),
            command: Vec::new(),
            ports: vec![5432],
            env: BTreeMap::new(),
            depends_on: Vec::new(),
            readiness: readiness(5432),
            health: None,
        }
    }

    fn valid_config() -> WorkspaceConfig {
        WorkspaceConfig {
            setup: setup(),
            app_url: "http://app:3000/".to_owned(),
            services: vec![app_service(), db_service()],
        }
    }

    fn expect_error(config: WorkspaceConfig) -> ConfigError {
        validate_workspace_config(config).expect_err("config should be rejected")
    }

    #[test]
    fn valid_config_defaults_the_app_image() {
        let validated = validate_workspace_config(valid_config()).expect("valid config");
        assert_eq!(validated.services[0].image.as_deref(), Some(APP_IMAGE));
        assert_eq!(validated.services[1].image.as_deref(), Some("postgres:16"));
        assert_eq!(validated.setup, setup());
        assert_eq!(validated.app_url, "http://app:3000/");
    }

    #[test]
    fn loopback_app_url_is_accepted() {
        let mut config = valid_config();
        config.app_url = "http://localhost:3000/".to_owned();
        let validated = validate_workspace_config(config).expect("loopback host is allowed");
        assert_eq!(validated.app_url, "http://localhost:3000/");
    }

    #[test]
    fn empty_setup_command_is_rejected() {
        let mut config = valid_config();
        config.setup.command.clear();
        let err = expect_error(config);
        assert_eq!(err.field(), "setup.command");
        assert_eq!(err.detail(), "setup command must not be empty");
    }

    #[test]
    fn absolute_lockfile_is_rejected() {
        let mut config = valid_config();
        config.setup.lockfiles = vec!["/etc/passwd".to_owned()];
        let err = expect_error(config);
        assert_eq!(err.field(), "setup.lockfiles[0]");
        assert_eq!(err.detail(), "lockfile path must stay inside the workspace");
    }

    #[test]
    fn parent_dir_lockfile_is_rejected() {
        let mut config = valid_config();
        config.setup.lockfiles = vec!["../package-lock.json".to_owned()];
        let err = expect_error(config);
        assert_eq!(err.field(), "setup.lockfiles[0]");
        assert_eq!(err.detail(), "lockfile path must stay inside the workspace");
    }

    #[test]
    fn relative_cache_dir_is_rejected() {
        let mut config = valid_config();
        config.setup.cache_dirs = vec!["node_modules".to_owned()];
        let err = expect_error(config);
        assert_eq!(err.field(), "setup.cache_dirs[0]");
        assert_eq!(err.detail(), "cache directory must stay inside /workspace");
    }

    #[test]
    fn cache_dir_outside_workspace_is_rejected() {
        let mut config = valid_config();
        config.setup.cache_dirs = vec!["/workspace-other/cache".to_owned()];
        let err = expect_error(config);
        assert_eq!(err.field(), "setup.cache_dirs[0]");
        assert_eq!(err.detail(), "cache directory must stay inside /workspace");
    }

    #[test]
    fn cache_dir_with_parent_dir_is_rejected() {
        let mut config = valid_config();
        config.setup.cache_dirs = vec!["/workspace/../etc".to_owned()];
        let err = expect_error(config);
        assert_eq!(err.field(), "setup.cache_dirs[0]");
        assert_eq!(err.detail(), "cache directory must stay inside /workspace");
    }

    #[test]
    fn workspace_root_cache_dir_is_accepted() {
        let mut config = valid_config();
        config.setup.cache_dirs = vec![WORKSPACE_MOUNT.to_owned()];
        validate_workspace_config(config).expect("the workspace root is a valid cache dir");
    }

    #[test]
    fn empty_service_name_is_rejected() {
        let mut config = valid_config();
        config.services[1].name = "  ".to_owned();
        let err = expect_error(config);
        assert_eq!(err.field(), "services[1].name");
        assert_eq!(err.detail(), "service name must not be empty");
    }

    #[test]
    fn duplicate_service_name_is_rejected() {
        let mut config = valid_config();
        config.services[1].name = "app".to_owned();
        let err = expect_error(config);
        assert_eq!(err.field(), "services[1].name");
        assert_eq!(err.detail(), "duplicate service name `app`");
    }

    #[test]
    fn missing_app_service_is_rejected() {
        let mut config = valid_config();
        config.services[0].role = ServiceRole::Backing;
        config.services[0].image = Some("node:22".to_owned());
        config.services[0].depends_on.clear();
        let err = expect_error(config);
        assert_eq!(err.field(), "services");
        assert_eq!(
            err.detail(),
            "exactly one app-role service is required; found none"
        );
    }

    #[test]
    fn second_app_service_is_rejected() {
        let mut config = valid_config();
        config.services[1].role = ServiceRole::App;
        let err = expect_error(config);
        assert_eq!(err.field(), "services[1].role");
        assert_eq!(err.detail(), "exactly one app-role service is allowed");
    }

    #[test]
    fn wrong_app_image_is_rejected() {
        let mut config = valid_config();
        config.services[0].image = Some("node:20".to_owned());
        let err = expect_error(config);
        assert_eq!(err.field(), "services[0].image");
        assert_eq!(err.detail(), format!("app image must be `{APP_IMAGE}`"));
    }

    #[test]
    fn backing_service_without_image_is_rejected() {
        let mut config = valid_config();
        config.services[1].image = None;
        let err = expect_error(config);
        assert_eq!(err.field(), "services[1].image");
        assert_eq!(err.detail(), "backing service must declare an image");
    }

    #[test]
    fn backing_service_with_empty_image_is_rejected() {
        let mut config = valid_config();
        config.services[1].image = Some(String::new());
        let err = expect_error(config);
        assert_eq!(err.field(), "services[1].image");
        assert_eq!(err.detail(), "backing service must declare an image");
    }

    #[test]
    fn unparsable_app_url_is_rejected() {
        let mut config = valid_config();
        config.app_url = "not a url".to_owned();
        let err = expect_error(config);
        assert_eq!(err.field(), "app_url");
        assert_eq!(
            err.detail(),
            "app URL must be an absolute http or https URL"
        );
    }

    #[test]
    fn non_http_app_url_scheme_is_rejected() {
        let mut config = valid_config();
        config.app_url = "ftp://app:3000/".to_owned();
        let err = expect_error(config);
        assert_eq!(err.field(), "app_url");
        assert_eq!(err.detail(), "app URL scheme must be http or https");
    }

    #[test]
    fn undeclared_app_url_host_is_rejected() {
        let mut config = valid_config();
        config.app_url = "http://example.com:3000/".to_owned();
        let err = expect_error(config);
        assert_eq!(err.field(), "app_url");
        assert_eq!(
            err.detail(),
            "app URL host `example.com` is neither loopback nor a declared service"
        );
    }

    #[test]
    fn undeclared_app_url_port_is_rejected() {
        let mut config = valid_config();
        config.app_url = "http://app:4000/".to_owned();
        let err = expect_error(config);
        assert_eq!(err.field(), "app_url");
        assert_eq!(
            err.detail(),
            "app URL port must be a port declared by the app service"
        );
    }

    #[test]
    fn unknown_dependency_is_rejected() {
        let mut config = valid_config();
        config.services[1].depends_on = vec!["cache".to_owned()];
        let err = expect_error(config);
        assert_eq!(err.field(), "services[1].depends_on");
        assert_eq!(err.detail(), "unknown dependency `cache`");
    }

    #[test]
    fn dependency_cycle_is_rejected() {
        let mut config = valid_config();
        config.services[0].depends_on = vec!["db".to_owned()];
        config.services[1].depends_on = vec!["app".to_owned()];
        let err = expect_error(config);
        assert_eq!(err.field(), "services[1].depends_on");
        assert_eq!(err.detail(), "dependency cycle: app -> db -> app");
    }

    #[test]
    fn service_without_ports_or_readiness_is_rejected() {
        let mut config = valid_config();
        config.services[1].ports.clear();
        config.services[1].readiness = None;
        let err = expect_error(config);
        assert_eq!(err.field(), "services[1].ports");
        assert_eq!(
            err.detail(),
            "service must declare at least one port or a readiness probe"
        );
    }

    #[test]
    fn readiness_without_ports_is_allowed() {
        let mut config = valid_config();
        config.services[1].ports.clear();
        let validated =
            validate_workspace_config(config).expect("a readiness probe satisfies the rule");
        assert!(validated.services[1].ports.is_empty());
    }

    #[test]
    fn port_zero_and_duplicate_ports_are_allowed() {
        let mut config = valid_config();
        config.services[0].ports = vec![3000, 3000, 0];
        let validated =
            validate_workspace_config(config).expect("port 0 and duplicates are not rejected");
        assert_eq!(validated.services[0].ports, vec![3000, 3000, 0]);
    }

    #[test]
    fn backing_service_with_whitespace_image_is_rejected() {
        let mut config = valid_config();
        config.services[1].image = Some("   ".to_owned());
        let err = expect_error(config);
        assert_eq!(err.field(), "services[1].image");
        assert_eq!(err.detail(), "backing service must declare an image");
    }

    #[test]
    fn empty_readiness_with_ports_is_rejected() {
        let mut config = valid_config();
        config.services[1].readiness = Some(Readiness {
            tcp_port: None,
            http_path: None,
            log_pattern: None,
        });
        let err = expect_error(config);
        assert_eq!(err.field(), "services[1].readiness");
        assert_eq!(
            err.detail(),
            "readiness probe must configure a tcp_port, http_path, or log_pattern"
        );
    }

    #[test]
    fn empty_readiness_without_ports_is_rejected_at_readiness() {
        let mut config = valid_config();
        config.services = vec![db_service(), app_service()];
        config.services[0].ports.clear();
        config.services[0].readiness = Some(Readiness {
            tcp_port: None,
            http_path: None,
            log_pattern: None,
        });
        let err = expect_error(config);
        assert_eq!(err.field(), "services[0].readiness");
        assert_eq!(
            err.detail(),
            "readiness probe must configure a tcp_port, http_path, or log_pattern"
        );
    }

    #[test]
    fn log_pattern_readiness_without_ports_is_accepted() {
        let mut config = valid_config();
        config.services[1].ports.clear();
        config.services[1].readiness = Some(Readiness {
            tcp_port: None,
            http_path: None,
            log_pattern: Some("listening".to_owned()),
        });
        let validated =
            validate_workspace_config(config).expect("a configured probe satisfies the rule");
        assert!(validated.services[1].ports.is_empty());
        assert_eq!(
            validated.services[1]
                .readiness
                .as_ref()
                .and_then(|readiness| readiness.log_pattern.as_deref()),
            Some("listening")
        );
    }

    #[test]
    fn relative_working_dir_is_rejected() {
        let mut config = valid_config();
        config.setup.working_dir = "app".to_owned();
        let err = expect_error(config);
        assert_eq!(err.field(), "setup.working_dir");
        assert_eq!(
            err.detail(),
            "setup working directory must stay inside /workspace"
        );
    }

    #[test]
    fn escaping_working_dir_is_rejected() {
        let mut config = valid_config();
        config.setup.working_dir = "/workspace/../etc".to_owned();
        let err = expect_error(config);
        assert_eq!(err.field(), "setup.working_dir");
        assert_eq!(
            err.detail(),
            "setup working directory must stay inside /workspace"
        );

        let mut config = valid_config();
        config.setup.working_dir = "/tmp".to_owned();
        let err = expect_error(config);
        assert_eq!(err.field(), "setup.working_dir");
        assert_eq!(
            err.detail(),
            "setup working directory must stay inside /workspace"
        );
    }

    #[test]
    fn workspace_working_dirs_are_accepted() {
        let mut config = valid_config();
        config.setup.working_dir = WORKSPACE_MOUNT.to_owned();
        validate_workspace_config(config).expect("the workspace root is a valid working dir");

        let mut config = valid_config();
        config.setup.working_dir = format!("{WORKSPACE_MOUNT}/app");
        let validated =
            validate_workspace_config(config).expect("a workspace subdirectory is valid");
        assert_eq!(validated.setup.working_dir, "/workspace/app");
    }

    #[test]
    fn alternate_loopback_app_urls_are_accepted() {
        let mut config = valid_config();
        config.app_url = "http://127.0.0.2:3000/".to_owned();
        validate_workspace_config(config).expect("127.0.0.2 is loopback");

        let mut config = valid_config();
        config.app_url = "http://[::1]:3000/".to_owned();
        validate_workspace_config(config).expect("::1 is loopback");
    }

    #[test]
    fn declared_service_name_app_url_host_is_accepted() {
        let mut config = valid_config();
        config.app_url = "http://web:3000/".to_owned();
        config.services.push(ServiceConfig {
            name: "web".to_owned(),
            role: ServiceRole::Backing,
            image: Some("nginx:1.27".to_owned()),
            command: Vec::new(),
            ports: vec![8080],
            env: BTreeMap::new(),
            depends_on: Vec::new(),
            readiness: readiness(8080),
            health: None,
        });
        let validated =
            validate_workspace_config(config).expect("a declared service host is allowed");
        assert_eq!(validated.app_url, "http://web:3000/");
    }

    #[test]
    fn first_failure_empty_command_wins_over_duplicate_names() {
        let mut config = valid_config();
        config.setup.command.clear();
        config.services[1].name = "app".to_owned();
        let err = expect_error(config);
        assert_eq!(err.field(), "setup.command");
    }

    #[test]
    fn first_failure_service_name_wins_over_app_url() {
        let mut config = valid_config();
        config.services[0].name = String::new();
        config.app_url = "https://nope".to_owned();
        let err = expect_error(config);
        assert_eq!(err.field(), "services[0].name");
    }
}
