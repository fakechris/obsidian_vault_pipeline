//! Answer-level evaluation. Live and offline runs share the same transcript
//! scorer. A resolved reference establishes identity, not semantic support.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ovp_llm::{AssistantBlock, ModelMessage};
use ovp_memory::agent_transcript::{TRANSCRIPT_SCHEMA, TranscriptEvent as Event};
use ovp_memory::verify::citations_in_order;
use serde_json::{Value, json};

use super::retrieval_eval::{Qrel, load_qrels};
use crate::CliError;

pub struct AgentEvalArgs {
    pub vault_root: PathBuf,
    /// Qrel file or directory (same format as retrieval-eval).
    pub qrels: PathBuf,
    /// Only run these qrel ids (empty = all).
    pub ids: Vec<String>,
    pub out: PathBuf,
    /// Cap on questions actually run (cost guard).
    pub max_questions: usize,
    pub replay_transcript: Option<PathBuf>,
}

pub fn run(args: AgentEvalArgs) -> Result<(), CliError> {
    let mut qrels = load_qrels(&args.qrels)?;
    if !args.ids.is_empty() {
        for id in &args.ids {
            if !qrels.iter().any(|q| q.id == *id) {
                return Err(CliError::Io(format!("unknown qrel id: {id}")));
            }
        }
        qrels.retain(|q| args.ids.contains(&q.id));
    }
    if qrels.is_empty() || args.max_questions == 0 {
        return Err(CliError::Io("no qrel records selected".into()));
    }
    let model = ovp_index::read_index(&args.vault_root).map_err(CliError::Io)?;
    let catalog = Catalog::new(&model);
    let rows = if let Some(path) = &args.replay_transcript {
        let (session, events) = read_turn(path)?;
        let Some(Event::TurnStarted { question, .. }) = events.first() else {
            return Err(CliError::Io("missing turn start".into()));
        };
        let q = qrels
            .iter()
            .find(|q| &q.question == question)
            .ok_or_else(|| CliError::Io("transcript does not match a selected question".into()))?;
        vec![score(q, &catalog, &session, &events)?]
    } else {
        qrels.truncate(args.max_questions);
        run_live(&args, &qrels, &catalog)?
    };
    write_report(
        &args,
        model.built_at.as_deref(),
        model.run_id.as_deref(),
        &rows,
    )
}

fn write_report(
    args: &AgentEvalArgs,
    built_at: Option<&str>,
    run_id: Option<&str>,
    rows: &[Value],
) -> Result<(), CliError> {
    let replay = args.replay_transcript.is_some();
    let mut summary = summarize(rows);
    if !replay {
        // Paid turns have already finished. Keep their diagnostics even if
        // the final generation check can no longer read the index.
        let stable = match ovp_index::read_index(&args.vault_root) {
            Ok(after) => {
                run_id.is_some()
                    && built_at.is_some()
                    && run_id == after.run_id.as_deref()
                    && built_at == after.built_at.as_deref()
            }
            Err(error) => {
                summary["index_read_error"] = json!(error);
                false
            }
        };
        let degraded = rows
            .iter()
            .flat_map(|r| r["tools"].as_array().into_iter().flatten())
            .any(|t| {
                matches!(
                    t["tool"].as_str(),
                    Some("search_sources" | "search_evidence" | "search_claims")
                ) && t["lane"] != "fts"
            });
        summary["fts_valid"] = json!(stable && !degraded);
    }
    let failed = summary["errors"] != 0 || summary["fts_valid"] == false;
    summary["complete"] = json!(!failed);
    let report = json!({
        "schema":"ovp.retrieval_eval.agent_eval/v2",
        "mode": if replay {"transcript_replay"} else {"live"},
        "scoring_generation":{"built_at":built_at, "run_id":run_id},
        "summary":summary,"per_question":rows,
    });
    std::fs::write(
        &args.out,
        serde_json::to_string_pretty(&report).map_err(|e| CliError::Io(e.to_string()))?,
    )
    .map_err(|e| CliError::Io(e.to_string()))?;
    println!("wrote {}", args.out.display());
    if failed {
        return Err(CliError::Io(
            "incomplete agent turns or invalid FTS baseline; diagnostic report retained".into(),
        ));
    }
    Ok(())
}

