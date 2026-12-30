use super::super::*;
use super::*;

const OWNER: &str = "00000000-0000-4000-8000-000000000001";
const FIRST_SESSION: &str = "00000000-0000-4000-8000-000000000002";
const FIRST_RUN: &str = "00000000-0000-4000-8000-000000000003";
const BOOT: &str = "00000000-0000-4000-8000-000000000004";

fn identity() -> SessionIdentity {
    SessionIdentity {
        provider: "chat_completions".into(),
        endpoint_sha256: "a".repeat(64),
        model: "model".into(),
        system_sha256: "b".repeat(64),
        instructions: vec![],
        workspace: None,
        tools: vec![],
    }
}

fn binding() -> WorkflowBinding {
    WorkflowBinding {
        version: 1,
        route_sha256: "b".repeat(64),
        policy_sha256: "c".repeat(64),
        bindings_sha256: "d".repeat(64),
        boot_id: BOOT.into(),
        started_ms: 1,
        expires_ms: 2,
        verification: WorkflowVerification::Reply,
        steps: vec![WorkflowStep {
            relative_path: "steps/one.md".into(),
            sha256: "a".repeat(64),
            gates: vec!["ok".into(), "accepted".into()],
        }],
    }
}

#[test]
fn a_journal_cannot_mix_step_sources() {
    let mut route = binding();
    let mut next = route.steps[0].clone();
    next.relative_path = "WORKFLOW.yaml#two".into();
    route.steps.push(next);
    assert!(validate_binding(&route).is_err());
    route.steps[0].relative_path = "WORKFLOW.md#one".into();
    assert!(validate_binding(&route).is_err());
    route.steps[0].relative_path = "WORKFLOW.yaml#one".into();
    assert!(validate_binding(&route).is_ok());
    for bad in [
        "WORKFLOW.yaml#../one",
        "other.yaml#one",
        "WORKFLOW.yaml#one#two",
        "WORKFLOW.yaml#",
    ] {
        route.steps[0].relative_path = bad.into();
        assert!(validate_binding(&route).is_err());
    }
}

fn reservation() -> StepReservation {
    StepReservation {
        index: 0,
        step_sha256: "a".repeat(64),
        session_id: FIRST_SESSION.into(),
        run_id: FIRST_RUN.into(),
    }
}

fn success(reservation: StepReservation) -> StepDecision {
    StepDecision {
        reservation,
        run_status: RunStatus::Completed,
        gates: vec![true, true],
        failure: None,
    }
}

#[test]
fn writer_persists_binding_reservation_and_decision_across_reopen() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path(), "tester");
    let binding = binding();
    let mut writer = WorkflowWriter::create(&store, OWNER, &identity(), binding.clone()).unwrap();
    let path = store.path(OWNER).unwrap();
    let genesis = std::fs::read(&path).unwrap();
    assert_eq!(genesis.split(|b| *b == b'\n').count(), 3);
    assert_eq!(inspect(&store, OWNER).unwrap().binding, binding);
    assert!(matches!(
        WorkflowWriter::open(&store, OWNER),
        Err(HarnessError::SessionLocked(_))
    ));

    let reservation = reservation();
    writer.reserve(reservation.clone()).unwrap();
    drop(writer);
    let mut writer = WorkflowWriter::open(&store, OWNER).unwrap();
    assert_eq!(writer.state().pending, Some(reservation.clone()));
    let decision = success(reservation);
    writer.decide(decision.clone()).unwrap();
    assert!(writer.state().pending.is_none());
    assert_eq!(writer.state().decisions, [decision]);
    assert_eq!(&inspect(&store, OWNER).unwrap(), writer.state());
    assert!(std::fs::read(path).unwrap().starts_with(&genesis));
}

