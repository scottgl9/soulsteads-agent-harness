//! A single agent can use several explicitly typed local libraries.
mod common;
use common::{calls_body, ok, start, text_body, Setup};
use serde_json::{json, Value};
use soulsteads_harness::{
    build_offline_engine, config::Config, skills::SkillFormat, Engine, RunRequest,
};
use std::{fs, os::unix::fs::symlink, path::Path, process::Command};
use tokio_util::sync::CancellationToken;

const MIXED: &str = r#"[skills]
roots = [
    {path='claw', format='openclaw'},
    {path='hermes', format='hermes'},
    'portable',
]
"#;

fn setup<'a>(dir: &'a Path, config: &'a str) -> Setup<'a> {
    let mut agent = Setup::new(dir, "http://localhost:8000/v1");
    agent.extra_toml = config;
    agent.tools = &[];
    agent
}

fn offline(setup: &Setup<'_>) -> Engine {
    build_offline_engine(&setup.loaded(), &setup.home(), None).unwrap()
}

fn package(dir: &Path, path: &str, name: &str, extra: &str, body: &str) {
    let pkg = dir.join(path);
    fs::create_dir_all(&pkg).unwrap();
    fs::write(
        pkg.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: Review notes.\n{extra}\n---\n{body}\n"),
    )
    .unwrap();
}

fn request(session_id: Option<String>) -> RunRequest {
    RunRequest {
        task: "Review the notes.".into(),
        session_id,
        ack_interrupted: vec![],
        allow_grants_change: false,
        allow_instruction_change: false,
    }
}

#[test]
fn one_catalog_uses_only_the_selected_parser_and_a_shared_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    package(
        d,
        "claw/ops/note",
        "receipt",
        "user-invocable: true",
        "Original",
    );
    package(d, "claw/wrong", "wrong", "version: 1.0.0", "Wrong parser");
    package(
        d,
        "hermes/ops/note",
        "receipt",
        "version: 1.0.0",
        "Duplicate",
    );
    package(
        d,
        "hermes/team/review",
        "ReviewNotes",
        "version: 1.0.0",
        "Checklist",
    );
    package(
        d,
        "hermes/wrong",
        "wrong",
        "disable-model-invocation: true",
        "Wrong parser",
    );
    package(d, "portable/summary", "summary", "", "Facts");
    package(
        d,
        "portable/nested/hidden",
        "hidden",
        "",
        "No recursive scan",
    );
    let agent = setup(d, MIXED);
    let engine = offline(&agent);
    let set = engine.skills.as_ref().unwrap();
    let names: Vec<_> = set
        .skills
        .iter()
        .map(|s| (s.name.as_str(), s.format))
        .collect();
    assert_eq!(
        names,
        [
            ("receipt", SkillFormat::OpenClaw),
            ("ReviewNotes", SkillFormat::Hermes),
            ("summary", SkillFormat::Portable),
        ]
    );
    assert_eq!(
        set.diagnostics
            .iter()
            .filter(|d| d.code == "unknown_field")
            .count(),
        2
    );
    assert!(set
        .diagnostics
        .iter()
        .any(|d| d.code == "duplicate_name" && d.path.ends_with("hermes/ops/note")));
    let cap = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .arg("--config")
        .arg(agent.config_path())
        .arg("--home")
        .arg(agent.home())
        .arg("capabilities")
        .output()
        .unwrap();
    assert!(cap.status.success(), "{cap:?}");
    let cap: Value = serde_json::from_slice(&cap.stdout).unwrap();
    let skills = &cap["protocols"]["agent_skills"];
    assert_eq!(skills["format"], "mixed");
    assert_eq!(
        skills["root_formats"],
        json!(["openclaw", "hermes", "portable"])
    );
    assert_eq!(skills["packages"][1]["format"], "hermes");
    assert!(!cap.to_string().contains("Checklist"));

    for (limit, reason) in [
        ("skills_max_skills=1", "too_many_skills"),
        ("skills_max_catalog_bytes=28", "catalog_budget"),
    ] {
        let mut agent = setup(d, MIXED);
        agent.limits = limit;
        let engine = offline(&agent);
        let set = engine.skills.as_ref().unwrap();
        assert_eq!(set.skills.len(), 1);
        assert_eq!(set.skills[0].name, "receipt");
        assert_eq!(
            set.diagnostics.iter().filter(|d| d.code == reason).count(),
            2
        );
    }
}