fn run_live(
    args: &AgentEvalArgs,
    qrels: &[Qrel],
    catalog: &Catalog,
) -> Result<Vec<Value>, CliError> {
    use ovp_memory::agent::{AgentConfig, run_agent_turn_with_progress};
    use ovp_memory::agent_transcript::SessionStore;
    use ovp_memory::vault_tools::VaultTools;

    // Before any paid invocation, exercise the same three tools as the baseline.
    let mut probe = VaultTools::new(&args.vault_root);
    for name in ["search_sources", "search_evidence", "search_claims"] {
        let (_, _, lane, error) =
            super::retrieval_eval::run_tool(&mut probe, name, json!({"query":"agent","limit":1}));
        if lane.as_deref() != Some("fts") || error.is_some() {
            return Err(CliError::Io(format!(
                "live agent-eval requires FTS: {name} lane={lane:?} error={error:?}; verify the index first"
            )));
        }
    }
    let Some(factory) = ovp_server::providers_ask_client_factory(args.vault_root.clone()) else {
        return Err(CliError::Io(
            "agent-eval needs a live model: build with --features anthropic".into(),
        ));
    };

    let epoch_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut rows = Vec::new();
    for (i, q) in qrels.iter().enumerate() {
        eprintln!("[{}/{}] {} …", i + 1, qrels.len(), q.id);
        let session = format!("agenteval-{}-{}", q.id, epoch_ms);
        // SessionStore takes the SESSIONS DIR, not the vault root — passing
        // the root scattered transcripts into the vault top level once.
        let sessions_dir = args.vault_root.join(".ovp/ask-sessions");
        let mut store = SessionStore::open(&sessions_dir, &session)
            .map_err(|e| CliError::Io(format!("session store: {e}")))?;
        let mut client = factory().map_err(CliError::Io)?;
        let cfg = AgentConfig {
            // The production recipe (server handle_ask_agent): policy
            // prompt, default model name, answer headroom, deep rounds.
            model: ovp_memory::ask::AskArgs::default().model_name,
            system: ovp_memory::agent_policy::AGENT_POLICY.to_string(),
            max_tokens: 4096,
            max_rounds: 10,
            deadline: Duration::from_secs(180),
            ..AgentConfig::default()
        };
        let mut tools = VaultTools::new(&args.vault_root)
            .with_result_cap(cfg.max_result_bytes.saturating_sub(2 * 1024));
        let started = Instant::now();
        let outcome = run_agent_turn_with_progress(
            client.as_mut(),
            &mut tools,
            &mut store,
            &q.question,
            None,
            &cfg,
            None,
        );
        let wall_ms = started.elapsed().as_millis() as u64;

        let mut row = match outcome {
            Ok(_) => score(q, catalog, &session, store.events())?,
            Err(e) => json!({"id":q.id,"session":session,"error":format!("{e:?}")}),
        };
        row["wall_ms"] = json!(wall_ms);
        rows.push(row);
    }
    Ok(rows)
}

// Never open a SessionStore for replay: opening can repair a partial session.
fn read_turn(path: &Path) -> Result<(String, Vec<Event>), CliError> {
    let text = std::fs::read_to_string(path).map_err(|e| CliError::Io(e.to_string()))?;
    let mut identity = None;
    let mut events = Vec::new();
    for line in text.lines() {
        let v: Value = serde_json::from_str(line).map_err(|e| CliError::Io(e.to_string()))?;
        let ids = (
            v["session_id"].as_str().unwrap_or_default().to_string(),
            v["turn_id"].as_str().unwrap_or_default().to_string(),
        );
        if v["schema"] != TRANSCRIPT_SCHEMA
            || ids.0.is_empty()
            || ids.1.is_empty()
            || identity.get_or_insert_with(|| ids.clone()) != &ids
        {
            return Err(CliError::Io("expected one identified Ask turn".into()));
        }
        events.push(serde_json::from_value(v).map_err(|e| CliError::Io(e.to_string()))?);
    }
    let (session, _) = identity.ok_or_else(|| CliError::Io("empty transcript".into()))?;
    Ok((session, events))
}

