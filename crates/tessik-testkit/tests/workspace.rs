//! Behavioral tests for temporary Workspace trees.

use std::io;
use std::path::PathBuf;

use tessik_testkit::{TestkitError, Workspace};

fn io_error(error: TestkitError) -> io::Error {
    match error {
        TestkitError::Io(source) => source,
        other => panic!("expected TestkitError::Io, got {other:?}"),
    }
}

#[test]
fn writes_nested_files_under_the_root() {
    let workspace = Workspace::new().expect("create workspace");
    let contents = "fn main() {\n    println!(\"tessik\");\n}\n";

    let written = workspace
        .write("src/app/main.rs", contents)
        .expect("write nested file");

    assert!(written.exists(), "the returned path must exist on disk");
    assert!(workspace.exists("src/app/main.rs"));
    assert_eq!(
        workspace.read("src/app/main.rs").expect("read back"),
        contents
    );
}

#[test]
fn dropping_the_workspace_removes_its_root() {
    let root: PathBuf = {
        let workspace = Workspace::new().expect("create workspace");
        workspace.write("kept.txt", "data").expect("write");
        let root = workspace.path().to_path_buf();
        assert!(root.is_dir());
        root
    };

    assert!(!root.exists(), "the temp root must be gone after drop");
}

#[test]
fn missing_files_are_absent_and_reads_fail() {
    let workspace = Workspace::new().expect("create workspace");

    assert!(!workspace.exists("missing.txt"));

    let error = io_error(workspace.read("missing.txt").expect_err("read must fail"));
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
}

#[test]
fn rejects_relative_paths_that_climb_above_the_root() {
    let workspace = Workspace::new().expect("create workspace");
    let escape = format!("tessik-escape-{}.txt", std::process::id());
    let outside = workspace
        .path()
        .parent()
        .expect("temp root parent")
        .join(&escape);

    let error = workspace
        .write(format!("../{escape}"), "escaped")
        .expect_err("write must reject parent traversal");

    let source = io_error(error);
    assert_eq!(source.kind(), io::ErrorKind::InvalidInput);
    assert!(
        source.to_string().contains(&escape),
        "error must name the offending path: {source}"
    );
    assert!(!outside.exists(), "nothing may be written above the root");
    assert!(!workspace.exists(format!("../{escape}")));
    let source = io_error(
        workspace
            .read(format!("../{escape}"))
            .expect_err("read must reject"),
    );
    assert_eq!(source.kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn rejects_absolute_paths() {
    let workspace = Workspace::new().expect("create workspace");
    let absolute = workspace.path().join("absolute.txt");

    let error = workspace
        .write(&absolute, "escaped")
        .expect_err("write must reject absolute paths");

    let source = io_error(error);
    assert_eq!(source.kind(), io::ErrorKind::InvalidInput);
    assert!(
        source.to_string().contains(&absolute.display().to_string()),
        "error must name the offending path: {source}"
    );
    assert!(!absolute.exists(), "absolute writes must not land anywhere");
    assert!(!workspace.exists(&absolute));
}