#[test]
fn typed_roots_preserve_existing_pins_and_cannot_reinterpret_overlapping_trees() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    package(d, "portable/summary", "summary", "", "Facts");
    package(d, "hermes/review", "review", "", "Checklist");
    let legacy = offline(&setup(d, "[skills]\nroots=['portable']"));
    let typed = offline(&setup(
        d,
        "[skills]\nformat='hermes'\nroots=[{path='portable',format='portable'}]",
    ));
    assert_eq!(legacy.grants, typed.grants);
    assert_eq!(legacy.system_prompt, typed.system_prompt);
    let old = offline(&setup(d, "[skills]\nformat='hermes'\nroots=['hermes']"));
    let new = offline(&setup(
        d,
        "[skills]\nroots=[{path='hermes',format='hermes'}]",
    ));
    assert_eq!(old.grants, new.grants);
    let partial = offline(&setup(
        d,
        "[skills]\nformat='hermes'\nroots=['hermes',{path='portable',format='portable'}]",
    ));
    assert_eq!(
        partial.skills.as_ref().unwrap().skills[0].format,
        SkillFormat::Hermes
    );

    symlink(d.join("hermes"), d.join("alias")).unwrap();
    for path in ["hermes", "alias", "hermes/review"] {
        let config = format!("[skills]\nroots=['{path}',{{path='hermes',format='hermes'}}]");
        let agent = setup(d, &config);
        let err = build_offline_engine(&agent.loaded(), &agent.home(), None)
            .err()
            .unwrap();
        assert!(err.to_string().contains("different formats"), "{err:?}");
    }
    for root in [
        "{path='hermes'}",
        "{format='hermes'}",
        "{path='',format='hermes'}",
        "{path='hermes',format='auto'}",
        "{path='hermes',format='hermes',approval='allow'}",
    ] {
        let config = format!("[skills]\nroots=[{root}]");
        assert!(
            Config::load(&setup(d, &config).config_path()).is_err(),
            "{root}"
        );
    }
    let denied = offline(&setup(d, &format!("{MIXED}approval='deny'")));
    assert!(denied.skills.is_none());
    assert!(!denied.policy.granted_tools.contains("skill_activate"));

    let config = "[skills]\nroots=['portable',{path='ws',format='openclaw'}]";
    let agent = setup(d, config);
    let err = build_offline_engine(&agent.loaded(), &agent.home(), None)
        .err()
        .unwrap();
    assert!(
        err.to_string().contains("overlaps the workspace"),
        "{err:?}"
    );
}