#[derive(Default)]
struct Catalog {
    sources: BTreeSet<String>,
    claims: BTreeMap<String, Vec<String>>,
}

impl Catalog {
    fn new(model: &ovp_index::IndexModel) -> Self {
        // Same first-match join as resolved_source_ids, built once for the full catalog.
        let mut packs = BTreeMap::new();
        for p in &model.packs {
            let case = p.pack_dir.rsplit(['/', '\\']).next().unwrap_or_default();
            packs.entry(case).or_insert(p.source_sha256.as_ref());
        }
        Self {
            sources: model.sources.iter().map(|s| s.sha256.clone()).collect(),
            claims: model
                .claims
                .iter()
                .filter_map(|c| {
                    let key = c.claim_key.clone()?;
                    let mut receipts = Vec::new();
                    for case in &c.sources {
                        if let Some(Some(sha)) = packs.get(case.as_str()) {
                            receipts.push((*sha).clone());
                        }
                        if case.len() == 64 {
                            receipts.push(case.clone());
                        }
                    }
                    Some((key, receipts))
                })
                .collect(),
        }
    }

    fn resolve_source(&self, prefix: &str) -> Option<&str> {
        if prefix.is_empty() {
            return None;
        }
        let mut matches = self.sources.iter().filter(|s| s.starts_with(prefix));
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }
}

fn score(q: &Qrel, catalog: &Catalog, session: &str, events: &[Event]) -> Result<Value, CliError> {
    let [
        Event::TurnStarted { question, .. },
        body @ ..,
        Event::TurnFinished {
            answer,
            stopped_reason,
            rounds,
            input_tokens_total,
            output_tokens_total,
            ..
        },
    ] = events
    else {
        return Err(CliError::Io("expected a complete Ask transcript".into()));
    };
    if question != &q.question
        || body
            .iter()
            .any(|e| matches!(e, Event::TurnStarted { .. } | Event::TurnFinished { .. }))
    {
        return Err(CliError::Io("expected exactly one matching turn".into()));
    }
    let mut row = json!({
        "id":q.id,"class":q.class,"language":q.language,"no_answer":q.no_answer,
        "session":session,"stopped_reason":stopped_reason,"rounds":rounds,
        "input_tokens":input_tokens_total,"output_tokens":output_tokens_total,
        "tools":trace(q,body),"answer_head":answer.chars().take(400).collect::<String>(),
    });
    if stopped_reason != "final" || answer.trim().is_empty() {
        row["error"] = json!(if stopped_reason == "final" {
            "empty_answer"
        } else {
            stopped_reason
        });
        return Ok(row);
    }
    let sources: BTreeSet<_> = q
        .relevant
        .iter()
        .filter(|r| r.surface == "source")
        .map(|r| r.id.as_str())
        .collect();
    let claims: BTreeSet<_> = q
        .relevant
        .iter()
        .filter(|r| r.surface == "claim")
        .map(|r| r.id.as_str())
        .collect();
    let cited = citations_in_order(answer);
    let mut attributed = BTreeSet::new();
    let mut direct_claims = BTreeSet::new();
    let mut unresolved = Vec::new();
    let mut unchecked = Vec::new();
    for c in &cited {
        if let Some(id) = c.strip_prefix("source:") {
            if let Some(full) = catalog.resolve_source(id) {
                attributed.insert(full);
            } else {
                unresolved.push(c);
            }
        } else if let Some(key) = c.strip_prefix("claim:") {
            if let Some(receipts) = catalog.claims.get(key) {
                direct_claims.insert(key);
                attributed.extend(
                    receipts
                        .iter()
                        .filter(|s| catalog.sources.contains(*s))
                        .map(String::as_str),
                );
            } else {
                unresolved.push(c);
            }
        } else {
            unchecked.push(c);
        }
    }
    let matched = attributed.intersection(&sources).count();
    row["gold_source_cited"] = json!((!sources.is_empty()).then_some(matched > 0));
    row["gold_claim_cited"] =
        json!((!claims.is_empty()).then_some(!direct_claims.is_disjoint(&claims)));
    let answer_bearing: Vec<_> = q
        .relevant
        .iter()
        .filter(|r| r.grade == Some(3) && matches!(r.surface.as_str(), "source" | "claim"))
        .collect();
    let strong_hit = answer_bearing.iter().any(|r| match r.surface.as_str() {
        "source" => attributed.contains(r.id.as_str()),
        _ => direct_claims.contains(r.id.as_str()),
    });
    row["grade3_cited"] = json!((!answer_bearing.is_empty()).then_some(strong_hit));
    row["matched_sources"] = json!(matched);
    row["labeled_sources"] = json!(sources.len());
    row["attributed_sources"] = json!(attributed.len());
    let unjudged: Vec<_> = attributed.difference(&sources).collect();
    row["unjudged_sources"] = json!(unjudged.len());
    row["unjudged_source_ids"] = json!(unjudged);
    row["labeled_source_fraction"] = json!(
        (!attributed.is_empty() && !sources.is_empty())
            .then(|| matched as f64 / attributed.len() as f64)
    );
    row["citations"] = json!(cited);
    row["unresolved"] = json!(unresolved);
    row["unchecked"] = json!(unchecked);
    row["citation_free"] = json!(cited.is_empty());
    row["needs_review"] = json!(
        q.no_answer
            || !strong_hit
            || cited.is_empty()
            || !unchecked.is_empty()
            || !unresolved.is_empty()
            || matched < attributed.len()
    );
    Ok(row)
}

