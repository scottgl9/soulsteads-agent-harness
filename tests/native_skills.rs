//! Native formats are local opt-ins. The portable and MCP parsers stay strict.
mod common;

use common::{calls_body, ok, start, text_body, Setup};
use serde_json::{json, Value};
use soulsteads_harness::{build_offline_engine, Engine, RunRequest};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

const CLAW: &str = "[skills]\nformat='openclaw'\nroots=['skills']\n";
const HERMES: &str = "[skills]\nformat='hermes'\nroots=['skills']\n";

fn package(root: &Path, path: &str, fields: &str, body: &str) -> PathBuf {
    let dir = root.join("skills").join(path);
    fs::create_dir_all(&dir).unwrap();
    let name = dir.file_name().unwrap().to_str().unwrap();
    fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: A {name} skill.\n{fields}\n---\n{body}\n"),
    )
    .unwrap();
    dir
}

fn offline(dir: &Path, settings: &str) -> Engine {
    let mut setup = Setup::new(dir, "http://localhost:8000/v1");
    setup.extra_toml = settings;
    build_offline_engine(&setup.loaded(), &setup.home(), None).unwrap()
}

fn request(session_id: Option<String>) -> RunRequest {
    RunRequest {
        task: "Review the ledger.".into(),
        session_id,
        ack_interrupted: vec![],
        allow_grants_change: false,
        allow_instruction_change: false,
    }
}

#[test]
fn direct_edit_of_a_skill_is_refused_even_with_a_receipt_from_before_discovery() {
    for format in ["portable", "openclaw", "hermes"] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let package = package(dir, "ledger", "", "Read the checklist.");
        let mut setup = Setup::new(dir, "http://localhost:8000/v1");
        setup.tools = &["edit_files"];
        let edits =
            json!({"edits":[{"path":"SKILL.md","old_string":"checklist","new_string":"plan"}]});
        fs::write(dir.join("request.json"), edits.to_string()).unwrap();
        let edit = |action: &str, args: &[&str], extra: &str| {
            let cfg = setup.toml().replace(
                setup.workspace().to_str().unwrap(),
                package.to_str().unwrap(),
            );
            fs::write(dir.join("agent.toml"), format!("{cfg}{extra}")).unwrap();
            std::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
                .current_dir(dir)
                .args([
                    "--config",
                    "agent.toml",
                    "--home",
                    "state",
                    "workspace-edit",
                    action,
                    "--edits",
                    "request.json",
                ])
                .args(args)
                .output()
                .unwrap()
        };
        let original = edit("preview", &[], "");
        let review: Value = serde_json::from_slice(&original.stdout).unwrap();
        let code = review["confirmation"].as_str().unwrap();
        let config = format!("[skills]\nroots=['skills']\nformat='{format}'\n");
        for result in [
            edit("preview", &[], &config),
            edit("apply", &["--confirm", code], &config),
        ] {
            assert!(!result.status.success(), "{format}: {result:?}");
            assert!(String::from_utf8_lossy(&result.stderr).contains("skills root"));
        }
        assert!(fs::read_to_string(package.join("SKILL.md"))
            .unwrap()
            .contains("Read the checklist."));
    }
}

#[test]
fn openclaw_gates_accept_flow_metadata_without_running_installers_or_granting_tools() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let json5 = r#"homepage: https://example.org/
allowed-tools: [run_command, extra]
metadata:
  {
    "openclaw": {
      "os": ["linux","darwin"],
      "requires": { "bins": ["sh"], "anyBins": ["missing-command","provided-command"], "env": ["KEY"], "config": ["browser.enabled"] },
      "install": [ { "kind": "brew", "formula": "marker", }, ],
    },
  }"#;
    package(dir, "group/ledger", json5, "Never offered as a grant.");
    package(
        dir,
        "ordinary",
        "metadata:\n  openclaw:\n    always: true\n    requires:\n      env: [NOT_DECLARED]",
        "valid",
    );
    package(
        dir,
        "wrong-os",
        "metadata: {openclaw: {always: true, os: [win32]}}",
        "ignored",
    );
    package(
        dir,
        "dispatch",
        "command-dispatch: tool\ncommand-tool: run_command",
        "ignored",
    );
    package(
        dir,
        "both-off",
        "user-invocable: false\ndisable-model-invocation: true",
        "ignored",
    );
    let e = offline(dir, CLAW);
    let set = e.skills.as_ref().unwrap();
    assert_eq!(set.skills.len(), 1, "{:?}", set.diagnostics);
    assert_eq!(set.skills[0].name, "ordinary");
    for code in [
        "missing_requirements",
        "platform_unavailable",
        "unsupported_dispatch",
        "not_invocable",
    ] {
        assert!(
            set.diagnostics.iter().any(|d| d.code == code),
            "{code}: {:?}",
            set.diagnostics
        );
    }
    let declared=format!("{CLAW}[skills.available]\nbinaries=['provided-command']\nenvironment_variables=['KEY']\nenabled_config=['browser.enabled']");
    let e = offline(dir, &declared);
    let set = e.skills.as_ref().unwrap();
    let ledger = set.skills.iter().find(|s| s.name == "ledger").unwrap();
    assert_eq!(ledger.dir_name, "group/ledger");
    assert_eq!(ledger.allowed_tools.as_deref(), Some("run_command extra"));
    assert!(e.system_prompt.contains("A ledger skill."));
    for absent in [
        "Never offered",
        "marker",
        "KEY",
        "provided-command",
        "browser.enabled",
    ] {
        assert!(!e.system_prompt.contains(absent), "{absent}");
    }
    assert!(!e.policy.granted_tools.contains("run_command"));
    // Default portable discovery remains flat and its parser does not admit the new fields.
    let portable = offline(dir, "[skills]\nroots=['skills']");
    assert!(portable.skills.as_ref().unwrap().skills.is_empty());
    let deny = offline(dir, &format!("{CLAW}approval='deny'"));
    assert!(deny.skills.is_none());
}

