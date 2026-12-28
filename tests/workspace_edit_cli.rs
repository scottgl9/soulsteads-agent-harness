//! Standalone approvals must keep the reviewed profile and recovery destination.
mod common;

use common::Setup;
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    process::{Command, Output},
};
use tempfile::TempDir;

struct Edit(TempDir);

impl Edit {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let mut setup = Setup::new(tmp.path(), "http://localhost:8000/v1");
        setup.tools = &["edit_files"];
        setup.config_path();
        fs::write(setup.workspace().join("note"), "first\n").unwrap();
        let request = json!({"edits":[{"path":"note","old_string":"first","new_string":"second"}]});
        fs::write(tmp.path().join("request.json"), request.to_string()).unwrap();
        Self(tmp)
    }

    fn run(&self, home: &str, profile: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
            .current_dir(self.0.path())
            .args(["--home", home, "--config", profile, "workspace-edit"])
            .args(args)
            .output()
            .unwrap()
    }

    fn preview(&self, home: &str) -> Value {
        success(self.run(home, "tester.toml", &["preview", "--edits", "request.json"]))
    }

    fn apply(&self, home: &str, profile: &str, review: &Value) -> Output {
        self.run(
            home,
            profile,
            &[
                "apply",
                "--edits",
                "request.json",
                "--confirm",
                review["confirmation"].as_str().unwrap(),
            ],
        )
    }

    fn stale(&self, home: &str, profile: &str, review: &Value) {
        let result = self.apply(home, profile, review);
        assert!(!result.status.success(), "{result:?}");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("Preview again"),
            "{result:?}"
        );
        let dir = self.0.path();
        assert_eq!(fs::read_to_string(dir.join("ws/note")).unwrap(), "first\n");
        assert!(!dir.join(home).join("workspace-edits").exists());
    }
}

fn success(result: Output) -> Value {
    assert!(result.status.success(), "{result:?}");
    serde_json::from_slice(&result.stdout).unwrap()
}

#[test]
fn approval_rejects_another_home_or_a_relocated_or_replaced_home() {
    let edit = Edit::new();
    let dir = edit.0.path();
    fs::create_dir(dir.join("home")).unwrap();
    symlink("home", dir.join("current")).unwrap();
    let review = edit.preview("current");
    edit.stale("elsewhere", "tester.toml", &review);
    assert!(!dir.join("elsewhere").exists());
    fs::rename(dir.join("home"), dir.join("moved")).unwrap();
    edit.stale("moved", "tester.toml", &review);
    edit.stale("home", "tester.toml", &review);
    fs::create_dir(dir.join("home")).unwrap();
    edit.stale("current", "tester.toml", &review);
    assert!(!dir.join("moved/workspace-edits").exists());
}

#[test]
fn approval_rejects_a_copied_profile_or_changed_agent_or_source() {
    let edit = Edit::new();
    let dir = edit.0.path();
    let profile = dir.join("tester.toml");
    let text = fs::read_to_string(&profile).unwrap();
    let review = edit.preview("home");
    fs::copy(&profile, dir.join("copy.toml")).unwrap();
    edit.stale("home", "copy.toml", &review);
    for changed in [
        text.replace("id = \"tester\"", "id = \"editor\""),
        format!("{text}# revised\n"),
    ] {
        fs::write(&profile, changed).unwrap();
        edit.stale("home", "tester.toml", &review);
    }
    assert!(!dir.join("home").exists());
}

#[test]
fn a_retargeted_parent_alias_changes_even_a_missing_home() {
    let edit = Edit::new();
    let dir = edit.0.path();
    fs::create_dir(dir.join("one")).unwrap();
    fs::create_dir(dir.join("two")).unwrap();
    symlink("one", dir.join("current")).unwrap();
    let review = edit.preview("current/home");
    fs::remove_file(dir.join("current")).unwrap();
    symlink("two", dir.join("current")).unwrap();
    edit.stale("current/home", "tester.toml", &review);
    assert!(!dir.join("two/home").exists());
    success(edit.apply("one/home", "tester.toml", &review));
}