fn summarize(rows: &[Value]) -> Value {
    let completed: Vec<_> = rows.iter().filter(|r| r.get("error").is_none()).collect();
    let rate = |k: &str| {
        let flags: Vec<_> = completed.iter().filter_map(|r| r[k].as_bool()).collect();
        let hits = flags.iter().filter(|v| **v).count();
        let rate = (!flags.is_empty()).then(|| hits as f64 / flags.len() as f64);
        json!({"n": flags.len(), "rate": rate})
    };
    json!({
        "questions_run": rows.len(),
        "completed": completed.len(),
        "errors": rows.len() - completed.len(),
        "citation_basis": "Reference overlap only. Review whether each cited passage supports its claim.",
        "gold_source_cited": rate("gold_source_cited"),
        "gold_claim_cited": rate("gold_claim_cited"),
        "grade3_cited": rate("grade3_cited"),
        "review_required": completed.iter().filter(|r| r["needs_review"] == true).count(),
        "mean_rounds": mean(&completed, "rounds"),
        "mean_wall_ms": mean(&completed, "wall_ms"),
        "mean_output_tokens": mean(&completed, "output_tokens")
    })
}

fn mean(rows: &[&Value], key: &str) -> Value {
    let vals: Vec<f64> = rows.iter().filter_map(|r| r[key].as_f64()).collect();
    if vals.is_empty() {
        Value::Null
    } else {
        json!(vals.iter().sum::<f64>() / vals.len() as f64)
    }
}

