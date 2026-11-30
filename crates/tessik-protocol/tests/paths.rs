//! Paths resolution behavior: the filesystem contract the daemon, CLI, and
//! testkit all build on.
//!
//! Expected values are literal paths worked out from the documented layout,
//! not recomputed with the helpers under test.

use std::path::{Path, PathBuf};

use tessik_protocol::paths::{PathError, PathInputs, resolve, resolve_data_dir, resolve_socket};

/// Inputs that populate every source, so precedence is unambiguous.
fn all_sources() -> PathInputs {
    PathInputs {
        socket_env: Some(PathBuf::from("/env/socket.sock")),
        data_dir_env: Some(PathBuf::from("/env/data")),
        xdg_runtime_dir: Some(PathBuf::from("/run/user/1000")),
        xdg_data_home: Some(PathBuf::from("/xdg/data")),
        home: Some(PathBuf::from("/home/ada")),
        temp_dir: Some(PathBuf::from("/tmp")),
        uid: Some(1000),
    }
}

fn assert_relative<T: std::fmt::Debug>(
    result: Result<T, PathError>,
    source: &'static str,
    path: &str,
) {
    match result {
        Err(PathError::Relative {
            source: actual_source,
            path: actual_path,
        }) => {
            assert_eq!(actual_source, source);
            assert_eq!(actual_path, PathBuf::from(path));
        }
        other => panic!("expected PathError::Relative for {source}, got {other:?}"),
    }
}

#[test]
fn flags_take_precedence_over_environment_and_xdg() {
    let inputs = all_sources();

    let socket = resolve_socket(Some(Path::new("/flag/socket.sock")), &inputs).unwrap();
    assert_eq!(socket.socket, PathBuf::from("/flag/socket.sock"));
    assert_eq!(socket.runtime_dir, PathBuf::from("/flag"));
    assert!(!socket.owns_runtime_dir);

    let data = resolve_data_dir(Some(Path::new("/flag/data")), &inputs).unwrap();
    assert_eq!(data.data_dir, PathBuf::from("/flag/data"));
    assert!(!data.owns_data_dir);
}

#[test]
fn environment_takes_precedence_over_xdg_defaults() {
    let inputs = all_sources();

    let socket = resolve_socket(None, &inputs).unwrap();
    assert_eq!(socket.socket, PathBuf::from("/env/socket.sock"));
    assert_eq!(socket.runtime_dir, PathBuf::from("/env"));
    assert!(!socket.owns_runtime_dir);

    let data = resolve_data_dir(None, &inputs).unwrap();
    assert_eq!(data.data_dir, PathBuf::from("/env/data"));
    assert!(!data.owns_data_dir);
}

#[test]
fn xdg_defaults_resolve_to_owned_directories() {
    let inputs = PathInputs {
        xdg_runtime_dir: Some(PathBuf::from("/run/user/1000")),
        xdg_data_home: Some(PathBuf::from("/home/ada/.local/share")),
        ..PathInputs::default()
    };

    let resolved = resolve(None, None, &inputs).unwrap();
    assert_eq!(
        resolved.socket,
        PathBuf::from("/run/user/1000/tessik/tessikd.sock")
    );
    assert_eq!(resolved.runtime_dir, PathBuf::from("/run/user/1000/tessik"));
    assert_eq!(
        resolved.data_dir,
        PathBuf::from("/home/ada/.local/share/tessik")
    );
    assert!(resolved.owns_runtime_dir);
    assert!(resolved.owns_data_dir);
}

#[test]
fn unset_xdg_variables_fall_back_to_temp_and_home() {
    let inputs = PathInputs {
        home: Some(PathBuf::from("/home/ada")),
        temp_dir: Some(PathBuf::from("/tmp")),
        uid: Some(1000),
        ..PathInputs::default()
    };

    let socket = resolve_socket(None, &inputs).unwrap();
    assert_eq!(
        socket.socket,
        PathBuf::from("/tmp/tessik-1000/tessikd.sock")
    );
    assert_eq!(socket.runtime_dir, PathBuf::from("/tmp/tessik-1000"));
    assert!(socket.owns_runtime_dir);

    let data = resolve_data_dir(None, &inputs).unwrap();
    assert_eq!(
        data.data_dir,
        PathBuf::from("/home/ada/.local/share/tessik")
    );
    assert!(data.owns_data_dir);
}

#[test]
fn flag_only_paths_are_not_owned_and_use_the_socket_parent() {
    let inputs = PathInputs::default();

    let socket = resolve_socket(Some(Path::new("/opt/tessik/run/daemon.sock")), &inputs).unwrap();
    assert_eq!(socket.socket, PathBuf::from("/opt/tessik/run/daemon.sock"));
    assert_eq!(socket.runtime_dir, PathBuf::from("/opt/tessik/run"));
    assert!(!socket.owns_runtime_dir);

    let data = resolve_data_dir(Some(Path::new("/opt/tessik/data")), &inputs).unwrap();
    assert_eq!(data.data_dir, PathBuf::from("/opt/tessik/data"));
    assert!(!data.owns_data_dir);
}