#[test]
fn unresolved_parent_in_a_missing_home_cannot_redirect_recovery() {
    let edit = Edit::new();
    let result = edit.run(
        "missing/../ws",
        "tester.toml",
        &["preview", "--edits", "request.json"],
    );
    assert!(!result.status.success(), "{result:?}");
    assert!(!edit.0.path().join("missing").exists());
}

#[test]
fn aliases_and_relative_paths_keep_the_same_selection_and_recovery() {
    let edit = Edit::new();
    let dir = edit.0.path().canonicalize().unwrap();
    fs::create_dir(dir.join("home")).unwrap();
    symlink("home", dir.join("current")).unwrap();
    symlink("tester.toml", dir.join("alias.toml")).unwrap();
    let review = edit.preview("./current");
    assert_eq!(review["home"], json!(dir.join("home")));
    assert_eq!(review["profile"], json!(dir.join("tester.toml")));
    assert_eq!(review["agent"], "tester");
    assert!(!review.to_string().contains("Be brief."));
    let applied = success(edit.apply(dir.join("home").to_str().unwrap(), "./alias.toml", &review));
    assert_eq!(fs::read_to_string(dir.join("ws/note")).unwrap(), "second\n");
    let id = applied["recovery"].as_str().unwrap();
    let original = success(edit.run(
        "current",
        "missing.toml",
        &["recover", id, "--original", "note"],
    ));
    assert_eq!(original, "first\n");
}

#[test]
fn missing_home_is_created_privately_only_at_apply() {
    let edit = Edit::new();
    let dir = edit.0.path();
    let home = "nested/home";
    let review = edit.preview(home);
    assert!(!dir.join("nested").exists());
    success(edit.apply("./nested/home", "tester.toml", &review));
    for path in ["nested", home, "nested/home/workspace-edits"] {
        assert_eq!(
            fs::metadata(dir.join(path)).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}

#[test]
fn home_created_between_preview_and_apply_needs_a_fresh_review() {
    let edit = Edit::new();
    let review = edit.preview("home");
    fs::create_dir(edit.0.path().join("home")).unwrap();
    edit.stale("home", "tester.toml", &review);
    success(edit.apply("home", "tester.toml", &edit.preview("home")));
}

#[test]
fn recovery_reports_growth_and_preserves_the_displaced_file_location() {
    use std::os::unix::fs::MetadataExt;

    let edit = Edit::new();
    let applied = success(edit.apply("home", "tester.toml", &edit.preview("home")));
    let id = applied["recovery"].as_str().unwrap();
    let recover = || success(edit.run("home", "missing.toml", &["recover", id]));
    let original = || {
        success(edit.run(
            "home",
            "missing.toml",
            &["recover", id, "--original", "note"],
        ))
    };
    let workspace = edit.0.path().join("ws");
    let note = workspace.join("note");
    let initial = recover();
    let first = &initial["files"][0]["observed"];
    assert_eq!(first["current"], "proposed");
    let name = first["preserved_name"].as_str().unwrap();
    let displaced = workspace.join(name);
    let check = |expected: &str| {
        let report = recover();
        let observed = &report["files"][0]["observed"];
        assert_eq!(observed["current"], expected, "{report}");
        assert_eq!(observed["preserved_name"], name);
        assert_eq!(original(), "first\n");
        assert_eq!(fs::read(&displaced).unwrap(), b"first\n");
    };
    for (text, expected) in [
        ("second\n!", "changed"),
        ("second!", "changed"),
        ("x", "changed"),
        ("first\n", "original"),
    ] {
        fs::write(&note, text).unwrap();
        check(expected);
        assert_eq!(fs::read_to_string(&note).unwrap(), text);
    }

    // A sparse file much larger than an edit must not need a content read.
    fs::File::options()
        .write(true)
        .open(&note)
        .unwrap()
        .set_len(32 * 1024 * 1024)
        .unwrap();
    let before = fs::metadata(&note).unwrap();
    check("changed");
    let after = fs::metadata(&note).unwrap();
    assert_eq!((before.ino(), before.len()), (after.ino(), after.len()));
    fs::remove_file(&note).unwrap();
    check("unavailable");
    assert!(!note.exists());

    fs::remove_file(displaced).unwrap();
    let report = recover();
    assert!(report["files"][0]["observed"]["preserved_name"].is_null());
    assert_eq!(original(), "first\n");
    assert!(!note.exists());
}