#[tokio::test]
async fn mixed_manual_access_is_one_turn_and_resumes_check_each_root() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    package(
        d,
        "claw/manual",
        "manual",
        "disable-model-invocation: true\nallowed-tools: [run_command]",
        "Use {baseDir}/ref.txt.",
    );
    package(
        d,
        "hermes/team/manual",
        "meeting",
        "version: 1.0.0",
        "ID: ${HERMES_SESSION_ID}",
    );
    package(d, "portable/summary", "summary", "", "Facts");
    fs::write(d.join("claw/manual/ref.txt"), "Approved note").unwrap();
    let path = d.join("claw/manual/ref.txt");
    let resource = json!({"skill":"manual","path":path}).to_string();
    let srv = start(vec![
        ok(calls_body(&[("a", "skill_read", &resource)])),
        ok(text_body("Read.")),
        ok(calls_body(&[("b", "skill_read", &resource)])),
        ok(text_body("No access.")),
    ])
    .await;
    let mut agent = setup(d, MIXED);
    agent.url = &srv.url;
    let (e, _) = agent.engine();
    let cancel = CancellationToken::new();
    assert!(!e.policy.granted_tools.contains("run_command"));
    let activate = e.registry.get("skill_activate").unwrap();
    // The hidden OpenClaw name takes priority over a Hermes folder alias.
    assert!(activate
        .call(&json!({"name":"manual"}), &cancel)
        .await
        .is_err());
    assert!(activate
        .call(&json!({"name":"team/manual"}), &cancel)
        .await
        .is_ok());
    let read = e.registry.get("skill_read").unwrap();
    assert!(read
        .call(&json!({"skill":"meeting","path":path}), &cancel)
        .await
        .is_err());
    let first = e
        .run_with_skill(request(None), "manual", cancel.clone())
        .await
        .unwrap();
    let next = e
        .run_with_skill(
            request(Some(first.session_id.clone())),
            "meeting",
            cancel.clone(),
        )
        .await
        .unwrap();
    assert_eq!(first.session_id, next.session_id);
    {
        let requests = srv.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[0].contains(path.to_str().unwrap()));
        assert!(requests[1].contains("Approved note"));
        assert!(requests[2].contains(&format!("ID: {}", first.session_id)));
        assert!(requests[3].contains("no such skill"));
    }
    // A fresh engine without the selected native format cannot continue.
    let changed = MIXED.replace("format='hermes'", "format='openclaw'");
    agent.extra_toml = &changed;
    let (other, _) = agent.engine();
    let err = other
        .run(request(Some(first.session_id)), cancel)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "grants_changed");
    assert_eq!(srv.requests.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn identical_entry_bytes_still_pin_the_native_path_and_format() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    for folder in ["first/ledger", "second/ledger"] {
        package(d, folder, "ledger", "", "Identical entry.");
    }
    package(d, "portable/summary", "summary", "", "Facts");
    let base = "[skills]\nroots=['portable',{path='first',format='hermes'}]";
    let server = start(vec![ok(text_body("Recorded"))]).await;
    let mut agent = setup(d, base);
    agent.url = &server.url;
    let (original, _) = agent.engine();
    let cancel = CancellationToken::new();
    let sid = original
        .run(request(None), cancel.clone())
        .await
        .unwrap()
        .session_id;
    let before = fs::read(agent.session_path(&sid)).unwrap();
    for changed in [
        base.replace("first", "second"),
        base.replace("hermes", "openclaw"),
    ] {
        let mut other = setup(d, &changed);
        other.url = &server.url;
        let (engine, _) = other.engine();
        assert_eq!(original.system_prompt, engine.system_prompt);
        assert_ne!(original.grants, engine.grants);
        let error = engine
            .run(request(Some(sid.clone())), cancel.clone())
            .await
            .unwrap_err();
        assert_eq!(error.code(), "grants_changed");
        assert_eq!(fs::read(agent.session_path(&sid)).unwrap(), before);
    }
    let ask = format!("{base}\napproval='ask'");
    let mut other = setup(d, &ask);
    other.url = &server.url;
    let (engine, _) = other.engine();
    let err = engine
        .run_with_skill(request(None), "ledger", cancel)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("approval allow"));
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

