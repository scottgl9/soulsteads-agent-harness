use super::{recall_text, safe, ModelIdentity, Tool, Turn, MAX_TOOLS, MAX_TURNS};
use soulsteads_harness::{
    error::HarnessError,
    journal::{derive_runs, Record, SessionDisplaySnapshot, SessionStore},
    usage::Totals,
};
use std::collections::{HashMap, VecDeque};
use std::time::Duration;

pub(super) struct History {
    pub turns: VecDeque<Turn>,
    pub summary: String,
    pub model: ModelIdentity,
}

impl History {
    /// Read the same bounded, private journal view used on reopen.
    pub(super) fn finished_usage(store: &SessionStore, session: &str, run: &str) -> Option<Totals> {
        if run.is_empty() {
            return None;
        }
        let snapshot = store.display_snapshot(session).ok()?;
        if snapshot.state.torn_tail.is_some() || snapshot.state.unterminated_tail {
            return None;
        }
        finished_usage(&snapshot.records, run)
    }

    pub fn load(store: &SessionStore, session: &str) -> Result<Self, HarnessError> {
        let SessionDisplaySnapshot {
            state,
            records,
            writer_live,
        } = store.display_snapshot(session)?;
        let runs = derive_runs(&records, &state.dangling, writer_live);
        let mut summary = match runs.last() {
            Some(run) => format!(
                "Saved session · last recorded: {}",
                status(run.status, &run.engine_status)
            ),
            None => match &state.forked_from {
                Some(source) => format!(
                    "Fork · {} inherited messages through record {}",
                    source.context_messages, source.parent_record
                ),
                None if matches!(records.get(1), Some((_, Record::HandoffImported { .. }))) => {
                    "Imported conversation · untrusted text only".into()
                }
                None => "Saved session · no recorded turns".into(),
            },
        };
        if writer_live {
            summary.push_str(" · another writer observed at reopen");
        } else if !state.dangling.is_empty() {
            summary.push_str(" · tool effect unknown; inspect before continuing");
        } else if state.torn_tail.is_some() || state.unterminated_tail {
            summary.push_str(" · incomplete journal tail");
        }
        let selected = runs.len().saturating_sub(MAX_TURNS - 1);
        let mut turns: VecDeque<_> = runs[selected..]
            .iter()
            .map(|r| {
                let mut t = Turn {
                    status: status(r.status, &r.engine_status),
                    tool_total: r.tool_outcomes.len() + r.unknown_effect_attempts.len(),
                    ..Turn::default()
                };
                for d in state
                    .dangling
                    .iter()
                    .filter(|d| d.run_id == r.run_id)
                    .take(MAX_TOOLS)
                {
                    let status =
                        if writer_live && runs.last().is_some_and(|last| last.run_id == r.run_id) {
                            "in flight at reopen"
                        } else {
                            "effect unknown"
                        };
                    t.tools.push(Tool::recorded(&d.attempt_id, &d.name, status));
                }
                t.tools.extend(
                    r.tool_outcomes
                        .iter()
                        .take(MAX_TOOLS.saturating_sub(t.tools.len()))
                        .map(|o| {
                            let label = if o.tool.is_empty() { "tool" } else { &o.tool };
                            Tool::recorded(&o.attempt_id, label, &o.status)
                        }),
                );
                t
            })
            .collect();
        let index: HashMap<_, _> = runs[selected..]
            .iter()
            .enumerate()
            .map(|(i, r)| (r.run_id.as_str(), i))
            .collect();
        let mut run_start = HashMap::new();
        let mut tool_start = HashMap::new();
        for (ms, rec) in &records {
            let run = match rec {
                Record::UserMessage { run_id, .. }
                | Record::AssistantMessage { run_id, .. }
                | Record::ModelUsage { run_id, .. }
                | Record::RunStarted { run_id, .. }
                | Record::RunFinished { run_id, .. }
                | Record::ToolAttempt { run_id, .. }
                | Record::ToolResult { run_id, .. } => run_id,
                _ => continue,
            };
            let Some(t) = index.get(run.as_str()).and_then(|i| turns.get_mut(*i)) else {
                continue;
            };
            match rec {
                Record::UserMessage { content, .. } => {
                    if !t.user.is_empty() {
                        t.recall_user = None;
                        t.user.push('\n');
                    } else {
                        t.recall_user = recall_text(content);
                    }
                    let available = 4096usize.saturating_sub(t.user.len());
                    if available > 0 {
                        t.user.push_str(&safe(content, available, true));
                    }
                }
                Record::AssistantMessage {
                    content: Some(text),
                    check_id: None,
                    ..
                } if !text.trim().is_empty() => {
                    t.record_answer(text, false);
                }
                Record::ModelUsage { .. } => add_usage(&mut t.usage, rec),
                Record::RunStarted { .. } => {
                    run_start.insert(run.as_str(), *ms);
                }
                Record::RunFinished { .. } => {
                    t.usage_verified = state.torn_tail.is_none() && !state.unterminated_tail;
                    t.elapsed = run_start
                        .get(run.as_str())
                        .and_then(|start| elapsed(*start, *ms));
                }
                Record::ToolAttempt { attempt_id, .. }
                    if t.tools.iter().any(|x| x.id == *attempt_id) =>
                {
                    tool_start.insert(attempt_id.as_str(), *ms);
                }
                Record::ToolResult { attempt_id, .. } => {
                    if let Some(tool) = t.tools.iter_mut().find(|x| x.id == *attempt_id) {
                        tool.elapsed = tool_start
                            .get(attempt_id.as_str())
                            .and_then(|start| elapsed(*start, *ms));
                    }
                }
                _ => {}
            }
        }
        Ok(Self {
            turns,
            summary,
            model: ModelIdentity {
                model: state.model,
                provider: state.provider,
                endpoint: state.endpoint_sha256,
            },
        })
    }
}