#[test]
fn hermes_categories_and_offer_filters_preserve_the_one_turn_manual_option() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let path = package(dir, "tools/ops/demo", "", "placeholder");
    fs::write(path.join("SKILL.md"),"\u{feff}---\ndescription: >-\n  Track the\n  queue.\nversion: 1.2.0\nauthor: Operator\nplatforms: [linux, macos]\nprerequisites:\n  commands: [cli]\ntriggers: [review]\ntags: [work]\ndependencies: []\nenvironments: [kanban]\nrequires_apps: [board]\nmetadata:\n  audience: local\n  hermes:\n    related_skills: [next]\n    requires_toolsets: [terminal]\n    requires_tools: [ls]\n    fallback_for_tools: [custom]\n    session_platforms: [cli]\n---\nPrivate detail.").unwrap();
    package(
        dir,
        "tools/ops/demo/references/example",
        "",
        "Not another package",
    );
    package(dir, ".archive/retired", "", "Never offer");
    package(dir, "node_modules/retired", "", "Never offer");
    let e = offline(dir, HERMES);
    let set = e.skills.as_ref().unwrap();
    assert_eq!(set.skills.len(), 1, "{:?}", set.diagnostics);
    let item = &set.skills[0];
    assert_eq!(item.name, "demo");
    assert_eq!(item.dir_name, "tools/ops/demo");
    assert_eq!(item.metadata["audience"], "local");
    assert!(item.user_invocable && !item.model_invocable);
    assert!(!e.system_prompt.contains("<available_skills>"));
    let declared=format!("{HERMES}[skills.available]\nenvironments=['kanban']\napps=['board']\ntoolsets=['terminal']\ntools=['ls']\nsession_platform='cli'");
    let qualified = offline(dir, &declared);
    assert!(qualified.system_prompt.contains("demo: Track the queue."));
    assert_ne!(qualified.grants.tools, e.grants.tools);
    let fallback = offline(dir, &declared.replace("['ls']", "['ls','custom']"));
    assert!(!fallback.system_prompt.contains("Track the queue."));
}

#[test]
fn hermes_offer_filters_trim_names_and_fold_only_environment_and_session_tags() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let cases = [
        ("environment", "environments: [' KANBAN ']", true),
        ("app", "requires_apps: ' board '", true),
        ("toolset", "requires_toolsets: [' terminal ']", true),
        (
            "session",
            "metadata: {hermes: {session_platforms: [' CLI ']}}",
            true,
        ),
        (
            "tools",
            "metadata: {hermes: {requires_tools: [' ls ']}}",
            true,
        ),
        (
            "toolsets",
            "metadata: {hermes: {requires_toolsets: ' terminal '}}",
            true,
        ),
        (
            "fallback",
            "metadata: {hermes: {fallback_for_tools: [' ls ']}}",
            false,
        ),
        (
            "fallback-set",
            "metadata: {hermes: {fallback_for_toolsets: [' terminal ']}}",
            false,
        ),
        ("other-app", "requires_apps: [' BOARD ']", false),
        (
            "other-tool",
            "metadata: {hermes: {requires_tools: [' LS ']}}",
            false,
        ),
    ];
    for (name, fields, _) in cases {
        package(dir, name, fields, "local guidance");
    }
    let settings = format!(
        "{HERMES}[skills.available]\nenvironments=['kanban']\napps=['board']\ntoolsets=['terminal']\ntools=['ls']\nsession_platform='cli'"
    );
    let engine = offline(dir, &settings);
    let set = engine.skills.as_ref().unwrap();
    assert_eq!(set.skills.len(), cases.len(), "{:?}", set.diagnostics);
    for (name, _, visible) in cases {
        let skill = set.skills.iter().find(|s| s.name == name).unwrap();
        assert!(skill.user_invocable, "{name}");
        assert_eq!(skill.model_invocable, visible, "{name}");
    }
}

