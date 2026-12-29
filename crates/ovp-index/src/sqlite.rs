//! SQLite shadow read-model (stage 3 of `docs/design/storage-read-model.md`).
//!
//! Same philosophy as the JSON projection: derived, rebuildable state — every
//! build produces a FRESH database file. There is no migration story (`ovp2
//! index` IS the migration). The JSON files remain the serving projection;
//! this shadow exists to be diffed against them until parity has soaked long
//! enough to switch endpoints over (stage 4).
//!
//! Placement: the database lives in a MACHINE-LOCAL cache directory, never
//! inside the vault — the vault syncs (Obsidian/iCloud/Dropbox), and a
//! rewritten multi-MB binary per run would thrash sync and conflict across
//! machines. `OVP_CACHE_DIR` overrides the platform default.
//!
//! Promotion contract: build into a unique tmp → fsync the file → verify
//! parity against the in-memory projections → only THEN atomically rename
//! over the previous generation (+ directory fsync). Any build/verify/sync
//! failure leaves the last-good generation untouched.
//!
//! Deliberately NOT here yet: incremental cursors (full rebuild is minutes at
//! 100x scale, measured), FTS tables (stage 3c), vector columns (stage 5).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::{Value, json};

use crate::evidence::EvidenceModel;
use crate::model::IndexModel;

/// A layout point is stored as two nullable REAL columns; both or neither.
fn xy_of(x: Option<f64>, y: Option<f64>) -> Option<[f64; 2]> {
    Some([x?, y?])
}

/// `claims.propagation` column payload (v8). Absent = no propagation.
#[derive(Serialize, serde::Deserialize)]
struct ClaimPropagationCol {
    origin_source: String,
    #[serde(default)]
    adoption_timeline: Vec<crate::model::AdoptionTimelineEntry>,
    #[serde(default)]
    adoption_count: Option<usize>,
    #[serde(default)]
    credit_rate: Option<f64>,
}

const SQLITE_FILE: &str = "read-model.sqlite";
// v8: claims.propagation (JSON: origin / adoption timeline / credit rate,
// INV-1882) and sources/claims x,y (precomputed graph layout, INV-1884).
// Before it the reader dropped those fields — for xy that made every build
// fail the parity check, so the shadow silently stopped being rebuilt.
// v7: TWO DDL changes landed in the same version, which is fine because the
// shadow is rebuilt wholesale on a version mismatch rather than migrated
// step by step — anything older than v7 rebuilds and gets both:
//   - source_meta (custom frontmatter keys carried to the index, INV-621)
//   - sources.capture_path (pre-move capture origin, INV-623)
// v5: claims.patched_by (human patch ledger overlay, M37). A version
// bump is MANDATORY for any DDL change: the reader trusts the stored
// version, so an old shadow without the column would otherwise pass the
// check and then fail at SELECT time instead of requesting a rebuild.
const SCHEMA_VERSION: &str = "8";
/// The FTS analyzer version, stamped into `meta` — index-side and query-side
/// tokenization MUST match, so any change to [`tokenize_for_fts`] bumps this
/// and the next build re-tokenizes everything (fresh-file builds make that
/// automatic; the stamp exists so a reader can detect a mismatched db).
pub const FTS_ANALYZER_VERSION: &str = "fts-v1";

/// Process-wide cache-base override, first call wins. For EMBEDDERS and
/// in-process tests: mutating `OVP_CACHE_DIR` via `set_var` is unsafe under
/// parallel test threads (the race is on the environment block itself), and
/// the env var only reliably covers child processes.
static CACHE_BASE_OVERRIDE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub fn override_cache_base(path: PathBuf) {
    let _ = CACHE_BASE_OVERRIDE.set(path);
}

/// The machine-local cache root: the in-process override, else
/// `OVP_CACHE_DIR` (child processes, portable setups), else the platform
/// cache directory.
fn cache_base() -> Result<PathBuf, String> {
    if let Some(dir) = CACHE_BASE_OVERRIDE.get() {
        return Ok(dir.clone());
    }
    if let Some(dir) = std::env::var_os("OVP_CACHE_DIR") {
        return Ok(PathBuf::from(dir));
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
        Ok(PathBuf::from(home).join("Library/Caches"))
    }
    #[cfg(target_os = "windows")]
    {
        let local = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is not set")?;
        Ok(PathBuf::from(local))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
            return Ok(PathBuf::from(xdg));
        }
        let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
        Ok(PathBuf::from(home).join(".cache"))
    }
}

/// Stable per-vault fingerprint: hash of the canonicalized root. Needs no
/// state file inside the vault; moving the vault just cold-starts a new
/// cache entry (the shadow is rebuildable by definition).
fn vault_fingerprint(vault_root: &Path) -> String {
    let canon = std::fs::canonicalize(vault_root).unwrap_or_else(|_| vault_root.to_path_buf());
    let hex = ovp_intake::vaultops::hex_sha256(canon.to_string_lossy().as_bytes());
    hex[..16].to_string()
}

/// Where this vault's shadow database lives on THIS machine.
pub fn sqlite_path(vault_root: &Path) -> Result<PathBuf, String> {
    Ok(sqlite_path_in(&cache_base()?, vault_root))
}

/// [`sqlite_path`] under an EXPLICIT cache base — no env/override resolution.
/// Lets a test that handed `OVP_CACHE_DIR` to a child process locate the
/// promoted database without mutating its own environment.
pub fn sqlite_path_in(cache_base: &Path, vault_root: &Path) -> PathBuf {
    cache_base
        .join("ovp")
        .join(vault_fingerprint(vault_root))
        .join(SQLITE_FILE)
}

/// Pre-tokenization for the FTS surfaces (stage 3c): ASCII/word runs
/// lowercase, CJK-ideograph runs expand into ORDERED overlapping bigrams
/// PLUS per-character unigrams (interleaved by position) with duplicates
/// kept — unlike `score::tokenize_for_search` (a dedup'd BTreeSet for
/// lexical scoring), BM25 needs term frequency and position, and the
/// unigrams keep single-character queries (`记` against indexed `记忆`)
/// recalling, which bigrams alone cannot. Output is space-joined tokens fed
/// to fts5's unicode61 (each han token survives whole; words as themselves).
/// Applied identically at index time and query time —
/// [`FTS_ANALYZER_VERSION`] names this contract.
pub fn tokenize_for_fts(input: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut cjk: Vec<char> = Vec::new();

    fn flush_word(word: &mut String, out: &mut Vec<String>) {
        if !word.is_empty() {
            out.push(std::mem::take(word));
        }
    }
    fn flush_cjk(cjk: &mut Vec<char>, out: &mut Vec<String>) {
        for (i, ch) in cjk.iter().enumerate() {
            out.push(ch.to_string());
            if i + 1 < cjk.len() {
                out.push(cjk[i..=i + 1].iter().collect());
            }
        }
        cjk.clear();
    }

    for ch in input.chars() {
        if crate::score::is_cjk(ch) {
            flush_word(&mut word, &mut out);
            cjk.push(ch);
        } else if ch.is_alphanumeric() {
            flush_cjk(&mut cjk, &mut out);
            for lower in ch.to_lowercase() {
                word.push(lower);
            }
        } else {
            flush_word(&mut word, &mut out);
            flush_cjk(&mut cjk, &mut out);
        }
    }
    flush_word(&mut word, &mut out);
    flush_cjk(&mut cjk, &mut out);
    out.join(" ")
}

/// serde's snake_case string for a status enum — the SAME strings the JSON
/// projection carries, so parity comparison is byte-for-byte.
fn enum_str<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|j| j.as_str().map(String::from))
        .unwrap_or_default()
}

const DDL: &str = "
CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE sources(
  sha256 TEXT NOT NULL, status TEXT NOT NULL, title TEXT, author TEXT,
  url TEXT, origin TEXT, rel_path TEXT, date TEXT, content_date TEXT,
  captured_on TEXT, processed_on TEXT, last_run_id TEXT, pack_dir TEXT,
  fail_count INTEGER NOT NULL, last_reason TEXT, annotation TEXT,
  capture_path TEXT, x REAL, y REAL);
CREATE INDEX idx_sources_sha ON sources(sha256);
CREATE INDEX idx_sources_status ON sources(status);
CREATE INDEX idx_sources_date ON sources(date);
CREATE TABLE source_tags(sha256 TEXT NOT NULL, tag TEXT NOT NULL, kind TEXT NOT NULL);
CREATE INDEX idx_source_tags ON source_tags(tag, sha256);
CREATE INDEX idx_source_tags_sha ON source_tags(sha256);
CREATE TABLE source_link_titles(sha256 TEXT NOT NULL, label TEXT NOT NULL, referrer TEXT NOT NULL);
CREATE TABLE source_entities(sha256 TEXT NOT NULL, entity TEXT NOT NULL);
CREATE INDEX idx_source_entities ON source_entities(entity, sha256);
CREATE INDEX idx_source_entities_sha ON source_entities(sha256);
CREATE TABLE source_meta(sha256 TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL);
CREATE INDEX idx_source_meta ON source_meta(key, value, sha256);
CREATE INDEX idx_source_meta_sha ON source_meta(sha256);
CREATE TABLE packs(
  pack_dir TEXT NOT NULL, title TEXT NOT NULL, date TEXT,
  units INTEGER NOT NULL, cards INTEGER NOT NULL,
  json_repaired INTEGER NOT NULL, source_sha256 TEXT);