fn run_command(agent: &Setup<'_>) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
    command
        .env_clear()
        .env("HOME", agent.dir)
        .env("TOKIO_WORKER_THREADS", "2")
        .arg("--config")
        .arg(agent.config_path())
        .arg("--home")
        .arg(agent.home())
        .arg("run");
    command
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_skill_selects_one_manual_package_per_turn_and_checks_resume_pins() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    package(
        d,
        "claw/dispatch",
        "dispatch",
        "disable-model-invocation: true",
        "Dispatch worksheet.",
    );
    package(
        d,
        "hermes/ops/review",
        "ledger",
        "environments: [kanban]",
        "Ledger session=${HERMES_SESSION_ID}.",
    );
    package(d, "portable/summary", "summary", "", "Facts");
    let server = start(vec![
        ok(text_body("Started.")),
        ok(text_body("Ready.")),
        ok(text_body("Done.")),
    ])
    .await;
    let mut agent = setup(d, MIXED);
    agent.url = &server.url;
    let input = d.join("task.txt");
    fs::write(&input, "Review orders.\nKeep totals.").unwrap();
    let first = run_command(&agent)
        .args(["--skill", "ops/review", "-"])
        .stdin(fs::File::open(input).unwrap())
        .output()
        .unwrap();
    assert!(first.status.success(), "{first:?}");
    let event: Value = serde_json::from_str(
        std::str::from_utf8(&first.stdout)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    let sid = event["session_id"].as_str().unwrap();
    let resumed = |name: &str| {
        run_command(&agent)
            .args([
                "--session",
                sid,
                "--skill",
                name,
                "--format",
                "text",
                "Check totals.",
            ])
            .output()
            .unwrap()
    };
    let second = resumed("dispatch");
    assert!(second.status.success(), "{second:?}");
    assert!(String::from_utf8_lossy(&second.stdout).contains("Ready."));
    let third = resumed("ledger");
    assert!(third.status.success(), "{third:?}");
    {
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let ledger = format!("Ledger session={sid}.");
        assert!(requests[0].contains(r"Review orders.\nKeep totals."));
        for (i, request) in requests.iter().enumerate() {
            assert_eq!(request.contains(&ledger), i != 1);
            assert_eq!(request.contains("Dispatch worksheet."), i == 1);
            assert!(request.contains("<skill_content "));
        }
    }
    let journal = agent.session_path(sid);
    let original = fs::read_to_string(&journal).unwrap();
    assert!(!original.contains("Ledger session=") && !original.contains("Dispatch worksheet."));
    package(
        d,
        "hermes/ops/review",
        "ledger",
        "environments: [kanban]",
        "New ledger.",
    );
    let stale = resumed("ledger");
    assert_eq!(stale.status.code(), Some(2), "{stale:?}");
    assert!(
        String::from_utf8_lossy(&stale.stderr).contains("grants_changed"),
        "{stale:?}"
    );
    assert_eq!(fs::read_to_string(journal).unwrap(), original);
    assert_eq!(server.requests.lock().unwrap().len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_skill_rejects_unavailable_ambiguous_and_unapproved_selections_before_dispatch() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    package(
        d,
        "claw/automatic",
        "automatic",
        "user-invocable: false",
        "Model only.",
    );
    package(d, "hermes/ops/review", "orders", "", "Review orders.");
    package(d, "hermes/team/review", "people", "", "Review people.");
    package(d, "portable/summary", "summary", "", "Facts");
    let server = start(vec![]).await;
    let mut agent = setup(d, MIXED);
    agent.url = &server.url;
    for (name, task, reason) in [
        ("missing", "Task", "no such skill"),
        ("review", "Task", "no such skill"),
        ("automatic", "Task", "unavailable for manual invocation"),
        ("orders", "  ", "nonempty task"),
        ("   ", "Task", "skill name"),
    ] {
        let out = run_command(&agent)
            .args(["--skill", name, task])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        let error: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(error["code"], "config_invalid");
        assert!(error.to_string().contains(reason), "{error}");
    }
    let ask = format!("{MIXED}approval='ask'");
    agent.extra_toml = &ask;
    let out = run_command(&agent)
        .args(["--skill", "summary", "--approve-ask", "Task"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("approval allow"),
        "{out:?}"
    );
    assert!(server.requests.lock().unwrap().is_empty());
    assert!(!agent.home().join("agents").exists());
}

#[test]
fn run_skill_rejects_incompatible_modes_before_setup() {
    let tmp = tempfile::tempdir().unwrap();
    let agent = setup(tmp.path(), MIXED);
    for args in [
        &["--skill", "other", "Task"][..],
        &["--image", "x", "Task"],
        &["--allow-grants-change", "Task"],
        &[
            "--remote-skill-origin",
            "remote",
            "--remote-skill-uri",
            "skill://other/SKILL.md",
            "Task",
        ],
        &["--recover-once", "Task"],
        &["--session", "s", "--wait-for-review", ""],
        &["--session", "s", "--resume-goal"],
    ] {
        let out = run_command(&agent)
            .args(["--skill", "manual"])
            .args(args)
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(
            error.contains("--skill")
                && (error.contains("cannot be used") || error.contains("multiple times")),
            "{out:?}"
        );
    }
    assert!(!agent.home().exists());
}