#[tokio::test]
async fn openclaw_workspace_names_select_one_pinned_package_without_directory_aliases() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let first = package(dir, "archive", "", "placeholder");
    let second = package(dir, "team/ledger", "", "Second package");
    let fallback = package(dir, "team/notes", "", "placeholder");
    fs::write(
        first.join("SKILL.md"),
        "---\nname: ledger\ndescription: First package.\n---\nRead {baseDir}/job.md.",
    )
    .unwrap();
    fs::write(first.join("job.md"), "ALDER-42").unwrap();
    fs::write(second.join("job.md"), "WILLOW-67").unwrap();
    fs::write(
        fallback.join("SKILL.md"),
        "---\ndescription: Notes.\n---\nFrom notes.",
    )
    .unwrap();
    let e = offline(dir, CLAW);
    let set = e.skills.as_ref().unwrap();
    let names: Vec<_> = set
        .skills
        .iter()
        .map(|s| (s.name.as_str(), s.dir_name.as_str()))
        .collect();
    assert_eq!(names, [("ledger", "archive"), ("notes", "team/notes")]);
    assert_eq!(set.diagnostics.len(), 1);
    assert_eq!(set.diagnostics[0].code, "duplicate_name");
    let activate = e.registry.get("skill_activate").unwrap();
    let read = e.registry.get("skill_read").unwrap();
    let cancel = CancellationToken::new();
    let text = activate
        .call(&json!({"name":"ledger"}), &cancel)
        .await
        .unwrap()
        .text;
    assert!(text.contains(first.join("job.md").to_str().unwrap()));
    let file = |name: &str, root: &Path| json!({"skill":name,"path":root.join("job.md")});
    assert!(read
        .call(&file("ledger", &first), &cancel)
        .await
        .unwrap()
        .text
        .contains("ALDER-42"));
    assert!(read.call(&file("ledger", &second), &cancel).await.is_err());
    for alias in ["archive", "team/ledger", "team/notes"] {
        assert!(activate
            .call(&json!({"name":alias}), &cancel)
            .await
            .is_err());
        assert!(read.call(&file(alias, &first), &cancel).await.is_err());
    }
    let portable = offline(dir, "[skills]\nroots=['skills']");
    assert!(portable
        .skills
        .as_ref()
        .unwrap()
        .diagnostics
        .iter()
        .any(|d| d.code == "name_mismatch"));
    fs::rename(first, dir.join("skills/moved")).unwrap();
    assert_ne!(
        set.pins(),
        offline(dir, CLAW).skills.as_ref().unwrap().pins()
    );
    assert!(activate
        .call(&json!({"name":"ledger"}), &cancel)
        .await
        .is_err());
}

#[test]
fn openclaw_invocation_strings_preserve_manual_and_automatic_visibility() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    for (idx, (yes, no)) in [
        ("TrUe", " False "),
        ("yes", "no"),
        ("1", "0"),
        ("ON", "OFF"),
    ]
    .iter()
    .enumerate()
    {
        for (mode, value) in [("manual", yes), ("automatic", no)] {
            let fields =
                format!("user-invocable: '{value}'\ndisable-model-invocation: \"{value}\"");
            package(
                dir,
                &format!("{mode}-{idx}"),
                &fields,
                "Only one invocation mode",
            );
        }
    }
    package(
        dir,
        "neither",
        "user-invocable: 'false'\ndisable-model-invocation: 'true'",
        "Unavailable",
    );
    let e = offline(dir, CLAW);
    let set = e.skills.as_ref().unwrap();
    assert_eq!(set.skills.len(), 8, "{:?}", set.diagnostics);
    assert_eq!(set.diagnostics[0].code, "not_invocable");
    for s in &set.skills {
        assert_eq!(s.user_invocable, s.name.starts_with("manual-"));
        assert_eq!(s.model_invocable, s.name.starts_with("automatic-"));
    }
}