#[test]
fn env_only_paths_are_not_owned_and_use_the_socket_parent() {
    let inputs = PathInputs {
        socket_env: Some(PathBuf::from("/run/user/1000/tessik/custom.sock")),
        data_dir_env: Some(PathBuf::from("/srv/tessik")),
        ..PathInputs::default()
    };

    let socket = resolve_socket(None, &inputs).unwrap();
    assert_eq!(
        socket.socket,
        PathBuf::from("/run/user/1000/tessik/custom.sock")
    );
    assert_eq!(socket.runtime_dir, PathBuf::from("/run/user/1000/tessik"));
    assert!(!socket.owns_runtime_dir);

    let data = resolve_data_dir(None, &inputs).unwrap();
    assert_eq!(data.data_dir, PathBuf::from("/srv/tessik"));
    assert!(!data.owns_data_dir);
}

#[test]
fn relative_inputs_are_rejected_naming_their_source() {
    let defaults = PathInputs::default();

    assert_relative(
        resolve_socket(Some(Path::new("run/tessikd.sock")), &defaults),
        "--socket",
        "run/tessikd.sock",
    );
    assert_relative(
        resolve_data_dir(Some(Path::new("data")), &defaults),
        "--data-dir",
        "data",
    );

    let socket_env = PathInputs {
        socket_env: Some(PathBuf::from("tessikd.sock")),
        ..PathInputs::default()
    };
    assert_relative(
        resolve_socket(None, &socket_env),
        "TESSIK_SOCKET",
        "tessikd.sock",
    );

    let data_env = PathInputs {
        data_dir_env: Some(PathBuf::from("data")),
        ..PathInputs::default()
    };
    assert_relative(resolve_data_dir(None, &data_env), "TESSIK_DATA_DIR", "data");

    let runtime = PathInputs {
        xdg_runtime_dir: Some(PathBuf::from("run/user/1000")),
        ..PathInputs::default()
    };
    assert_relative(
        resolve_socket(None, &runtime),
        "XDG_RUNTIME_DIR",
        "run/user/1000",
    );

    let data_home = PathInputs {
        xdg_data_home: Some(PathBuf::from("share")),
        ..PathInputs::default()
    };
    assert_relative(resolve_data_dir(None, &data_home), "XDG_DATA_HOME", "share");
}

#[test]
fn relative_home_is_rejected() {
    let inputs = PathInputs {
        home: Some(PathBuf::from("home/ada")),
        ..PathInputs::default()
    };

    assert_relative(resolve_data_dir(None, &inputs), "HOME", "home/ada");
}

#[test]
fn relative_temp_dir_is_rejected() {
    let inputs = PathInputs {
        temp_dir: Some(PathBuf::from("tmp")),
        uid: Some(1000),
        ..PathInputs::default()
    };

    assert_relative(resolve_socket(None, &inputs), "TMPDIR", "tmp");
}

#[test]
fn missing_runtime_sources_are_reported() {
    let error = resolve_socket(None, &PathInputs::default()).unwrap_err();
    assert!(matches!(error, PathError::MissingRuntimeDir));

    let no_uid = PathInputs {
        temp_dir: Some(PathBuf::from("/tmp")),
        ..PathInputs::default()
    };
    let error = resolve_socket(None, &no_uid).unwrap_err();
    assert!(matches!(error, PathError::UserId(_)));
}

#[test]
fn socket_resolution_is_independent_of_data_sources() {
    let inputs = PathInputs {
        xdg_runtime_dir: Some(PathBuf::from("/run/user/1000")),
        ..PathInputs::default()
    };

    let socket = resolve_socket(None, &inputs).unwrap();
    assert_eq!(
        socket.socket,
        PathBuf::from("/run/user/1000/tessik/tessikd.sock")
    );

    let error = resolve(None, None, &inputs).unwrap_err();
    assert!(matches!(error, PathError::MissingDataDir));
}

#[test]
fn data_resolution_requires_a_data_source() {
    let inputs = PathInputs {
        xdg_runtime_dir: Some(PathBuf::from("/run/user/1000")),
        ..PathInputs::default()
    };

    let error = resolve_data_dir(None, &inputs).unwrap_err();
    assert!(matches!(error, PathError::MissingDataDir));

    let error = resolve(None, None, &inputs).unwrap_err();
    assert!(matches!(error, PathError::MissingDataDir));
}