#[test]
fn rejected_final_decision_preserves_the_reserved_authority() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path(), "tester");
    let mut writer = WorkflowWriter::create(&store, OWNER, &identity(), binding()).unwrap();
    let path = store.path(OWNER).unwrap();
    let reservation = reservation();
    writer.reserve(reservation.clone()).unwrap();
    let reserved = std::fs::read(&path).unwrap();
    let accepted = writer
        .publish_decision(success(reservation.clone()), || {
            // The passing evidence is already synced but cannot advance
            // the cursor without a matching confirmation.
            let bytes = std::fs::read(&path).unwrap();
            assert!(bytes.starts_with(&reserved) && bytes.len() > reserved.len());
            assert!(inspect(&store, OWNER).unwrap().decisions.is_empty());
            assert_eq!(
                inspect(&store, OWNER).unwrap().pending.as_ref(),
                Some(&reservation)
            );
            false
        })
        .unwrap();
    assert!(!accepted);
    let prepared = std::fs::read(&path).unwrap();
    assert!(prepared.starts_with(&reserved));
    assert!(!String::from_utf8_lossy(&prepared).contains("decision_confirmed"));
    drop(writer);
    let reopened = WorkflowWriter::open(&store, OWNER).unwrap();
    assert!(reopened.state().decisions.is_empty());
    assert_eq!(reopened.state().pending.as_ref(), Some(&reservation));
}

#[test]
fn workflow_owner_lock_probe() {
    let Some(home) = std::env::var_os("HARNESS_WORKFLOW_LOCK_PROBE_HOME") else {
        return;
    };
    let store = SessionStore::new(Path::new(&home), "tester");
    assert!(matches!(
        WorkflowWriter::open(&store, OWNER),
        Err(HarnessError::SessionLocked(_))
    ));
    assert_eq!(inspect(&store, OWNER).unwrap().pending, Some(reservation()));
}

#[test]
fn owner_lock_excludes_an_independent_process_but_not_read_only_status() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path(), "tester");
    let mut writer = WorkflowWriter::create(&store, OWNER, &identity(), binding()).unwrap();
    writer.reserve(reservation()).unwrap();
    let path = store.path(OWNER).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "journal::workflows::tests::workflow_owner_lock_probe",
        ])
        .env("HARNESS_WORKFLOW_LOCK_PROBE_HOME", home.path())
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{output:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    drop(writer);
    assert_eq!(
        WorkflowWriter::open(&store, OWNER).unwrap().state().pending,
        Some(reservation())
    );
}

#[test]
fn typed_failures_round_trip_as_terminal_owner_decisions() {
    use WorkflowFailure::*;
    use WorkflowVerification::*;
    for (verification, failure, run_status, gates) in [
        (Reply, IncompleteTurn, RunStatus::Failed, vec![]),
        (Reply, IncompleteTurn, RunStatus::Completed, vec![]),
        (Reply, Cancelled, RunStatus::Cancelled, vec![]),
        (Reply, DeadlineExceeded, RunStatus::TimedOut, vec![]),
        (Mixed, Cancelled, RunStatus::Completed, vec![]),
        (Mixed, DeadlineExceeded, RunStatus::Completed, vec![]),
        (
            Mixed,
            ReplyMismatch,
            RunStatus::Completed,
            vec![false, true],
        ),
        (
            Artifact,
            ArtifactUnavailable,
            RunStatus::Completed,
            vec![false, true],
        ),
        (
            Mixed,
            ArtifactSha256Mismatch,
            RunStatus::Completed,
            vec![true, false],
        ),
    ] {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path(), "tester");
        let mut writer = WorkflowWriter::create(
            &store,
            OWNER,
            &identity(),
            WorkflowBinding {
                verification,
                ..binding()
            },
        )
        .unwrap();
        writer.reserve(reservation()).unwrap();
        let expected = StepDecision {
            reservation: reservation(),
            run_status,
            gates,
            failure: Some(failure),
        };
        writer.decide(expected.clone()).unwrap();
        assert_eq!(inspect(&store, OWNER).unwrap().decisions, [expected]);
    }
}

#[test]
fn invalid_genesis_is_never_published() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path(), "tester");
    let mut with_grant = identity();
    with_grant.tools.push("run_command".into());
    let mut bad_version = binding();
    bad_version.version = 2;
    let mut oversized = binding();
    oversized.steps[0].relative_path = "part/".repeat(MAX_BYTES / 5) + "step.md";
    for (id, identity, binding) in [
        (OWNER, with_grant, binding()),
        (OWNER, identity(), bad_version),
        (OWNER, identity(), oversized),
        ("ordinary-id", identity(), binding()),
    ] {
        assert!(WorkflowWriter::create(&store, id, &identity, binding).is_err());
        assert!(store.list().unwrap().is_empty());
        assert!(!store.path(OWNER).unwrap().with_extension("lock").exists());
    }
}