#[test]
fn openclaw_csv_requirements_keep_bounds_and_require_all_declared_names() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let metadata = r#"metadata: {openclaw: {os: 'linux, darwin', requires: {bins: 'first-cli, second-cli', anyBins: 'missing-cli, present-cli', env: 'FIRST, SECOND', config: 'first.key, second.key'}}}"#;
    package(dir, "review", metadata, "Review");
    let available = format!("{CLAW}[skills.available]\nbinaries=['first-cli','second-cli','present-cli']\nenvironment_variables=['FIRST','SECOND']\nenabled_config=['first.key','second.key']");
    let e = offline(dir, &available);
    assert_eq!(e.skills.as_ref().unwrap().skills.len(), 1);
    assert!(!e.policy.granted_tools.contains("run_command"));
    for absent in ["second-cli", "present-cli", "SECOND", "second.key"] {
        let blocked = offline(dir, &available.replace(absent, "missing-entry"));
        assert_eq!(
            blocked.skills.as_ref().unwrap().diagnostics[0].code,
            "missing_requirements",
            "{absent}"
        );
    }
    let many = ["first-cli"; 129].join(",");
    for (idx, invalid) in [
        format!("'{many}'"),
        "'first-cli,,second-cli'".into(),
        "['first-cli,second-cli']".into(),
        "['first-cli',false]".into(),
    ]
    .iter()
    .enumerate()
    {
        package(
            dir,
            &format!("bad-{idx}"),
            &format!("metadata: {{openclaw: {{requires: {{bins: {invalid}}}}}}}"),
            "Skip",
        );
    }
    let bounded = offline(dir, &available);
    let set = bounded.skills.as_ref().unwrap();
    assert_eq!(set.skills.len(), 1);
    assert_eq!(set.diagnostics.len(), 4);
}

#[test]
fn invalid_ambiguities_do_not_silently_change_invocation_policy() {
    let tmp = tempfile::tempdir().unwrap();
    for (i, fields) in [
        "user-invocable: false\nuser-invocable: true",
        "disable-model-invocation: 'false-ish'",
        "disable-model-invocation: null",
        "metadata: {openclaw: {always: 1}}",
        "metadata: {openclaw: {always: 'true'}}",
        "metadata: {openclaw: {requires: {bins: [false]}}}",
        "metadata: {openclaw: {requires: {env: [A], env: [B]}}}",
        "metadata: &base {openclaw: {}}",
        "metadata: {<<: {openclaw: {}}}",
        "metadata: !!str value",
        "metadata: {openclaw: {requires: {unsupported: [shell]}}}",
        "unknown-policy: true",
    ]
    .iter()
    .enumerate()
    {
        package(tmp.path(), &format!("bad-{i}"), fields, "ignore");
    }
    let e = offline(tmp.path(), CLAW);
    let set = e.skills.as_ref().unwrap();
    assert!(set.skills.is_empty(), "{:?}", set.skills);
    assert_eq!(set.diagnostics.len(), 12);
}

#[test]
fn openclaw_json5_is_limited_to_metadata_and_obeys_all_gates() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let metadata = r#"metadata:
  {
    // A JSON5 comment and compact identifiers aren't general YAML.
    openclaw:{requires:{bins:['sh'],env:['DEPLOY_TAG',]}, /* keep this */ install:[{id:'local'}],},
  }
disable-model-invocation: true"#;
    package(dir, "ops/status", metadata, "status instructions");
    package(
        dir,
        "quoted",
        r#"metadata: "{openclaw:{always:true,requires:{bins:['absent-tool']}}}""#,
        "test",
    );
    for (index, bad) in [
        "metadata: {openclaw:{always:false,always:true}}",
        "metadata: {openclaw:{always:true}}\nmetadata: {}",
        "metadata: {openclaw:{requires:{bins:[42]}}}",
        "metadata: {openclaw:{always:1}}",
        "metadata: {openclaw:{}}\nuser-invocable: false // invalid YAML",
        "metadata: {openclaw:{requires:{bins:['sh'],bins:[]}}}",
        "metadata: {openclaw:{'<<':{always:true}}}",
    ]
    .iter()
    .enumerate()
    {
        package(dir, &format!("bad-{index}"), bad, "ignored");
    }
    let deep = format!(
        "metadata: {{openclaw:{{install:{}0{}}}}}",
        "[".repeat(90),
        "]".repeat(90)
    );
    package(dir, "deep", &deep, "ignored");
    let e = offline(dir, CLAW);
    let set = e.skills.as_ref().unwrap();
    assert_eq!(
        set.skills.len(),
        1,
        "{:?} {:?}",
        set.skills,
        set.diagnostics
    );
    assert_eq!(set.skills[0].name, "quoted");
    assert!(set
        .diagnostics
        .iter()
        .any(|d| d.path.ends_with("/ops/status") && d.code == "missing_requirements"));
    let e = offline(
        dir,
        &format!("{CLAW}[skills.available]\nenvironment_variables=['DEPLOY_TAG']"),
    );
    let set = e.skills.as_ref().unwrap();
    assert_eq!(set.skills.len(), 2, "{:?}", set.diagnostics);
    let selected = set.skills.iter().find(|s| s.name == "status").unwrap();
    assert!(selected.user_invocable && !selected.model_invocable);
    assert!(!e.system_prompt.contains("A status skill."));
    let other = offline(dir, HERMES);
    assert!(other.skills.as_ref().unwrap().skills.is_empty());
}