CREATE INDEX idx_packs_dir ON packs(pack_dir);
CREATE INDEX idx_packs_source ON packs(source_sha256);
CREATE TABLE pack_card_titles(pack_dir TEXT NOT NULL, idx INTEGER NOT NULL, title TEXT NOT NULL);
CREATE INDEX idx_pack_card_titles ON pack_card_titles(pack_dir, idx);
CREATE TABLE claims(
  claim_id TEXT NOT NULL, claim_key TEXT, claim TEXT NOT NULL, theme TEXT,
  theme_id INTEGER,
  status TEXT NOT NULL, strength TEXT, run_id TEXT, run_date TEXT, lane TEXT,
  patched_by TEXT, propagation TEXT, x REAL, y REAL);
CREATE INDEX idx_claims_id ON claims(claim_id);
CREATE INDEX idx_claims_status ON claims(status);
CREATE TABLE claim_sources(claim_rowid INTEGER NOT NULL, claim_id TEXT NOT NULL, sha256 TEXT NOT NULL);
CREATE INDEX idx_claim_sources ON claim_sources(claim_id);
CREATE INDEX idx_claim_sources_rowid ON claim_sources(claim_rowid);
CREATE INDEX idx_claim_sources_sha ON claim_sources(sha256);
CREATE TABLE runs(
  run_id TEXT NOT NULL, date TEXT NOT NULL, report_file TEXT NOT NULL,
  succeeded INTEGER NOT NULL, failed INTEGER NOT NULL, skipped INTEGER NOT NULL,
  blocked INTEGER NOT NULL, ingested INTEGER NOT NULL,
  pinboard_new INTEGER NOT NULL, lifecycle_warnings INTEGER NOT NULL);
CREATE TABLE cards(
  id TEXT NOT NULL, pack_dir TEXT NOT NULL, source_sha256 TEXT,
  source_title TEXT NOT NULL, title TEXT NOT NULL, content TEXT NOT NULL,
  unit_type TEXT, cited_unit_ids TEXT NOT NULL);
CREATE INDEX idx_cards_id ON cards(id);
CREATE INDEX idx_cards_pack ON cards(pack_dir);
CREATE INDEX idx_cards_source ON cards(source_sha256);
CREATE TABLE units(
  id TEXT NOT NULL, pack_dir TEXT NOT NULL, source_sha256 TEXT,
  source_title TEXT NOT NULL, unit_id TEXT NOT NULL, text TEXT NOT NULL,
  quote TEXT NOT NULL, line INTEGER, attribution TEXT NOT NULL,
  modality TEXT NOT NULL);
CREATE INDEX idx_units_id ON units(id);
CREATE INDEX idx_units_pack ON units(pack_dir);
CREATE INDEX idx_units_source ON units(source_sha256);
CREATE VIRTUAL TABLE sources_fts USING fts5(text, content='');
CREATE VIRTUAL TABLE claims_fts USING fts5(text, content='');
CREATE VIRTUAL TABLE cards_fts USING fts5(text, content='');
CREATE VIRTUAL TABLE units_fts USING fts5(text, content='');
";

/// Build a fresh shadow, verify it, and promote it — see the module docs for
/// the promotion contract. Returns the database path and the parity report.
/// Plain (non-unique) indexes throughout: this is a projection, and a
/// constraint abort on quirky data would kill the whole index build;
/// uniqueness is the parity checker's job.
pub fn write_shadow(
    vault_root: &Path,
    model: &IndexModel,
    evidence: Option<&EvidenceModel>,
) -> Result<(PathBuf, ShadowParity), String> {
    let target = sqlite_path(vault_root)?;
    let parent = target
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", target.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("creating {}: {e}", parent.display()))?;
    // Sweep stale tmp generations from crashed builds. Scoped: only OUR
    // pid's leftover (a same-pid concurrent build cannot exist) plus foreign
    // tmps old enough to be certainly dead — `index`/`console` do not hold
    // daily's RunLock, so a blanket sweep could unlink a live concurrent
    // candidate mid-build and fail its verify for no reason.
    const FOREIGN_TMP_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
    let own_tmp_name = format!("read-model.sqlite.tmp.{}", std::process::id());
    if let Ok(entries) = std::fs::read_dir(parent) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("read-model.sqlite.tmp.") {
                continue;
            }
            let dead_foreign = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| m.elapsed().ok())
                .is_some_and(|age| age > FOREIGN_TMP_MAX_AGE);
            if name == own_tmp_name || dead_foreign {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let tmp = parent.join(own_tmp_name);

    let outcome = build_into(&tmp, model, evidence)
        // Flush the candidate BEFORE validating/promoting: the build runs
        // with synchronous=OFF, so without this a post-rename power loss
        // could expose torn pages behind a rename that itself survived.
        .and_then(|_| {
            // Windows FlushFileBuffers requires a handle opened for writing;
            // File::open creates a read-only handle and fails with
            // ERROR_ACCESS_DENIED even though the SQLite build succeeded.
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&tmp)
                .and_then(|f| f.sync_all())
                .map_err(|e| format!("syncing {}: {e}", tmp.display()))
        })
        // Verify the CANDIDATE — promotion only happens on parity, so a
        // failed build can never replace the last-good generation.
        .and_then(|_| verify_at(&tmp, model, evidence));
    let parity = match outcome {
        Ok(parity) => parity,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    };
    std::fs::rename(&tmp, &target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("renaming {} into place: {e}", target.display())
    })?;
    crate::build::sync_dir(parent)?;
    Ok((target, parity))
}

/// Re-verify the CURRENT generation against in-memory projections (stage-3b
/// standalone check; `write_shadow` already verified the candidate it
/// promoted).
pub fn verify_shadow(
    vault_root: &Path,
    model: &IndexModel,
    evidence: Option<&EvidenceModel>,
) -> Result<ShadowParity, String> {
    verify_at(&sqlite_path(vault_root)?, model, evidence)
}