#[test]
fn a_binding_that_fits_but_cannot_confirm_every_step_is_refused_before_publication() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path(), "tester");
    let mut binding = binding();
    binding.steps = (0..MAX_STEPS)
        .map(|index| WorkflowStep {
            relative_path: format!("{}{index}.md", format!("{}/", "x".repeat(64)).repeat(46)),
            sha256: "a".repeat(64),
            gates: (0..MAX_GATES)
                .map(|gate| format!("{}_{gate}", "g".repeat(62)))
                .collect(),
        })
        .collect();
    let header = Record::Workflow {
        event: WorkflowEvent::Started {
            agent_id: "tester".into(),
            session_id: OWNER.into(),
        },
    };
    let mut bytes = encode_line(&header, u128::MAX).unwrap();
    bytes.extend(
        encode_line(
            &Record::Workflow {
                event: WorkflowEvent::Bound {
                    binding: binding.clone(),
                },
            },
            u128::MAX,
        )
        .unwrap(),
    );
    assert!(
        project(&bytes, "tester", OWNER).is_ok(),
        "genesis alone fits"
    );
    assert!(WorkflowWriter::create(&store, OWNER, &identity(), binding).is_err());
    assert!(!store.path(OWNER).unwrap().exists());
    assert!(!store.path(OWNER).unwrap().with_extension("lock").exists());
}

#[test]
fn writer_checks_reservation_order_and_rejects_reused_ids_cross_field() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path(), "tester");
    let mut binding = binding();
    binding.steps.push(WorkflowStep {
        relative_path: "two.md".into(),
        ..binding.steps[0].clone()
    });
    let mut writer = WorkflowWriter::create(&store, OWNER, &identity(), binding).unwrap();
    let path = store.path(OWNER).unwrap();
    let first = reservation();
    let genesis = std::fs::read(&path).unwrap();
    assert!(writer.decide(success(first.clone())).is_err());
    for bad in [
        StepReservation {
            index: 1,
            ..first.clone()
        },
        StepReservation {
            step_sha256: "e".repeat(64),
            ..first.clone()
        },
        StepReservation {
            session_id: OWNER.into(),
            ..first.clone()
        },
        StepReservation {
            run_id: FIRST_SESSION.into(),
            ..first.clone()
        },
        StepReservation {
            run_id: "00000000-0000-4000-8000-00000000000A".into(),
            ..first.clone()
        },
    ] {
        assert!(writer.reserve(bad).is_err());
    }
    assert_eq!(std::fs::read(&path).unwrap(), genesis);
    writer.reserve(first.clone()).unwrap();
    let reserved = std::fs::read(&path).unwrap();
    assert!(writer.reserve(first.clone()).is_err());
    assert!(writer
        .decide(success(StepReservation {
            run_id: BOOT.into(),
            ..first.clone()
        }))
        .is_err());
    assert_eq!(std::fs::read(&path).unwrap(), reserved);
    writer.decide(success(first.clone())).unwrap();
    assert!(writer.decide(success(first.clone())).is_err());
    let second = StepReservation {
        index: 1,
        session_id: FIRST_RUN.into(),
        run_id: BOOT.into(),
        ..first
    };
    assert!(writer.reserve(second.clone()).is_err());
    let second = StepReservation {
        session_id: "00000000-0000-4000-8000-000000000005".into(),
        ..second
    };
    writer.reserve(second.clone()).unwrap();
    writer.decide(success(second.clone())).unwrap();
    assert!(writer.reserve(second).is_err());
    assert_eq!(&inspect(&store, OWNER).unwrap(), writer.state());
}