#[test]
fn native_root_budget_and_shadowing_are_deterministic_across_categories() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    package(dir, "z/summary", "", "Last in library");
    package(dir, "a/summary", "", "First in library");
    package(&dir.join("shared"), "summary", "", "Global");
    let both = "[skills]\nroots=['skills','shared/skills']\nformat='hermes'\n";
    let e = offline(dir, both);
    let set = e.skills.as_ref().unwrap();
    assert_eq!(set.skills.len(), 1);
    assert_eq!(set.skills[0].dir_name, "a/summary");
    assert_eq!(
        set.diagnostics
            .iter()
            .filter(|d| d.code == "duplicate_name")
            .count(),
        2
    );
    let bounded = offline(dir, &format!("skills_max_root_entries=1\n{both}"));
    let set = bounded.skills.as_ref().unwrap();
    assert!(set
        .diagnostics
        .iter()
        .any(|d| d.code == "root_entry_budget"));
    assert_eq!(set.skills.len(), 1);
    assert_eq!(set.skills[0].dir_name, "summary");
    let bounded = offline(dir, &format!("skills_max_root_entries=2\n{both}"));
    let set = bounded.skills.as_ref().unwrap();
    assert_eq!(
        set.diagnostics
            .iter()
            .filter(|d| d.code == "root_entry_budget")
            .count(),
        2
    );
    assert_eq!(set.skills.len(), 1);
    assert_eq!(set.skills[0].dir_name, "summary");
}

#[tokio::test]
async fn hermes_declared_names_and_unique_package_aliases_share_one_visibility_rule() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    for (path, name, filters) in [
        ("prod/check", "Review_Live", ""),
        ("test/check", "Review_Staging", ""),
        ("prod/setup", "Private_Install", "environments: [kanban]"),
        ("test/runbook", "Plan", ""),
    ] {
        let folder = package(dir, path, "", "placeholder");
        fs::write(folder.join("SKILL.md"),format!("---\nname: {name}\ndescription: Review notes.\ndeps: [sample]\n{filters}\n---\nOnly {name}.")).unwrap();
        fs::write(folder.join("notes.txt"), format!("Note {name}.")).unwrap();
    }
    let e = offline(dir, HERMES);
    let cancel = CancellationToken::new();
    let activate = e.registry.get("skill_activate").unwrap();
    let read = e.registry.get("skill_read").unwrap();
    for (alias, expected) in [
        ("Review_Live", "Review_Live"),
        ("prod/check", "Review_Live"),
        ("test/check", "Review_Staging"),
        ("runbook", "Plan"),
    ] {
        let text = activate
            .call(&json!({"name":alias}), &cancel)
            .await
            .unwrap()
            .text;
        assert!(
            text.contains(&format!("Only {expected}.")),
            "{alias}: {text}"
        );
        let note = read
            .call(&json!({"skill":alias,"path":"notes.txt"}), &cancel)
            .await
            .unwrap()
            .text;
        assert!(note.contains(&format!("Note {expected}.")));
    }
    for alias in [
        "check",
        "Private_Install",
        "prod/setup",
        "setup",
        "../prod/check",
        "/prod/check",
    ] {
        assert!(
            activate
                .call(&json!({"name":alias}), &cancel)
                .await
                .is_err(),
            "{alias}"
        );
        assert!(
            read.call(&json!({"skill":alias,"path":"notes.txt"}), &cancel)
                .await
                .is_err(),
            "{alias}"
        );
    }
    assert!(offline(dir, CLAW)
        .skills
        .as_ref()
        .unwrap()
        .skills
        .is_empty());
    let server = start(vec![]).await;
    let mut setup = Setup::new(dir, &server.url);
    let ask = format!("{HERMES}approval='ask'");
    setup.extra_toml = &ask;
    let (engine, _) = setup.engine();
    let err = engine
        .run_with_skill(request(None), "prod/setup", cancel.clone())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("approval allow"));
    assert!(server.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn native_reads_recheck_hard_links_without_a_command_grant_and_bound_expansion() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let stored = package(dir, "category/receipts", "", "See {baseDir}/note.md");
    fs::write(stored.join("note.md"), "reviewed").unwrap();
    package(dir, "category/large", "", &"{baseDir}".repeat(16));
    let e = offline(dir, &format!("skills_max_skill_md_bytes=220\n{CLAW}"));
    let activation = e.registry.get("skill_activate").unwrap();
    let reader = e.registry.get("skill_read").unwrap();
    let cancel = CancellationToken::new();
    let info = json!({"name":"receipts"});
    let note = json!({"skill":"receipts","path":"note.md"});
    assert!(activation.call(&info, &cancel).await.is_ok());
    assert!(reader.call(&note, &cancel).await.is_ok());
    let err = activation
        .call(&json!({"name":"large"}), &cancel)
        .await
        .err()
        .expect("expansion must refuse oversized content");
    assert!(format!("{err:?}").contains("expanded skill"), "{err:?}");
    for name in ["note.md", "SKILL.md"] {
        fs::hard_link(stored.join(name), dir.join(name)).unwrap();
    }
    assert!(reader.call(&note, &cancel).await.is_err());
    assert!(activation.call(&info, &cancel).await.is_err());
    let e = offline(dir, CLAW);
    let set = e.skills.as_ref().unwrap();
    assert!(set
        .diagnostics
        .iter()
        .any(|d| d.path.ends_with("/receipts") && d.code == "unreadable"));
}

