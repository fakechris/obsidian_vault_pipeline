//! `PublicView` — the redaction choke-point.
//!
//! Reduces a full `IndexModel` to a public-safe clone BEFORE any body builder
//! runs, so nothing private can leak into a published site. Single place to
//! audit: durable claims only, processed sources only, no internal paths,
//! failure reasons, run internals, or operational backlog.

use ovp_index::{ClaimStatus, IndexModel, OpsState, SourceStatus};

/// Last path segment of a `pack_dir` — the case_id, which claim↔source linking
/// keys on. Publishing this instead of the full path drops the vault layout.
fn case_id(pack_dir: &str) -> &str {
    pack_dir.rsplit(['/', '\\']).next().unwrap_or(pack_dir)
}

/// A public-safe projection of the read model. Hold onto `.model()` and feed it
/// to the same body builders the live server uses.
pub struct PublicView {
    model: IndexModel,
}

impl PublicView {
    /// Filter + scrub a full model into its public-safe form.
    pub fn from_model(model: &IndexModel) -> Self {
        let mut m = model.clone();

        // Sources: only the happy-path Processed rows appear publicly; strip
        // internal vault paths, failure diagnostics, and run internals. Reduce
        // `pack_dir` to its case_id basename so the vault folder layout
        // (`40-Resources/Reader/…`) doesn't leak while claim↔source linking
        // (which keys on the last path segment) still works.
        m.sources.retain(|s| s.status == SourceStatus::Processed);
        for s in m.sources.iter_mut() {
            s.rel_path = None;
            // Same reason as `rel_path`, and worse: the capture path is the
            // PRE-move location, so it names the capture mechanism and the
            // producer's own filename as well as the vault layout.
            s.capture_path = None;
            s.last_reason = None;
            s.last_run_id = None;
            s.fail_count = 0;
            s.pack_dir = s.pack_dir.as_deref().map(case_id).map(str::to_string);
            // Tags are the operator's personal taxonomy — private by default.
            // Publishing them is a deliberate future decision, not a side
            // effect of the tag facet landing on the live portal.
            s.tags.clear();
            s.tags_inferred.clear();
            s.tags_implied.clear();
            // `annotation` is the reader's own words about the source — as
            // personal as tags, and often more candid. Private by default.
            s.annotation = None;
            // `meta` is the capture source's own provenance: producer names,
            // capture ids, run ids. That is the operator's pipeline internals
            // — the same class as `last_run_id`, which is already cleared —
            // and it is meaningless to a public reader. Private by default.
            s.meta.clear();
            // A public article can have inbound links from private notes.
            s.link_titles.clear();
            // `author` is KEPT, deliberately: it is the byline of an article
            // that is already public, and the `url` beside it names the same
            // person or org anyway. This scrubber works by deletion, so every
            // new SourceRow field publishes unless someone decides otherwise
            // here — that decision is this comment.
        }
        let public_shas: std::collections::HashSet<&str> =
            m.sources.iter().map(|s| s.sha256.as_str()).collect();

        // Packs: keep only those joined to a retained (processed) source — drop
        // orphan packs. Strip the folder path (→ case_id) and the card titles
        // (synthesis internals that also feed search).
        m.packs.retain(|p| {
            p.source_sha256
                .as_deref()
                .is_some_and(|sha| public_shas.contains(sha))
        });
        for p in m.packs.iter_mut() {
            p.pack_dir = case_id(&p.pack_dir).to_string();
            p.card_titles.clear();
        }
        // The public case_id universe: the retained packs' basenames. A claim
        // citing anything outside this is citing an orphan/private pack.
        let public_cases: std::collections::HashSet<String> =
            m.packs.iter().map(|p| p.pack_dir.clone()).collect();

        // Claims: durable only. Caveated/superseded/retracted never ship, and
        // the review lane (`review.json`) is simply never read. Drop the run id
        // (a pipeline internal), and scrub citations to PUBLIC cases only — a
        // raw orphan case id carries a date/title/hash. A claim left with no
        // public source can't show provenance, so it's dropped entirely.
        m.claims.retain(|c| c.status == ClaimStatus::Durable);
        for c in m.claims.iter_mut() {
            c.run_id = None;
            c.sources.retain(|s| public_cases.contains(s));
            scrub_propagation(c, &public_cases);
        }
        m.claims.retain(|c| !c.sources.is_empty());

        // Runs + ops are pipeline internals (report paths, blocked backlog,
        // liveness heartbeat) — drop them entirely.
        m.runs.clear();
        m.ops = OpsState::default();

        // Recompute totals so no backlog/failure counts leak; the public view
        // only knows about what it actually ships.
        m.totals.sources = m.sources.len();
        m.totals.processed = m.sources.len();
        m.totals.queued = 0;
        m.totals.failed = 0;
        m.totals.blocked = 0;
        m.totals.needs_content = 0;
        m.totals.unparseable = 0;
        m.totals.duplicates = 0;
        m.totals.packs = m.packs.len();
        m.totals.claims_durable = m.claims.len();
        m.totals.claims_caveated = 0;
        m.totals.runs = 0;

        Self { model: m }
    }