#[test]
fn decision_requires_consistent_gate_evidence_and_a_failure_is_terminal() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path(), "tester");
    let mut binding = binding();
    binding.steps.push(WorkflowStep {
        relative_path: "two.md".into(),
        ..binding.steps[0].clone()
    });
    let mut writer = WorkflowWriter::create(&store, OWNER, &identity(), binding).unwrap();
    let path = store.path(OWNER).unwrap();
    let reservation = reservation();
    writer.reserve(reservation.clone()).unwrap();
    let reserved = std::fs::read(&path).unwrap();
    let ok = success(reservation.clone());
    let mismatch = StepDecision {
        gates: vec![true, false],
        failure: Some(WorkflowFailure::ReplyMismatch),
        ..ok.clone()
    };
    for bad in [
        StepDecision {
            gates: vec![true],
            ..ok.clone()
        },
        StepDecision {
            gates: vec![true, false],
            ..ok.clone()
        },
        StepDecision {
            run_status: RunStatus::Failed,
            ..ok.clone()
        },
        StepDecision {
            failure: mismatch.failure,
            ..ok.clone()
        },
        StepDecision {
            failure: Some(WorkflowFailure::ArtifactUnavailable),
            ..mismatch.clone()
        },
        StepDecision {
            failure: Some(WorkflowFailure::IncompleteTurn),
            ..mismatch.clone()
        },
        StepDecision {
            run_status: RunStatus::Cancelled,
            ..mismatch.clone()
        },
    ] {
        assert!(writer.decide(bad).is_err());
    }
    assert_eq!(std::fs::read(&path).unwrap(), reserved);
    writer.decide(mismatch.clone()).unwrap();
    let failed = std::fs::read(&path).unwrap();
    drop(writer);
    let mut writer = WorkflowWriter::open(&store, OWNER).unwrap();
    assert_eq!(writer.state().decisions, [mismatch]);
    assert!(writer
        .reserve(StepReservation {
            index: 1,
            session_id: BOOT.into(),
            run_id: "00000000-0000-4000-8000-000000000005".into(),
            ..reservation
        })
        .is_err());
    assert_eq!(std::fs::read(&path).unwrap(), failed);
}

#[test]
fn readers_refuse_malformed_or_unterminated_producer_bytes_without_repairs() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path(), "tester");
    let mut writer = WorkflowWriter::create(&store, OWNER, &identity(), binding()).unwrap();
    let path = store.path(OWNER).unwrap();
    let genesis = std::fs::read_to_string(&path).unwrap();
    writer.reserve(reservation()).unwrap();
    let pending = std::fs::read_to_string(&path).unwrap();
    writer.decide(success(reservation())).unwrap();
    drop(writer);
    let valid = std::fs::read_to_string(&path).unwrap();
    let one_frame = genesis.lines().next().unwrap().to_owned() + "\n";
    let final_frame = valid.strip_prefix(&pending).unwrap();
    let cases = [
        ("missing binding", one_frame),
        (
            "unsupported binding version",
            valid.replace("\"version\":1", "\"version\":2"),
        ),
        (
            "unexpected header grant",
            valid.replace(
                "\"type\":\"started\"",
                "\"type\":\"started\",\"tools\":[\"run_command\"]",
            ),
        ),
        ("foreign owner", valid.replace(OWNER, BOOT)),
        (
            "foreign agent",
            valid.replace("\"agent_id\":\"tester\"", "\"agent_id\":\"other\""),
        ),
        (
            "duplicate header identity",
            valid.replace("\"agent_id\":", "\"agent_id\":\"other\",\"agent_id\":"),
        ),
        (
            "unknown frame key",
            valid.replace("\"event\":", "\"literal\":\"no\",\"event\":"),
        ),
        (
            "duplicate frame key",
            valid.replace(
                "\"kind\":\"workflow\"",
                "\"kind\":\"workflow\",\"kind\":\"workflow\"",
            ),
        ),
        (
            "unknown nested key",
            valid.replace("\"version\":1", "\"version\":1,\"text\":\"no\""),
        ),
        (
            "unknown event",
            valid.replace("decision_prepared", "future_event"),
        ),
        (
            "missing nullable failure",
            valid.replace(",\"failure\":null", ""),
        ),
        (
            "false success",
            valid.replace("\"gates\":[true,true]", "\"gates\":[false,true]"),
        ),
        (
            "decision without reservation",
            genesis.clone() + final_frame,
        ),
        (
            "ordinary event",
            genesis.clone() + "{\"ts_ms\":1,\"kind\":\"run_admitted\",\"run_id\":\"no\"}\n",
        ),
        (
            "torn event",
            pending.clone() + "{\"ts_ms\":1,\"kind\":\"workflow\",\"eve",
        ),
        ("unterminated binding", genesis.trim_end().to_owned()),
        ("unterminated success", valid.trim_end().to_owned()),
        ("oversized", pending + &" ".repeat(MAX_BYTES)),
    ];
    let lock = path.with_extension("lock");
    for (name, bytes) in cases {
        assert_ne!(bytes, valid, "mutation must change the fixture: {name}");
        std::fs::write(&path, bytes.as_bytes()).unwrap();
        std::fs::remove_file(&lock).unwrap();
        assert!(inspect(&store, OWNER).is_err(), "read-only: {name}");
        assert!(
            !lock.exists(),
            "read-only inspection created a lock: {name}"
        );
        assert!(
            WorkflowWriter::open(&store, OWNER).is_err(),
            "writer: {name}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes.as_bytes(), "{name}");
        assert!(!path.with_extension("attention").exists());
    }
}