/// Trace tool results separately from the capped messages projected to the model.
/// A projected ID is evidence of availability, not proof the model read it.
fn trace(q: &Qrel, events: &[Event]) -> Vec<Value> {
    let mut calls = BTreeMap::new();
    let mut positions = BTreeMap::new();
    let mut rows: Vec<Value> = Vec::new();
    let mut round = 0;
    for event in events {
        match event {
            Event::ModelCalled { round: r, .. } => round = *r,
            Event::Message {
                message: ModelMessage::AssistantBlocks { blocks },
                ..
            } => {
                for block in blocks {
                    if let AssistantBlock::ToolUse { id, input, .. } = block {
                        calls.insert(id, input);
                    }
                }
            }
            Event::ToolCalled {
                tool_call_id,
                tool,
                content,
                is_error,
                truncated,
                late,
                ..
            } => {
                let parsed = serde_json::from_str::<Value>(content).unwrap_or_default();
                let input = calls.get(tool_call_id);
                let rank = parsed["hits"]
                    .as_array()
                    .and_then(|hits| {
                        hits.iter().position(|h| {
                            q.relevant.iter().any(|r| match r.surface.as_str() {
                                "source" => {
                                    h["source_id"] == r.id
                                        || h["source_ids"]
                                            .as_array()
                                            .is_some_and(|ids| ids.iter().any(|id| id == &r.id))
                                }
                                "claim" => h["claim_key"] == r.id || h["claim_id"] == r.id,
                                _ => false,
                            })
                        })
                    })
                    .map(|i| i + 1);
                positions.insert(tool_call_id, rows.len());
                rows.push(json!({"round":round,"tool":tool,"call_id":tool_call_id,
                    "query":input.and_then(|v|v.get("query")),"source_id":input.and_then(|v|v.get("source_id")),
                    "lane":parsed["lane"],"first_gold_rank":rank,
                    "error":is_error,"truncated":truncated,"late":late}));
            }
            Event::Message {
                message: ModelMessage::ToolResults { results },
                ..
            } => {
                for r in results {
                    if let Some(i) = positions.remove(&r.tool_call_id) {
                        let row = &mut rows[i];
                        row["projected_gold_ids"] = json!(
                            q.relevant
                                .iter()
                                .filter(|g| !r.is_error
                                    && row["late"] == false
                                    && !g.id.is_empty()
                                    && r.content.contains(&g.id))
                                .map(|g| &g.id)
                                .collect::<Vec<_>>()
                        );
                    }
                }
            }
            _ => {}
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(relevant: Value) -> (Qrel, Catalog) {
        let q = serde_json::from_value(json!({"schema":"ovp.retrieval_eval.qrel/v1","id":"test",
          "question":"Which paper?", "no_answer":relevant==json!([]),"relevant":relevant}))
        .unwrap();
        let mut catalog = Catalog::default();
        catalog.sources.extend(["abcd".into(), "abce".into()]);
        catalog.claims.insert("ck-1".into(), vec!["abcd".into()]);
        (q, catalog)
    }
    fn turn(reason: &str, answer: &str) -> Vec<Event> {
        vec![
            Event::TurnStarted {
                turn_id: "t1".into(),
                question: "Which paper?".into(),
                idempotency_key: None,
            },
            Event::TurnFinished {
                turn_id: "t1".into(),
                stopped_reason: reason.into(),
                answer: answer.into(),
                rounds: 2,
                input_tokens_total: 10,
                output_tokens_total: 20,
            },
        ]
    }

    #[test]
    fn partial_answer_never_scores_even_with_gold_citation() {
        let (q, c) = fixture(json!([{"surface":"source","id":"abcd"}]));
        for reason in [
            "model_error",
            "timeout",
            "tool_error",
            "max_rounds",
            "unknown",
        ] {
            let r = score(&q, &c, "session", &turn(reason, "[source:abcd]")).unwrap();
            assert_eq!(r["error"], reason);
            assert!(r.get("gold_source_cited").is_none());
            let summary = summarize(&[r]);
            assert_eq!(summary["errors"], 1);
            assert_eq!(summary["gold_source_cited"], json!({"n":0,"rate":null}));
        }
        assert!(score(&q, &c, "session", &turn("final", "")[..1]).is_err());
        assert_eq!(
            score(&q, &c, "session", &turn("final", " ")).unwrap()["error"],
            "empty_answer"
        );
    }

    #[test]
    fn claim_only_and_source_attribution_have_separate_denominators() {
        let (q, c) = fixture(json!([{"surface":"claim","id":"ck-1"}]));
        let row = score(&q, &c, "session", &turn("final", "[ck-1]")).unwrap();
        assert_eq!(row["gold_claim_cited"], true);
        assert!(row["gold_source_cited"].is_null());
        let (q, c) = fixture(json!([{"surface":"source","id":"abcd"}]));
        let r = score(
            &q,
            &c,
            "session",
            &turn("final", "[ck-1] [source:abce] [source:abc] [unit:x]"),
        )
        .unwrap();
        assert_eq!(r["gold_source_cited"], true);
        assert_eq!(r["unjudged_sources"], 1);
        assert_eq!(r["unjudged_source_ids"], json!(["abce"]));
        assert_eq!(r["unresolved"], json!(["source:abc"]));
        assert_eq!(r["unchecked"], json!(["unit:x"]));
        let summary = summarize(&[row, r]);
        assert_eq!(summary["gold_claim_cited"], json!({"n":1,"rate":1.0}));
        assert_eq!(summary["gold_source_cited"], json!({"n":1,"rate":1.0}));
    }

    #[test]
    fn citation_free_is_not_a_verified_abstention() {
        let (q, c) = fixture(json!([]));
        let r = score(&q, &c, "session", &turn("final", "Sure, I made this up.")).unwrap();
        assert_eq!(r["needs_review"], true);
        assert_eq!(r["citation_free"], true);
        assert!(r.get("abstain_correct").is_none());
    }

    #[test]
    fn adjacent_match_cannot_substitute_for_answer_bearing_source() {
        let (q, c) = fixture(json!([
            {"surface":"source","id":"abcd","grade":2},
            {"surface":"source","id":"abce","grade":3}
        ]));
        let r = score(&q, &c, "session", &turn("final", "[source:abcd]")).unwrap();
        assert_eq!(r["gold_source_cited"], true);
        assert_eq!(r["grade3_cited"], false);
        assert_eq!(r["needs_review"], true);
        let hit = score(&q, &c, "session", &turn("final", "[source:abce]")).unwrap();
        assert_eq!(hit["grade3_cited"], true);
    }

    #[test]
    fn lost_index_after_live_turn_preserves_invalid_report() {
        let dir = tempfile::tempdir().unwrap();
        let args = AgentEvalArgs {
            vault_root: dir.path().join("missing"),
            qrels: dir.path().join("qrels"),
            ids: vec![],
            out: dir.path().join("report.json"),
            max_questions: 1,
            replay_transcript: None,
        };
        let rows = [json!({"id":"finished", "tools":[]})];
        assert!(write_report(&args, Some("date"), Some("run"), &rows).is_err());
        let report: Value = serde_json::from_slice(&std::fs::read(args.out).unwrap()).unwrap();
        assert_eq!(report["per_question"][0]["id"], "finished");
        assert_eq!(report["summary"]["completed"], 1);
        assert_eq!(report["summary"]["fts_valid"], false);
        assert_eq!(report["summary"]["complete"], false);
        assert!(report["summary"]["index_read_error"].is_string());
    }

    #[test]
    fn replay_rejects_mixed_sessions_and_does_not_repair_input() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replay.jsonl");
        let mut raw = String::new();
        for (i, event) in turn("final", "answer").iter().enumerate() {
            let mut line = serde_json::to_value(event).unwrap();
            line["schema"] = json!(TRANSCRIPT_SCHEMA);
            line["session_id"] = json!(format!("s{i}"));
            raw.push_str(&format!("{line}\n"));
        }
        std::fs::write(&path, &raw).unwrap();
        assert!(read_turn(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        std::fs::write(&path, raw.replace("s1", "s0")).unwrap();
        assert_eq!(read_turn(&path).unwrap().1.len(), 2);
    }

    #[test]
    fn raw_hit_does_not_imply_projected_hit() {
        let (q, _) = fixture(json!([{"surface":"source","id":"abcd"}]));
        let raw = json!({"hits":[{"source_id":"abcd"}],"lane":"fts"}).to_string();
        let events = vec![
            Event::ToolCalled {
                turn_id: "t1".into(),
                tool_call_id: "call".into(),
                tool: "search_sources".into(),
                is_error: false,
                result_bytes: raw.len(),
                content: raw,
                truncated: true,
                late: false,
            },
            Event::Message {
                turn_id: "t1".into(),
                message: ModelMessage::ToolResults {
                    results: vec![ovp_llm::ToolResultBlock {
                        tool_call_id: "call".into(),
                        content: "truncated".into(),
                        is_error: false,
                    }],
                },
            },
        ];
        let rows = trace(&q, &events);
        assert_eq!(rows[0]["first_gold_rank"], 1);
        assert_eq!(rows[0]["projected_gold_ids"], json!([]));
    }
}