    /// The filtered, public-safe model.
    pub fn model(&self) -> &IndexModel {
        &self.model
    }

    /// Take ownership of the filtered model (for callers that need to further
    /// adjust it, e.g. recompute claim themes from the surviving public cases).
    pub fn into_model(self) -> IndexModel {
        self.model
    }
}

/// Propagation (INV-1882) names cases and their publication dates, so it is
/// scrubbed to the public case universe like `sources`. A private origin
/// drops the whole projection (re-electing a public "origin" would claim a
/// chronology the private source contradicts); a public origin keeps only
/// public later sources, with count and credit rate recomputed over them.
fn scrub_propagation(c: &mut ovp_index::ClaimRow, public_cases: &std::collections::HashSet<String>) {
    use ovp_domain::citation_support::CitationType;
    let origin_public = c.origin_source.as_ref().is_some_and(|o| public_cases.contains(o));
    if origin_public {
        c.adoption_timeline.retain(|e| public_cases.contains(&e.source_case_id));
    }
    if !origin_public || c.adoption_timeline.is_empty() {
        c.origin_source = None;
        c.adoption_timeline.clear();
        c.adoption_count = None;
        c.credit_rate = None;
        return;
    }
    let classified =
        c.adoption_timeline.iter().filter(|e| e.citation_type != CitationType::Unknown).count();
    let credited = c
        .adoption_timeline
        .iter()
        .filter(|e| matches!(e.citation_type, CitationType::ExactLink | CitationType::Credit))
        .count();
    c.adoption_count = Some(c.adoption_timeline.len());
    c.credit_rate = (classified > 0).then(|| credited as f64 / classified as f64);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ovp_index::{ClaimRow, PackRow, SourceRow, Totals};

    fn pack(case: &str, sha: &str) -> PackRow {
        PackRow {
            pack_dir: format!("40-Resources/Reader/{case}"),
            title: "t".into(),
            date: None,
            units: 1,
            cards: 1,
            json_repaired: false,
            card_titles: vec!["secret card title".into()],
            source_sha256: Some(sha.into()),
        }
    }

    fn src(sha: &str, status: SourceStatus, reason: Option<&str>) -> SourceRow {
        SourceRow {
            link_titles: vec![ovp_index::model::LinkTitle {
                label: "Private link text".into(),
                from_source_id: "private".into(),
            }],
            sha256: sha.into(),
            status,
            title: Some("t".into()),
            author: Some("A. Byline".into()),
            url: Some("https://example.com".into()),
            origin: None,
            annotation: Some("secret personal note".into()),
            meta: [("x_capture_id".to_string(), "internal-42".to_string())]
                .into_iter()
                .collect(),
            capture_path: Some("50-Inbox/00-Capture/lumenbox/msg-7.md".into()),
            rel_path: Some("50-Inbox/01-Raw/2026-07/secret.md".into()),
            date: Some("2026-07-01".into()),
            content_date: None,
            captured_on: None,
            processed_on: None,
            last_run_id: Some("r9".into()),
            pack_dir: Some("40-Resources/Reader/case".into()),
            fail_count: 3,
            last_reason: reason.map(String::from),
            tags: vec!["agent".into()],
            tags_inferred: vec!["rust".into()],
            tags_implied: Vec::new(),
            entities: vec!["github:owner/repo".into()],
            xy: None,
        }
    }

    fn claim(id: &str, status: ClaimStatus) -> ClaimRow {
        ClaimRow {
            claim_id: id.into(),
            claim_key: None,
            claim: "c".into(),
            theme: Some("Th".into()),
            theme_id: None,
            status,
            sources: vec!["case".into()],
            strength: Some("supported".into()),
            run_id: Some("r9".into()),
            run_date: None,
            lane: None,
            patched_by: None,
        origin_source: None,
        adoption_timeline: Vec::new(),
        adoption_count: None,
        credit_rate: None,
        xy: None,
        }
    }

    fn model() -> IndexModel {
        IndexModel {
            schema: "ovp.index/v2".into(),
            date: "2026-07-01".into(),
            built_at: Some("2026-07-01T00:00:00Z".into()),
            run_id: Some("r9".into()),
            totals: Totals::default(),
            sources: vec![
                src("aaa", SourceStatus::Processed, None),
                src("bbb", SourceStatus::Blocked, Some("3 strikes: llm 500")),
                src("ccc", SourceStatus::NeedsContent, None),
            ],
            // "case" joins to processed "aaa" (public); "orphan" joins to blocked
            // "bbb" (dropped) so a claim citing it is scrubbed.
            packs: vec![pack("case", "aaa"), pack("orphan", "bbb")],
            claims: vec![
                claim("d1", ClaimStatus::Durable),
                claim("c1", ClaimStatus::Caveated),
                claim("s1", ClaimStatus::Superseded),
            ],
            runs: vec![],
            ops: OpsState::default(),
        }
    }

    #[test]
    fn drops_non_public_rows_and_scrubs_internal_fields() {
        let pv = PublicView::from_model(&model());
        let m = pv.model();
        // Only the Processed source survives.
        assert_eq!(m.sources.len(), 1);
        assert_eq!(m.sources[0].sha256, "aaa");
        // Internal path + failure diagnostics scrubbed.
        assert!(m.sources[0].rel_path.is_none());
        // The pre-move capture path leaks the capture mechanism and the
        // producer's filename on top of the vault layout, so it must go too.
        assert!(
            m.sources[0].capture_path.is_none(),
            "capture_path must never reach a published artifact"
        );
        assert!(m.sources[0].last_reason.is_none());
        assert!(m.sources[0].last_run_id.is_none());
        assert_eq!(m.sources[0].fail_count, 0);
        // Personal taxonomy never ships publicly (operator or inferred).
        assert!(m.sources[0].tags.is_empty());
        assert!(m.sources[0].tags_inferred.is_empty());
        assert_eq!(m.sources[0].annotation, None);
        // Capture provenance is pipeline internals, not public metadata.
        assert!(m.sources[0].link_titles.is_empty());
        assert!(m.sources[0].meta.is_empty(), "{:?}", m.sources[0].meta);
        // URL entities are public content (unlike personal tags) — they survive.
        assert_eq!(m.sources[0].entities, vec!["github:owner/repo".to_string()]);
        // Only the durable claim survives, citing only the public case.
        assert_eq!(m.claims.len(), 1);
        assert_eq!(m.claims[0].claim_id, "d1");
        assert_eq!(m.claims[0].sources, vec!["case".to_string()]);
        assert!(m.claims[0].run_id.is_none());
        // Packs: orphan (blocked-source) pack dropped; path reduced to case_id;
        // card_titles scrubbed.
        assert_eq!(m.packs.len(), 1);
        assert_eq!(m.packs[0].pack_dir, "case");
        assert!(m.packs[0].card_titles.is_empty());
        assert_eq!(m.sources[0].pack_dir.as_deref(), Some("case"));
        // The byline PUBLISHES, on purpose (see from_model). Asserted so the
        // choice is visible in the test surface: flipping it should break a
        // test and force a decision, not slip through as a diff nobody read.
        assert_eq!(m.sources[0].author.as_deref(), Some("A. Byline"));
        // Totals recomputed — no backlog/failure leakage.
        assert_eq!(m.totals.sources, 1);
        assert_eq!(m.totals.blocked, 0);
        assert_eq!(m.totals.needs_content, 0);
        assert_eq!(m.totals.claims_caveated, 0);
        assert_eq!(m.totals.claims_durable, 1);
    }

    #[test]
    fn propagation_never_names_private_cases() {
        use ovp_domain::citation_support::CitationType;
        use ovp_index::AdoptionTimelineEntry;
        let entry = |case: &str, ct| AdoptionTimelineEntry {
            source_case_id: case.into(),
            first_seen_date: Some("2026-01-05".into()),
            lag_days: Some(4),
            citation_type: ct,
        };
        let mut m = model();
        m.packs.push(pack("case2", "aaa"));
        // d1: public origin, one public + one private later source.
        m.claims[0].origin_source = Some("case".into());
        m.claims[0].adoption_timeline =
            vec![entry("orphan", CitationType::ExactLink), entry("case2", CitationType::Inferred)];
        m.claims[0].adoption_count = Some(2);
        m.claims[0].credit_rate = Some(0.5);
        // d2: private origin.
        let mut d2 = claim("d2", ClaimStatus::Durable);
        d2.origin_source = Some("orphan".into());
        d2.adoption_timeline = vec![entry("case", CitationType::Credit)];
        d2.adoption_count = Some(1);
        d2.credit_rate = Some(1.0);
        m.claims.push(d2);

        let pv = PublicView::from_model(&m);
        let json = serde_json::to_string(pv.model()).unwrap();
        assert!(!json.contains("orphan"), "private case leaked: {json}");
        let d1 = pv.model().claims.iter().find(|c| c.claim_id == "d1").unwrap();
        assert_eq!(d1.origin_source.as_deref(), Some("case"));
        assert_eq!(d1.adoption_timeline.len(), 1);
        assert_eq!(d1.adoption_count, Some(1));
        assert_eq!(d1.credit_rate, Some(0.0), "recomputed over public sources only");
        let d2 = pv.model().claims.iter().find(|c| c.claim_id == "d2").unwrap();
        assert!(d2.origin_source.is_none() && d2.adoption_timeline.is_empty());
        assert!(d2.credit_rate.is_none() && d2.adoption_count.is_none());
    }

    #[test]
    fn settings_public_body_hides_vault_and_ask() {
        let m = model();
        let body = crate::bodies::settings_public_body(Some(&m));
        assert!(body.get("vault_root").is_none());
        assert!(body.get("llm_configured").is_none());
        assert!(body.get("ask_limits").is_none());
        assert!(body.get("last_run").is_none());
        assert_eq!(body["schema_version"], "ovp.index/v2");
    }
}