fn build_into(
    path: &Path,
    model: &IndexModel,
    evidence: Option<&EvidenceModel>,
) -> Result<(), String> {
    let mut conn = Connection::open(path).map_err(|e| format!("opening {}: {e}", path.display()))?;
    // The candidate is made durable by the explicit file sync + rename in
    // `write_shadow`, not by the journal — skip WAL/fsync during the build.
    conn.pragma_update(None, "journal_mode", "OFF")
        .and_then(|_| conn.pragma_update(None, "synchronous", "OFF"))
        .map_err(|e| format!("pragmas: {e}"))?;
    conn.execute_batch(DDL).map_err(|e| format!("schema: {e}"))?;

    let tx = conn.transaction().map_err(|e| format!("begin: {e}"))?;
    {
        let mut meta = tx
            .prepare("INSERT INTO meta(key, value) VALUES(?1, ?2)")
            .map_err(|e| format!("prepare meta: {e}"))?;
        for (k, v) in [
            ("schema_version", SCHEMA_VERSION.to_string()),
            ("fts_analyzer", FTS_ANALYZER_VERSION.to_string()),
            ("index_schema", model.schema.clone()),
            ("date", model.date.clone()),
            ("built_at", model.built_at.clone().unwrap_or_default()),
            ("run_id", model.run_id.clone().unwrap_or_default()),
            // Display-state blobs (small, no query need) so the FULL
            // IndexModel/EvidenceModel reconstruct from this file alone —
            // stage 4 serves from here, JSON is only the fallback.
            (
                "totals_json",
                serde_json::to_string(&model.totals).map_err(|e| format!("totals: {e}"))?,
            ),
            (
                "ops_json",
                serde_json::to_string(&model.ops).map_err(|e| format!("ops: {e}"))?,
            ),
            (
                "has_evidence",
                if evidence.is_some() { "1" } else { "0" }.to_string(),
            ),
            (
                "evidence_schema",
                evidence.map(|e| e.schema.clone()).unwrap_or_default(),
            ),
            (
                "evidence_date",
                evidence.map(|e| e.date.clone()).unwrap_or_default(),
            ),
            (
                "evidence_warnings_json",
                serde_json::to_string(&evidence.map(|e| e.warnings.clone()).unwrap_or_default())
                    .map_err(|e| format!("warnings: {e}"))?,
            ),
        ] {
            meta.execute((k, v)).map_err(|e| format!("meta {k}: {e}"))?;
        }

        let mut src = tx
            .prepare(
                "INSERT INTO sources(sha256, status, title, author, url, origin, rel_path,
                 date, content_date, captured_on, processed_on, last_run_id, pack_dir,
                 fail_count, last_reason, annotation, capture_path, x, y)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
            )
            .map_err(|e| format!("prepare sources: {e}"))?;
        let mut tag = tx
            .prepare("INSERT INTO source_tags(sha256, tag, kind) VALUES(?1,?2,?3)")
            .map_err(|e| format!("prepare source_tags: {e}"))?;
        let mut ent = tx
            .prepare("INSERT INTO source_entities(sha256, entity) VALUES(?1,?2)")
            .map_err(|e| format!("prepare source_entities: {e}"))?;
        let mut links = tx
            .prepare("INSERT INTO source_link_titles VALUES(?1,?2,?3)")
            .map_err(|e| format!("prepare source_link_titles: {e}"))?;
        let mut smeta = tx
            .prepare("INSERT INTO source_meta(sha256, key, value) VALUES(?1,?2,?3)")
            .map_err(|e| format!("prepare source_meta: {e}"))?;
        let mut src_fts = tx
            .prepare("INSERT INTO sources_fts(rowid, text) VALUES(?1,?2)")
            .map_err(|e| format!("prepare sources_fts: {e}"))?;
        for s in &model.sources {
            // `params!`, not a tuple: rusqlite only implements `Params` for
            // tuples up to 16 and this row now binds 17 columns.
            src.execute(params![
                &s.sha256,
                enum_str(&s.status),
                &s.title,
                &s.author,
                &s.url,
                &s.origin,
                &s.rel_path,
                &s.date,
                &s.content_date,
                &s.captured_on,
                &s.processed_on,
                &s.last_run_id,
                &s.pack_dir,
                s.fail_count as i64,
                &s.last_reason,
                &s.annotation,
                &s.capture_path,
                s.xy.map(|p| p[0]),
                s.xy.map(|p| p[1]),
            ])
            .map_err(|e| format!("source {}: {e}", s.sha256))?;
            let rowid = tx.last_insert_rowid();
            for link in &s.link_titles {
                links.execute((&s.sha256, &link.label, &link.from_source_id))
                    .map_err(|e| format!("source_link_titles: {e}"))?;
            }
            let mut fts_text = String::new();
            // The reader's own note is how people remember a source ("the one
            // I said was about X"), so it is searchable — but never evidence.
            for part in [
                s.title.as_deref(),
                s.author.as_deref(),
                s.url.as_deref(),
                s.annotation.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                fts_text.push_str(part);
                fts_text.push(' ');
            }
            for t in s.tags.iter().chain(&s.tags_inferred).chain(&s.tags_implied).chain(&s.entities) {
                fts_text.push_str(t);
                fts_text.push(' ');
            }
            src_fts
                .execute((rowid, tokenize_for_fts(&fts_text)))
                .map_err(|e| format!("sources_fts {}: {e}", s.sha256))?;
            for (kind, list) in [
                ("tag", &s.tags),
                ("inferred", &s.tags_inferred),
                ("implied", &s.tags_implied),
            ] {
                for t in list {
                    tag.execute((&s.sha256, t, kind))
                        .map_err(|e| format!("tag {}: {e}", s.sha256))?;
                }
            }
            for entity in &s.entities {
                ent.execute((&s.sha256, entity))
                    .map_err(|e| format!("entity {}: {e}", s.sha256))?;
            }
            // Deliberately NOT in `fts_text`: a capture id or a producer name
            // is an exact-match facet (`--meta k=v`), not prose. Folding it
            // into full-text would make every source match its own producer's
            // name as if the word appeared in the article.
            for (key, value) in &s.meta {
                smeta
                    .execute((&s.sha256, key, value))
                    .map_err(|e| format!("meta {}: {e}", s.sha256))?;
            }
        }

        let mut pack = tx
            .prepare(
                "INSERT INTO packs(pack_dir, title, date, units, cards, json_repaired,
                 source_sha256) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            )
            .map_err(|e| format!("prepare packs: {e}"))?;
        let mut card_title = tx
            .prepare("INSERT INTO pack_card_titles(pack_dir, idx, title) VALUES(?1,?2,?3)")
            .map_err(|e| format!("prepare pack_card_titles: {e}"))?;
        for p in &model.packs {
            pack.execute((
                &p.pack_dir,
                &p.title,
                &p.date,
                p.units as i64,
                p.cards as i64,
                p.json_repaired as i64,
                &p.source_sha256,
            ))
            .map_err(|e| format!("pack {}: {e}", p.pack_dir))?;
            for (idx, t) in p.card_titles.iter().enumerate() {
                card_title
                    .execute((&p.pack_dir, idx as i64, t))
                    .map_err(|e| format!("card title {}: {e}", p.pack_dir))?;
            }
        }

        let mut claim = tx
            .prepare(
                "INSERT INTO claims(claim_id, claim_key, claim, theme, theme_id, status, strength,
                 run_id, run_date, lane, patched_by, propagation, x, y)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            )
            .map_err(|e| format!("prepare claims: {e}"))?;
        let mut claim_src = tx
            .prepare("INSERT INTO claim_sources(claim_rowid, claim_id, sha256) VALUES(?1,?2,?3)")
            .map_err(|e| format!("prepare claim_sources: {e}"))?;
        let mut claims_fts = tx
            .prepare("INSERT INTO claims_fts(rowid, text) VALUES(?1,?2)")
            .map_err(|e| format!("prepare claims_fts: {e}"))?;
        for c in &model.claims {
            let propagation = c
                .origin_source
                .as_ref()
                .map(|origin| {
                    serde_json::to_string(&ClaimPropagationCol {
                        origin_source: origin.clone(),
                        adoption_timeline: c.adoption_timeline.clone(),
                        adoption_count: c.adoption_count,
                        credit_rate: c.credit_rate,
                    })
                })
                .transpose()
                .map_err(|e| format!("claim {} propagation: {e}", c.claim_id))?;
            claim
                .execute(rusqlite::params![
                    &c.claim_id,
                    &c.claim_key,
                    &c.claim,
                    &c.theme,
                    &c.theme_id,
                    enum_str(&c.status),
                    &c.strength,
                    &c.run_id,
                    &c.run_date,
                    &c.lane,
                    &c.patched_by,
                    &propagation,
                    c.xy.map(|p| p[0]),
                    c.xy.map(|p| p[1]),
                ])
                .map_err(|e| format!("claim {}: {e}", c.claim_id))?;
            let rowid = tx.last_insert_rowid();
            let fts_text = format!("{} {}", c.claim, c.theme.as_deref().unwrap_or(""));
            claims_fts
                .execute((rowid, tokenize_for_fts(&fts_text)))
                .map_err(|e| format!("claims_fts {}: {e}", c.claim_id))?;
            for sha in &c.sources {
                claim_src
                    .execute((rowid, &c.claim_id, sha))
                    .map_err(|e| format!("claim source {}: {e}", c.claim_id))?;
            }
        }

        let mut run = tx
            .prepare(
                "INSERT INTO runs(run_id, date, report_file, succeeded, failed, skipped,
                 blocked, ingested, pinboard_new, lifecycle_warnings)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            )
            .map_err(|e| format!("prepare runs: {e}"))?;
        for r in &model.runs {
            run.execute((
                &r.run_id,
                &r.date,
                &r.report_file,
                r.succeeded as i64,
                r.failed as i64,
                r.skipped as i64,
                r.blocked as i64,
                r.ingested as i64,
                r.pinboard_new as i64,
                r.lifecycle_warnings as i64,
            ))
            .map_err(|e| format!("run {}: {e}", r.run_id))?;
        }

        if let Some(ev) = evidence {
            let mut card = tx
                .prepare(
                    "INSERT INTO cards(id, pack_dir, source_sha256, source_title, title,
                     content, unit_type, cited_unit_ids)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                )
                .map_err(|e| format!("prepare cards: {e}"))?;
            let mut cards_fts = tx
                .prepare("INSERT INTO cards_fts(rowid, text) VALUES(?1,?2)")
                .map_err(|e| format!("prepare cards_fts: {e}"))?;
            for c in &ev.cards {
                card.execute((
                    &c.id,
                    &c.pack_dir,
                    &c.source_sha256,
                    &c.source_title,
                    &c.title,
                    &c.content,
                    &c.unit_type,
                    serde_json::to_string(&c.cited_unit_ids).unwrap_or_else(|_| "[]".into()),
                ))
                .map_err(|e| format!("card {}: {e}", c.id))?;
                let rowid = tx.last_insert_rowid();
                cards_fts
                    .execute((rowid, tokenize_for_fts(&format!("{} {}", c.title, c.content))))
                    .map_err(|e| format!("cards_fts {}: {e}", c.id))?;
            }
            let mut unit = tx
                .prepare(
                    "INSERT INTO units(id, pack_dir, source_sha256, source_title, unit_id,
                     text, quote, line, attribution, modality)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                )
                .map_err(|e| format!("prepare units: {e}"))?;
            let mut units_fts = tx
                .prepare("INSERT INTO units_fts(rowid, text) VALUES(?1,?2)")
                .map_err(|e| format!("prepare units_fts: {e}"))?;
            for u in &ev.units {
                unit.execute((
                    &u.id,
                    &u.pack_dir,
                    &u.source_sha256,
                    &u.source_title,
                    &u.unit_id,
                    &u.text,
                    &u.quote,
                    u.line.map(|l| l as i64),
                    &u.attribution,
                    &u.modality,
                ))
                .map_err(|e| format!("unit {}: {e}", u.id))?;
                let rowid = tx.last_insert_rowid();
                units_fts
                    .execute((rowid, tokenize_for_fts(&format!("{} {}", u.text, u.quote))))
                    .map_err(|e| format!("units_fts {}: {e}", u.id))?;
            }
        }
    }
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(())
}

/// The four FTS surfaces (stage 3c). One combined text column per surface —
/// field weighting is a later quality pass; v1 is the recall floor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FtsSurface {
    /// title + author + url + all tag kinds + entities → `sources.sha256`
    Sources,
    /// claim + theme → `claims.claim_id`
    Claims,
    /// title + content → `cards.id`
    Cards,
    /// text + quote → `units.id`
    Units,
}