#[tokio::test]
async fn resource_reads_check_the_pinned_entry_before_returning_new_content() {
    for format in ["hermes", "openclaw", "portable"] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let folder = package(dir, "ledger", "", "OPEN-517");
        fs::write(folder.join("notes.md"), "release notes").unwrap();
        let e = offline(
            dir,
            &format!("skills_max_resource_bytes=8\n[skills]\nroots=['skills']\nformat='{format}'"),
        );
        let reader = e.registry.get("skill_read").unwrap();
        let cancel = CancellationToken::new();
        let file = |path: &str| json!({"skill":"ledger","path":path});
        let original = reader.call(&file("SKILL.md"), &cancel).await.unwrap().text;
        assert!(original.contains("truncated=\"true\"") && original.contains("---\nname"));
        assert!(reader.call(&file("notes.md"), &cancel).await.is_ok());
        package(dir, "ledger", "", "DONE-710");
        for path in ["SKILL.md", "./SKILL.md", "notes.md"] {
            let err = reader
                .call(&file(path), &cancel)
                .await
                .err()
                .expect("a change requires a new pin");
            assert!(
                format!("{err:?}").contains("changed since"),
                "{format}: {err:?}"
            );
        }
    }
}

#[tokio::test]
async fn openclaw_manual_invocation_grants_one_private_resource_reader_only_for_that_turn() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let folder = package(
        dir,
        "ops/manual",
        "disable-model-invocation: true",
        "Read {baseDir}/references/note.md.",
    );
    fs::create_dir(folder.join("references")).unwrap();
    fs::write(folder.join("references/note.md"), "RECEIPT-174").unwrap();
    package(dir, "ops/automatic", "user-invocable: false", "model only");
    let resource = json!({"skill":"manual","path":folder.join("references/note.md")}).to_string();
    let server = start(vec![
        ok(calls_body(&[("first", "skill_read", &resource)])),
        ok(text_body("done")),
        ok(calls_body(&[("second", "skill_read", &resource)])),
        ok(text_body("done")),
    ])
    .await;
    let mut setup = Setup::new(dir, &server.url);
    setup.extra_toml = CLAW;
    let (e, _) = setup.engine();
    let cancel = CancellationToken::new();
    assert!(!e.system_prompt.contains("manual"));
    assert!(e.system_prompt.contains("automatic"));
    let activation = e.registry.get("skill_activate").unwrap();
    assert!(activation
        .call(&json!({"name":"manual","user_invocable":true}), &cancel)
        .await
        .is_err());
    assert!(activation
        .call(&json!({"name":"automatic"}), &cancel)
        .await
        .unwrap()
        .text
        .contains("model only"));
    let err = e
        .run_with_skill(request(None), "automatic", cancel.clone())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("manual invocation"));
    assert!(server.requests.lock().unwrap().is_empty());
    e.run_with_skill(request(None), "manual", cancel.clone())
        .await
        .unwrap();
    e.run(request(None), cancel).await.unwrap();
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[0].contains(folder.join("references/note.md").to_str().unwrap()));
    assert!(!requests[0].contains("{baseDir}"));
    assert!(requests[1].contains("RECEIPT-174"));
    assert!(!requests[2].contains("RECEIPT-174"));
    assert!(!requests[3].contains("RECEIPT-174"));
    assert!(requests[3].contains("no such skill"));
}

#[tokio::test]
async fn nested_packages_stay_beneath_the_original_root_and_recheck_all_components() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let package_dir = package(
        dir,
        "a/b/c/d/e/f/allowed",
        "metadata: {openclaw: {}}",
        "Use {baseDir}/note.txt",
    );
    fs::write(package_dir.join("note.txt"), "sample reference").unwrap();
    package(dir, "other/b/c/d/e/f/g/too-deep", "", "hidden");
    symlink(dir.join("skills/a"), dir.join("skills/link")).unwrap();
    let e = offline(dir, CLAW);
    let set = e.skills.as_ref().unwrap();
    assert_eq!(set.skills.len(), 1);
    assert!(set
        .diagnostics
        .iter()
        .any(|d| d.code == "category_too_deep"));
    assert!(set.diagnostics.iter().any(|d| d.code == "symlink"));
    let cancel = CancellationToken::new();
    let activation = e.registry.get("skill_activate").unwrap();
    let read = e.registry.get("skill_read").unwrap();
    let args = json!({"name":"allowed"});
    let resource = |path: &Path| json!({"skill":"allowed","path":path});
    let absolute = resource(&package_dir.join("note.txt"));
    assert!(activation
        .call(&args, &cancel)
        .await
        .unwrap()
        .text
        .contains(package_dir.to_str().unwrap()));
    assert!(read
        .call(&absolute, &cancel)
        .await
        .unwrap()
        .text
        .contains("sample reference"));
    assert!(read
        .call(&resource(&package_dir.join("../note.txt")), &cancel)
        .await
        .is_err());
    assert!(read
        .call(&resource(&dir.join("note.txt")), &cancel)
        .await
        .is_err());
    fs::rename(dir.join("skills/a"), dir.join("moved")).unwrap();
    symlink(dir.join("moved"), dir.join("skills/a")).unwrap();
    assert!(activation.call(&args, &cancel).await.is_err());
    assert!(read.call(&absolute, &cancel).await.is_err());
}

