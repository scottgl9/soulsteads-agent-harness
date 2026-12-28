//! Multiple exact changes can share a file but remain a single reviewed write.
use serde_json::json;
use soulsteads_harness::{
    interactive::args_summary,
    workspace_edit::{apply, inspect, preview, read_edits, Review, TOOL},
};
use std::{fs, path::Path};
use tokio_util::sync::CancellationToken;

type Request<'a> = (&'a str, &'a str, &'a str);

fn review(work: &Path, edits: &[Request<'_>], limit: usize) -> std::io::Result<Review> {
    let edits = edits
        .iter()
        .map(|(path, old, new)| json!({"path":path,"old_string":old,"new_string":new}))
        .collect::<Vec<_>>();
    let text = json!({"edits":edits}).to_string();
    preview(
        work,
        read_edits(text.as_bytes())?,
        limit,
        &CancellationToken::new(),
    )
}

#[test]
fn interleaved_edits_are_reviewed_in_file_then_source_order_and_recovered_once() {
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    fs::create_dir(&work).unwrap();
    let original = "private\nλ old\tend\r\nhide ζtwo tail";
    fs::write(work.join("z"), original).unwrap();
    fs::write(work.join("a"), "fruit\n").unwrap();
    let request = [
        ("z", "two", "TWO"),
        ("a", "fruit", "apple"),
        ("z", "old", "new\nplus"),
        ("z", "end", ""),
    ];
    let plan = review(&work, &request, 256).unwrap();
    let changes = json!(plan.changes());
    assert_eq!(changes.as_array().unwrap().len(), 4);
    assert_eq!(changes[3]["path"], "a");
    assert_eq!(changes[3]["old_string"], "fruit");
    assert!(changes[3].get("part").is_none());
    assert_eq!(
        args_summary(TOOL, &json!({"files":changes})),
        "4 edits in 2 files"
    );
    for (i, (old, line, column, updated_line, updated_column)) in [
        ("old", 2, 3, 2, 3),
        ("end", 2, 7, 3, 6),
        ("two", 3, 7, 4, 7),
    ]
    .into_iter()
    .enumerate()
    {
        let change = &changes[i];
        assert_eq!(change["path"], "z");
        assert_eq!(change["old_string"], old);
        assert_eq!(change["part"], i + 1);
        assert_eq!(change["parts"], 3);
        assert_eq!(change["line"], line);
        assert_eq!(change["column"], column);
        assert_eq!(change["updated_line"], updated_line);
        assert_eq!(change["updated_column"], updated_column);
        assert_eq!(change["before_sha256"], changes[0]["before_sha256"]);
        assert_eq!(change["after_sha256"], changes[0]["after_sha256"]);
        let diff = change["diff"].as_str().unwrap();
        assert!(diff.contains(&format!("part {} of 3", i + 1)));
        assert!(diff.contains(&format!("- line {line}, column {column}")));
        assert!(diff.contains(&format!("+ line {updated_line}, column {updated_column}")));
    }
    assert!(changes[1]["diff"].as_str().unwrap().contains("+ (delete)"));
    assert!(changes[2]["diff"]
        .as_str()
        .unwrap()
        .contains("+ 4 | \"TWO\""));
    for hidden in ["private", "hide", "tail"] {
        assert!(!changes.to_string().contains(hidden));
    }
    assert!(!home.exists());
    let report = apply(&home, plan, &CancellationToken::new()).unwrap();
    assert_eq!(report.status, "applied");
    assert_eq!(report.files.len(), 2);
    assert_eq!(report.files[0].path, "z");
    assert_eq!(report.files[1].path, "a");
    assert_eq!(
        fs::read_to_string(work.join("z")).unwrap(),
        "private\nλ new\nplus\t\r\nhide ζTWO tail"
    );
    assert_eq!(fs::read_to_string(work.join("a")).unwrap(), "apple\n");
    let record = inspect(&home, &report.recovery, None).unwrap();
    assert_eq!(record["files"].as_array().unwrap().len(), 2);
    let displaced = record["files"][0]["observed"]["preserved_name"]
        .as_str()
        .unwrap();
    assert_eq!(fs::read_to_string(work.join(displaced)).unwrap(), original);
    assert_eq!(fs::read_dir(&work).unwrap().count(), 4);
    assert_eq!(
        inspect(&home, &report.recovery, Some("z")).unwrap(),
        original
    );
}

#[test]
fn confirmation_binds_input_order_and_fragments_even_when_final_text_is_identical() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join("a"), "abcd").unwrap();
    fs::write(root.join("b"), "x").unwrap();
    let x = ("a", "a", "A");
    let y = ("a", "d", "D");
    let z = ("b", "x", "X");
    let receipt = |edits: &[Request<'_>]| review(root, edits, 4).unwrap().receipt().unwrap();
    let reviewed = receipt(&[x, z, y]);
    assert_eq!(reviewed, receipt(&[x, z, y]));
    assert_ne!(reviewed, receipt(&[x, y, z]));
    assert_ne!(reviewed, receipt(&[y, z, x]));
    assert_ne!(reviewed, receipt(&[x, z, ("a", "cd", "cD")]));
    assert_ne!(reviewed, receipt(&[x, z, ("a", "d", "E")]));
    assert_ne!(reviewed, receipt(&[("a", "abcd", "AbcD"), z]));
}