impl FtsSurface {
    fn tables(self) -> (&'static str, &'static str, &'static str) {
        match self {
            FtsSurface::Sources => ("sources_fts", "sources", "sha256"),
            FtsSurface::Claims => ("claims_fts", "claims", "claim_id"),
            FtsSurface::Cards => ("cards_fts", "cards", "id"),
            FtsSurface::Units => ("units_fts", "units", "id"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FtsHit {
    /// The surface's stable id (`sha256` / `claim_id` / card / unit id).
    /// NOT guaranteed unique for claims — a claim_id can legitimately exist
    /// in more than one lane; `rowid` is the unambiguous row identity.
    pub id: String,
    /// The base-table rowid — unique within this database generation; the
    /// hydration/RRF key when ids collide.
    pub rowid: i64,
    /// bm25 rank — LOWER is better (fts5's native ordering, preserved
    /// untransformed so callers can RRF-fuse without re-deriving ranks).
    pub rank: f64,
}

/// BM25 top-k over one surface. The query goes through the SAME
/// [`tokenize_for_fts`] as the index side; each token is quoted into an fts5
/// string term (no query-syntax injection). Tokens are AND-matched first —
/// when that yields nothing, an OR pass catches partial matches so a long
/// bilingual query degrades to best-effort instead of a silent zero.
pub fn fts_search(
    vault_root: &Path,
    surface: FtsSurface,
    query: &str,
    limit: usize,
) -> Result<Vec<FtsHit>, String> {
    let path = sqlite_path(vault_root)?;
    fts_search_at(&path, surface, query, limit)
}

/// A read-only handle on ONE shadow generation. The underlying fd survives
/// a concurrent promotion (POSIX rename keeps open files alive), so every
/// query through one reader sees the SAME snapshot — checking the generation
/// on one connection and searching on another could straddle a promotion.
/// Opening validates the analyzer stamp once.
pub struct ShadowReader {
    conn: Connection,
}

/// One ranked claim hit from the claims surface. `claim_key` is the
/// canonical identity when the row has one; `(claim_id, status)` is the
/// legacy fallback — claim_id alone can repeat even within a status.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaimRankHit {
    pub claim_key: Option<String>,
    pub claim_id: String,
    pub status: String,
}

impl ShadowReader {
    pub fn open(vault_root: &Path) -> Result<Self, String> {
        let path = sqlite_path(vault_root)?;
        let conn = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| format!("opening {}: {e}", path.display()))?;
        check_analyzer(&conn)?;
        Ok(Self { conn })
    }

    /// This snapshot's generation stamps — (built_at, run_id) from meta.
    /// Callers compare with the projections they actually loaded: the
    /// promotion contract keeps last-good when a rebuild fails, so the
    /// shadow can legitimately lag the JSON generation and MUST NOT serve
    /// for it.
    pub fn generation(&self) -> Result<(String, String), String> {
        let get = |key: &str| -> Result<String, String> {
            self.conn
                .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
                .map_err(|e| format!("reading meta {key}: {e}"))
        };
        Ok((get("built_at")?, get("run_id")?))
    }

    /// BM25 top-k over one surface — see [`fts_search`] for the contract.
    pub fn fts_search(
        &self,
        surface: FtsSurface,
        query: &str,
        limit: usize,
    ) -> Result<Vec<FtsHit>, String> {
        fts_search_on(&self.conn, surface, query, limit)
    }

    /// bm25-ranked claim hits with status eligibility applied IN the query,
    /// BEFORE the top-k — the claims surface also indexes superseded and
    /// retracted rows, and a pile of better-scoring ineligible rows must not
    /// eat the cap while the payload reads complete. `statuses` must come
    /// from the fixed vocabulary (defense against SQL splicing).
    pub fn fts_claims_rank(
        &self,
        query: &str,
        limit: usize,
        statuses: &[&str],
    ) -> Result<Vec<ClaimRankHit>, String> {
        const ALLOWED: [&str; 4] = ["durable", "caveated", "superseded", "retracted"];
        if statuses.is_empty() || statuses.iter().any(|s| !ALLOWED.contains(s)) {
            return Err(format!("invalid claim status filter: {statuses:?}"));
        }
        let terms = fts_query_terms(query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let status_list = statuses
            .iter()
            .map(|s| format!("'{s}'"))
            .collect::<Vec<_>>()
            .join(",");
        let run = |match_expr: &str| -> Result<Vec<ClaimRankHit>, String> {
            let sql = format!(
                "SELECT b.claim_key, b.claim_id, b.status FROM claims_fts
                 JOIN claims b ON b.rowid = claims_fts.rowid
                 WHERE claims_fts MATCH ?1 AND b.status IN ({status_list})
                 ORDER BY bm25(claims_fts) LIMIT ?2"
            );
            self.conn
                .prepare(&sql)
                .and_then(|mut st| {
                    st.query_map((match_expr, limit as i64), |r| {
                        Ok(ClaimRankHit {
                            claim_key: r.get(0)?,
                            claim_id: r.get(1)?,
                            status: r.get(2)?,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()
                })
                .map_err(|e| format!("fts claims rank: {e}"))
        };
        let hits = run(&terms.join(" "))?;
        if !hits.is_empty() || terms.len() == 1 {
            return Ok(hits);
        }
        run(&terms.join(" OR "))
    }
}

/// Quote each analyzer token into an fts5 string term (no query-syntax
/// injection) — shared by every fts query entry point.
fn fts_query_terms(query: &str) -> Vec<String> {
    tokenize_for_fts(query)
        .split_whitespace()
        .map(|t| format!("\"{}\"", t.replace('"', "")))
        .collect()
}

/// Enforce the analyzer stamp BEFORE matching: new query tokens against old
/// postings silently miss — the whole point of the version stamp.
fn check_analyzer(conn: &Connection) -> Result<(), String> {
    let analyzer: String = conn
        .query_row("SELECT value FROM meta WHERE key = 'fts_analyzer'", [], |r| r.get(0))
        .map_err(|e| format!("reading fts_analyzer stamp: {e}"))?;
    if analyzer != FTS_ANALYZER_VERSION {
        return Err(format!(
            "shadow was built with analyzer {analyzer}, this binary speaks \
             {FTS_ANALYZER_VERSION} — rebuild the projection (`ovp2 index`) first"
        ));
    }
    Ok(())
}

fn fts_search_at(
    path: &Path,
    surface: FtsSurface,
    query: &str,
    limit: usize,
) -> Result<Vec<FtsHit>, String> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("opening {}: {e}", path.display()))?;
    check_analyzer(&conn)?;
    fts_search_on(&conn, surface, query, limit)
}

fn fts_search_on(
    conn: &Connection,
    surface: FtsSurface,
    query: &str,
    limit: usize,
) -> Result<Vec<FtsHit>, String> {
    let terms = fts_query_terms(query);
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let (fts, base, id_col) = surface.tables();

    let run = |match_expr: &str| -> Result<Vec<FtsHit>, String> {
        let sql = format!(
            "SELECT b.{id_col}, b.rowid, bm25({fts}) AS rank FROM {fts}
             JOIN {base} b ON b.rowid = {fts}.rowid
             WHERE {fts} MATCH ?1 ORDER BY rank LIMIT ?2"
        );
        conn.prepare(&sql)
            .and_then(|mut st| {
                st.query_map((match_expr, limit as i64), |r| {
                    Ok(FtsHit {
                        id: r.get(0)?,
                        rowid: r.get(1)?,
                        rank: r.get(2)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()
            })
            .map_err(|e| format!("fts search {base}: {e}"))
    };

    let hits = run(&terms.join(" "))?;
    if !hits.is_empty() || terms.len() == 1 {
        return Ok(hits);
    }
    run(&terms.join(" OR "))
}

/// Reconstruct the FULL `IndexModel` from the shadow database — the stage-4
/// serving path. Row order is insertion order (`ORDER BY rowid`), which is
/// the model order the projection was built from, so a round-trip is
/// `PartialEq`-identical to the model that produced the file (and the
/// parity gate asserts exactly that on every build).
pub fn read_index_sqlite(vault_root: &Path) -> Result<IndexModel, String> {
    read_index_sqlite_at(&sqlite_path(vault_root)?)
}

fn meta_value(conn: &Connection, key: &str) -> Result<String, String> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .map_err(|e| format!("reading meta {key}: {e}"))
}

fn parse_enum<T: serde::de::DeserializeOwned>(s: &str, what: &str) -> Result<T, String> {
    serde_json::from_value(Value::String(s.to_string()))
        .map_err(|e| format!("parsing {what} `{s}`: {e}"))
}

fn read_index_sqlite_at(path: &Path) -> Result<IndexModel, String> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("opening {}: {e}", path.display()))?;
    if meta_value(&conn, "schema_version")? != SCHEMA_VERSION {
        return Err(format!(
            "shadow schema is not v{SCHEMA_VERSION} — rebuild the projection (`ovp2 index`)"
        ));
    }

    // Child rows first, grouped by their owner, insertion order preserved.
    type TagKinds = (Vec<String>, Vec<String>, Vec<String>);
    let mut tags_by_sha: HashMap<String, TagKinds> = HashMap::new();
    conn.prepare("SELECT sha256, tag, kind FROM source_tags ORDER BY rowid")
        .and_then(|mut st| {
            st.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            })?
            .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|e| format!("reading source_tags: {e}"))?
        .into_iter()
        .for_each(|(sha, tag, kind)| {
            let entry = tags_by_sha.entry(sha).or_default();
            match kind.as_str() {
                "inferred" => entry.1.push(tag),
                "implied" => entry.2.push(tag),
                _ => entry.0.push(tag),
            }
        });
    let mut entities_by_sha: HashMap<String, Vec<String>> = HashMap::new();
    conn.prepare("SELECT sha256, entity FROM source_entities ORDER BY rowid")
        .and_then(|mut st| {
            st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|e| format!("reading source_entities: {e}"))?
        .into_iter()
        .for_each(|(sha, entity)| entities_by_sha.entry(sha).or_default().push(entity));
    // Old shadows have no hints. Only a missing table is optional.
    let mut links_by_sha: HashMap<String, Vec<crate::model::LinkTitle>> = HashMap::new();
    if conn.table_exists(None, "source_link_titles").map_err(|e| e.to_string())? {
        conn.prepare("SELECT sha256, label, referrer FROM source_link_titles ORDER BY rowid")
            .and_then(|mut st| {
                let mut rows = st.query([])?;
                while let Some(row) = rows.next()? {
                    links_by_sha.entry(row.get(0)?).or_default().push(crate::model::LinkTitle {
                        label: row.get(1)?,
                        from_source_id: row.get(2)?,
                    });
                }
                Ok(())
            })
            .map_err(|e| format!("reading source_link_titles: {e}"))?;
    }
    let mut meta_by_sha: HashMap<String, std::collections::BTreeMap<String, String>> =
        HashMap::new();
    conn.prepare("SELECT sha256, key, value FROM source_meta ORDER BY rowid")
        .and_then(|mut st| {
            st.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            })?
            .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|e| format!("reading source_meta: {e}"))?
        .into_iter()
        .for_each(|(sha, key, value)| {
            meta_by_sha.entry(sha).or_default().insert(key, value);
        });

    let sources = conn
        .prepare(
            "SELECT sha256, status, title, author, url, origin, rel_path, date, content_date,
             captured_on, processed_on, last_run_id, pack_dir, fail_count, last_reason,
             annotation, capture_path, x, y
             FROM sources ORDER BY rowid",
        )
        .and_then(|mut st| {
            st.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, Option<String>>(12)?,
                    r.get::<_, i64>(13)?,
                    r.get::<_, Option<String>>(14)?,
                    r.get::<_, Option<String>>(15)?,
                    r.get::<_, Option<String>>(16)?,
                    r.get::<_, Option<f64>>(17)?,
                    r.get::<_, Option<f64>>(18)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|e| format!("reading sources: {e}"))?
        .into_iter()
        .map(|row| {
            let (tags, tags_inferred, tags_implied) =
                tags_by_sha.remove(&row.0).unwrap_or_default();
            Ok(crate::model::SourceRow {
                link_titles: links_by_sha.remove(&row.0).unwrap_or_default(),
                entities: entities_by_sha.remove(&row.0).unwrap_or_default(),
                meta: meta_by_sha.remove(&row.0).unwrap_or_default(),
                sha256: row.0,
                status: parse_enum(&row.1, "source status")?,
                title: row.2,
                author: row.3,
                url: row.4,
                origin: row.5,
                rel_path: row.6,
                date: row.7,
                content_date: row.8,
                captured_on: row.9,
                processed_on: row.10,
                last_run_id: row.11,
                pack_dir: row.12,
                fail_count: row.13 as usize,
                last_reason: row.14,
                annotation: row.15,
                capture_path: row.16,
                tags,
                tags_inferred,
                tags_implied,
                xy: xy_of(row.17, row.18),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;

    let mut titles_by_pack: HashMap<String, Vec<String>> = HashMap::new();
    conn.prepare("SELECT pack_dir, title FROM pack_card_titles ORDER BY pack_dir, idx")
        .and_then(|mut st| {
            st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|e| format!("reading pack_card_titles: {e}"))?
        .into_iter()
        .for_each(|(pack, title)| titles_by_pack.entry(pack).or_default().push(title));

    let packs = conn
        .prepare(
            "SELECT pack_dir, title, date, units, cards, json_repaired, source_sha256
             FROM packs ORDER BY rowid",
        )
        .and_then(|mut st| {
            st.query_map([], |r| {
                Ok(crate::model::PackRow {
                    pack_dir: r.get(0)?,
                    title: r.get(1)?,
                    date: r.get(2)?,
                    units: r.get::<_, i64>(3)? as usize,
                    cards: r.get::<_, i64>(4)? as usize,
                    json_repaired: r.get::<_, i64>(5)? != 0,
                    card_titles: Vec::new(),
                    source_sha256: r.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|e| format!("reading packs: {e}"))?
        .into_iter()
        .map(|mut pack| {
            pack.card_titles = titles_by_pack.remove(&pack.pack_dir).unwrap_or_default();
            pack
        })
        .collect::<Vec<_>>();

    let mut sources_by_claim_rowid: HashMap<i64, Vec<String>> = HashMap::new();
    conn.prepare("SELECT claim_rowid, sha256 FROM claim_sources ORDER BY rowid")
        .and_then(|mut st| {
            st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|e| format!("reading claim_sources: {e}"))?
        .into_iter()
        .for_each(|(rowid, sha)| sources_by_claim_rowid.entry(rowid).or_default().push(sha));

    let claims = conn
        .prepare(
            "SELECT rowid, claim_id, claim_key, claim, theme, theme_id, status, strength, run_id,
             run_date, lane, patched_by, propagation, x, y FROM claims ORDER BY rowid",
        )
        .and_then(|mut st| {
            st.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    crate::model::ClaimRow {
                        claim_id: r.get(1)?,
                        claim_key: r.get(2)?,
                        claim: r.get(3)?,
                        theme: r.get(4)?,
                        theme_id: r.get(5)?,
                        status: crate::model::ClaimStatus::Caveated,
                        sources: Vec::new(),
                        strength: r.get(7)?,
                        run_id: r.get(8)?,
                        run_date: r.get(9)?,
                        lane: r.get(10)?,
                        patched_by: r.get(11)?,
                        origin_source: None,
                        adoption_timeline: Vec::new(),
                        adoption_count: None,
                        credit_rate: None,
                        xy: None,
                    },
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<String>>(12)?,
                    xy_of(r.get(13)?, r.get(14)?),
                ))
            })?
            .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|e| format!("reading claims: {e}"))?
        .into_iter()
        .map(|(rowid, mut claim, status, propagation, xy)| {
            claim.xy = xy;
            claim.status = parse_enum(&status, "claim status")?;
            if let Some(raw) = propagation {
                let p: ClaimPropagationCol = serde_json::from_str(&raw)
                    .map_err(|e| format!("claim {} propagation: {e}", claim.claim_id))?;
                claim.origin_source = Some(p.origin_source);
                claim.adoption_timeline = p.adoption_timeline;
                claim.adoption_count = p.adoption_count;
                claim.credit_rate = p.credit_rate;
            }
            claim.sources = sources_by_claim_rowid.remove(&rowid).unwrap_or_default();
            Ok(claim)
        })
        .collect::<Result<Vec<_>, String>>()?;

    let runs = conn
        .prepare(
            "SELECT run_id, date, report_file, succeeded, failed, skipped, blocked, ingested,
             pinboard_new, lifecycle_warnings FROM runs ORDER BY rowid",
        )
        .and_then(|mut st| {
            st.query_map([], |r| {
                Ok(crate::model::RunRow {
                    run_id: r.get(0)?,
                    date: r.get(1)?,
                    report_file: r.get(2)?,
                    succeeded: r.get::<_, i64>(3)? as usize,
                    failed: r.get::<_, i64>(4)? as usize,
                    skipped: r.get::<_, i64>(5)? as usize,
                    blocked: r.get::<_, i64>(6)? as usize,
                    ingested: r.get::<_, i64>(7)? as usize,
                    pinboard_new: r.get::<_, i64>(8)? as usize,
                    lifecycle_warnings: r.get::<_, i64>(9)? as usize,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|e| format!("reading runs: {e}"))?;

    let built_at = meta_value(&conn, "built_at")?;
    let run_id = meta_value(&conn, "run_id")?;
    Ok(IndexModel {
        schema: meta_value(&conn, "index_schema")?,
        date: meta_value(&conn, "date")?,
        built_at: (!built_at.is_empty()).then_some(built_at),
        run_id: (!run_id.is_empty()).then_some(run_id),
        totals: serde_json::from_str(&meta_value(&conn, "totals_json")?)
            .map_err(|e| format!("parsing totals: {e}"))?,
        sources,
        packs,
        claims,
        runs,
        ops: serde_json::from_str(&meta_value(&conn, "ops_json")?)
            .map_err(|e| format!("parsing ops: {e}"))?,
    })
}

/// Reconstruct the evidence sidecar — `Ok(None)` mirrors a build without an
/// evidence model (the JSON path's "legitimately absent" case).
pub fn read_evidence_sqlite(vault_root: &Path) -> Result<Option<EvidenceModel>, String> {
    read_evidence_sqlite_at(&sqlite_path(vault_root)?)
}

fn read_evidence_sqlite_at(path: &Path) -> Result<Option<EvidenceModel>, String> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("opening {}: {e}", path.display()))?;
    // Same guard as the index reader — both caches must fall back TOGETHER
    // on an unsupported generation, never serve evidence from one schema
    // and the model from another.
    if meta_value(&conn, "schema_version")? != SCHEMA_VERSION {
        return Err(format!(
            "shadow schema is not v{SCHEMA_VERSION} — rebuild the projection (`ovp2 index`)"
        ));
    }
    if meta_value(&conn, "has_evidence")? != "1" {
        return Ok(None);
    }
    let cards = conn
        .prepare(
            "SELECT id, pack_dir, source_sha256, source_title, title, content, unit_type,
             cited_unit_ids FROM cards ORDER BY rowid",
        )
        .and_then(|mut st| {
            st.query_map([], |r| {
                Ok((
                    crate::evidence::CardEvidenceRow {
                        id: r.get(0)?,
                        pack_dir: r.get(1)?,
                        source_sha256: r.get(2)?,
                        source_title: r.get(3)?,
                        title: r.get(4)?,
                        content: r.get(5)?,
                        unit_type: r.get(6)?,
                        cited_unit_ids: Vec::new(),
                    },
                    r.get::<_, String>(7)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|e| format!("reading cards: {e}"))?
        .into_iter()
        .map(|(mut card, cited)| {
            card.cited_unit_ids = serde_json::from_str(&cited)
                .map_err(|e| format!("parsing cited_unit_ids for {}: {e}", card.id))?;
            Ok(card)
        })
        .collect::<Result<Vec<_>, String>>()?;
    let units = conn
        .prepare(
            "SELECT id, pack_dir, source_sha256, source_title, unit_id, text, quote, line,
             attribution, modality FROM units ORDER BY rowid",
        )
        .and_then(|mut st| {
            st.query_map([], |r| {
                Ok(crate::evidence::UnitEvidenceRow {
                    id: r.get(0)?,
                    pack_dir: r.get(1)?,
                    source_sha256: r.get(2)?,
                    source_title: r.get(3)?,
                    unit_id: r.get(4)?,
                    text: r.get(5)?,
                    quote: r.get(6)?,
                    line: r.get::<_, Option<i64>>(7)?.map(|l| l as usize),
                    attribution: r.get(8)?,
                    modality: r.get(9)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|e| format!("reading units: {e}"))?;
    Ok(Some(EvidenceModel {
        schema: meta_value(&conn, "evidence_schema")?,
        date: meta_value(&conn, "evidence_date")?,
        cards,
        units,
        warnings: serde_json::from_str(&meta_value(&conn, "evidence_warnings_json")?)
            .map_err(|e| format!("parsing warnings: {e}"))?,
    }))
}

/// Parity report between a shadow database and the in-memory projections it
/// was built from. Counts must ALL match and every sampled row — INCLUDING
/// its child-table rows — must round-trip field-for-field; any mismatch is an
/// `Err` naming the first divergence, because a silently drifting shadow is
/// worse than none.
#[derive(Debug, PartialEq)]
pub struct ShadowParity {
    pub sources: usize,
    pub packs: usize,
    pub claims: usize,
    pub runs: usize,
    pub cards: usize,
    pub units: usize,
    pub sampled: usize,
}


/// Compare two full-row JSON encodings, naming the surface and key on drift.
fn expect_row(surface: &str, key: &str, got: &Value, want: &Value) -> Result<(), String> {
    if got != want {
        return Err(format!(
            "{surface} {key} diverges:\n  sqlite: {got}\n  model:  {want}"
        ));
    }
    Ok(())
}

fn verify_at(
    path: &Path,
    model: &IndexModel,
    evidence: Option<&EvidenceModel>,
) -> Result<ShadowParity, String> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("opening {}: {e}", path.display()))?;

    let count = |table: &str| -> Result<usize, String> {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| {
            r.get::<_, i64>(0)
        })
        .map(|n| n as usize)
        .map_err(|e| format!("counting {table}: {e}"))
    };
    let expect = |table: &str, got: usize, want: usize| -> Result<(), String> {
        if got != want {
            return Err(format!("{table}: sqlite has {got} rows, model has {want}"));
        }
        Ok(())
    };

    let parity = ShadowParity {
        sources: count("sources")?,
        packs: count("packs")?,
        claims: count("claims")?,
        runs: count("runs")?,
        cards: count("cards")?,
        units: count("units")?,
        sampled: 0,
    };
    expect("sources", parity.sources, model.sources.len())?;
    expect("packs", parity.packs, model.packs.len())?;
    expect("claims", parity.claims, model.claims.len())?;
    expect("runs", parity.runs, model.runs.len())?;
    let (want_cards, want_units) = evidence
        .map(|e| (e.cards.len(), e.units.len()))
        .unwrap_or((0, 0));
    expect("cards", parity.cards, want_cards)?;
    expect("units", parity.units, want_units)?;
    // Child tables count-check in full (cheap) so drift there cannot hide
    // outside the sampled parents.
    let want_tags: usize = model
        .sources
        .iter()
        .map(|s| s.tags.len() + s.tags_inferred.len() + s.tags_implied.len())
        .sum();
    expect("source_tags", count("source_tags")?, want_tags)?;
    let want_entities: usize = model.sources.iter().map(|s| s.entities.len()).sum();
    expect("source_entities", count("source_entities")?, want_entities)?;
    let want_card_titles: usize = model.packs.iter().map(|p| p.card_titles.len()).sum();
    expect("pack_card_titles", count("pack_card_titles")?, want_card_titles)?;
    let want_claim_sources: usize = model.claims.iter().map(|c| c.sources.len()).sum();
    expect("claim_sources", count("claim_sources")?, want_claim_sources)?;
    // Every base row must have exactly one FTS row (rowid-aligned).
    expect("sources_fts", count("sources_fts")?, model.sources.len())?;
    expect("claims_fts", count("claims_fts")?, model.claims.len())?;
    expect("cards_fts", count("cards_fts")?, want_cards)?;
    expect("units_fts", count("units_fts")?, want_units)?;
    // Equal counts can still hide a diverged ROWID SET (a base row with no
    // postings plus an orphaned posting) — and fts_search joins by rowid, so
    // that state silently drops results. Check set equality both ways.
    for (fts, base) in [
        ("sources_fts", "sources"),
        ("claims_fts", "claims"),
        ("cards_fts", "cards"),
        ("units_fts", "units"),
    ] {
        let orphans: i64 = conn
            .query_row(
                &format!(
                    "SELECT (SELECT COUNT(*) FROM {base} b WHERE NOT EXISTS \
                       (SELECT 1 FROM {fts} f WHERE f.rowid = b.rowid)) \
                     + (SELECT COUNT(*) FROM {fts} f WHERE NOT EXISTS \
                       (SELECT 1 FROM {base} b WHERE b.rowid = f.rowid))"
                ),
                [],
                |r| r.get(0),
            )
            .map_err(|e| format!("checking {fts} rowid alignment: {e}"))?;
        if orphans != 0 {
            return Err(format!(
                "{fts}/{base} rowid sets diverge ({orphans} orphaned row(s)) — \
                 postings and projection rows are misaligned"
            ));
        }
    }

    // meta scalars: built_at exists precisely so a stale projection cannot
    // render like a fresh one — the verifier must not skip the one surface
    // it writes but never reads.
    let mut got_meta: Vec<(String, String)> = conn
        .prepare("SELECT key, value FROM meta ORDER BY key")
        .and_then(|mut st| {
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|e| format!("reading meta: {e}"))?;
    got_meta.sort();
    let mut want_meta = vec![
        ("schema_version".to_string(), SCHEMA_VERSION.to_string()),
        ("fts_analyzer".to_string(), FTS_ANALYZER_VERSION.to_string()),
        ("index_schema".to_string(), model.schema.clone()),
        ("date".to_string(), model.date.clone()),
        ("built_at".to_string(), model.built_at.clone().unwrap_or_default()),
        ("run_id".to_string(), model.run_id.clone().unwrap_or_default()),
        (
            "totals_json".to_string(),
            serde_json::to_string(&model.totals).unwrap_or_default(),
        ),
        (
            "ops_json".to_string(),
            serde_json::to_string(&model.ops).unwrap_or_default(),
        ),
        (
            "has_evidence".to_string(),
            if evidence.is_some() { "1" } else { "0" }.to_string(),
        ),
        (
            "evidence_schema".to_string(),
            evidence.map(|e| e.schema.clone()).unwrap_or_default(),
        ),
        (
            "evidence_date".to_string(),
            evidence.map(|e| e.date.clone()).unwrap_or_default(),
        ),
        (
            "evidence_warnings_json".to_string(),
            serde_json::to_string(&evidence.map(|e| e.warnings.clone()).unwrap_or_default())
                .unwrap_or_default(),
        ),
    ];
    want_meta.sort();
    expect_row("meta", "scalars", &json!(got_meta), &json!(want_meta))?;

    // FULL-model equality: reconstruct both projections from this database
    // through the exact stage-4 serving readers and require PartialEq with
    // the models that produced it — the gate proves the serving path, not a
    // sample of it. Section-by-section comparison names the divergence.
    // Name the FIRST divergent row (vec sections) or dump both sides
    // (scalar sections) — "diverges in ops" alone is undebuggable.
    fn first_diff<T: PartialEq + Serialize>(
        name: &str,
        rebuilt: &[T],
        want: &[T],
    ) -> Result<(), String> {
        if rebuilt == want {
            return Ok(());
        }
        let i = rebuilt
            .iter()
            .zip(want.iter())
            .position(|(a, b)| a != b)
            .unwrap_or(rebuilt.len().min(want.len()));
        Err(format!(
            "reconstructed index diverges in {name}[{i}]:\n  sqlite: {}\n  model:  {}",
            rebuilt
                .get(i)
                .and_then(|v| serde_json::to_string(v).ok())
                .unwrap_or_else(|| "<missing>".into()),
            want.get(i)
                .and_then(|v| serde_json::to_string(v).ok())
                .unwrap_or_else(|| "<missing>".into()),
        ))
    }
    let rebuilt = read_index_sqlite_at(path)?;
    if rebuilt != *model {
        first_diff("sources", &rebuilt.sources, &model.sources)?;
        first_diff("packs", &rebuilt.packs, &model.packs)?;
        first_diff("claims", &rebuilt.claims, &model.claims)?;
        first_diff("runs", &rebuilt.runs, &model.runs)?;
        for (name, differs, got, want) in [
            (
                "totals",
                rebuilt.totals != model.totals,
                serde_json::to_string(&rebuilt.totals).unwrap_or_default(),
                serde_json::to_string(&model.totals).unwrap_or_default(),
            ),
            (
                "ops",
                rebuilt.ops != model.ops,
                serde_json::to_string(&rebuilt.ops).unwrap_or_default(),
                serde_json::to_string(&model.ops).unwrap_or_default(),
            ),
        ] {
            if differs {
                return Err(format!(
                    "reconstructed index diverges in {name}:\n  sqlite: {got}\n  model:  {want}"
                ));
            }
        }
        return Err("reconstructed index diverges in header fields".into());
    }
    let rebuilt_evidence = read_evidence_sqlite_at(path)?;
    match (rebuilt_evidence.as_ref(), evidence) {
        (Some(a), Some(b)) if a == b => {}
        (None, None) => {}
        (Some(a), Some(b)) => {
            for (name, differs) in [
                ("cards", a.cards != b.cards),
                ("units", a.units != b.units),
                ("warnings", a.warnings != b.warnings),
            ] {
                if differs {
                    return Err(format!("reconstructed evidence diverges in {name}"));
                }
            }
            return Err("reconstructed evidence diverges in header fields".into());
        }
        _ => return Err("reconstructed evidence presence diverges".into()),
    }

    // `sampled` now reports FULLY-compared rows (the equality pass covers
    // every row, not a sample).
    let sampled =
        parity.sources + parity.packs + parity.claims + parity.runs + parity.cards + parity.units;
    Ok(ShadowParity { sampled, ..parity })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evidence::{CardEvidenceRow, UnitEvidenceRow};
    use crate::model::{ClaimRow, ClaimStatus, OpsState, PackRow, SourceRow, SourceStatus, Totals};

    /// Unique self-cleaning test dir under the repo's gitignored `.run/`
    /// (run-artifact rule: never the system temp dir).
    fn test_dir() -> tempfile::TempDir {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.run/stage3-tests");
        std::fs::create_dir_all(&base).unwrap();
        tempfile::Builder::new().prefix("sqlite-").tempdir_in(base).unwrap()
    }

    /// In-process tests pin the db path explicitly (no env: parallel tests
    /// share the process environment); the CLI e2e covers env resolution.
    fn shadow_at(
        dir: &Path,
        model: &IndexModel,
        evidence: Option<&EvidenceModel>,
    ) -> Result<(PathBuf, ShadowParity), String> {
        let tmp = dir.join("candidate.sqlite");
        build_into(&tmp, model, evidence)?;
        let parity = verify_at(&tmp, model, evidence)?;
        Ok((tmp, parity))
    }

    fn model() -> IndexModel {
        IndexModel {
            schema: "ovp.index/v2".into(),
            date: "2026-08-05".into(),
            built_at: Some("2026-08-05T10:00:00Z".into()),
            run_id: Some("daily-2026-08-05".into()),
            totals: Totals::default(),
            sources: vec![SourceRow {
                link_titles: Vec::new(),
                sha256: "sha-a".into(),
                status: SourceStatus::Processed,
                title: Some("A 标题 <\"quoted\">".into()),
                author: Some("Ada".into()),
                url: Some("https://e.x/a?q=1&z=2".into()),
                origin: Some("pinboard".into()),
                annotation: Some("my own note: 值得再读".into()),
                meta: [
                    ("clipped_from".to_string(), "pinboard".to_string()),
                    ("x_capture_id".to_string(), "abc123".to_string()),
                ]
                .into_iter()
                .collect(),
                capture_path: None,
                rel_path: Some("50-Inbox/03-Processed/a.md".into()),
                date: Some("2026-08-01".into()),
                content_date: Some("2026-07-30".into()),
                captured_on: Some("2026-07-31".into()),
                processed_on: Some("2026-08-02".into()),
                last_run_id: Some("daily-2026-08-02".into()),
                pack_dir: Some("40-Resources/Reader/a".into()),
                fail_count: 0,
                last_reason: None,
                tags: vec!["ai".into()],
                tags_inferred: vec!["agents".into(), "记忆".into()],
                tags_implied: vec!["ml".into()],
                entities: vec!["Anthropic".into()],
                xy: None,
            }],
            packs: vec![PackRow {
                pack_dir: "40-Resources/Reader/a".into(),
                title: "A pack".into(),
                date: Some("2026-08-02".into()),
                units: 1,
                cards: 1,
                json_repaired: false,
                card_titles: vec!["Card one".into()],
                source_sha256: Some("sha-a".into()),
            }],
            claims: vec![ClaimRow {
                claim_id: "m1-01".into(),
                claim_key: Some("ck-abc".into()),
                claim: "记忆是持久状态 with \"quotes\"".into(),
                theme: Some("agent-memory".into()),
                theme_id: Some(0),
                status: ClaimStatus::Durable,
                sources: vec!["sha-a".into()],
                strength: Some("well_supported".into()),
                run_id: None,
                run_date: None,
                lane: None,
                patched_by: None,
            origin_source: None,
            adoption_timeline: Vec::new(),
            adoption_count: None,
            credit_rate: None,
            xy: None,
            }],
            runs: vec![crate::model::RunRow {
                run_id: "daily-2026-08-02".into(),
                date: "2026-08-02".into(),
                report_file: ".ovp/reports/daily-2026-08-02.json".into(),
                succeeded: 3,
                failed: 1,
                skipped: 0,
                blocked: 0,
                ingested: 2,
                pinboard_new: 1,
                lifecycle_warnings: 0,
            }],
            ops: OpsState::default(),
        }
    }

    fn evidence() -> EvidenceModel {
        EvidenceModel {
            schema: "ovp.index.evidence/v1".into(),
            date: "2026-08-05".into(),
            cards: vec![CardEvidenceRow {
                id: "card:40-Resources/Reader/a:0".into(),
                pack_dir: "40-Resources/Reader/a".into(),
                source_sha256: Some("sha-a".into()),
                source_title: "A pack".into(),
                title: "Card one".into(),
                content: "内容 body".into(),
                unit_type: Some("fact".into()),
                cited_unit_ids: vec!["u-1".into()],
            }],
            units: vec![UnitEvidenceRow {
                id: "unit:40-Resources/Reader/a:u-1".into(),
                pack_dir: "40-Resources/Reader/a".into(),
                source_sha256: Some("sha-a".into()),
                source_title: "A pack".into(),
                unit_id: "u-1".into(),
                text: "unit text 中文".into(),
                quote: "\"quoted\" 引文".into(),
                line: Some(12),
                attribution: "author".into(),
                modality: "asserted".into(),
            }],
            warnings: vec![],
        }
    }

    #[test]
    fn shadow_round_trips_and_verifies_all_surfaces() {
        let tmp = test_dir();
        let m = model();
        let ev = evidence();
        let (_, parity) = shadow_at(tmp.path(), &m, Some(&ev)).unwrap();
        assert_eq!(
            parity,
            ShadowParity {
                sources: 1,
                packs: 1,
                claims: 1,
                runs: 1,
                cards: 1,
                units: 1,
                sampled: 6,
            }
        );
    }

    #[test]
    fn link_titles_round_trip_and_pre_hint_shadows_remain_readable() {
        let tmp = test_dir();
        let mut m = model();
        m.sources[0].link_titles.push(crate::model::LinkTitle {
            label: "Earlier title".into(),
            from_source_id: "referrer".into(),
        });
        let (path, _) = shadow_at(tmp.path(), &m, None).unwrap();
        assert_eq!(read_index_sqlite_at(&path).unwrap(), m);
        Connection::open(&path)
            .unwrap()
            .execute("DROP TABLE source_link_titles", [])
            .unwrap();
        m.sources[0].link_titles.clear();
        assert_eq!(read_index_sqlite_at(&path).unwrap(), m);
    }

    #[test]
    fn claim_propagation_survives_the_sqlite_round_trip() {
        // Before v8 the reader hard-coded these to None, so a portal serving
        // from sqlite (the default) never saw propagation (INV-1882).
        let tmp = test_dir();
        let mut m = model();
        m.claims[0].origin_source = Some("case-a".into());
        m.claims[0].adoption_count = Some(1);
        m.claims[0].credit_rate = Some(0.0);
        m.claims[0].adoption_timeline = vec![crate::model::AdoptionTimelineEntry {
            source_case_id: "case-b".into(),
            first_seen_date: Some("2026-01-04".into()),
            lag_days: Some(3),
            citation_type: ovp_domain::citation_support::CitationType::Inferred,
        }];
        let db = tmp.path().join("candidate.sqlite");
        build_into(&db, &m, None).unwrap();
        let back = read_index_sqlite_at(&db).unwrap();
        let c = &back.claims[0];
        assert_eq!(c.origin_source, m.claims[0].origin_source);
        assert_eq!(c.adoption_timeline, m.claims[0].adoption_timeline);
        assert_eq!(c.adoption_count, Some(1));
        assert_eq!(c.credit_rate, Some(0.0));
    }

    #[test]
    fn layout_coordinates_survive_the_sqlite_round_trip() {
        // Before v8 xy was dropped on read, so EVERY real build failed the
        // parity check and the shadow silently stopped updating (INV-1884).
        let tmp = test_dir();
        let mut m = model();
        m.sources[0].xy = Some([651.0479920224949, 250.18260734356457]);
        m.claims[0].xy = Some([1.5, 2.25]);
        let db = tmp.path().join("layout.sqlite");
        build_into(&db, &m, None).unwrap();
        let back = read_index_sqlite_at(&db).unwrap();
        assert_eq!(back.sources[0].xy, m.sources[0].xy);
        assert_eq!(back.claims[0].xy, m.claims[0].xy);
        let (_, parity) = shadow_at(tmp.path(), &m, Some(&evidence())).unwrap();
        assert_eq!(parity.sources, 1);
    }

    #[test]
    fn old_schema_shadow_is_rejected_with_a_rebuild_hint() {
        // v3 shadows lack claims.theme_id — the reader must reject them by
        // VERSION (loud, actionable) instead of passing the check and dying
        // at SELECT time (CodeRabbit, PR #438).
        let tmp = test_dir();
        let m = model();
        let ev = evidence();
        let db = tmp.path().join("candidate.sqlite");
        build_into(&db, &m, Some(&ev)).unwrap();
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "UPDATE meta SET value = '3' WHERE key = 'schema_version'",
                [],
            )
            .unwrap();
        }
        let err = read_index_sqlite_at(&db).unwrap_err();
        assert!(err.contains("rebuild the projection"), "unexpected error: {err}");
        let err = read_evidence_sqlite_at(&db).unwrap_err();
        assert!(err.contains("rebuild the projection"), "unexpected error: {err}");
    }

    #[test]
    fn verify_catches_divergence_in_unsampled_looking_fields() {
        let tmp = test_dir();
        let m = model();
        let ev = evidence();
        let db = tmp.path().join("candidate.sqlite");
        build_into(&db, &m, Some(&ev)).unwrap();

        // Count drift.
        let mut newer = m.clone();
        let mut extra = newer.sources[0].clone();
        extra.sha256 = "sha-b".into();
        newer.sources.push(extra);
        let err = verify_at(&db, &newer, Some(&ev)).unwrap_err();
        assert!(err.contains("sources"), "unexpected error: {err}");

        // Field-level drift in fields the OLD sampler never looked at:
        // author, a tag KIND, an entity, a run column, a card citation.
        let mut edited = m.clone();
        edited.sources[0].author = Some("Mallory".into());
        assert!(verify_at(&db, &edited, Some(&ev)).is_err(), "author drift");

        let mut edited = m.clone();
        edited.sources[0].tags_implied = vec!["other".into()];
        assert!(verify_at(&db, &edited, Some(&ev)).is_err(), "tag-kind drift");

        let mut edited = m.clone();
        edited.sources[0].entities = vec!["Someone".into()];
        assert!(verify_at(&db, &edited, Some(&ev)).is_err(), "entity drift");

        let mut edited = m.clone();
        edited.runs[0].ingested = 99;
        assert!(verify_at(&db, &edited, Some(&ev)).is_err(), "run drift");

        let mut ev_edited = ev.clone();
        ev_edited.cards[0].cited_unit_ids = vec!["u-2".into()];
        assert!(verify_at(&db, &m, Some(&ev_edited)).is_err(), "citation drift");

        let mut edited = m.clone();
        edited.packs[0].card_titles = vec!["Other".into()];
        assert!(verify_at(&db, &edited, Some(&ev)).is_err(), "card-title drift");
    }

    #[test]
    fn write_shadow_keeps_last_good_when_candidate_fails_verify() {
        // Simulate the promotion contract at the verify layer: a candidate
        // that fails parity must never replace the previous generation.
        // (write_shadow wires cache-path resolution + this exact sequence;
        // the e2e exercises it end-to-end through the binary.)
        let tmp = test_dir();
        let m = model();
        let ev = evidence();
        let (good, _) = shadow_at(tmp.path(), &m, Some(&ev)).unwrap();

        let mut drifted = m.clone();
        drifted.sources[0].title = Some("tampered".into());
        // Candidate built from drifted model verifies fine against itself…
        let candidate = tmp.path().join("candidate2.sqlite");
        build_into(&candidate, &drifted, Some(&ev)).unwrap();
        // …but never against the authoritative model — promotion must stop.
        assert!(verify_at(&candidate, &m, Some(&ev)).is_err());
        // Last-good is still readable and still passes.
        assert!(verify_at(&good, &m, Some(&ev)).is_ok());
    }

    #[test]
    fn tokenize_for_fts_keeps_order_frequency_and_unigrams() {
        // Interleaved unigrams + bigrams per position (single-char queries
        // must recall against multi-char runs), embedded Latin lowercased,
        // duplicates KEPT (BM25 term frequency), punctuation separates.
        assert_eq!(
            tokenize_for_fts("手写Transformer求职"),
            "手 手写 写 transformer 求 求职 职"
        );
        assert_eq!(tokenize_for_fts("Memory memory MEMORY"), "memory memory memory");
        assert_eq!(tokenize_for_fts("《转型》foo-bar"), "转 转型 型 foo bar");
        assert_eq!(tokenize_for_fts("记"), "记");
        assert_eq!(tokenize_for_fts("  !!!  "), "");
    }

    #[test]
    fn fts_search_recalls_cjk_and_latin_with_or_fallback() {
        let tmp = test_dir();
        let m = model();
        let ev = evidence();
        let db = tmp.path().join("candidate.sqlite");
        build_into(&db, &m, Some(&ev)).unwrap();

        // Unsegmented Chinese over claims: 记忆 is a bigram of the claim text.
        let hits = fts_search_at(&db, FtsSurface::Claims, "记忆", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "m1-01");
        assert!(hits[0].rowid > 0, "rowid is the unambiguous row identity");

        // A SINGLE Han character must recall against the multi-char run
        // (the unigram postings exist exactly for this).
        let hits = fts_search_at(&db, FtsSurface::Claims, "记", 10).unwrap();
        assert_eq!(hits.len(), 1, "unigram query must hit 记忆");

        // Latin over units (quote text), case-insensitive.
        let hits = fts_search_at(&db, FtsSurface::Units, "QUOTED", 10).unwrap();
        assert_eq!(hits[0].id, "unit:40-Resources/Reader/a:u-1");

        // Sources surface covers tags + entities.
        let hits = fts_search_at(&db, FtsSurface::Sources, "anthropic", 10).unwrap();
        assert_eq!(hits[0].id, "sha-a");

        // AND misses (one term absent) → OR fallback still recalls.
        let hits = fts_search_at(&db, FtsSurface::Cards, "body 不存在词", 10).unwrap();
        assert_eq!(hits.len(), 1, "OR fallback must recall the partial match");

        // Zero-term query is an honest empty, not an error.
        assert!(fts_search_at(&db, FtsSurface::Units, "!!!", 10).unwrap().is_empty());

        // An analyzer-version mismatch refuses to search: new query tokens
        // against old postings would silently miss.
        let conn = Connection::open(&db).unwrap();
        conn.execute("UPDATE meta SET value = 'fts-v0' WHERE key = 'fts_analyzer'", [])
            .unwrap();
        drop(conn);
        let err = fts_search_at(&db, FtsSurface::Units, "quoted", 10).unwrap_err();
        assert!(err.contains("rebuild"), "unexpected error: {err}");
    }

    #[test]
    fn verify_catches_fts_rowid_drift_with_equal_counts() {
        let tmp = test_dir();
        let m = model();
        let ev = evidence();
        let db = tmp.path().join("candidate.sqlite");
        build_into(&db, &m, Some(&ev)).unwrap();
        verify_at(&db, &m, Some(&ev)).unwrap();

        // Shift a BASE rowid: counts stay identical on both sides, but the
        // rowid sets diverge — postings point at nothing, and the base row
        // has no postings. The count checks alone cannot see this.
        let conn = Connection::open(&db).unwrap();
        conn.execute("UPDATE units SET rowid = rowid + 100", []).unwrap();
        drop(conn);
        let err = verify_at(&db, &m, Some(&ev)).unwrap_err();
        assert!(
            err.contains("rowid sets diverge"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn readers_reconstruct_models_identically() {
        let tmp = test_dir();
        let m = model();
        let ev = evidence();
        let db = tmp.path().join("candidate.sqlite");
        build_into(&db, &m, Some(&ev)).unwrap();
        // The stage-4 serving readers must round-trip PartialEq-identically.
        assert_eq!(read_index_sqlite_at(&db).unwrap(), m);
        assert_eq!(read_evidence_sqlite_at(&db).unwrap(), Some(ev));

        // An evidence-less build reconstructs as legitimately-absent.
        let db2 = tmp.path().join("no-evidence.sqlite");
        build_into(&db2, &m, None).unwrap();
        assert_eq!(read_evidence_sqlite_at(&db2).unwrap(), None);
        assert_eq!(read_index_sqlite_at(&db2).unwrap(), m);
    }

}