#[tokio::test]
async fn native_catalog_visibility_changes_invalidate_session_pins() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    package(dir, "tools/demo", "environments: [kanban]", "queue details");
    let server = start(vec![ok(text_body("done"))]).await;
    let mut setup = Setup::new(dir, &server.url);
    setup.extra_toml = HERMES;
    let (e, _) = setup.engine();
    let run = e
        .run(request(None), CancellationToken::new())
        .await
        .unwrap();
    let available = format!("{HERMES}[skills.available]\nenvironments=['kanban']");
    setup.extra_toml = &available;
    let (changed, _) = setup.engine();
    let err = changed
        .run(request(Some(run.session_id)), CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(err.code(), "grants_changed");
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a2a_card_only_exposes_skills_enabled_for_both_user_and_model() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    package(
        dir,
        "manual",
        "disable-model-invocation: true",
        "Hidden from model",
    );
    package(
        dir,
        "automatic",
        "user-invocable: false",
        "Hidden from operator",
    );
    package(dir, "visible", "", "Never expose this body");
    let var = format!("HARNESS_SKILL_TEST_{}", uuid::Uuid::new_v4().simple());
    std::env::set_var(&var, format!("local-{}", uuid::Uuid::new_v4()));
    let config = format!("{CLAW}[a2a]\nenabled=true\nbind='127.0.0.1:0'\ntoken_env='{var}'");
    let mut setup = Setup::new(dir, "http://localhost:8000/v1");
    setup.extra_toml = &config;
    let server = soulsteads_harness::a2a::start(setup.loaded(), setup.home())
        .await
        .unwrap();
    std::env::remove_var(var);
    let addr = server.local_addr();
    let body = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!("http://{addr}/.well-known/agent-card.json"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    server.shutdown().await;
    assert!(body.contains("skill-visible"));
    assert!(!body.contains("manual"));
    assert!(!body.contains("automatic"));
    assert!(!body.contains("Never expose this body"));
}

#[tokio::test]
async fn hermes_templates_expand_only_verified_native_bodies_and_resources_stay_confined() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let body = "Read ${HERMES_SKILL_DIR}/note.md for ${HERMES_SESSION_ID}. Keep ${HOME}, $HERMES_SKILL_DIR and {baseDir}.";
    let folder = package(dir, "team/ledger", "", body);
    let other = package(dir, "team/ledger-old", "", "Unrelated.");
    fs::write(folder.join("note.md"), body).unwrap();
    fs::write(other.join("note.md"), "old").unwrap();
    let e = offline(dir, HERMES);
    let cancel = CancellationToken::new();
    let read = e.registry.get("skill_read").unwrap();
    let activate = e.registry.get("skill_activate").unwrap();
    let args = json!({"name":"ledger","session_id":"spoofed123"});
    let text = activate.call(&args, &cancel).await.unwrap().text;
    assert!(text.contains(&body.replace("${HERMES_SKILL_DIR}", folder.to_str().unwrap())));
    let file = |path: PathBuf| json!({"skill":"team/ledger","path":path});
    let absolute = file(folder.join("note.md"));
    assert!(read
        .call(&absolute, &cancel)
        .await
        .unwrap()
        .text
        .contains(body));
    for path in [other.join("note.md"), folder.join("../ledger-old/note.md")] {
        assert!(read.call(&file(path), &cancel).await.is_err());
    }
    symlink(other.join("note.md"), folder.join("link")).unwrap();
    assert!(read
        .call(&file(folder.join("link")), &cancel)
        .await
        .is_err());
    fs::write(folder.join("SKILL.md"), "changed").unwrap();
    assert!(read.call(&absolute, &cancel).await.is_err());
    assert!(activate.call(&args, &cancel).await.is_err());
}