fn add_usage(totals: &mut Totals, record: &Record) {
    if let Record::ModelUsage {
        prompt_tokens,
        completion_tokens,
        ..
    } = record
    {
        totals.add(*prompt_tokens, *completion_tokens);
    }
}

fn finished_usage(records: &[(u128, Record)], run: &str) -> Option<Totals> {
    let mut totals = Totals::default();
    let mut finished = false;
    for (_, record) in records {
        match record {
            Record::ModelUsage { run_id, .. } if run_id == run => {
                add_usage(&mut totals, record);
            }
            Record::RunFinished { run_id, .. } if run_id == run => finished = true,
            _ => {}
        }
    }
    finished.then_some(totals)
}

fn status(value: &str, engine: &str) -> String {
    match value {
        "admitted" => "admitted at reopen".into(),
        "running" => "running at reopen".into(),
        "failed" if engine == "timed_out" => "timed out".into(),
        "failed" if engine == "limit_exceeded" => "limit exceeded".into(),
        "uncertain" => "interrupted or uncertain".into(),
        s => safe(s, 80, false),
    }
}

fn elapsed(start: u128, end: u128) -> Option<Duration> {
    if start == 0 || end < start {
        return None;
    }
    u64::try_from(end - start).ok().map(Duration::from_millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finished_usage_counts_checker_and_only_selected_run() {
        let usage = |run: &str, ordinal, check: Option<&str>, prompt, completion| {
            (
                0,
                Record::ModelUsage {
                    run_id: run.into(),
                    ordinal,
                    check_id: check.map(str::to_owned),
                    prompt_tokens: prompt,
                    completion_tokens: completion,
                    details: Default::default(),
                    served_model: None,
                },
            )
        };
        let mut records = vec![
            usage("other", 1, None, Some(99), Some(99)),
            usage("selected", 1, None, Some(12), Some(3)),
            usage("selected", 2, Some("checker"), Some(7), Some(2)),
            usage("selected", 3, Some("checker"), None, Some(2)),
        ];
        assert!(finished_usage(&records, "selected").is_none());
        records.push((
            0,
            Record::RunFinished {
                run_id: "selected".into(),
                status: "completed".into(),
                reason: None,
                provider_failure: None,
                context_limit: None,
            },
        ));
        let totals = finished_usage(&records, "selected").unwrap();
        assert_eq!(
            (
                totals.requests,
                totals.prompt_tokens,
                totals.completion_tokens,
                totals.unknown_requests,
            ),
            (3, 19, 7, 1)
        );
        assert!(finished_usage(&records, "other").is_none());
    }
}
