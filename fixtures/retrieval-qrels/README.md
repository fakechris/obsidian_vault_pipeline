# Retrieval evaluation records

The original 44 records include 30 questions generated from sources or claims
and 14 session-derived questions, including regression and smoke sessions.
See `docs/design/retrieval-eval.md` for the design.

```
gold/         33 active questions for development
holdout/      10 frozen questions (2026-08-14)
quarantine/    1 historical record excluded from scoring
```

The original negative q-017 and positive q-040 ask the same question. The
negative label was inferred from one unsuccessful search. The later session
found a matching source. Keep the original q-017 JSON for provenance. Compare
older results by shared ID and index generation. Do not count q-017 as a
second independent question. Both evaluators reject duplicate IDs and
whitespace-normalized duplicate questions in the selected input directory.

## The holdout rule

**Never** use `holdout/` to choose fusion weights, thresholds, stop-words, query
modes, or any other knob. It is scored once, at the acceptance of a candidate,
and the result goes in the evolution ledger. Selection was deterministic
(sha256 of the id), stratified across classes, and excluded every question that
had already been analysed individually.

A holdout you consult while tuning is not a holdout — it is a second training
set that reports flattering numbers. `qrels_gold_and_holdout_stay_disjoint` in
`crates/ovp-cli/src/commands/retrieval_eval.rs` enforces the split mechanically
so the rule survives a copy-paste; it cannot enforce the discipline of not
looking, which stays on the operator.

## Bucket sizes are small on purpose

`docs/design/retrieval-eval.md` §2: 50–80 questions, not 300 — a single-operator
dogfood product cannot sustain weeks of annotation, and an abandoned 300-question
set is worth less than a finished 44. Several buckets hold fewer than 5
questions (`meta`, `source_scoped`, `negative`, `recent`). Per §4 those buckets
are **reported, not adjudicated**: read them as a smoke signal, never as a
verdict on a change.

## Running

```sh
mkdir -p .run/eval
ovp2 index --vault-root "$VAULT" --verify-sqlite
ovp2 retrieval-eval --vault-root "$VAULT" --qrels fixtures/retrieval-qrels/gold \
  --gold-only --require-fts --out .run/eval/tools.json
ovp2 agent-eval --vault-root "$VAULT" --qrels fixtures/retrieval-qrels/gold \
  --replay-transcript "$TRANSCRIPT" --out .run/eval/turn.json
```

For a diagnostic scan, set `OVP_ASK_FTS=0` and omit `--require-fts`.
Always check `fts_valid`, `lane_counts`, and `fts_issues`. Strict mode
preserves diagnostics before returning a nonzero exit on degradation.
`source_recall.union` interleaves the three tools under one budget.
`any_tool_source_recall` gives each tool its own top-k budget.
`grade3_union_recall` restricts the denominator to answer-bearing sources.
None of these simulate agent tool selection.

Transcript replay reads one complete, matching, single-turn JSONL session
without contacting a model or opening the session for writes. References
resolve against the current scoring index. Historical retrieval lanes are
reported only when recorded. For a live run omit `--replay-transcript`,
configure a provider and set a question budget. Live runs require FTS,
call the provider and write new sessions.

Agent report v2 separates completed turns from errors. Read `summary.complete`
before using the rates. Each rate has its own denominator. Only final nonempty
answers contribute. Source, claim and grade-3 hits measure overlap with the
labels. Unjudged sources need review. A citation-free reply alone cannot prove
a correct abstention. Card and unit identifiers remain unchecked. The tool
trace records raw ranks and IDs found in the model-facing results, which can
be truncated. Keep reports and transcripts private.

### Reviewing incomplete source labels

Source recall measures overlap with known labels. For an open question, a
zero can coexist with useful material outside the labeled pool. Check
the per-question `source_review_required` and `unjudged_source_ids` in
retrieval reports. The latter pools distinct unlabeled sources across tools
without preserving tool rank. The report-level count is in questions.
Review the underlying passages independently before adding any labels.
Negative questions with hits also warrant inspection.

Agent reports list unjudged attributed source IDs alongside their count.
A matching citation ID alone cannot establish that a passage supports a
particular answer. Review that judgment against the original text.