#[tokio::test]
async fn hermes_templates_use_each_run_session_for_model_manual_and_resumed_turns() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let body = "session=${HERMES_SESSION_ID} folder=${HERMES_SKILL_DIR}";
    // The directory itself contains a template. Only original body tokens expand.
    let auto = package(dir, "reports/${HERMES_SESSION_ID}/regular", "", body);
    let manual = package(dir, "reports/private", "environments: [kanban]", body);
    let (server, held, release) = common::start_with_response_gate(
        vec![
            ok(calls_body(&[(
                "first",
                "skill_activate",
                r#"{"name":"regular"}"#,
            )])),
            ok(text_body("second finished")),
            ok(text_body("first finished")),
            ok(text_body("resumed")),
        ],
        0,
    )
    .await;
    let mut setup = Setup::new(dir, &server.url);
    setup.extra_toml = HERMES;
    let (e, _) = setup.engine();
    let cancel = CancellationToken::new();
    let (first, second) = tokio::join!(e.run(request(None), cancel.clone()), async {
        held.await.unwrap();
        let turn = e
            .run_with_skill(request(None), "private", cancel.clone())
            .await;
        release.send(()).unwrap();
        turn
    });
    let (first, second) = (first.unwrap().session_id, second.unwrap().session_id);
    assert_ne!(first, second);
    e.run_with_skill(request(Some(second.clone())), "regular", cancel.clone())
        .await
        .unwrap();
    let unbound = e
        .registry
        .get("skill_activate")
        .unwrap()
        .call(&json!({"name":"regular"}), &cancel)
        .await
        .unwrap()
        .text;
    assert!(unbound.contains("session=${HERMES_SESSION_ID}"));
    assert!(!unbound.contains(&first) && !unbound.contains(&second));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    for (index, id, folder, absent) in [
        (1, &second, &manual, &first),
        (2, &first, &auto, &second),
        (3, &second, &auto, &first),
    ] {
        assert!(requests[index].contains(&format!("session={id} folder={}", folder.display())));
        assert!(!requests[index].contains(absent));
    }
    assert!(!requests[3].contains(manual.to_str().unwrap()));
}

#[tokio::test]
async fn hermes_templates_never_expand_other_formats_or_exceed_body_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let body = "${HERMES_SESSION_ID} ${HERMES_SKILL_DIR}";
    package(dir, "ledger", "", body);
    let cancel = CancellationToken::new();
    for settings in [CLAW, "[skills]\nroots=['skills']"] {
        let e = offline(dir, settings);
        let tool = e.registry.get("skill_activate").unwrap();
        let text = tool
            .call(&json!({"name":"ledger"}), &cancel)
            .await
            .unwrap()
            .text;
        assert!(text.contains(body));
    }
    package(dir, "team/large", "", &"${HERMES_SKILL_DIR}".repeat(8));
    package(dir, "team/session", "", &"${HERMES_SESSION_ID}".repeat(8));
    let e = offline(dir, &format!("skills_max_skill_md_bytes=240\n{HERMES}"));
    let tool = e.registry.get("skill_activate").unwrap();
    let err = tool
        .call(&json!({"name":"large"}), &cancel)
        .await
        .err()
        .expect("over limit");
    assert!(format!("{err:?}").contains("expanded skill"));
    let server = start(vec![]).await;
    let mut setup = Setup::new(dir, &server.url);
    setup.limits = "skills_max_skill_md_bytes=240";
    setup.extra_toml = HERMES;
    let (engine, _) = setup.engine();
    let err = engine
        .run_with_skill(request(None), "session", cancel)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("expanded skill"), "{err}");
    assert!(server.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn hermes_manual_activation_never_enables_model_activation_or_later_reads() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let folder = package(
        dir,
        "team/private",
        "environments: [kanban]",
        "Read ${HERMES_SKILL_DIR}/job.txt for ${HERMES_SESSION_ID}.",
    );
    let job = folder.join("job.txt");
    fs::write(&job, "FIRST-123").unwrap();
    let read = json!({"skill":"private","path":job}).to_string();
    let server = start(vec![
        ok(calls_body(&[
            ("a", "skill_activate", r#"{"name":"private"}"#),
            ("b", "skill_read", &read),
        ])),
        ok(text_body("done")),
        ok(calls_body(&[("c", "skill_read", &read)])),
        ok(text_body("done")),
    ])
    .await;
    let mut setup = Setup::new(dir, &server.url);
    setup.extra_toml = HERMES;
    let (engine, _) = setup.engine();
    let cancel = CancellationToken::new();
    let turn = engine
        .run_with_skill(request(None), "private", cancel.clone())
        .await
        .unwrap();
    fs::write(&job, "SECOND-234").unwrap();
    engine
        .run(request(Some(turn.session_id)), cancel)
        .await
        .unwrap();
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[1].contains("no such skill") && requests[1].contains("FIRST-123"));
    assert!(!requests[3].contains("SECOND-234"));
    assert_eq!(requests[3].matches("no such skill").count(), 2);
}