#[test]
fn a_conflict_preserves_both_originals_and_applies_all_or_no_changes_per_file() {
    use std::os::fd::AsRawFd;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("work");
    let home = temp.path().join("home");
    fs::create_dir(&root).unwrap();
    let a = root.join("a");
    let b = root.join("b");
    fs::write(&a, "red blue").unwrap();
    fs::write(&b, "penguin").unwrap();
    let request = [
        ("a", "red", "green"),
        ("b", "penguin", "gull"),
        ("a", "blue", "gold"),
    ];
    let cancel = CancellationToken::new();
    let stale = review(&root, &request, 256).unwrap();
    fs::write(&b, "penguin, revised").unwrap();
    assert!(apply(&home, stale, &cancel).is_err());
    assert_eq!(fs::read_to_string(&a).unwrap(), "red blue");
    assert!(!home.exists());
    let fresh = review(&root, &request, 256).unwrap();
    let lock = fs::File::open(&b).unwrap();
    // SAFETY: lock remains live through apply.
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let result = apply(&home, fresh, &cancel).unwrap();
    assert_eq!(result.status, "incomplete");
    assert_eq!(result.files.len(), 2);
    assert_eq!(result.files[0].status, "applied");
    assert_eq!(result.files[1].status, "refused");
    assert_eq!(fs::read_to_string(&a).unwrap(), "green gold");
    assert_eq!(fs::read_to_string(&b).unwrap(), "penguin, revised");
    assert_eq!(
        inspect(&home, &result.recovery, Some("a")).unwrap(),
        "red blue"
    );
    assert_eq!(
        inspect(&home, &result.recovery, Some("b")).unwrap(),
        "penguin, revised"
    );
}

#[test]
fn adjacent_changes_match_only_the_original_and_use_the_final_size() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join("a"), "abcd").unwrap();
    let first = ("a", "a", "bcd");
    let second = ("a", "bcd", "a");
    let plan = review(root, &[second, first], 4).unwrap();
    let output = json!(plan.changes());
    assert_eq!(output[1]["updated_column"], 4);
    assert_eq!(
        output[0]["after_sha256"],
        soulsteads_harness::instructions::sha256_hex(b"bcda")
    );
    assert_eq!(
        args_summary(TOOL, &json!({"edits":[{"path":"a"},{"path":"a"}]})),
        "2 edits in 1 file"
    );
}

#[test]
fn reject_ambiguous_overlapping_cascading_no_op_or_oversized_changes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join("a"), "abcd").unwrap();
    for (first, second, reason) in [
        (("ab", "A"), ("bc", "B"), "overlap"),
        (("ab", "X"), ("ab", "Y"), "overlap"),
        (("a", "z"), ("z", "x"), "not found"),
        (("a", "ab"), ("bc", "c"), "unchanged"),
        (("a", "aa"), ("b", "bb"), "budget"),
    ] {
        let err = review(
            root,
            &[("a", first.0, first.1), ("a", second.0, second.1)],
            5,
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains(reason), "{err}");
    }
    fs::write(root.join("a"), "aaabc").unwrap();
    let ambiguous = review(root, &[("a", "c", "C"), ("a", "aa", "z")], 5)
        .err()
        .unwrap();
    assert!(ambiguous.to_string().contains("unique"));
    assert_eq!(fs::read_to_string(root.join("a")).unwrap(), "aaabc");
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);
}

#[test]
fn the_eight_edit_limit_counts_replacements_and_the_byte_budget_counts_files() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let meg = 1024 * 1024;
    let text = format!("123456789{}", ".".repeat(meg - 9));
    fs::write(root.join("a"), &text).unwrap();
    fs::write(root.join("b"), &text).unwrap();
    let mut edits = ["1", "2", "3", "4", "5", "6", "7", "8"]
        .map(|s| ("a", s, "x"))
        .to_vec();
    assert_eq!(review(root, &edits, meg).unwrap().changes().len(), 8);
    edits.push(("a", "9", "x"));
    assert!(review(root, &edits, meg).is_err());
    edits.truncate(2);
    edits.push(("b", "3", "x"));
    review(root, &edits, meg + 1).unwrap();
    edits[0].2 = "xx";
    assert!(review(root, &edits, meg + 1).is_err());
}