#[test]
fn ordinary_open_does_not_mark_recognizable_malformed_workflow_frames() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path(), "tester");
    let journal = store.create(OWNER, &identity()).unwrap();
    let path = journal.path();
    let mut bytes = std::fs::read(path).unwrap();
    bytes.extend(b"{\"ts_ms\":1,\"kind\":\"workflow\",\"event\":{\"type\":\"unknown\"}}\n");
    std::fs::write(path, &bytes).unwrap();
    let lock = store.lock(OWNER).unwrap();
    assert!(matches!(
        store.open_for_run(OWNER, &lock),
        Err(HarnessError::SessionInvalid(_))
    ));
    assert!(!path.with_extension("attention").exists());
    assert_eq!(std::fs::read(path).unwrap(), bytes);
}

#[test]
fn ordinary_authority_refuses_every_owner_event_without_repair() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path(), "tester");
    let journal = store.create(OWNER, &identity()).unwrap();
    let path = journal.path();
    let header = std::fs::read(path).unwrap();
    let reservation = serde_json::json!({
        "index": 0, "step_sha256": "a".repeat(64), "session_id": FIRST_SESSION, "run_id": FIRST_RUN,
    });
    let variants = [
        serde_json::json!({"type": "bound", "binding": {
            "version": 1, "route_sha256": "b".repeat(64), "policy_sha256": "c".repeat(64),
            "bindings_sha256": "d".repeat(64), "boot_id": BOOT, "started_ms": 1, "expires_ms": 2,
            "verification": "reply_contract_only",
            "steps": [{"relative_path": "step.md", "sha256": "a".repeat(64), "gates": ["ok"]}],
        }}),
        serde_json::json!({"type": "step_reserved", "reservation": reservation}),
        serde_json::json!({"type": "decision_prepared", "decision": {
            "reservation": reservation, "run_status": "completed", "gates": [true], "failure": null,
        }}),
    ];
    let lock = store.lock(OWNER).unwrap();
    for event in variants {
        let mut bytes = header.clone();
        let line = serde_json::json!({"ts_ms": 10, "kind": "workflow", "event": event});
        bytes.extend(line.to_string().as_bytes());
        bytes.extend(b"\n{\"ts_ms\":10,\"kind\":");
        std::fs::write(path, &bytes).unwrap();
        let refused = |err: Option<HarnessError>| {
            assert!(
                matches!(err, Some(HarnessError::SessionInvalid(ref detail)) if detail.contains("workflow")),
                "{err:?}"
            );
        };
        refused(store.inspect(OWNER).err());
        refused(store.records(OWNER).err());
        refused(store.closed_snapshot(OWNER, 8192).err());
        refused(store.open_for_run(OWNER, &lock).err());
        refused(store.recovery_snapshot(OWNER, &lock).err());
        refused(
            store
                .open_for_recovery(OWNER, &lock, &crate::instructions::sha256_hex(&bytes))
                .err(),
        );
        refused(store.fork_source(OWNER, None, None, &lock).err());
        assert_eq!(std::fs::read(path).unwrap(), bytes);
        let mut names = crate::private::list_names(&store.home, &store.dir).unwrap();
        names.sort();
        assert_eq!(names, [format!("{OWNER}.jsonl"), format!("{OWNER}.lock")]);
    }
}
