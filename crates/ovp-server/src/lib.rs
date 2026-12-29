//! `ovp-server` — synchronous localhost HTTP server for the OVP2 portal
//! and API.
//!
//! Serves the portal SPA at the site root (deployed `.ovp/console/app/` or
//! the `--viz-dir` overlay; see `resolve_static` for the precedence rule),
//! legacy generated console pages by exact filename, and JSON API endpoints
//! (`/api/find`, `/api/search`, `/api/graph`, `/api/claim/:id`,
//! `/api/source/:sha`, `/api/flow`, `/api/settings`, `GET /api/schedule`,
//! `POST /api/ask`, `/api/chats`). Uses `tiny_http` to avoid any async
//! runtime dependency.

// Read-only `/api/*` body builders + graph assembly + fs readers live in the
// shared `ovp-api-projection` crate so the live server and the static publisher
// can never drift. `graph` is re-exported under its old path so the many
// `graph::…` call sites in this file are unchanged.
use ovp_api_projection::{bodies, graph, is_plain_relative, readers};

mod ask_client;
pub use ask_client::{
    api_key_configured, providers_ask_client_factory, providers_ask_client_factory_bounded,
    LLM_NOT_CONFIGURED,
};

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, mpsc};
use std::time::{Duration, SystemTime};

use ovp_domain::VaultLayout;
use ovp_domain::crystal::DurableRecord;
use ovp_index::{
    EvidenceModel, IndexModel, LastRunModel, Query, QueryKind, evidence_path, read_evidence,
    read_index, read_last_run_model,
};
use ovp_llm::ModelClient;
use ovp_memory::ask::{
    AskArgs, AskHistoryTurn, AskResult, ChatFocusMeta, EvidenceItem, EvidenceKind,
    parse_chat_surface_meta, valid_chat_stem,
};
use ovp_memory::receipts::{agent_citations, agent_citations_unindexed, args_brief};
use ovp_memory::verify::{citation_key, citations_in_order};
use tiny_http::{Header, Method, Response, Server};

/// Cap for source markdown shipped in the /api/source payload — beyond this
/// the response truncates with an explicit flag instead of shipping megabytes
/// of JSON (same limit the v1 server-rendered page used).
pub const MAX_SOURCE_DOC_BYTES: usize = 200 * 1024;

/// Cap for a single image attachment served by `GET /api/file/…` — keeps a
/// mis-labelled multi-hundred-MB blob from being read into memory.
pub const MAX_VAULT_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Skip the expensive full-text body scan when metadata already filled the
/// result list (omnibox is satisfied; scanning 48 MiB for more hits is waste).
const FULLTEXT_SKIP_WHEN_METADATA_HITS: usize = 10;

/// Cap for POST request bodies (`/api/ask` questions are short; anything
/// bigger is a mistake, not a question).
pub const MAX_POST_BODY_BYTES: usize = 64 * 1024;

/// Default LLM transport timeout. Restates
/// `ovp_llm::anthropic` `DEFAULT_TIMEOUT_SECS` (feature-gated behind
/// `anthropic` there, so not importable from this transport-free crate);
/// `OVP_LLM_TIMEOUT_SECS` supersedes both, exactly like the client itself.
const DEFAULT_TRANSPORT_TIMEOUT_SECS: u64 = 180;

/// Margin the /api/ask wall-clock guard adds ON TOP of the transport
/// timeout — retrieval, citation shaping and the chat write around the LLM
/// call. A guard shorter than the transport timeout would 504 the portal
/// while the billable call keeps running.
const ASK_GUARD_MARGIN_SECS: u64 = 30;

/// Guard when the operator DISABLED the transport timeout
/// (`OVP_LLM_TIMEOUT_SECS=0`): the guard is then the only bound on how
/// long a request handle stays open.
const ASK_GUARD_NO_TRANSPORT_TIMEOUT_SECS: u64 = 600;

/// Cap on concurrently running ask pipelines. Every in-flight ask is a
/// paid LLM call holding a worker thread; a stuck provider holds its slot
/// until the transport gives up. Saturation answers 429 immediately — no
/// queue. Override via [`ServeConfig::max_concurrent_asks`].
pub const DEFAULT_MAX_CONCURRENT_ASKS: usize = 2;

/// The /api/ask wall-clock guard, derived from the SAME `OVP_LLM_TIMEOUT_SECS`
/// the live client reads, plus [`ASK_GUARD_MARGIN_SECS`]. NOTE: the guard
/// firing does NOT cancel the provider call — the worker finishes (and
/// saves the chat) in the background; the 504 body says so.
pub fn ask_guard_from_env() -> Duration {
    ask_guard(|k| std::env::var(k).ok())
}

/// Testable core of [`ask_guard_from_env`] (same lookup-injection pattern
/// as the CLI's `LiveClientConfig::from_lookup`). Unparseable values fall
/// back to the default rather than failing — the CLIENT validates the var
/// fail-loud at startup; the guard just needs a sane bound.
fn ask_guard(lookup: impl Fn(&str) -> Option<String>) -> Duration {
    let transport = lookup("OVP_LLM_TIMEOUT_SECS").and_then(|v| v.trim().parse::<u64>().ok());
    let secs = match transport {
        Some(0) => return Duration::from_secs(ASK_GUARD_NO_TRANSPORT_TIMEOUT_SECS),
        Some(n) => n,
        None => DEFAULT_TRANSPORT_TIMEOUT_SECS,
    };
    Duration::from_secs(secs + ASK_GUARD_MARGIN_SECS)
}

/// Builds the LLM client for `POST /api/ask` on demand. Product hosts install
/// [`providers_ask_client_factory`] (re-reads `.ovp/providers.toml` each call;
/// no `set_var`). `None` = binary built without the `anthropic` feature — ask
/// answers 503. A present factory that cannot resolve a key returns
/// [`LLM_NOT_CONFIGURED`] (also mapped to 503).
pub type AskClientFactory = Arc<dyn Fn() -> Result<Box<dyn ModelClient>, String> + Send + Sync>;

pub struct ServeConfig {
    pub vault_root: PathBuf,
    pub host: String,
    pub port: u16,
    /// Fallback directory for the portal SPA build (`console-ui/dist`).
    /// When the vault's deployed `.ovp/console/app/` misses, files are
    /// served from here — so a dev checkout can serve ANY vault without
    /// copying the build in.
    pub viz_dir: Option<PathBuf>,
    /// LLM client factory for `POST /api/ask` — `None` when no live LLM is
    /// configured (missing key / feature); ask then answers 503.
    pub ask_client: Option<AskClientFactory>,
    /// Override the /api/ask wall-clock guard (tests). `None` derives it
    /// from the transport timeout env — see [`ask_guard_from_env`].
    pub ask_timeout: Option<Duration>,
    /// The `ovp2` CLI binary the manual-run endpoint spawns for
    /// `schedule run-now`. `None` → `std::env::current_exe()` (correct when
    /// the server IS `ovp2 serve`); the desktop app passes its bundled
    /// sidecar (its own current_exe is the GUI shell, not the CLI).
    pub ovp2_bin: Option<PathBuf>,
    /// Override the in-flight ask cap (tests). `None` =
    /// [`DEFAULT_MAX_CONCURRENT_ASKS`].
    pub max_concurrent_asks: Option<usize>,
    /// FLAG-GATED agent path for `POST /api/ask` (candidate
    /// `ask_product_wiring-v1`): when true, ask runs the A1b tool loop with
    /// the A2 vault tools and the A3a policy. Default false — the legacy
    /// single-shot path stays the product default until A3d flips it.
    pub ask_agent: bool,
}

/// Counting semaphore for in-flight asks — no queue, `try_acquire` only.
/// The slot travels INTO the pipeline thread and releases on drop, so an
/// ask that outlived its 504 guard still counts against the cap until the
/// provider call actually returns.
struct AskSlots {
    active: std::sync::atomic::AtomicUsize,
    /// The cap — surfaced read-only via `/api/settings`.
    max: usize,
}

impl AskSlots {
    fn new(max: usize) -> Arc<Self> {
        Arc::new(Self {
            active: std::sync::atomic::AtomicUsize::new(0),
            max,
        })
    }

    fn try_acquire(self: &Arc<Self>) -> Option<AskSlot> {
        use std::sync::atomic::Ordering;
        let mut current = self.active.load(Ordering::Relaxed);
        loop {
            if current >= self.max {
                return None;
            }
            match self.active.compare_exchange(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(AskSlot(Arc::clone(self))),
                Err(now) => current = now,
            }
        }
    }
}

/// RAII slot — dropping it (pipeline done, success or panic-unwind) frees
/// the concurrency unit.
struct AskSlot(Arc<AskSlots>);

impl Drop for AskSlot {
    fn drop(&mut self) {
        self.0
            .active
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// mtime-keyed disk cache. `stamp` records the source file's modified-time
/// AT LOAD TIME so an accessor can compare it against the file's current
/// mtime and reload only when the file actually changed. A cache built from
/// an ABSENT file stores `stamp: None` — so it never re-reads a
/// legitimately-missing sidecar every request, yet reloads the moment one
/// appears. `data` is `None` when the file was absent or failed to parse.
///
/// `Cached::default()` (`loaded=false`) is the "never attempted" state; once
/// an accessor runs it is always `loaded=true`, distinguishing "no data
/// because absent" from "not yet looked".
struct Cached<T> {
    loaded: bool,
    stamp: Option<SystemTime>,
    /// `Arc`, not `T`: accessors hand out a refcount bump, NOT a deep clone.
    /// The evidence model is ~tens of MB — cloning it per request was the
    /// portal's single largest per-request cost (storage-read-model.md §1).
    data: Option<Arc<T>>,
}

impl<T> Default for Cached<T> {
    fn default() -> Self {
        Self {
            loaded: false,
            stamp: None,
            data: None,
        }
    }
}

/// The source file's modified-time, or `None` when the file is absent /
/// unstattable. A `stat` per request is negligible next to a reload.
fn mtime_of(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Crystal-ledger projections (active records + claim lineage), folded once
/// per (ledger.jsonl, themes.json) mtime pair instead of per request. Before
/// this cache, `/api/themes`, `/api/graph`, `/api/claim/*`, and subgraph
/// search each re-read and re-folded the ENTIRE event ledger from disk on
/// every request — `/api/claim` did it twice (records + lineage). Both
/// projections derive from the same files, so one cache and one invalidation
/// rule covers them; two stamps because the theme relabel reads themes.json.
#[derive(Default)]
struct CrystalCache {
    loaded: bool,
    ledger_stamp: Option<SystemTime>,
    themes_stamp: Option<SystemTime>,
    /// The human patch ledger feeds the same projection (M37 overlay): a
    /// `crystal-patch apply/rollback` that never touches `ledger.jsonl` or
    /// `themes.json` must still invalidate the cache, or claim/graph APIs
    /// keep serving the pre-patch text until `/api/refresh` or a restart.
    patches_stamp: Option<SystemTime>,
    /// Empty until `loaded` — both are always rebuilt together on reload.
    records: Arc<Vec<DurableRecord>>,
    lineage: Arc<ClaimLineageIndex>,
}

type ClaimLineageIndex =
    std::collections::BTreeMap<String, ovp_domain::crystal::lineage::ClaimLineage>;

/// Count `.md` files under `dir` recursively, skipping dotfiles/dot-dirs.
/// Mirrors `ovp_index::build`'s `walk` (the same rule that feeds the
/// projection's raw-inbox scan) so the two see the SAME set of files. This is
/// the RAW walk — the gross 01-Raw backlog; [`AppState::live_queued_count`]
/// then subtracts the non-queued rows the projection knows about to match
/// `SourceStatus::Queued`. An absent dir → 0 (a fresh vault has no backlog).
/// I/O errors degrade to the partial count already walked — the server keeps
/// serving; the number is a gauge, not a gate.
/// The set of `.md` file basenames physically present under `dir` (recursive,
/// dotfiles skipped). Basename, not full path, because the live-queued count
/// intersects this with projection sources whose `rel_path` may point at the
/// PRE-lifecycle intake location (rel_path is not rewritten when a source is
/// moved to 03-Processed) — the basename is the only stable identity across
/// the move.
fn markdown_basenames(dir: &Path) -> std::collections::HashSet<String> {
    fn walk(dir: &Path, out: &mut std::collections::HashSet<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "md") {
                out.insert(name);
            }
        }
    }
    let mut out = std::collections::HashSet::new();
    walk(dir, &mut out);
    out
}

struct AppState {
    vault_root: PathBuf,
    layout: VaultLayout,
    /// The index read-model, cached with the mtime of `index.json` it was
    /// loaded from. `current_model` auto-reloads when the file is newer, so
    /// the portal reflects the latest `daily`/`crystal-synth` run without a
    /// manual `/api/refresh` (the separate serve process no longer serves a
    /// frozen startup snapshot).
    model: RwLock<Cached<IndexModel>>,
    /// Card/unit bodies for the /api/source/:sha memory layer — same
    /// mtime-keyed auto-reload as the model, keyed on `evidence.json`.
    evidence: RwLock<Cached<EvidenceModel>>,
    /// Folded crystal-ledger projections — see [`CrystalCache`].
    crystal: RwLock<CrystalCache>,
    /// Which store the LAST model load actually served — surfaced on
    /// /api/model as `serving_backend` so the stage-4 observation window
    /// has a visible signal (desktop swallows stderr, so the fallback
    /// warning alone is invisible in the GUI).
    serving_backend: RwLock<&'static str>,
    /// The last sqlite load FAILURE (None after a healthy load) — the
    /// portal's repair banner reads this; once the JSON fallback is retired
    /// this is the difference between "silently degraded" and "the operator
    /// was told and offered the rebuild button".
    sqlite_error: RwLock<Option<String>>,
    /// The one in-flight portal-triggered projection rebuild (repair flow):
    /// double-click protection + last-outcome surface, mirroring ManualRun.
    index_rebuild: Arc<std::sync::Mutex<IndexRebuild>>,
    /// Bilingual sidecars for `/api/source/:sha` — `cards_zh.json` alone is
    /// over 10 MB on the live vault and was parsed from disk on EVERY source
    /// request; same mtime-keyed reload as the model.
    cards_zh: RwLock<Cached<ovp_memory::bilingual::CardsZhFile>>,
    claims_zh: RwLock<Cached<ovp_memory::bilingual::ClaimsZhFile>>,
    /// The run-liveness heartbeat (`.ovp/last-run.json`), read LIVE (mtime
    /// auto-reload) — NOT the baked `index.json` snapshot. The heartbeat is a
    /// live sidecar: `daily` writes it before the index is rebuilt (and a crash
    /// can leave the index's baked copy saying "running" forever), so every
    /// server surface overlays THIS fresh value over `model.ops.last_run`.
    last_run: RwLock<Cached<LastRunModel>>,
    viz_dir: Option<PathBuf>,
    ask_client: Option<AskClientFactory>,
    /// The /api/ask wall-clock guard — [`ask_guard_from_env`] unless
    /// overridden via [`ServeConfig::ask_timeout`].
    ask_timeout: Duration,
    /// In-flight ask cap — see [`AskSlots`].
    ask_slots: Arc<AskSlots>,
    /// Serve-time LIVE queued backlog — the count of pending-source `.md` files
    /// under `50-Inbox/01-Raw/**` RIGHT NOW, TTL-cached (see [`LiveQueued`]).
    /// This is ground truth, not the `index.json` projection's `totals.queued`,
    /// which is only rebuilt at the END of a `daily` run: during a 1-2h run the
    /// projection is frozen even as sources drain out of 01-Raw. Overlaying this
    /// live number is the whole point — it may differ from the projection
    /// mid-run, and it is the authoritative-now figure.
    live_queued: RwLock<LiveQueued>,
    /// Serializes the tag mutation handlers end-to-end (decisions/vocabulary
    /// load-modify-save + note frontmatter replace + projection rebuild) —
    /// two concurrent curation writes must never interleave.
    tags_write_lock: std::sync::Mutex<()>,
    /// The one background publish job (`POST /api/publish` + status). One at
    /// a time — the vault RunLock inside the run enforces cross-process
    /// safety, this slot gives the portal an honest "already running".
    publish_job: Arc<std::sync::Mutex<PublishJob>>,
    /// The one MANUAL pipeline run (`POST /api/schedule/run`): double-click
    /// protection at the endpoint. The scheduler dispatch lock + the vault
    /// RunLock still guard cross-process races underneath.
    manual_run: Arc<std::sync::Mutex<ManualRun>>,
    /// See [`ServeConfig::ovp2_bin`].
    ovp2_bin: Option<PathBuf>,
    /// Serializes attention-ack read-modify-writes.
    acks_write_lock: std::sync::Mutex<()>,
    /// Serializes portal projection rebuilds for the whole read and write.
    /// Tag curation and attention retry both rebuild `index.json`; without
    /// this, two rebuilds finish out of order and the older snapshot wins.
    /// Never take `acks_write_lock` or `tags_write_lock` while holding this.
    projection_build_lock: std::sync::Mutex<()>,
    /// Agent-path flag (see [`ServeConfig::ask_agent`]).
    ask_agent: bool,
    /// Per-session agent progress feeds (`progress_slot_bounded`): replaced at
    /// each turn start, marked done at turn end, polled by
    /// `GET /api/ask/progress`. In-memory only — progress is ephemeral UI
    /// state; the transcript is the durable audit.
    ask_progress: Arc<std::sync::Mutex<HashMap<String, AskProgressFeed>>>,
    /// Serializes saved-chat markdown writes (A3d gate: the save happens
    /// after the session lock releases; 409-busy admission makes a same-
    /// session reorder window sub-millisecond, but the create-vs-append
    /// file race needs real mutual exclusion).
    chat_saves: Arc<std::sync::Mutex<()>>,
    /// Per-article translate/summarize queue (serial across sources; parallel
    /// tasks within one source). See `ovp_memory::source_work_queue`.
    source_work_queue: Arc<ovp_memory::source_work_queue::SourceWorkQueue>,
    /// Held for process lifetime when THIS portal won the worker election.
    /// Dropping the process releases the lock so another portal can take over.
    _source_work_worker_lock: Option<ovp_intake::OsLock>,
    /// True when this process runs the background source-work worker.
    source_work_worker_here: bool,
}

/// State of the portal-triggered projection rebuild (the sqlite repair
/// flow: `ovp2 index` rebuilds JSON + shadow from the ledgers and packs).
#[derive(Default)]
struct IndexRebuild {
    running: bool,
    /// Last finished rebuild: `{ok, exit, finished, stderr_tail}`.
    last: Option<serde_json::Value>,
}

/// State of the portal-triggered manual pipeline run.
#[derive(Default)]
struct ManualRun {
    /// The job id currently running, if any.
    running: Option<String>,
    /// Last finished run: `{ok, job, exit, finished_at, ...}`.
    last: Option<serde_json::Value>,
}

/// State of the portal-triggered publish job.
#[derive(Default)]
struct PublishJob {
    running: bool,
    /// Last finished run: the RunSummary JSON on success, `{error}` on
    /// failure, plus `finished_at`.
    last: Option<serde_json::Value>,
}

/// TTL cache for the live 01-Raw backlog count. A recursive walk of ~200 files
/// is cheap, but under request load (portal poll + monitor tab) an unbounded
/// per-request walk is wasteful, so a recount happens at most once per
/// [`LIVE_QUEUED_TTL`]. Never negative-cached forever: the TTL is short enough
/// that the count tracks a draining run within seconds.
#[derive(Default)]
struct LiveQueued {
    count: usize,
    /// When `count` was computed; `None` = never (forces a first walk).
    computed_at: Option<std::time::Instant>,
}

/// How long a live queued count is served before a fresh 01-Raw walk. Short by
/// design: the whole feature exists so the number ticks down DURING a run.
const LIVE_QUEUED_TTL: Duration = Duration::from_secs(5);

impl AppState {
    fn index_path(&self) -> PathBuf {
        self.vault_root.join(self.layout.index_file())
    }

    fn evidence_path(&self) -> PathBuf {
        evidence_path(&self.vault_root)
    }

    fn last_run_path(&self) -> PathBuf {
        self.vault_root.join(self.layout.last_run_file())
    }

    /// The LIVE queued backlog, TTL-cached (see [`LiveQueued`]) — the number the
    /// portal shows as "Queued" so it ticks DOWN as a run drains 01-Raw, while
    /// the projection's `totals.queued` only refreshes at end-of-run.
    ///
    /// It must match the projection's `SourceStatus::Queued` semantics, NOT a
    /// naive raw-file walk: blocked / failed / needs-content / unparseable
    /// sources and parked duplicate COPIES all keep files in 01-Raw yet are NOT
    /// queued, so a bare walk over-counts and stays inflated after a run. The
    /// formula (verified against `ovp-index::build_sources`):
    ///
    /// ```text
    /// queued_live = (current .md under 01-Raw)
    ///             − (projection sources classified non-queued whose rel_path
    ///                is under 01-Raw)
    /// ```
    ///
    /// The subtrahend is STABLE during a run: a source classified blocked /
    /// failed / needs_content / unparseable / duplicate does not change class as
    /// OTHER (queued) sources get processed and leave 01-Raw. So the raw walk
    /// ticks down live as processed sources move to 03-Processed, while the
    /// stable subtrahend keeps the number equal to the projection's queued at
    /// rest. `queued` and `processed` rows are NOT subtracted (a queued row IS
    /// the file we're counting; a processed row's file already left 01-Raw).
    fn live_queued_count(&self, model: Option<&IndexModel>) -> usize {
        {
            let guard = self.live_queued.read().unwrap();
            if let Some(at) = guard.computed_at
                && at.elapsed() < LIVE_QUEUED_TTL
            {
                return guard.count;
            }
        }
        let mut guard = self.live_queued.write().unwrap();
        // Re-check under the write lock: a burst of requests recounts once.
        if let Some(at) = guard.computed_at
            && at.elapsed() < LIVE_QUEUED_TTL
        {
            return guard.count;
        }
        let raw_dir = self.vault_root.join(self.layout.inbox_raw_dir());
        // Physical .md files actually in 01-Raw right now (basenames).
        let present = markdown_basenames(&raw_dir);
        // Of those, drop the ones the projection classifies as NON-queued
        // (blocked/failed/needs-content/dup/processed). Matching by basename —
        // NOT rel_path prefix — because a processed source's rel_path still
        // points at 01-Raw after the lifecycle move to 03-Processed, so a
        // prefix filter over-counts departed files and can drive the result
        // negative. A file that physically LEFT 01-Raw simply isn't in
        // `present`, so the intersection excludes it automatically; a
        // non-queued file that STAYED (blocked/failed/needs-content, or any
        // status under --no-lifecycle) is in both sets and is subtracted.
        let non_queued_present = model
            .map(|m| {
                m.sources
                    .iter()
                    .filter(|src| src.status != ovp_index::SourceStatus::Queued)
                    .filter_map(|src| {
                        std::path::Path::new(src.rel_path.as_deref()?)
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                    })
                    .filter(|name| present.contains(name))
                    .count()
            })
            .unwrap_or(0);
        let count = present.len().saturating_sub(non_queued_present);
        *guard = LiveQueued {
            count,
            computed_at: Some(std::time::Instant::now()),
        };
        count
    }

    /// The LIVE run-liveness heartbeat, mtime-freshened against
    /// `.ovp/last-run.json`. This is the single source of truth for last-run
    /// status on every API surface — never the baked `index.json` copy, which
    /// can be a stale "running" snapshot from before a crash. A corrupt file
    /// degrades to `None` here (the server must keep serving); `doctor` is the
    /// fail-loud gate for corruption.
    fn current_last_run(&self) -> Option<LastRunModel> {
        // A killed process cannot update the heartbeat mtime. Re-probe
        // cached running records for both the banner and repair admission.
        let cached_running = self.last_run.read().unwrap().data.as_ref()
            .is_some_and(|run| run.status == "running");
        if cached_running {
            return read_last_run_model(&self.vault_root).ok().flatten();
        }
        let path = self.last_run_path();
        // The heartbeat is a few hundred bytes — unwrapping the Arc with a
        // clone keeps every caller's `ops.last_run: Option<LastRunModel>`
        // assignment untouched.
        freshen(&self.last_run, &path, || {
            read_last_run_model(&self.vault_root).ok().flatten()
        })
        .map(|arc| (*arc).clone())
    }

    /// The index model with its `ops.last_run` field OVERLAID by the live
    /// heartbeat sidecar — so `/api/model` (and the SPA banner reading it) never
    /// sees a stale baked "running". Returns None only when there is no index
    /// at all.
    /// The ONE accessor that still deep-clones: it must mutate `ops.last_run`
    /// with the live heartbeat overlay. Only `/api/model` pays this; the
    /// phase-4 summary/pagination rework removes it entirely.
    fn model_with_live_last_run(&self) -> Option<IndexModel> {
        let mut model = (*self.current_model()?).clone();
        model.ops.last_run = self.current_last_run();
        Some(model)
    }

    /// The cached index read-model, auto-freshened against `index.json`'s
    /// mtime. A `stat` per call is negligible; the parse only happens when
    /// the file actually changed (or was never loaded), so a separate
    /// `daily` process rebuilding the index is picked up on the next request
    /// — the portal is never stuck on the startup snapshot.
    fn current_model(&self) -> Option<Arc<IndexModel>> {
        let stamp = self.projection_stamp();
        freshen_with(&self.model, &stamp, || self.load_model_projection())
    }

    /// The cached evidence sidecar, same stamp-keyed auto-reload as the
    /// model. Legitimately absent on pre-M31 vaults; a missing file caches
    /// `None` without re-reading every request, yet reloads the instant one
    /// appears.
    fn current_evidence(&self) -> Option<Arc<EvidenceModel>> {
        let stamp = self.projection_stamp();
        freshen_with(&self.evidence, &stamp, || self.load_evidence_projection())
    }

    /// Freshness stamp for the serving projections: the NEWEST of the sqlite
    /// shadow and the JSON files — whichever store a rebuild touched last
    /// invalidates the cache, in both backends and through fallback flips.
    fn projection_stamp(&self) -> Option<SystemTime> {
        let db = ovp_index::sqlite::sqlite_path(&self.vault_root)
            .ok()
            .and_then(|p| mtime_of(&p));
        let json = mtime_of(&self.index_path()).max(mtime_of(&self.evidence_path()));
        db.max(json)
    }

    /// True when the sqlite shadow is at least as new as the JSON files —
    /// a JSON-only rebuild (portal tag curation calls `rebuild_index_now`,
    /// which does not re-shadow) must serve the NEWER JSON, never a valid
    /// but older shadow generation.
    fn sqlite_is_newest(&self) -> bool {
        let db = ovp_index::sqlite::sqlite_path(&self.vault_root)
            .ok()
            .and_then(|p| mtime_of(&p));
        let json = mtime_of(&self.index_path()).max(mtime_of(&self.evidence_path()));
        match (db, json) {
            (Some(db), Some(json)) => db >= json,
            (Some(_), None) => true,
            _ => false,
        }
    }

    /// Stage-4 loader: the sqlite read-model is the serving store (operator
    /// decision 2026-08-06 — direct switch) WHEN it is the newest
    /// generation; the JSON projection serves otherwise and remains the
    /// fallback until the observation window closes. `OVP_INDEX_BACKEND=json`
    /// forces the old path.
    fn load_model_projection(&self) -> Option<IndexModel> {
        if index_backend_is_sqlite() && self.sqlite_is_newest() {
            match ovp_index::sqlite::read_index_sqlite(&self.vault_root) {
                Ok(model) => {
                    *self.serving_backend.write().unwrap() = "sqlite";
                    *self.sqlite_error.write().unwrap() = None;
                    return Some(model);
                }
                Err(e) => {
                    eprintln!(
                        "warning: sqlite read-model unavailable ({e}); serving the JSON fallback"
                    );
                    *self.sqlite_error.write().unwrap() = Some(e);
                }
            }
        }
        *self.serving_backend.write().unwrap() = "json";
        read_index(&self.vault_root).ok()
    }

    fn load_evidence_projection(&self) -> Option<EvidenceModel> {
        if index_backend_is_sqlite() && self.sqlite_is_newest() {
            match ovp_index::sqlite::read_evidence_sqlite(&self.vault_root) {
                // Ok(None) = the shadow generation was built without an
                // evidence model — mirror the JSON absent case, no fallback.
                Ok(evidence) => return evidence,
                Err(e) => eprintln!(
                    "warning: sqlite evidence unavailable ({e}); serving the JSON fallback"
                ),
            }
        }
        read_evidence(&self.vault_root).ok()
    }

    /// Force-reload both caches from disk regardless of mtime. `/api/refresh`
    /// keeps this for scripts; with mtime auto-reload it is now optional
    /// (every accessor already freshens on its own).
    fn refresh_model(&self) {
        let stamp = self.projection_stamp();
        force_reload_with(&self.model, stamp, self.load_model_projection());
        force_reload_with(&self.evidence, stamp, self.load_evidence_projection());
        force_reload(
            &self.last_run,
            &self.last_run_path(),
            read_last_run_model(&self.vault_root).ok().flatten(),
        );
        // The crystal + bilingual caches key on mtimes too — a same-mtime
        // rewrite (the case /api/refresh exists for) must reset them as
        // well, or graph/claim/source responses stay stale after a 200.
        *self.crystal.write().unwrap() = CrystalCache::default();
        force_reload(&self.cards_zh, &self.vault_root.join(ovp_memory::bilingual::CARDS_ZH_REL), {
            ovp_memory::bilingual::CardsZhFile::load(&self.vault_root).ok()
        });
        force_reload(&self.claims_zh, &self.vault_root.join(ovp_memory::bilingual::CLAIMS_ZH_REL), {
            ovp_memory::bilingual::ClaimsZhFile::load(&self.vault_root).ok()
        });
    }

    fn console_dir(&self) -> PathBuf {
        self.vault_root.join(self.layout.console_dir())
    }

    /// Folded crystal projections, reloaded only when `ledger.jsonl`,
    /// `themes.json`, or the human patch ledger changed on disk. Same
    /// double-checked locking shape as [`freshen`]; both projections rebuild
    /// together so a caller can never pair records from one ledger
    /// generation with lineage from another.
    fn crystal_projections(&self) -> (Arc<Vec<DurableRecord>>, Arc<ClaimLineageIndex>) {
        let store = self.vault_root.join(self.layout.crystal_store_dir());
        let ledger = store.join("ledger.jsonl");
        let themes = store.join("themes.json");
        let patches = self.vault_root.join(self.layout.crystal_patches_ledger());

        let hit = |cache: &CrystalCache,
                   ledger_stamp: &Option<SystemTime>,
                   themes_stamp: &Option<SystemTime>,
                   patches_stamp: &Option<SystemTime>| {
            if cache.loaded
                && cache.ledger_stamp == *ledger_stamp
                && cache.themes_stamp == *themes_stamp
                && cache.patches_stamp == *patches_stamp
            {
                Some((cache.records.clone(), cache.lineage.clone()))
            } else {
                None
            }
        };

        let (ledger_stamp, themes_stamp, patches_stamp) =
            (mtime_of(&ledger), mtime_of(&themes), mtime_of(&patches));
        {
            let guard = self.crystal.read().unwrap();
            if let Some(pair) = hit(&guard, &ledger_stamp, &themes_stamp, &patches_stamp) {
                return pair;
            }
        }
        let mut guard = self.crystal.write().unwrap();
        // Re-stat under the write lock — the files could have changed between
        // the read guard's stat and acquiring the write lock.
        let (ledger_stamp, themes_stamp, patches_stamp) =
            (mtime_of(&ledger), mtime_of(&themes), mtime_of(&patches));
        if let Some(pair) = hit(&guard, &ledger_stamp, &themes_stamp, &patches_stamp) {
            return pair;
        }
        let records = Arc::new(readers::load_active_records(&self.vault_root, &self.layout));
        let lineage = Arc::new(readers::load_lineage_index(&self.vault_root, &self.layout));
        *guard = CrystalCache {
            loaded: true,
            ledger_stamp,
            themes_stamp,
            patches_stamp,
            records: records.clone(),
            lineage: lineage.clone(),
        };
        (records, lineage)
    }

    /// Cached `cards_zh.json`, mtime-keyed. A missing file loads as the empty
    /// default (bilingual sidecars are optional) without re-reading per
    /// request, and reloads the moment a translate run writes one.
    fn current_cards_zh(&self) -> Option<Arc<ovp_memory::bilingual::CardsZhFile>> {
        let path = self.vault_root.join(ovp_memory::bilingual::CARDS_ZH_REL);
        freshen(&self.cards_zh, &path, || {
            ovp_memory::bilingual::CardsZhFile::load(&self.vault_root).ok()
        })
    }

    /// Cached `claims_zh.json` — same shape as [`Self::current_cards_zh`].
    fn current_claims_zh(&self) -> Option<Arc<ovp_memory::bilingual::ClaimsZhFile>> {
        let path = self.vault_root.join(ovp_memory::bilingual::CLAIMS_ZH_REL);
        freshen(&self.claims_zh, &path, || {
            ovp_memory::bilingual::ClaimsZhFile::load(&self.vault_root).ok()
        })
    }
}

/// Serve a cached value, reloading only when the source file's mtime advanced
/// (or the cache was never loaded). Read-guard fast path first; on a miss,
/// take the write guard and RE-CHECK the mtime under it (double-checked
/// locking) so a burst of concurrent requests reloads once, not N times.
/// `load` re-reads+parses the file and returns `None` if absent/invalid.
fn freshen<T>(
    cache: &RwLock<Cached<T>>,
    path: &Path,
    load: impl FnOnce() -> Option<T>,
) -> Option<Arc<T>> {
    let stamp = mtime_of(path);
    freshen_with(cache, &stamp, load)
}

/// [`freshen`] against a PRE-COMPUTED stamp — for caches whose freshness
/// spans more than one file (the serving projections watch both the sqlite
/// shadow and the JSON fallback).
fn freshen_with<T>(
    cache: &RwLock<Cached<T>>,
    stamp: &Option<SystemTime>,
    load: impl FnOnce() -> Option<T>,
) -> Option<Arc<T>> {
    {
        let guard = cache.read().unwrap();
        if guard.loaded && guard.stamp == *stamp {
            return guard.data.clone();
        }
    }
    let mut guard = cache.write().unwrap();
    // Re-check under the write lock: another thread may have just reloaded.
    if guard.loaded && guard.stamp == *stamp {
        return guard.data.clone();
    }
    let data = load().map(Arc::new);
    *guard = Cached {
        loaded: true,
        stamp: *stamp,
        data: data.clone(),
    };
    data
}

/// `OVP_INDEX_BACKEND`: `sqlite` (the default — operator decision
/// 2026-08-06, direct switch) or `json` to force the legacy path.
fn index_backend_is_sqlite() -> bool {
    !std::env::var("OVP_INDEX_BACKEND").is_ok_and(|v| v == "json")
}

/// Force-store a freshly-read value with the file's current mtime, bypassing
/// the freshness check. Used by `/api/refresh`.
fn force_reload<T>(cache: &RwLock<Cached<T>>, path: &Path, data: Option<T>) {
    force_reload_with(cache, mtime_of(path), data);
}

fn force_reload_with<T>(cache: &RwLock<Cached<T>>, stamp: Option<SystemTime>, data: Option<T>) {
    *cache.write().unwrap() = Cached {
        loaded: true,
        stamp,
        data: data.map(Arc::new),
    };
}


/// One session's in-flight agent progress feed. `gen` ties the feed to the
/// worker that ACQUIRED the session lock for this turn — cleanup and writes
/// mutate the feed only while it still belongs to that worker (a newer turn
/// on the same session replaces it with its own generation).
#[derive(Default, Clone)]
struct AskProgressFeed {
    events: Vec<serde_json::Value>,
    done: bool,
    generation: u64,
    /// The engine's Started event arrived (the turn truly began). A PENDING
    /// feed (started=false) is registered at admission so a poller during
    /// client-build/lock-acquisition sees a live feed, not a stale done one.
    started: bool,
    /// High-level stage: "retrieving" | "ranking" | "synthesizing" | "completed".
    stage: Option<String>,
}

pub fn run_server(config: ServeConfig) -> Result<(), String> {
    let bind = format!("{}:{}", config.host, config.port);
    let server = Server::http(&bind).map_err(|e| format!("failed to bind {bind}: {e}"))?;

    let vault_root = config.vault_root;
    let source_work_queue =
        Arc::new(ovp_memory::source_work_queue::SourceWorkQueue::open(&vault_root));
    // Cross-process worker election: only ONE portal (desktop or CLI serve)
    // runs the LLM worker for a given vault. Others still serve the API and
    // can enqueue; jobs are claimed by the lock holder after disk reload.
    let worker_lock = ovp_intake::OsLock::acquire_named(
        &vault_root,
        ovp_memory::source_work_queue::WORKER_LOCK,
    );
    let (worker_lock, worker_here) = match worker_lock {
        Ok(lock) => {
            eprintln!(
                "source-work-queue: this process is the worker (pid {})",
                std::process::id()
            );
            (Some(lock), true)
        }
        Err(e) => {
            let owner = source_work_queue
                .worker_owner_pid()
                .map(|p| format!("pid {p}"))
                .unwrap_or_else(|| "another process".into());
            eprintln!(
                "source-work-queue: worker already running ({owner}); \
                 this portal will only enqueue/read — {e}"
            );
            (None, false)
        }
    };
    let state = Arc::new(AppState {
        vault_root,
        layout: VaultLayout::new(),
        model: RwLock::new(Cached::default()),
        evidence: RwLock::new(Cached::default()),
        crystal: RwLock::new(CrystalCache::default()),
        serving_backend: RwLock::new("unloaded"),
        sqlite_error: RwLock::new(None),
        index_rebuild: Arc::new(std::sync::Mutex::new(IndexRebuild::default())),
        cards_zh: RwLock::new(Cached::default()),
        claims_zh: RwLock::new(Cached::default()),
        last_run: RwLock::new(Cached::default()),
        viz_dir: config.viz_dir,
        ask_client: config.ask_client,
        ask_timeout: config.ask_timeout.unwrap_or_else(ask_guard_from_env),
        ask_slots: AskSlots::new(
            config
                .max_concurrent_asks
                .unwrap_or(DEFAULT_MAX_CONCURRENT_ASKS),
        ),
        live_queued: RwLock::new(LiveQueued::default()),
        tags_write_lock: std::sync::Mutex::new(()),
        publish_job: Arc::new(std::sync::Mutex::new(PublishJob::default())),
        manual_run: Arc::new(std::sync::Mutex::new(ManualRun::default())),
        ovp2_bin: config.ovp2_bin,
        acks_write_lock: std::sync::Mutex::new(()),
        projection_build_lock: std::sync::Mutex::new(()),
        ask_agent: config.ask_agent,
        ask_progress: Arc::new(std::sync::Mutex::new(HashMap::new())),
        chat_saves: Arc::new(std::sync::Mutex::new(())),
        source_work_queue,
        _source_work_worker_lock: worker_lock,
        source_work_worker_here: worker_here,
    });

    // Pre-load model
    state.refresh_model();

    // Background worker: only the elected process.
    if worker_here {
        let worker_state = Arc::clone(&state);
        std::thread::Builder::new()
            .name("source-work-queue".into())
            .spawn(move || source_work_queue_worker(worker_state))
            .ok();
    }

    eprintln!("ovp-server listening on http://{bind}");
    eprintln!("  console: http://{bind}/");
    eprintln!("  API:     http://{bind}/api/find?term=...");
    eprintln!(
        "  reload:  automatic — the portal reflects the latest completed run \
         (index.json mtime); http://{bind}/api/refresh forces it (optional)"
    );
    match &state.viz_dir {
        Some(dir) => eprintln!("  portal:  overlay from {}", dir.display()),
        None => {
            if !state.console_dir().join("app").join("index.html").exists() {
                eprintln!(
                    "  portal:  NOT DEPLOYED in this vault — pass --viz-dir \
                     <repo>/console-ui/dist to serve the SPA build \
                     (legacy console pages still served)"
                );
            }
        }
    }

    serve_loop(&server, &state);

    Ok(())
}

/// The accept loop, extracted from `run_server` so tests can drive it on an
/// ephemeral port. `POST /api/ask` is the one long-running route (it makes
/// an LLM call): the WHOLE request moves to a detached worker thread
/// (`tiny_http::Request` is Send) which reads the body, runs the pipeline
/// (with its own wall-clock guard) and responds itself — the loop continues
/// immediately, so every other request stays snappy while an ask is in
/// flight.
fn serve_loop(server: &Server, state: &Arc<AppState>) {
    let pool_tx = spawn_request_pool(state);
    for mut request in server.incoming_requests() {
        let path = request.url().to_string();
        let method = request.method().clone();
        if method == Method::Post && path.split('?').next().unwrap_or(&path) == "/api/ask" {
            // Bounded admission BEFORE any body bytes are read: a client
            // that sends headers with a nonzero Content-Length and then
            // withholds the body would otherwise pin an unbounded number
            // of reader threads despite the ask cap (codex review P2).
            // Saturation answers 429 inline — nothing spawned, nothing read.
            let slot = match admit_ask_slot(state) {
                Ok(slot) => slot,
                Err(resp) => {
                    let _ = request.respond(resp);
                    continue;
                }
            };
            let state = Arc::clone(state);
            std::thread::spawn(move || {
                let headers = AskHeaders::of(&request);
                let body = read_post_body(&mut request);
                let resp = handle_ask(&state, &headers, &body, slot);
                let _ = request.respond(resp);
            });
            continue;
        }
        // Tag mutation routes: same JSON/same-origin gate as ask BEFORE any
        // body is read, and the body read + handler run on a detached worker
        // — a client that stalls mid-body must never pin the accept loop
        // (the same slow-body failure mode /api/ask already avoids).
        if method == Method::Post {
            let p = path.split('?').next().unwrap_or(&path).to_string();
            if p == "/api/tags/decision"
                || p == "/api/publish"
                || p == "/api/schedule/run"
                || p == "/api/index/rebuild"
                || p == "/api/schedule/features"
                || p == "/api/attention/ack"
                || p == "/api/attention/retry"
                || p == "/api/providers"
                || p.starts_with("/api/providers/")
                || (p.starts_with("/api/source/") && p.ends_with("/tags"))
                || (p.starts_with("/api/source/") && p.ends_with("/translate"))
                || (p.starts_with("/api/source/") && p.ends_with("/summarize"))
                || p == "/api/source-work/queue"
                || p == "/api/source-work/queue/order"
                || (p.starts_with("/api/source-work/queue/") && p.ends_with("/cancel"))
            {
                let headers = AskHeaders::of(&request);
                if let Some(resp) = guard_json_same_origin(&headers) {
                    let _ = request.respond(resp);
                    continue;
                }
                let state = Arc::clone(state);
                std::thread::spawn(move || {
                    let body = read_post_body(&mut request);
                    let resp = dispatch(&state, Method::Post, &path, &body);
                    let _ = request.respond(resp);
                });
                continue;
            }
        }
        // Everything else — every GET and the remaining POSTs — goes to the
        // bounded worker pool. Inline dispatch on the accept loop meant ONE
        // slow handler (a cold model reload, a fulltext scan) stalled the
        // whole portal; now it stalls one worker. try_send gives backpressure:
        // a full queue answers 503 immediately instead of buffering without
        // bound.
        match pool_tx.try_send(request) {
            Ok(()) => {}
            Err(std::sync::mpsc::TrySendError::Full(request)) => {
                let body = serde_json::json!({
                    "error": "server busy — request queue full, retry shortly"
                });
                let _ = request.respond(json_response(503, &body.to_string()));
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(mut request)) => {
                // Workers only exit when the sender drops — reaching here
                // means the pool died; answer inline rather than hanging.
                let path = request.url().to_string();
                let method = request.method().clone();
                let body = if method == Method::Post {
                    read_post_body(&mut request)
                } else {
                    String::new()
                };
                let resp = dispatch(state, method, &path, &body);
                let _ = request.respond(resp);
            }
        }
    }
}

/// Worker count for the general request pool — enough that a handful of slow
/// reads cannot freeze the portal, small enough that per-thread stacks and
/// cache contention stay negligible on a desktop machine.
const GET_WORKER_THREADS: usize = 8;
/// Accept-queue depth before try_send answers 503 — bounds memory when a
/// client floods faster than workers drain.
const GET_QUEUE_DEPTH: usize = 128;

/// Spawn the bounded worker pool: N threads draining one sync channel. Each
/// worker reads the body (slow bodies pin a worker, never the accept loop)
/// and dispatches. The pool lives for the server's lifetime; the channel
/// disconnects only if the accept loop exits first.
fn spawn_request_pool(state: &Arc<AppState>) -> std::sync::mpsc::SyncSender<tiny_http::Request> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<tiny_http::Request>(GET_QUEUE_DEPTH);
    let rx = Arc::new(std::sync::Mutex::new(rx));
    for _ in 0..GET_WORKER_THREADS {
        let rx = Arc::clone(&rx);
        let state = Arc::clone(state);
        std::thread::spawn(move || {
            loop {
                let next = rx.lock().unwrap().recv();
                let Ok(mut request) = next else {
                    break;
                };
                let path = request.url().to_string();
                let method = request.method().clone();
                let body = if method == Method::Post {
                    read_post_body(&mut request)
                } else {
                    String::new()
                };
                let resp = dispatch(&state, method, &path, &body);
                let _ = request.respond(resp);
            }
        });
    }
    tx
}

/// Read a POST body up to one byte past [`MAX_POST_BODY_BYTES`] — the
/// handler rejects oversize bodies with a 400 instead of parsing a silent
/// truncation. Read/encoding errors yield an unparseable body (→ 400 too).
fn read_post_body(request: &mut tiny_http::Request) -> String {
    use std::io::Read;
    let mut body = String::new();
    let limit = (MAX_POST_BODY_BYTES + 1) as u64;
    let _ = request.as_reader().take(limit).read_to_string(&mut body);
    body
}

/// Route one request. Extracted from the accept loop so routing is unit
/// testable. Matching runs on the path WITHOUT the query string (so exact
/// routes like `/api/model?x=1` still hit their handler); handlers get the
/// full url and parse their own params. `body` is only populated for POST.
/// `POST /api/ask` never reaches here — `serve_loop` hands it to a detached
/// worker before dispatch so the accept loop can't block on an LLM call.
/// Anything under `/api/` that matches no route is a JSON 404 — it must
/// never fall through to the SPA shell.
fn dispatch(
    state: &AppState,
    method: Method,
    url: &str,
    // POST bodies are consumed pre-dispatch today (ask is the only POST
    // route); the parameter stays so a future body-taking route slots in.
    body: &str,
) -> Response<std::io::Cursor<Vec<u8>>> {
    let path = url.split('?').next().unwrap_or(url);
    match (method, path) {
        (Method::Get, "/api/refresh") => {
            state.refresh_model();
            json_response(200, r#"{"ok":true}"#)
        }
        (Method::Get, "/api/tags") => handle_tags_api(state),
        (Method::Get, "/api/publish/status") => handle_publish_status(state),
        (Method::Post, "/api/publish") => handle_publish_start(state),
        (Method::Get, "/api/schedule/run/status") => handle_run_status(state),
        (Method::Get, "/api/index/rebuild/status") => handle_index_rebuild_status(state),
        (Method::Post, "/api/index/rebuild") => handle_index_rebuild_start(state),
        (Method::Get, "/api/schedule") => handle_schedule(state),
        (Method::Post, "/api/schedule/features") => handle_schedule_features(state, body),
        (Method::Get, p) if p.starts_with("/api/ask/progress") => {
            handle_ask_progress(state, url)
        }
        // Agent-mode discovery MUST work index-free (the agent path itself
        // does): /api/model 503s on an unindexed vault, so the SPA reads
        // this instead before minting a session id and polling. Carries the
        // server's version identity — the first question when anything looks
        // stale is "which build am I talking to?".
        (Method::Get, "/api/ask/status") => json_response(
            200,
            &serde_json::json!({
                "agent": state.ask_agent,
                "version": server_version(),
            })
            .to_string(),
        ),
        (Method::Get, p) if p.starts_with("/api/ask/session/") => {
            handle_ask_session(state, p)
        }
        (Method::Post, "/api/schedule/run") => handle_run_start(state, body),
        (Method::Post, "/api/attention/ack") => handle_attention_ack(state, body),
        (Method::Post, "/api/attention/retry") => handle_attention_retry(state, body),
        (Method::Get, "/api/providers") => handle_providers_get(state),
        (Method::Post, "/api/providers") => handle_providers_set(state, body),
        (Method::Post, "/api/providers/profiles") => handle_profile_save(state, body),
        (Method::Post, "/api/providers/profiles/activate") => handle_profile_activate(state, body),
        (Method::Post, "/api/providers/profiles/delete") => handle_profile_delete(state, body),
        (Method::Post, "/api/tags/decision") => handle_tag_decision(state, body),
        (Method::Get, "/api/entities") => handle_entities_api(state),
        (Method::Get, p) if p.starts_with("/api/entity/") => handle_entity_api(state, url),
        (Method::Post, p) if p.starts_with("/api/source/") && p.ends_with("/tags") => {
            handle_source_tags_post(state, p, body)
        }
        (Method::Post, p) if p.starts_with("/api/source/") && p.ends_with("/translate") => {
            handle_source_translate(state, p, body)
        }
        (Method::Post, p) if p.starts_with("/api/source/") && p.ends_with("/summarize") => {
            handle_source_summarize(state, p, body)
        }
        (Method::Get, p) if p.starts_with("/api/source/") && p.ends_with("/work") => {
            handle_source_work_get(state, p)
        }
        (Method::Get, "/api/chats") => handle_chats_list(state),
        (Method::Get, p) if p.starts_with("/api/chats/") => handle_chat_detail(state, p),
        (Method::Get, "/api/source-work/queue") => handle_source_work_queue_get(state),
        (Method::Post, "/api/source-work/queue") => handle_source_work_queue_enqueue(state, body),
        (Method::Put, "/api/source-work/queue/order") => {
            handle_source_work_queue_reorder(state, body)
        }
        (Method::Post, p) if p.starts_with("/api/source-work/queue/") && p.ends_with("/cancel") => {
            handle_source_work_queue_cancel(state, p)
        }
        (Method::Delete, p) if p.starts_with("/api/source-work/queue/") => {
            handle_source_work_queue_delete(state, p)
        }
        (Method::Get, p) if p.starts_with("/api/find") => handle_find(state, url),
        (Method::Get, p) if p.starts_with("/api/search") => handle_search(state, url),
        (Method::Get, "/api/model") => handle_model(state),
        (Method::Get, p) if p.starts_with("/api/graph") => handle_graph(state, url),
        (Method::Get, "/api/flow") => handle_flow(state),
        (Method::Get, "/api/settings") => handle_settings(state),
        (Method::Get, "/api/portal-summary") => handle_portal_summary(state),
        (Method::Get, "/api/themes") => handle_themes(state),
        (Method::Get, "/api/theme-pages") => handle_theme_pages(state),
        (Method::Get, "/api/terrain") => handle_terrain(state),
        (Method::Get, p) if p.starts_with("/api/claim/") => handle_claim(state, url),
        (Method::Get, p) if p.starts_with("/api/source/") => handle_source_api(state, url),
        (Method::Get, p) if p.starts_with("/api/file/") => handle_vault_file(state, url),
        (Method::Get, p) if p == "/api" || p.starts_with("/api/") => {
            json_response(404, r#"{"error":"unknown api route"}"#)
        }
        (Method::Get, _) => serve_static(state, url),
        // HEAD for static assets — some WebViews probe modules with HEAD
        // before GET; answering 405 can leave the portal blank.
        (Method::Head, path) if !path.starts_with("/api/") => {
            let resp = serve_static(state, url);
            // tiny_http doesn't strip body on HEAD; drop payload so clients
            // that only read headers stay happy.
            let headers: Vec<_> = resp.headers().to_vec();
            let status = resp.status_code();
            let mut out = Response::from_data(Vec::<u8>::new()).with_status_code(status);
            for h in headers {
                out.add_header(h);
            }
            out
        }
        _ => text_response(405, "Method Not Allowed"),
    }
}

/// `GET /api/tags` — the curation surface's one read: the canonical
/// vocabulary with per-tag user/inferred counts, the banned list, and the
/// still-undecided merge proposals (`proposals.json` minus pairs the alias
/// table already resolves).
fn handle_tags_api(state: &AppState) -> Response<std::io::Cursor<Vec<u8>>> {
    let model = match state.current_model() {
        Some(m) => m,
        None => return json_response(503, r#"{"error":"index not available"}"#),
    };
    let vocabulary =
        ovp_domain::tags::TagVocabulary::load(&state.vault_root).unwrap_or_default();
    let mut counts: std::collections::BTreeMap<&str, (usize, usize, usize)> =
        std::collections::BTreeMap::new();
    // Seed from the vocabulary so zero-count community/llm entries still
    // appear (browser completeness + Source Detail autocomplete).
    for (name, _) in vocabulary.iter() {
        counts.entry(name).or_default();
    }
    for s in &model.sources {
        for t in &s.tags {
            counts.entry(t.as_str()).or_default().0 += 1;
        }
        for t in &s.tags_inferred {
            counts.entry(t.as_str()).or_default().1 += 1;
        }
        for t in &s.tags_implied {
            counts.entry(t.as_str()).or_default().2 += 1;
        }
    }
    let origins: std::collections::BTreeMap<&str, &str> = vocabulary
        .iter()
        .map(|(name, origin)| {
            (
                name,
                match origin {
                    ovp_domain::tags::TagOrigin::User => "user",
                    ovp_domain::tags::TagOrigin::Community => "community",
                    ovp_domain::tags::TagOrigin::Llm => "llm",
                },
            )
        })
        .collect();
    let tags: Vec<serde_json::Value> = counts
        .iter()
        .map(|(tag, (user, inferred, implied))| {
            serde_json::json!({
                "tag": tag,
                "user": user,
                "inferred": inferred,
                "implied": implied,
                "origin": origins.get(tag),
            })
        })
        .collect();
    // Proposals still awaiting a decision: drop pairs the (operator +
    // decisions) alias table already merges AND pairs rejected in the UI —
    // proposals.json only refreshes on the next tags-suggest run, so both
    // decision kinds must retire cards here, immediately.
    let aliases = ovp_domain::tags::TagAliases::load(&state.vault_root).unwrap_or_default();
    let decisions = ovp_domain::tags::TagDecisions::load(&state.vault_root).unwrap_or_default();
    let proposals: Vec<serde_json::Value> = std::fs::read_to_string(
        state
            .vault_root
            .join(state.layout.tags_proposals_json_file()),
    )
    .ok()
    .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
    .and_then(|v| v.get("proposals").cloned())
    .and_then(|v| v.as_array().cloned())
    .unwrap_or_default()
    .into_iter()
    .filter(|p| {
        let alias = p.get("alias").and_then(|v| v.as_str()).unwrap_or("");
        let canonical = p.get("canonical").and_then(|v| v.as_str()).unwrap_or("");
        !alias.is_empty()
            && aliases.resolve(alias) == alias
            && aliases.resolve(canonical) == canonical
            && !decisions.is_ignored(alias, canonical)
    })
    .collect();
    // Implication proposals awaiting a decision: drop ones already implied
    // (operator + UI table) or UI-rejected — same immediate-retire rule.
    let impl_proposals: Vec<serde_json::Value> = std::fs::read_to_string(
        state
            .vault_root
            .join(state.layout.tags_proposals_json_file()),
    )
    .ok()
    .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
    .and_then(|v| v.get("implications").cloned())
    .and_then(|v| v.as_array().cloned())
    .unwrap_or_default()
    .into_iter()
    .filter(|p| {
        let specific = p.get("specific").and_then(|v| v.as_str()).unwrap_or("");
        let generic = p.get("generic").and_then(|v| v.as_str()).unwrap_or("");
        !specific.is_empty()
            && !aliases.implied_generics(specific).contains(generic)
            && !decisions.is_ignored(specific, generic)
    })
    .collect();
    // The accepted implication edges (specific → generics) for the two-level
    // facet rollup.
    let implications = serde_json::to_value(
        aliases
            .implications()
            .iter()
            .map(|(s, generics)| (s.clone(), generics.iter().cloned().collect::<Vec<_>>()))
            .collect::<std::collections::BTreeMap<_, _>>(),
    )
    .unwrap_or_default();
    let banned: Vec<&str> = vocabulary.banned().collect();
    let body = serde_json::json!({
        "tags": tags,
        "banned": banned,
        "proposals": proposals,
        "implication_proposals": impl_proposals,
        "implications": implications,
    })
    .to_string();
    json_stamped(200, &body, Some(&model))
}

/// `POST /api/tags/decision` `{action: "accept"|"reject", alias, canonical}`
/// — record a curation decision in the MACHINE-owned decisions.toml (the
/// operator's aliases.toml is never rewritten), then rebuild the projection
/// so the merge takes effect immediately.
fn handle_tag_decision(state: &AppState, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let parsed: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return json_response(400, r#"{"error":"invalid JSON body"}"#),
    };
    let action = parsed.get("action").and_then(|v| v.as_str()).unwrap_or("");
    // Merge decisions carry alias/canonical; implication decisions carry
    // specific/generic. `reject` accepts either pair.
    let alias = parsed
        .get("alias")
        .or_else(|| parsed.get("specific"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let canonical = parsed
        .get("canonical")
        .or_else(|| parsed.get("generic"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if alias.is_empty() || canonical.is_empty() {
        return json_response(400, r#"{"error":"both tags of the pair are required"}"#);
    }
    let _write = state
        .tags_write_lock
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let mut decisions = match ovp_domain::tags::TagDecisions::load(&state.vault_root) {
        Ok(d) => d,
        Err(e) => return json_response(500, &format!(r#"{{"error":{}}}"#, json_str(&e))),
    };
    let result = match action {
        "accept" => decisions.accept(alias, canonical),
        "accept_implication" => decisions.accept_implication(alias, canonical),
        "reject" => decisions.reject(alias, canonical),
        _ => {
            return json_response(
                400,
                r#"{"error":"action must be accept, accept_implication, or reject"}"#,
            );
        }
    };
    if let Err(e) = result {
        return json_response(400, &format!(r#"{{"error":{}}}"#, json_str(&e)));
    }
    if let Err(e) = decisions.save(&state.vault_root) {
        return json_response(500, &format!(r#"{{"error":{}}}"#, json_str(&e)));
    }
    // An accept can be silently un-absorbed when it conflicts with the
    // operator's aliases.toml (e.g. `alias` is already an operator canonical):
    // the merged table then still resolves `alias` to itself. Detect that,
    // roll the decision back, and report a conflict instead of a false success
    // that leaves the proposal card stuck.
    if action == "accept" {
        let na = ovp_domain::tags::normalize_tag(alias).unwrap_or_default();
        let merged = ovp_domain::tags::TagAliases::load(&state.vault_root).unwrap_or_default();
        if na.is_empty() || merged.resolve(&na) == na {
            let mut d = ovp_domain::tags::TagDecisions::load(&state.vault_root).unwrap_or_default();
            d.remove_alias(alias);
            let _ = d.save(&state.vault_root);
            return json_response(
                409,
                &format!(
                    r#"{{"error":{}}}"#,
                    json_str(&format!(
                        "cannot merge #{alias} → #{canonical}: it conflicts with an existing \
                         rule in aliases.toml — edit that file directly"
                    ))
                ),
            );
        }
    }
    // Same class for implication accepts: absorb can silently discard the
    // edge (self-loop after alias resolution, or the generic is dropped /
    // boilerplate) — detect the no-op, roll the decision back, and 409
    // instead of a false success that leaves the proposal card stuck
    // (CodeRabbit on PR #347).
    if action == "accept_implication" {
        let ns = ovp_domain::tags::normalize_tag(alias).unwrap_or_default();
        let ng = ovp_domain::tags::normalize_tag(canonical).unwrap_or_default();
        let merged = ovp_domain::tags::TagAliases::load(&state.vault_root).unwrap_or_default();
        let s = merged.resolve(&ns).to_string();
        let g = merged.resolve(&ng).to_string();
        let effective =
            !ns.is_empty() && !ng.is_empty() && merged.implied_generics(&s).contains(&g);
        if !effective {
            let mut d = ovp_domain::tags::TagDecisions::load(&state.vault_root).unwrap_or_default();
            d.remove_implication(alias, canonical);
            let _ = d.save(&state.vault_root);
            return json_response(
                409,
                &format!(
                    r#"{{"error":{}}}"#,
                    json_str(&format!(
                        "implication #{alias} ⇒ #{canonical} cannot take effect (self-loop after \
                         alias resolution, or the generic is dropped/boilerplate)"
                    ))
                ),
            );
        }
    }
    match rebuild_index_now(state) {
        Ok(_) => json_response(200, r#"{"ok":true,"changed":true}"#),
        Err(e) => json_response(500, &format!(r#"{{"error":{}}}"#, json_str(&e))),
    }
}

/// `POST /api/source/:sha/tags` `{tags: ["..."]}` — the ONE sanctioned
/// product write to a source file: an explicit per-source user action
/// (accepting an inferred tag / adding a tag) inserts into that note's
/// frontmatter, identical in kind to an Obsidian edit. Everything else about
/// tags stays projection-only.
fn handle_source_tags_post(
    state: &AppState,
    path: &str,
    body: &str,
) -> Response<std::io::Cursor<Vec<u8>>> {
    let sha = path
        .trim_start_matches("/api/source/")
        .trim_end_matches("/tags")
        .trim_matches('/');
    let parsed: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return json_response(400, r#"{"error":"invalid JSON body"}"#),
    };
    let tags: Vec<String> = parsed
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|t| t.as_str())
                .filter_map(ovp_domain::tags::normalize_tag)
                .collect()
        })
        .unwrap_or_default();
    if tags.is_empty() {
        return json_response(400, r#"{"error":"tags must be a non-empty string array"}"#);
    }
    let _write = state
        .tags_write_lock
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let Some(model) = state.current_model() else {
        return json_response(503, r#"{"error":"index not available"}"#);
    };
    let Some(rel) = model
        .sources
        .iter()
        .find(|s| s.sha256 == sha)
        .and_then(|s| s.rel_path.clone())
    else {
        return json_response(404, r#"{"error":"unknown source or no file path"}"#);
    };
    // Same traversal guard as the read path: a poisoned index must never
    // direct a WRITE outside the vault.
    if !ovp_api_projection::is_plain_relative(&rel) {
        return json_response(400, r#"{"error":"source path rejected"}"#);
    }
    // Same lifecycle-move fallback as the read path: a processed source's
    // recorded raw-inbox path may have moved to 03-Processed.
    let recorded = state.vault_root.join(&rel);
    let note_path = if recorded.is_file() {
        recorded
    } else if let Some(moved) = ovp_api_projection::readers::lifecycle_moved_path(
        &state.vault_root,
        &state.layout,
        &rel,
        Some(sha),
    ) {
        moved
    } else {
        // Recorded path gone and no lifecycle candidate: a stale row, not a
        // server fault — 404, never a 500 from the read below.
        return json_response(404, r#"{"error":"source file not found"}"#);
    };
    let text = match std::fs::read_to_string(&note_path) {
        Ok(t) => t,
        Err(e) => {
            return json_response(
                500,
                &format!(
                    r#"{{"error":{}}}"#,
                    json_str(&format!("reading {rel}: {e}"))
                ),
            );
        }
    };
    match ovp_domain::tags::add_tags_to_frontmatter(&text, &tags) {
        Ok(Some(updated)) => {
            // Atomic replace with a unique temp sibling: canonical USER data,
            // not rebuildable — a crash mid-write must never truncate the note.
            if let Err(e) = ovp_domain::tags::write_atomic(&note_path, &updated) {
                return json_response(
                    500,
                    &format!(
                        r#"{{"error":{}}}"#,
                        json_str(&format!("writing {rel}: {e}"))
                    ),
                );
            }
            // Editing a QUEUED note changes its content hash → the rebuilt
            // index keys it under a NEW sha. Report the row now living at
            // this rel_path so the client can re-route instead of 404ing.
            match rebuild_index_now(state) {
                Ok(rebuilt) => {
                    let new_sha = rebuilt
                        .sources
                        .iter()
                        .find(|s| s.rel_path.as_deref() == Some(rel.as_str()))
                        .map(|s| s.sha256.clone())
                        .unwrap_or_else(|| sha.to_string());
                    json_response(
                        200,
                        &format!(
                            r#"{{"ok":true,"changed":true,"sha":{}}}"#,
                            json_str(&new_sha)
                        ),
                    )
                }
                Err(e) => json_response(500, &format!(r#"{{"error":{}}}"#, json_str(&e))),
            }
        }
        Ok(None) => json_response(200, r#"{"ok":true,"changed":false}"#),
        Err(e) => json_response(400, &format!(r#"{{"error":{}}}"#, json_str(&e))),
    }
}

/// Rebuild the read model (the tag changes live in files the projection
/// derives from), persist it, refresh the served snapshot, and return it.
/// Synchronous — vault-scale rebuilds are ~2s and curation is a
/// one-operator surface.
fn rebuild_index_now(state: &AppState) -> Result<ovp_index::IndexModel, String> {
    // Across the ledger read and the index write. Retry drops `acks_write_lock`
    // before calling; tag handlers already hold `tags_write_lock` and this
    // function does not take it back, so the two locks cannot cycle.
    let _build = state.projection_build_lock.lock().unwrap_or_else(|e| e.into_inner());
    let built_at = ovp_index::now_rfc3339();
    let date = built_at.get(..10).unwrap_or("1970-01-01").to_string();
    let model = ovp_index::build_index_at(&state.vault_root, &date, Some("tags-ui"), &built_at)?;
    ovp_index::write_index(&state.vault_root, &model)?;
    state.refresh_model();
    Ok(model)
}

/// A string as a JSON string literal (error payloads).
fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"error\"".into())
}

fn handle_find(state: &AppState, url: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let model = match state.current_model() {
        Some(m) => m,
        None => return json_response(503, r#"{"error":"index not available"}"#),
    };

    let params = parse_query_string(url);
    // Alias-resolve the tag param the same way `ovp2 find` does; a broken
    // alias table degrades to normalize-only (a read endpoint should answer,
    // not 500 — `ovp2 index` is where table breakage fails loud).
    let tag = params.get("tag").map(|raw| {
        let aliases = ovp_domain::tags::TagAliases::load(&state.vault_root).unwrap_or_default();
        aliases.resolve_raw(raw).unwrap_or_else(|| raw.clone())
    });
    let query = Query {
        kind: params.get("kind").and_then(|k| match k.as_str() {
            "sources" => Some(QueryKind::Sources),
            "packs" => Some(QueryKind::Packs),
            "claims" => Some(QueryKind::Claims),
            "runs" => Some(QueryKind::Runs),
            "tags" => Some(QueryKind::Tags),
            "entities" => Some(QueryKind::Entities),
            _ => None,
        }),
        status: params.get("status").cloned(),
        date: params.get("date").cloned(),
        term: params.get("term").cloned(),
        tag,
        entity: params.get("entity").cloned(),
        ..Default::default()
    };

    let body = bodies::find_body(&model, &query).to_string();
    json_stamped(200, &body, Some(&model))
}

fn handle_search(state: &AppState, url: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let params = parse_query_string(url);
    let term = params.get("q").or_else(|| params.get("term")).cloned();

    // Graph search mode: return a hit-flagged subgraph instead of text hits
    // (the ≤40-node tight-layout scenario in the console).
    if params.get("subgraph").map(String::as_str) == Some("1") {
        let Some(term) = term.filter(|t| !t.trim().is_empty()) else {
            return json_response(400, r#"{"error":"subgraph search requires q"}"#);
        };
        // One model read for the whole handler: the subgraph is joined against
        // the ledger records AND the index, so both halves must reflect the
        // same freshness — the stamp pairs them.
        let model = state.current_model();
        let records = load_active_records(state);
        let resp = graph::search_subgraph(&records, model.as_deref(), term.trim());
        let body = serde_json::to_string(&resp).unwrap_or_else(|_| "{}".into());
        return json_stamped(200, &body, model.as_deref());
    }

    let model = match state.current_model() {
        Some(m) => m,
        None => return json_response(503, r#"{"error":"index not available"}"#),
    };
    let query = Query {
        kind: None,
        status: None,
        date: None,
        term: term.clone(),
        tag: None,
        entity: None,
        ..Default::default()
    };
    let mut hits = bodies::find_body(&model, &query)
        .as_array()
        .cloned()
        .unwrap_or_default();
    // Full-text fallback over source BODIES: the metadata query above only
    // matches title/url/path, so a remembered phrase from inside an article
    // found nothing (operator report). Reuses the agent's bounded scanner
    // (ranked + snippeted); metadata hits win on duplicates, additions
    // capped at 20. Skipped for short/noisy ASCII terms and when metadata
    // already filled the list (omnibox is satisfied without a 48 MiB scan).
    if let Some(term) = term.as_deref().map(str::trim).filter(|t| !t.is_empty())
        && fulltext_term_worth_scanning(term)
        && hits.len() < FULLTEXT_SKIP_WHEN_METADATA_HITS
    {
        let mut seen: std::collections::HashSet<String> = hits
            .iter()
            .filter_map(|h| {
                h.get("id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            })
            .collect();
        let ft =
            ovp_memory::vault_tools::portal_fulltext_search(&state.vault_root, &model, term, 20);
        if let Some(body_hits) = ft.get("hits").and_then(serde_json::Value::as_array) {
            for h in body_hits {
                let Some(sha) = h.get("source_id").and_then(serde_json::Value::as_str) else {
                    continue;
                };
                if !seen.insert(sha.to_string()) {
                    continue;
                }
                let source = model.sources.iter().find(|s| s.sha256 == sha);
                let title = h
                    .get("title")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("(untitled)");
                let snippet = h
                    .get("snippet")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let status = source
                    .map(|s| ovp_index::query::source_status_str(s.status))
                    .unwrap_or("source");
                let line = if snippet.is_empty() {
                    title.to_string()
                } else {
                    format!("{title} — “{snippet}”")
                };
                hits.push(serde_json::json!({
                    "kind": "source",
                    "status": status,
                    "line": line,
                    "path": source.and_then(|s| s.rel_path.clone()),
                    "id": sha,
                }));
            }
        }
    }
    let body = serde_json::Value::Array(hits).to_string();
    json_stamped(200, &body, Some(&model))
}

/// `GET /api/portal-summary` (INV-1885) — computed per request from the
/// served model + the live ledger projection, the same pair `/api/themes`
/// reads, so the knowledge wall's counts track crystallize / review / patch
/// writes immediately instead of waiting for the next `index` or daily run.
/// 404 when no index exists (the portal then falls back to `/api/themes`).
fn handle_portal_summary(state: &AppState) -> Response<std::io::Cursor<Vec<u8>>> {
    let Some(model) = state.current_model() else {
        return json_response(404, r#"{"error":"no index — run `ovp2 index`"}"#);
    };
    let records = load_active_records(state);
    let summary = ovp_index::portal_summary_from_parts(&model, &records);
    match serde_json::to_string(&summary) {
        Ok(body) => json_stamped(200, &body, Some(&model)),
        Err(e) => json_response(500, &format!(r#"{{"error":"serializing portal summary: {e}"}}"#)),
    }
}

fn handle_themes(state: &AppState) -> Response<std::io::Cursor<Vec<u8>>> {
    // Read the model ONCE up front so the theme counts (from the live ledger)
    // ship with the projection stamp they were paired against — the client can
    // see both halves came from the same freshness.
    let model = state.current_model();
    let records = load_active_records(state);
    let body = bodies::themes_body(&records).to_string();
    json_stamped(200, &body, model.as_deref())
}

/// `POST /api/publish` — kick off ONE background publish run using
/// `.ovp/publish.toml` (the portal/desktop button never passes flags; an
/// unconfigured vault gets a 400 naming the file). 202 on start, 409 while a
/// prior run is still going; progress/result via `GET /api/publish/status`.
/// Vault consistency is the RunLock's job inside the run — this slot only
/// keeps the portal honest about concurrency.
fn handle_publish_start(state: &AppState) -> Response<std::io::Cursor<Vec<u8>>> {
    let resolved = match ovp_publish::run::resolve_publish(
        &state.vault_root,
        &ovp_publish::run::RunOverrides::default(),
    ) {
        Ok(r) => r,
        Err(e) => {
            let body = serde_json::json!({ "error": e, "code": "publish_not_configured" });
            return json_response(400, &body.to_string());
        }
    };
    {
        // A poisoned lock (a prior panic while holding it) must not brick the
        // endpoint for the server's lifetime — recover the inner state.
        let mut job = state.publish_job.lock().unwrap_or_else(|e| e.into_inner());
        if job.running {
            return json_response(
                409,
                r#"{"error":"publish already running","code":"publish_running"}"#,
            );
        }
        job.running = true;
    }
    let vault_root = state.vault_root.clone();
    let job = Arc::clone(&state.publish_job);
    std::thread::spawn(move || {
        let date = ovp_index::now_rfc3339()[..10].to_string();
        // catch_unwind: a panic anywhere inside the publish must still clear
        // `running` and surface as a failed outcome — otherwise the slot
        // wedges at running=true until restart (review finding).
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ovp_publish::run::run_publish(&vault_root, &date, &resolved, false, false)
        }))
        .unwrap_or_else(|panic| {
            let msg = panic
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "publish panicked".to_string());
            Err(format!("publish panicked: {msg}"))
        });
        let outcome = match result {
            Ok(summary) => {
                let mut v = serde_json::to_value(&summary).unwrap_or_default();
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("ok".into(), serde_json::Value::Bool(true));
                    obj.insert("finished_at".into(), ovp_index::now_rfc3339().into());
                }
                v
            }
            Err(e) => serde_json::json!({
                "ok": false,
                "error": e,
                "finished_at": ovp_index::now_rfc3339(),
            }),
        };
        let mut job = job.lock().unwrap_or_else(|e| e.into_inner());
        job.running = false;
        job.last = Some(outcome);
    });
    json_response(202, r#"{"started":true}"#)
}

/// `GET /api/publish/status` — `{running, configured, last}` for the portal's
/// publish card.
fn handle_publish_status(state: &AppState) -> Response<std::io::Cursor<Vec<u8>>> {
    let configured = ovp_publish::run::resolve_publish(
        &state.vault_root,
        &ovp_publish::run::RunOverrides::default(),
    )
    .is_ok();
    let job = state.publish_job.lock().unwrap_or_else(|e| e.into_inner());
    let body = serde_json::json!({
        "running": job.running,
        "configured": configured,
        "last": job.last,
    });
    json_response(200, &body.to_string())
}

// ---------------------------------------------------------------------------
// Manual pipeline run (`POST /api/schedule/run`) — the portal's "run today's
// job now". Triple protection: this slot rejects double-clicks (409), a LIVE
// heartbeat run rejects overlap with the automatic schedule (409), and the
// scheduler dispatch lock + vault RunLock in the child guard cross-process
// races underneath. The child is `ovp2 schedule run-now`, which records
// schedule-state so the automatic tick will NOT re-run the same occurrence.
// ---------------------------------------------------------------------------

/// Jobs the portal may trigger — the registry's built-ins.
const MANUAL_RUN_JOBS: &[&str] = &["daily", "crystallize"];

/// A missing or older shadow skips the SQLite loader entirely. Probe the
/// actual Ask search surfaces independently, including on a model cache hit.
fn search_index_issue(root: &Path, model: &IndexModel) -> Option<&'static str> {
    use ovp_index::sqlite::{FtsSurface, ShadowReader, sqlite_path};
    let Ok(path) = sqlite_path(root) else { return Some("unreadable") };
    if matches!(path.try_exists(), Ok(false)) {
        return Some("missing");
    }
    let Ok(reader) = ShadowReader::open(root) else { return Some("unreadable") };
    let Ok((built_at, run_id)) = reader.generation() else { return Some("unreadable") };
    if built_at != model.built_at.as_deref().unwrap_or_default()
        || run_id != model.run_id.as_deref().unwrap_or_default()
    {
        return Some("stale");
    }
    // Use a deliberately rare term so the probe doesn't rank common words.
    for surface in [FtsSurface::Sources, FtsSurface::Claims, FtsSurface::Cards, FtsSurface::Units] {
        if reader.fts_search(surface, "ovpindexhealthprobe", 1).is_err() {
            return Some("unreadable");
        }
    }
    None
}

fn verify_index_repair(root: &Path) -> Result<(), String> {
    // The CLI can succeed on JSON alone, logging a warning on shadow failure.
    let model = read_index(root)?;
    if let Some(issue) = search_index_issue(root, &model) {
        return Err(format!("SQLite FTS: {issue}"));
    }
    // Two builds can share second-resolution generation stamps. Only on
    // explicit repair, compare the complete projections as --verify-sqlite
    // does, including the evidence that backs cards and units.
    let evidence = read_evidence(root)?;
    ovp_index::sqlite::verify_shadow(root, &model, Some(&evidence))?;
    Ok(())
}

fn handle_index_rebuild_status(state: &AppState) -> Response<std::io::Cursor<Vec<u8>>> {
    let rebuild = state.index_rebuild.lock().unwrap_or_else(|e| e.into_inner());
    let body = serde_json::json!({"running": rebuild.running, "last": rebuild.last});
    json_response(200, &body.to_string())
}

/// The sqlite REPAIR flow: rebuild every projection (JSON + shadow, with the
/// whole-model parity gate) by running `ovp2 index` as a child — the same
/// battle-tested path daily uses, never a second in-process implementation.
/// The shadow's verify-then-promote contract means a failed rebuild leaves
/// last-good untouched; success is picked up by the mtime stamps on the next
/// request, no cache poke needed.
fn handle_index_rebuild_start(state: &AppState) -> Response<std::io::Cursor<Vec<u8>>> {
    if state.current_last_run().is_some_and(|run| run.status == "running") {
        return json_response(409, r#"{"error":"a pipeline run is already in progress","code":"run_in_progress"}"#);
    }
    {
        let mut slot = state.index_rebuild.lock().unwrap_or_else(|e| e.into_inner());
        if slot.running {
            return json_response(
                409,
                r#"{"error":"an index rebuild is already in progress","code":"rebuild_running"}"#,
            );
        }
        slot.running = true;
    }
    let bin = state
        .ovp2_bin
        .clone()
        .or_else(|| std::env::current_exe().ok());
    let Some(bin) = bin else {
        let mut slot = state.index_rebuild.lock().unwrap_or_else(|e| e.into_inner());
        slot.running = false;
        return json_response(500, r#"{"error":"cannot resolve the ovp2 binary"}"#);
    };
    let vault_root = state.vault_root.clone();
    let slot = Arc::clone(&state.index_rebuild);
    std::thread::spawn(move || {
        let out = std::process::Command::new(&bin)
            .args(["index", "--vault-root", &vault_root.display().to_string()])
            .output();
        let last = match out {
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let tail: String = stderr
                    .lines()
                    .rev()
                    .take(5)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("\n");
                let verification_error = if out.status.success() {
                    verify_index_repair(&vault_root).err()
                } else {
                    None
                };
                serde_json::json!({
                    "ok": out.status.success() && verification_error.is_none(),
                    "error": verification_error,
                    "exit": out.status.code(),
                    "stderr_tail": tail,
                })
            }
            Err(e) => serde_json::json!({"ok": false, "error": format!("spawn: {e}")}),
        };
        let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
        slot.running = false;
        slot.last = Some(last);
    });
    json_response(202, r#"{"started":true}"#)
}

fn handle_run_start(state: &AppState, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let job = if body.trim().is_empty() {
        "daily".to_string()
    } else {
        match serde_json::from_str::<serde_json::Value>(body) {
            Ok(v) => v
                .get("job")
                .and_then(|j| j.as_str())
                .unwrap_or("daily")
                .to_string(),
            Err(_) => return json_response(400, r#"{"error":"body must be JSON"}"#),
        }
    };
    if !MANUAL_RUN_JOBS.contains(&job.as_str()) {
        let body = serde_json::json!({
            "error": format!("unknown job `{job}` — expected one of {MANUAL_RUN_JOBS:?}"),
            "code": "unknown_job",
        });
        return json_response(400, &body.to_string());
    }
    // Overlap guard 1: a run the SCHEDULER (or a previous click) already has
    // in flight, as seen by the live heartbeat.
    if let Some(lr) = state.current_last_run()
        && lr.status == "running"
    {
        return json_response(
            409,
            r#"{"error":"a pipeline run is already in progress","code":"run_in_progress"}"#,
        );
    }
    // Overlap guard 2: this endpoint's own slot (double-click protection).
    {
        let mut slot = state.manual_run.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(running) = &slot.running {
            let body = serde_json::json!({
                "error": format!("manual run `{running}` is already in progress"),
                "code": "manual_run_running",
            });
            return json_response(409, &body.to_string());
        }
        slot.running = Some(job.clone());
    }
    let bin = state
        .ovp2_bin
        .clone()
        .or_else(|| std::env::current_exe().ok());
    let Some(bin) = bin else {
        let mut slot = state.manual_run.lock().unwrap_or_else(|e| e.into_inner());
        slot.running = None;
        return json_response(500, r#"{"error":"cannot resolve the ovp2 binary"}"#);
    };
    let vault_root = state.vault_root.clone();
    let slot = Arc::clone(&state.manual_run);
    let job_id = job.clone();
    std::thread::spawn(move || {
        let mut cmd = std::process::Command::new(&bin);
        // This server runs IN-PROCESS inside the desktop GUI, so a console
        // subsystem child would flash a black window over the operator's screen
        // on every "Run now" click.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        cmd.args([
            "schedule",
            "run-now",
            "--vault-root",
            &vault_root.display().to_string(),
            // `<ID>` is a POSITIONAL arg on `schedule run-now`, not a `--id`
            // flag — passing `--id` makes clap reject it. Keep this in sync with
            // the CLI definition (see the run_now_args parse test in ovp-cli).
            &job_id,
            // Atomic with the dispatch lock in the child: skip when the job
            // (auto tick or another trigger) already ran moments ago — closes
            // the check-then-spawn window (codex P2).
            "--unless-ran-within-secs",
            "120",
        ]);
        // The child must re-derive provider values from the FILES, not
        // inherit this server's startup env (env wins over providers.toml in
        // the child, so stale inherited values would shadow a fresh edit —
        // codex P1). Remove every provider-managed variable.
        let mut managed: std::collections::BTreeSet<String> =
            ovp_domain::providers::read_providers_file(&vault_root)
                .map(|m| m.into_keys().collect())
                .unwrap_or_default();
        managed.extend(ovp_domain::providers::read_legacy_daily_env(&vault_root).into_keys());
        for key in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_BASE_URL",
            "OVP_LLM_PROVIDER",
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "OVP_LLM_MODEL",
            "OVP_LLM_MAX_TOKENS",
            "OVP_LLM_NO_PROXY",
            "OVP_LLM_TIMEOUT_SECS",
            "GITHUB_TOKEN",
            "PINBOARD_TOKEN",
            "PINBOARD_API_BASE",
        ] {
            managed.insert(key.to_string());
        }
        for key in &managed {
            cmd.env_remove(key);
        }
        // catch_unwind: a panic anywhere here must still clear the slot, or
        // the manual-run button wedges until restart (same contract as the
        // publish job).
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cmd.output()))
            .unwrap_or_else(|_| Err(std::io::Error::other("manual-run thread panicked")));
        let outcome = match out {
            Ok(o) => {
                let stderr_tail: String = String::from_utf8_lossy(&o.stderr)
                    .lines()
                    .rev()
                    .take(5)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("\n");
                serde_json::json!({
                    "ok": o.status.success(),
                    "job": job_id,
                    "finished_at": ovp_index::now_rfc3339(),
                    "error": if o.status.success() { serde_json::Value::Null } else { serde_json::json!(stderr_tail) },
                })
            }
            Err(e) => serde_json::json!({
                "ok": false,
                "job": job_id,
                "finished_at": ovp_index::now_rfc3339(),
                "error": format!("spawn {}: {e}", bin.display()),
            }),
        };
        let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
        slot.running = None;
        slot.last = Some(outcome);
    });
    json_response(202, r#"{"started":true}"#)
}

/// `GET /api/schedule` — product-facing schedule registry + last-run state
/// so System can explain *what* the timer does (jobs, cadence, argv-derived
/// features) without the operator opening `.ovp/schedule.json`.
///
/// Shape:
/// ```json
/// {
///   "present": true,
///   "registry_rel": ".ovp/schedule.json",
///   "jobs": [{
///     "id", "cadence", "enabled", "description", "argv",
///     "last_run", "last_status", "next_run", "due",
///     "features": { "pinboard_live", "web_fetch_live", "github_live", "max_sources" }
///   }]
/// }
/// ```
/// Missing registry → `present: false, jobs: []` (200, not 404) so a fresh
/// vault still renders the explainer with empty state.
fn handle_schedule(state: &AppState) -> Response<std::io::Cursor<Vec<u8>>> {
    let now = chrono::Local::now().naive_local();
    // Missing state → empty default (never run). Corrupt/unreadable state
    // must 500 — not silently look like a fresh install.
    let runs = match ovp_scheduler::load_state(&state.vault_root) {
        Ok(st) => st.runs,
        Err(e) => {
            return json_response(
                500,
                &serde_json::json!({ "error": format!("schedule state: {e}") }).to_string(),
            );
        }
    };
    match ovp_scheduler::load_registry(&state.vault_root) {
        Ok(Some(loaded)) => {
            // Quarantined jobs ride along so the portal can show them red
            // instead of leaving an operator wondering where a job went.
            let rejected: Vec<serde_json::Value> = loaded
                .rejected
                .iter()
                .map(|r| serde_json::json!({ "id": r.id, "reason": r.reason }))
                .collect();
            let reg = loaded.registry;
            let jobs: Vec<serde_json::Value> = reg
                .jobs
                .iter()
                .map(|job| {
                    let run = runs.get(&job.id);
                    let last_run = run.map(|r| r.last_run.clone()).unwrap_or_default();
                    let last_status = run.map(|r| r.last_status.clone()).unwrap_or_default();
                    // "seeded" is an install placeholder — treat as never ran so
                    // next_run / due match tick semantics (first fire at NEXT
                    // occurrence, not immediately).
                    let last_for_due = run.and_then(|r| {
                        if r.last_status == "seeded" {
                            None
                        } else {
                            chrono::NaiveDateTime::parse_from_str(
                                &r.last_run,
                                "%Y-%m-%dT%H:%M:%S",
                            )
                            .ok()
                        }
                    });
                    let (next_run, due) = match job.parsed_cadence() {
                        Ok(c) => {
                            let next = c.next_occurrence(now);
                            let due = job.enabled
                                && ovp_scheduler::is_due(c, last_for_due, now);
                            (Some(next.format("%Y-%m-%dT%H:%M:%S").to_string()), due)
                        }
                        Err(_) => (None, false),
                    };
                    serde_json::json!({
                        "id": job.id,
                        "cadence": job.cadence,
                        "enabled": job.enabled,
                        "description": job.description,
                        "argv": job.argv,
                        "last_run": last_run,
                        "last_status": last_status,
                        // Trigger-level observability (2026-08-06): a
                        // scheduler that is alive but failing every trigger
                        // must be visible, WITH its evidence — the 08-03
                        // crystallize failure was undiagnosable because the
                        // tick discarded stderr.
                        "last_error": run.and_then(|r| r.last_error.clone()),
                        "runs_total": run.map(|r| r.runs_total).unwrap_or(0),
                        "failures_total": run.map(|r| r.failures_total).unwrap_or(0),
                        "consecutive_failures": run.map(|r| r.consecutive_failures).unwrap_or(0),
                        "next_run": next_run,
                        "due": due,
                        "features": job_features_from_argv(&job.argv),
                    })
                })
                .collect();
            json_response(
                200,
                &serde_json::json!({
                    "present": true,
                    "registry_rel": ovp_scheduler::REGISTRY_REL,
                    "jobs": jobs,
                    "rejected": rejected,
                })
                .to_string(),
            )
        }
        Ok(None) => json_response(
            200,
            &serde_json::json!({
                "present": false,
                "registry_rel": ovp_scheduler::REGISTRY_REL,
                "jobs": [],
            })
            .to_string(),
        ),
        Err(e) => json_response(
            500,
            &serde_json::json!({ "error": format!("schedule registry: {e}") }).to_string(),
        ),
    }
}

/// Derive product-facing capability flags from a job's argv (the only place
/// the scheduled daily command records pinboard/web/github/max-sources).
fn job_features_from_argv(argv: &[String]) -> serde_json::Value {
    let has = |flag: &str| argv.iter().any(|a| a == flag);
    let max_sources = argv
        .windows(2)
        .find(|w| w[0] == "--max-sources")
        .and_then(|w| w[1].parse::<u64>().ok());
    serde_json::json!({
        "pinboard_live": has("--pinboard-live"),
        "web_fetch_live": has("--web-fetch-live"),
        "github_live": has("--github-live"),
        "max_sources": max_sources,
    })
}

/// Add or remove a bare flag in a job argv (e.g. `--pinboard-live`).
fn set_argv_flag(argv: &mut Vec<String>, flag: &str, on: bool) {
    let present = argv.iter().any(|a| a == flag);
    if on && !present {
        argv.push(flag.to_string());
    } else if !on && present {
        argv.retain(|a| a != flag);
    }
}

/// `POST /api/schedule/features` — toggle daily capability flags that live in
/// the job argv (today: `pinboard_live`). Writes `.ovp/schedule.json` so the
/// next tick / run-now picks the change up with no restart.
///
/// Body: `{ "job": "daily", "pinboard_live": true }` (`job` defaults to daily).
fn handle_schedule_features(state: &AppState, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let v: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return json_response(400, r#"{"error":"body must be JSON","code":"bad_json"}"#),
    };
    let job_id = v
        .get("job")
        .and_then(|j| j.as_str())
        .unwrap_or("daily");
    if job_id != "daily" {
        return json_response(
            400,
            &serde_json::json!({
                "error": "only the daily job supports feature toggles in v1",
                "code": "unsupported_job",
            })
            .to_string(),
        );
    }
    let Some(pinboard) = v.get("pinboard_live").and_then(|x| x.as_bool()) else {
        return json_response(
            400,
            r#"{"error":"pinboard_live (bool) is required","code":"missing_field"}"#,
        );
    };

    // Same dispatch lock every CLI registry writer holds (init / install /
    // enable / disable / tick). Without it, this read-modify-write loses a
    // concurrent edit, and before per-process tmp names it could publish a
    // half-written registry that fails every tick (docs/tla/RegistryWrite.tla).
    // Non-blocking: a tick holds the lock for its whole dispatch (a daily run
    // takes minutes), so report busy instead of hanging the request.
    let _dispatch_lock =
        match ovp_intake::RunLock::acquire_named(&state.vault_root, "scheduler.lock") {
            Ok(lock) => lock,
            Err(_) => {
                return json_response(
                    409,
                    &serde_json::json!({
                        "error": "the scheduler is busy (a scheduled run or schedule edit is in progress); try again when it finishes",
                        "code": "scheduler_busy",
                    })
                    .to_string(),
                );
            }
        };
    let mut reg = match ovp_scheduler::load_registry(&state.vault_root) {
        // as_written: this path saves, and must not drop quarantined jobs.
        Ok(Some(r)) => r.as_written,
        Ok(None) => {
            return json_response(
                404,
                &serde_json::json!({
                    "error": "no schedule registry — open the desktop app or run `ovp2 schedule init`",
                    "code": "no_registry",
                })
                .to_string(),
            );
        }
        Err(e) => {
            return json_response(
                500,
                &serde_json::json!({ "error": format!("load registry: {e}") }).to_string(),
            );
        }
    };
    {
        let Some(job) = reg.get_mut(job_id) else {
            return json_response(
                404,
                &serde_json::json!({
                    "error": format!("job `{job_id}` not in registry"),
                    "code": "unknown_job",
                })
                .to_string(),
            );
        };
        set_argv_flag(&mut job.argv, "--pinboard-live", pinboard);
    }
    if let Err(e) = ovp_scheduler::save_registry(&state.vault_root, &reg) {
        return json_response(
            500,
            &serde_json::json!({ "error": format!("save registry: {e}") }).to_string(),
        );
    }
    let features = reg
        .get(job_id)
        .map(|j| job_features_from_argv(&j.argv))
        .unwrap_or_else(|| serde_json::json!({}));
    json_response(
        200,
        &serde_json::json!({
            "ok": true,
            "job": job_id,
            "features": features,
        })
        .to_string(),
    )
}

/// `GET /api/schedule/run/status` — `{running, heartbeat_running, last,
/// jobs: {id: {last_run, last_status}}}` so the portal can disable the
/// button, ask for confirmation on a re-run, and show the last outcome.
fn handle_run_status(state: &AppState) -> Response<std::io::Cursor<Vec<u8>>> {
    let heartbeat_running = state
        .current_last_run()
        .is_some_and(|lr| lr.status == "running");
    let jobs: serde_json::Map<String, serde_json::Value> =
        ovp_scheduler::load_state(&state.vault_root)
            .map(|st| {
                st.runs
                    .iter()
                    .map(|(id, run)| {
                        (
                            id.clone(),
                            serde_json::json!({
                                "last_run": run.last_run,
                                "last_status": run.last_status,
                            }),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
    let slot = state.manual_run.lock().unwrap_or_else(|e| e.into_inner());
    let body = serde_json::json!({
        "running": slot.running,
        "heartbeat_running": heartbeat_running,
        "last": slot.last,
        "jobs": jobs,
    });
    json_response(200, &body.to_string())
}

// ---------------------------------------------------------------------------
// Attention acknowledgements — append-only `.ovp/attention-acks/`, ONE FILE
// per (sha,status) ack, created once and never rewritten. Keyed by
// (sha, status): an acknowledged needs-content source stays hidden until its
// STATUS changes (e.g. it later blocks), which re-surfaces it.
//
// Why not a single read-modify-write JSON: the vault is written by BOTH
// terminal-spawned CLI/server processes AND the desktop app. macOS Sonoma
// binds every created file to its creator app (`com.apple.provenance`,
// unremovable) and EPERMs any OTHER app that modifies it
// (kTCCServiceSystemPolicyAppData) — so a shared `attention-acks.json` breaks
// for whichever app did not create it. Creating NEW files is always allowed,
// hence one create-once file per ack. Reads merge the dir with the legacy
// single file (read-only; no migration write is ever attempted).
// ---------------------------------------------------------------------------

const ATTENTION_ACKS_DIR_REL: &str = ".ovp/attention-acks";
/// Legacy single-file store. READ-ONLY going forward: older binaries may
/// still append to it, so the read path folds it in.
const ATTENTION_ACKS_REL: &str = ".ovp/attention-acks.json";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct AttentionAck {
    sha: String,
    status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    acked_at: Option<String>,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct AttentionAcksFile {
    #[serde(default)]
    acks: Vec<AttentionAck>,
}

/// Every ack: the append-only dir first, then legacy-file entries, deduped
/// by (sha,status). Unreadable/malformed entries are skipped (the overlay is
/// advisory state, never worth 500-ing the whole model payload over).
fn read_attention_acks(vault_root: &Path) -> AttentionAcksFile {
    let mut acks: Vec<AttentionAck> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(vault_root.join(ATTENTION_ACKS_DIR_REL)) {
        for entry in entries.flatten() {
            let Ok(raw) = std::fs::read_to_string(entry.path()) else { continue };
            if let Ok(ack) = serde_json::from_str::<AttentionAck>(&raw) {
                acks.push(ack);
            }
        }
    }
    if let Ok(raw) = std::fs::read_to_string(vault_root.join(ATTENTION_ACKS_REL))
        && let Ok(file) = serde_json::from_str::<AttentionAcksFile>(&raw)
    {
        acks.extend(file.acks);
    }
    let mut seen = std::collections::HashSet::new();
    acks.retain(|a| seen.insert((a.sha.clone(), a.status.clone())));
    acks.sort_by(|a, b| (&a.sha, &a.status).cmp(&(&b.sha, &b.status)));
    AttentionAcksFile { acks }
}

/// Filename for one ack record: `<sha>-<sanitized status>.json`.
fn attention_ack_path(dir: &Path, sha: &str, status: &str) -> std::path::PathBuf {
    let safe: String = status
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .collect();
    dir.join(format!("{sha}-{safe}.json"))
}

/// `POST /api/attention/retry` `{shas: [...], reason?}` — give blocked
/// sources another round (portal Attention → "retry this group"). Appends a
/// retry grant per source that is BLOCKED right now (failures at the retry
/// cap since its last grant), with the current failure count as the new zero
/// point; the next daily run plans them again. A source that already has a
/// grant and is under the cap is `already_queued` (a second click). Anything
/// else not blocked is `skipped`. The index is rebuilt only when a new grant
/// was written.
fn handle_attention_retry(state: &AppState, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let v: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return json_response(400, r#"{"error":"body must be JSON"}"#),
    };
    let Some(shas) = v.get("shas").and_then(|s| s.as_array()) else {
        return json_response(400, r#"{"error":"`shas` array is required"}"#);
    };
    let shas: Vec<&str> = shas.iter().filter_map(|s| s.as_str()).filter(|s| !s.is_empty()).collect();
    if shas.is_empty() || shas.len() > 500 {
        return json_response(400, r#"{"error":"`shas` must hold 1-500 source hashes"}"#);
    }
    let reason = v.get("reason").and_then(|r| r.as_str()).map(str::to_string);
    let _guard = state.acks_write_lock.lock().unwrap_or_else(|e| e.into_inner());
    let ledger = match ovp_daily::read_daily_ledger(&state.vault_root.join(state.layout.daily_ledger())) {
        Ok(l) => l,
        Err(e) => return json_response(500, &serde_json::json!({ "error": e }).to_string()),
    };
    let totals = ovp_daily::failed_counts(&ledger);
    let granted_before = ovp_daily::read_retry_grants(&state.vault_root);
    let at = ovp_index::now_rfc3339();
    let mut grants = Vec::new();
    let mut skipped = Vec::new();
    let mut already_queued = Vec::new();
    for sha in shas {
        let total = totals.get(sha).copied().unwrap_or(0);
        let prior = granted_before.get(sha).copied();
        let counted = ovp_daily::effective_failures(total, prior);
        if counted >= ovp_daily::MAX_FAILURES_BEFORE_BLOCKED {
            grants.push(ovp_daily::RetryGrant {
                schema: ovp_daily::RETRY_GRANT_SCHEMA.into(),
                source_sha256: sha.to_string(),
                failures_before: total,
                granted_at: at.clone(),
                reason: reason.clone(),
            });
        } else if prior.is_some() {
            already_queued.push(sha.to_string());
        } else {
            skipped.push(sha.to_string());
        }
    }
    if let Err(e) = ovp_daily::append_retry_grants(&state.vault_root, &grants) {
        return json_response(500, &serde_json::json!({ "error": e }).to_string());
    }
    drop(_guard);
    let rebuilt = !grants.is_empty() && rebuild_index_now(state).is_ok();
    let body = serde_json::json!({
        "granted": grants.len(),
        "skipped": skipped,
        "already_queued": already_queued,
        "index_rebuilt": rebuilt,
    });
    json_response(200, &body.to_string())
}

fn handle_attention_ack(state: &AppState, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let v: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return json_response(400, r#"{"error":"body must be JSON"}"#),
    };
    let (Some(sha), Some(status)) = (
        v.get("sha")
            .and_then(|s| s.as_str())
            .filter(|s| !s.is_empty()),
        v.get("status")
            .and_then(|s| s.as_str())
            .filter(|s| !s.is_empty()),
    ) else {
        return json_response(400, r#"{"error":"`sha` and `status` are required"}"#);
    };
    // Only real sources are acknowledgeable — a typo'd sha must not append.
    let known = state
        .current_model()
        .is_some_and(|m| m.sources.iter().any(|s| s.sha256 == sha));
    if !known {
        return json_response(404, r#"{"error":"unknown source sha"}"#);
    }
    let _guard = state
        .acks_write_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let ack = AttentionAck {
        sha: sha.to_string(),
        status: status.to_string(),
        acked_at: Some(ovp_index::now_rfc3339()),
    };
    let body_json = match serde_json::to_string_pretty(&ack) {
        Ok(b) => b,
        Err(e) => {
            let b = serde_json::json!({ "error": format!("serialize ack: {e}") });
            return json_response(500, &b.to_string());
        }
    };
    let dir = state.vault_root.join(ATTENTION_ACKS_DIR_REL);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        let b = serde_json::json!({ "error": format!("mkdir {}: {e}", dir.display()) });
        return json_response(500, &b.to_string());
    }
    let path = attention_ack_path(&dir, &ack.sha, &ack.status);
    // CREATE-NEW only — never modify an existing file (another app may own
    // it). A pre-existing record means this (sha,status) is already acked:
    // report success, touch nothing.
    match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(mut f) => {
            use std::io::Write as _;
            if let Err(e) = writeln!(f, "{body_json}") {
                let b = serde_json::json!({ "error": format!("write {}: {e}", path.display()) });
                return json_response(500, &b.to_string());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            let b = serde_json::json!({ "error": format!("write {}: {e}", path.display()) });
            return json_response(500, &b.to_string());
        }
    }
    json_response(200, r#"{"acked":true}"#)
}

// ---------------------------------------------------------------------------
// LLM provider configuration — a GUI over `.ovp/providers.toml`.
// ---------------------------------------------------------------------------

/// Values for these names are secrets: GET masks them to their last 4 chars,
/// and POST ignores round-tripped masked values.
fn provider_secret(name: &str) -> bool {
    name.contains("KEY") || name.contains("TOKEN") || name.contains("SECRET")
}

const MASK_PREFIX: &str = "\u{2022}\u{2022}\u{2022}\u{2022}";

/// Secrets shown as `••••<last 4>`; everything else plain.
fn mask_env(map: &std::collections::BTreeMap<String, String>) -> serde_json::Map<String, serde_json::Value> {
    map.iter()
        .map(|(k, v)| {
            let shown = if provider_secret(k) {
                let tail: String = v
                    .chars()
                    .rev()
                    .take(4)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                format!("{MASK_PREFIX}{tail}")
            } else {
                v.clone()
            };
            (k.clone(), serde_json::json!(shown))
        })
        .collect()
}

/// `GET /api/providers` — `[env]` (masked) plus the saved LLM profiles, each
/// masked, with `active` = the profile matching `[env]` (derived).
fn handle_providers_get(state: &AppState) -> Response<std::io::Cursor<Vec<u8>>> {
    let loaded = ovp_domain::providers::read_providers_file(&state.vault_root).and_then(|env| {
        ovp_domain::providers::read_llm_profiles(&state.vault_root).map(|p| (env, p))
    });
    match loaded {
        Ok((map, profiles)) => {
            let active = ovp_domain::providers::active_llm_profile(&map, &profiles);
            let list: Vec<serde_json::Value> = profiles
                .iter()
                .map(|(id, p)| {
                    serde_json::json!({
                        "id": id,
                        "label": p.label,
                        "env": mask_env(&p.env),
                        "active": active == Some(id.as_str()),
                    })
                })
                .collect();
            let body = serde_json::json!({
                "env": mask_env(&map),
                "profiles": list,
                "active_profile": active,
            });
            json_response(200, &body.to_string())
        }
        Err(e) => {
            let body = serde_json::json!({ "error": e });
            json_response(500, &body.to_string())
        }
    }
}

fn profile_id_of(v: &serde_json::Value) -> Result<String, Response<std::io::Cursor<Vec<u8>>>> {
    let id = v.get("id").and_then(|i| i.as_str()).unwrap_or("").trim().to_string();
    if !ovp_domain::providers::valid_profile_id(&id) {
        let body = serde_json::json!({
            "error": "`id` must be 1-40 chars of a-z, 0-9, _ or -"
        });
        return Err(json_response(400, &body.to_string()));
    }
    Ok(id)
}

fn provider_error(e: String) -> Response<std::io::Cursor<Vec<u8>>> {
    json_response(500, &serde_json::json!({ "error": e }).to_string())
}

/// `POST /api/providers/profiles` `{id, label, set:{VAR: value}}` — create or
/// update one saved LLM setup. Only LLM variables are accepted; a masked
/// value means "unchanged", an empty one removes the variable. Editing the
/// ACTIVE profile re-applies it to `[env]`, so the live setup follows.
fn handle_profile_save(state: &AppState, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    use ovp_domain::providers as prov;
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return json_response(400, r#"{"error":"body must be JSON"}"#);
    };
    let id = match profile_id_of(&v) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let Some(set) = v.get("set").and_then(|s| s.as_object()) else {
        return json_response(400, r#"{"error":"`set` object is required"}"#);
    };
    let _guard = state.acks_write_lock.lock().unwrap_or_else(|e| e.into_inner());
    let (env, mut profiles) = match prov::read_providers_file(&state.vault_root)
        .and_then(|e| prov::read_llm_profiles(&state.vault_root).map(|p| (e, p)))
    {
        Ok(x) => x,
        Err(e) => return provider_error(e),
    };
    let was_active = prov::active_llm_profile(&env, &profiles) == Some(id.as_str());
    let mut profile = profiles.get(&id).cloned().unwrap_or_default();
    if let Some(label) = v.get("label").and_then(|l| l.as_str()) {
        profile.label = label.trim().to_string();
    }
    if profile.label.is_empty() {
        profile.label = id.clone();
    }
    for (k, val) in set {
        if !prov::LLM_PROFILE_KEYS.contains(&k.as_str()) {
            let body = serde_json::json!({ "error": format!("`{k}` is not an LLM profile variable") });
            return json_response(400, &body.to_string());
        }
        let Some(text) = val.as_str() else {
            let body = serde_json::json!({ "error": format!("`{k}` must be a string") });
            return json_response(400, &body.to_string());
        };
        if text.starts_with(MASK_PREFIX) {
            // "Unchanged": keep the profile's own value — or, for a profile
            // being created FROM the live setup (no value yet), adopt the
            // live [env] value whose mask the form echoed back.
            if !profile.env.contains_key(k)
                && let Some(live) = env.get(k)
                && mask_env(&std::collections::BTreeMap::from([(k.clone(), live.clone())]))
                    .get(k)
                    .and_then(|m| m.as_str())
                    == Some(text)
            {
                profile.env.insert(k.clone(), live.clone());
            }
            continue;
        }
        if text.trim().is_empty() {
            profile.env.remove(k);
        } else {
            profile.env.insert(k.clone(), text.trim().to_string());
        }
    }
    // Never store a setup that cannot authenticate (e.g. switched from an
    // Anthropic-compatible endpoint to OpenAI without entering a new key):
    // saving it "successfully" would break the LLM the moment it is used.
    if ovp_llm::resolve_api_key(|k| profile.env.get(k).cloned()).is_err() {
        let var = ovp_llm::LlmProvider::from_lookup(&|k: &str| profile.env.get(k).cloned())
            .map(ovp_llm::LlmProvider::api_key_var)
            .unwrap_or("API key");
        let body = serde_json::json!({ "error": format!("{var} is required for this setup") });
        return json_response(400, &body.to_string());
    }
    // Live config FIRST when editing the active setup: if the profile write
    // then fails, [env] already equals the edited setup, so a retry finds it
    // active again and completes — never "saved" with a stale live config.
    if was_active
        && let Err(e) = prov::set_live_llm_env(&state.vault_root, &profile.env)
    {
        return provider_error(e);
    }
    profiles.insert(id.clone(), profile);
    if let Err(e) = prov::write_llm_profiles(&state.vault_root, &profiles) {
        return provider_error(e);
    }
    json_response(200, &serde_json::json!({ "saved": true, "id": id }).to_string())
}

/// `POST /api/providers/profiles/activate` `{id}` — make a saved setup live.
/// Scheduled jobs pick it up at their next start; Ask on its next question.
fn handle_profile_activate(state: &AppState, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return json_response(400, r#"{"error":"body must be JSON"}"#);
    };
    let id = match profile_id_of(&v) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let _guard = state.acks_write_lock.lock().unwrap_or_else(|e| e.into_inner());
    match ovp_domain::providers::activate_llm_profile(&state.vault_root, &id) {
        Ok(()) => json_response(200, &serde_json::json!({ "active": id }).to_string()),
        Err(e) if e.starts_with("no LLM profile") => {
            json_response(404, &serde_json::json!({ "error": e }).to_string())
        }
        Err(e) => provider_error(e),
    }
}

/// `POST /api/providers/profiles/delete` `{id}` — forget a saved setup.
/// `[env]` is untouched: deleting the active profile does not unconfigure
/// the live LLM.
fn handle_profile_delete(state: &AppState, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    use ovp_domain::providers as prov;
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return json_response(400, r#"{"error":"body must be JSON"}"#);
    };
    let id = match profile_id_of(&v) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let _guard = state.acks_write_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut profiles = match prov::read_llm_profiles(&state.vault_root) {
        Ok(p) => p,
        Err(e) => return provider_error(e),
    };
    if profiles.remove(&id).is_none() {
        let body = serde_json::json!({ "error": format!("no LLM profile `{id}`") });
        return json_response(404, &body.to_string());
    }
    match prov::write_llm_profiles(&state.vault_root, &profiles) {
        Ok(()) => json_response(200, &serde_json::json!({ "deleted": id }).to_string()),
        Err(e) => provider_error(e),
    }
}

fn handle_providers_set(state: &AppState, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let v: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return json_response(400, r#"{"error":"body must be JSON"}"#),
    };
    let Some(set) = v.get("set").and_then(|s| s.as_object()) else {
        return json_response(400, r#"{"error":"`set` object is required"}"#);
    };
    let unset: Vec<String> = v
        .get("unset")
        .and_then(|u| u.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let _guard = state
        .acks_write_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut map = match ovp_domain::providers::read_providers_file(&state.vault_root) {
        Ok(m) => m,
        Err(e) => {
            let body = serde_json::json!({ "error": e });
            return json_response(500, &body.to_string());
        }
    };
    for (k, val) in set {
        let Some(text) = val.as_str() else {
            let body = serde_json::json!({ "error": format!("`{k}` must be a string") });
            return json_response(400, &body.to_string());
        };
        // A masked value round-tripped from GET means "unchanged".
        if text.starts_with(MASK_PREFIX) {
            continue;
        }
        if text.trim().is_empty() {
            map.remove(k);
        } else {
            map.insert(k.clone(), text.to_string());
        }
    }
    for k in unset {
        map.remove(&k);
    }
    match ovp_domain::providers::write_providers_file(&state.vault_root, &map) {
        Ok(()) => json_response(
            200,
            // The RUNNING server seeded its env at startup and env wins over
            // the file — children (scheduler jobs) pick the change up
            // immediately, the in-process ask does after a restart.
            r#"{"saved":true,"restart_required":true}"#,
        ),
        Err(e) => {
            let body = serde_json::json!({ "error": e });
            json_response(500, &body.to_string())
        }
    }
}

/// `GET /api/theme-pages` — the grounded topic pages built by
/// `ovp2 crystal-theme-pages`, joined against the live active records for the
/// citation lookup. A missing/corrupt projection degrades to an empty body
/// (the portal simply hides the wiki panel); corruption is logged, and
/// `crystal-theme-pages` is where it fails loud.
fn handle_theme_pages(state: &AppState) -> Response<std::io::Cursor<Vec<u8>>> {
    let model = state.current_model();
    let records = load_active_records(state);
    let pages = match ovp_domain::crystal::theme_pages::ThemePagesFile::load(
        &state
            .vault_root
            .join(state.layout.crystal_store_dir())
            .join("theme_pages.json"),
    ) {
        Ok(pages) => pages,
        Err(e) => {
            eprintln!("handle_theme_pages: ignoring theme_pages.json ({e})");
            None
        }
    };
    let mut body = bodies::theme_pages_body(pages.as_ref(), &records);
    // Splice rebuildable zh projections (claims_zh + theme_pages_zh).
    ovp_memory::bilingual::splice_theme_pages_zh(&state.vault_root, pages.as_ref(), &mut body);
    json_stamped(200, &body.to_string(), model.as_deref())
}

/// `GET /api/terrain` — the knowledge-terrain projection built by
/// `ovp2 crystal-terrain` (`.ovp/crystal/terrain.json`), served raw. 404 with a
/// hint when it hasn't been built yet.
/// Cheap contract check for `terrain.json`: parseable, `schema` is an
/// `ovp.crystal.terrain*` string, and `points` is an array. Guards the client
/// from a truncated/wrong-shaped projection that would crash the Terrain view.
fn terrain_shape_ok(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .filter(|v| {
            v.get("schema")
                .and_then(|s| s.as_str())
                .is_some_and(|s| s.starts_with("ovp.crystal.terrain"))
                && v.get("points").is_some_and(|p| p.is_array())
        })
        .is_some()
}

fn handle_terrain(state: &AppState) -> Response<std::io::Cursor<Vec<u8>>> {
    let path = state.vault_root.join(".ovp/crystal/terrain.json");
    match std::fs::read_to_string(&path) {
        // Validate the v1 shape before claiming 200: a truncated or wrong-shaped
        // file (e.g. `{}`) would otherwise reach the client and crash the view on
        // `data.points`. Terrain is generated independently of the index — do NOT
        // stamp it with the index's built_at/run_id, or a lone `index build`
        // would advertise false freshness for a stale terrain body.
        Ok(body) if terrain_shape_ok(&body) => json_stamped(200, &body, None),
        Ok(_) => {
            eprintln!(
                "handle_terrain: corrupt/incompatible terrain.json at {}",
                path.display()
            );
            json_stamped(
                500,
                "{\"error\":\"terrain.json is corrupt — rebuild with `ovp2 crystal-terrain`\"}",
                None,
            )
        }
        // Only a genuinely-absent file is "not built yet". Permission errors,
        // invalid UTF-8, or a dir at the path are real faults — surface them as
        // 500 (and log) rather than telling the operator to rebuild.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json_stamped(
            404,
            "{\"error\":\"no terrain.json — run `ovp2 crystal-terrain --vault-root <v>`\"}",
            None,
        ),
        Err(e) => {
            eprintln!("handle_terrain: reading {}: {e}", path.display());
            json_stamped(500, "{\"error\":\"terrain read failed\"}", None)
        }
    }
}

/// How many packs the semantic-themes projection has never clustered —
/// mirrors daily's `stale_theme_packs` (a missing/corrupt themes.json counts
/// every pack as unthemed; that IS the signal to run crystal-themes).
fn stale_theme_packs_count(vault_root: &Path, model: &IndexModel) -> usize {
    if model.packs.is_empty() {
        return 0;
    }
    let themes =
        ovp_domain::crystal::themes::ThemesFile::load(&vault_root.join(".ovp/crystal/themes.json"))
            .ok()
            .flatten();
    match &themes {
        Some(t) => model
            .packs
            .iter()
            .filter(|p| {
                let case_id = ovp_domain::vault_layout::pack_case_id(&p.pack_dir);
                !t.packs.contains_key(case_id)
            })
            .count(),
        None => model.packs.len(),
    }
}

/// The zh-translation lookup key for a claim JSON object: canonical
/// `claim_key` when present, else `claim_id` — ONE rule for every endpoint,
/// or /api/model and /api/claim disagree on whether a translation exists.
fn claim_zh_lookup_key(obj: &serde_json::Map<String, serde_json::Value>) -> String {
    obj.get("claim_key")
        .and_then(|v| v.as_str())
        .filter(|k| !k.is_empty())
        .or_else(|| obj.get("claim_id").and_then(|v| v.as_str()))
        .unwrap_or_default()
        .to_string()
}

fn handle_model(state: &AppState) -> Response<std::io::Cursor<Vec<u8>>> {
    // Overlay the LIVE heartbeat over the baked `ops.last_run` so the SPA banner
    // never reads a stale "running" snapshot baked into index.json.
    let model = match state.model_with_live_last_run() {
        Some(m) => m,
        None => return json_response(503, r#"{"error":"index not available"}"#),
    };
    // The IndexModel already carries `built_at`/`run_id`; splice in the
    // server-computed `age_seconds` (now - built_at) so the client need not
    // trust its own clock, and echo the same three as headers.
    let mut value = serde_json::to_value(&model).unwrap_or_else(|_| serde_json::json!({}));
    if let Some(obj) = value.as_object_mut() {
        obj.insert(
            "age_seconds".into(),
            serde_json::json!(age_seconds(model.built_at.as_deref())),
        );
        // Agent-mode discovery: the SPA pre-generates a session id and polls
        // /api/ask/progress from turn 1 only when the agent path is live.
        obj.insert("ask_agent".into(), serde_json::json!(state.ask_agent));
        // Stage-4 observability: which store the model actually came from
        // (sqlite | json | unloaded). The desktop swallows stderr, so the
        // fallback warning alone is invisible — this field is the visible
        // signal the JSON-retirement observation window reads.
        obj.insert(
            "serving_backend".into(),
            serde_json::json!(*state.serving_backend.read().unwrap()),
        );
        // Themes-staleness overlay: packs missing from the semantic-themes
        // projection. The daily CLI has printed this hint since 95d9be14 —
        // into a stderr the desktop swallows, which is how the projection
        // once went a month stale unnoticed. The portal attention feed reads
        // THIS field instead. None→0 packs is not staleness (fresh vault).
        obj.insert(
            "themes_stale_packs".into(),
            serde_json::json!(stale_theme_packs_count(&state.vault_root, &model)),
        );
        // Explicit scan mode cannot be repaired by rebuilding a shadow.
        let issue = if std::env::var("OVP_ASK_FTS").is_ok_and(|v| v == "0") {
            None
        } else {
            search_index_issue(&state.vault_root, &model)
                .or_else(|| (!state.sqlite_is_newest()).then_some("stale"))
        };
        obj.insert("search_index_issue".into(), serde_json::json!(issue));
        obj.insert(
            "sqlite_error".into(),
            serde_json::json!(issue.map(str::to_owned).or_else(|| state.sqlite_error.read().unwrap().clone())),
        );
        {
            let rebuild = state.index_rebuild.lock().unwrap_or_else(|e| e.into_inner());
            obj.insert(
                "index_rebuild".into(),
                serde_json::json!({"running": rebuild.running, "last": rebuild.last}),
            );
        }
        // Splice claim_zh onto EVERY claim row (fresh-by-en_hash semantics).
        // The theme-pages lookup only covers claims cited by real community
        // pages, so Unclassified claims read "0/N 中文就绪" even when their
        // translations exist on disk — row-level splice makes the zh surface
        // independent of theme membership.
        let claims_zh_path = state.vault_root.join(ovp_memory::bilingual::CLAIMS_ZH_REL);
        let claims_zh_exists = claims_zh_path.is_file();
        let claims_zh_file = state.current_claims_zh();
        let is_corrupt = claims_zh_exists && claims_zh_file.is_none();
        if is_corrupt {
            obj.insert("claims_zh_corrupt".into(), serde_json::json!(true));
        }
        if let Some(rows) = obj.get_mut("claims").and_then(|c| c.as_array_mut()) {
            for row in rows {
                let Some(claim_obj) = row.as_object_mut() else {
                    continue;
                };
                let en = claim_obj
                    .get("claim")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let key = claim_zh_lookup_key(claim_obj);
                let view = if is_corrupt {
                    ovp_memory::bilingual::ClaimProjectionView {
                        status: ovp_memory::bilingual::ProjectionStatus::Corrupt,
                        text_zh: None,
                        en_hash: ovp_memory::bilingual::text_hash(&en),
                        stored_en_hash: None,
                        error: Some("projection file corrupt".into()),
                    }
                } else if let Some(ref zh_f) = claims_zh_file {
                    ovp_memory::bilingual::evaluate_claim_projection_from_file(
                        Ok(zh_f.as_ref()),
                        claims_zh_exists,
                        &key,
                        &en,
                    )
                } else {
                    ovp_memory::bilingual::evaluate_claim_projection_from_file(
                        Err("missing"),
                        claims_zh_exists,
                        &key,
                        &en,
                    )
                };
                claim_obj.insert("claim_zh_status".into(), serde_json::json!(view.status));
                if let Some(zh) = view.text_zh {
                    claim_obj.insert("claim_zh".into(), serde_json::json!(zh));
                }
            }
        }
        // Attention acknowledgements overlay: (sha,status) pairs the operator
        // dismissed. All attention surfaces (Today, System, the nav dot)
        // derive from this one model payload, so filtering stays consistent.
        let acks = read_attention_acks(&state.vault_root);
        obj.insert(
            "attention_acks".into(),
            serde_json::json!(
                acks.acks
                    .iter()
                    .map(|a| serde_json::json!({ "sha": a.sha, "status": a.status }))
                    .collect::<Vec<_>>()
            ),
        );
        // LIVE queued overlay: `totals.queued` stays the projection value (other
        // readers depend on it and it's the end-of-run provenance figure);
        // `queued_live` is the serve-time 01-Raw count the SPA renders as the
        // primary "Queued", so it ticks down during a run instead of freezing.
        // Also mirrored as `queued_at_build` for a symmetric label with settings.
        obj.insert(
            "queued_live".into(),
            serde_json::json!(state.live_queued_count(Some(&model))),
        );
        obj.insert(
            "queued_at_build".into(),
            serde_json::json!(model.totals.queued),
        );
    }
    let body = serde_json::to_string(&value).unwrap_or_else(|_| "{}".into());
    json_stamped(200, &body, Some(&model))
}

fn load_active_records(state: &AppState) -> Arc<Vec<DurableRecord>> {
    state.crystal_projections().0
}

fn handle_graph(state: &AppState, url: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let query = parse_query_string(url);

    // Read the model ONCE for the whole handler (torn-read fix): every scope
    // joins the live ledger records against this projection, so a single read
    // pairs both halves at one freshness and the stamp reflects that pairing.
    let model = state.current_model();

    // Portal v2 scoped-component API (design §4) — one KnowledgeGraph
    // component, three scopes:
    //   scope=neighborhood&source=<sha>  this source → citing claims →
    //                                    sibling sources (B2)
    //   scope=global[&limit=n]           the overview/density graph (claims
    //                                    + community metadata) — the
    //                                    knowledge-page graph view (B3)
    //   scope=theme&theme=<t>            the theme's claims + their sources
    //                                    — the theme-detail rail (B3)
    // Unknown scopes fail loud, never guess.
    if let Some(scope) = query.get("scope") {
        let result = match scope.as_str() {
            "neighborhood" => {
                let Some(sha) = query.get("source").filter(|s| !s.is_empty()) else {
                    return json_response(
                        400,
                        r#"{"error":"scope=neighborhood requires source=<sha256>"}"#,
                    );
                };
                let records = load_active_records(state);
                // Evidence sidecar feeds the memory-layer card nodes (B5).
                let evidence = state.current_evidence();
                graph::source_neighborhood(&records, model.as_deref(), evidence.as_deref(), sha)
            }
            "global" => {
                let limit = query
                    .get("limit")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(graph::DEFAULT_OVERVIEW_LIMIT)
                    .max(1);
                let persp = match query.get("persp").map(String::as_str) {
                    Some("source") => graph::Perspective::Source,
                    _ => graph::Perspective::Claim,
                };
                let params = graph::GraphParams {
                    mode: graph::GraphMode::Overview,
                    limit,
                    theme: None,
                    focus: None,
                    hops: graph::MAX_HOPS,
                    persp,
                };
                let records = load_active_records(state);
                graph::build_graph(&records, model.as_deref(), &params)
            }
            "theme" => {
                let Some(theme) = query.get("theme").filter(|t| !t.is_empty()) else {
                    return json_response(400, r#"{"error":"scope=theme requires theme=<theme>"}"#);
                };
                let records = load_active_records(state);
                graph::theme_subgraph(&records, model.as_deref(), theme)
            }
            other => {
                let body = serde_json::json!({
                    "error": format!("unknown scope: {other} (neighborhood|global|theme)"),
                });
                return json_response(400, &body.to_string());
            }
        };
        return match result {
            Ok(resp) => {
                let body = serde_json::to_string(&resp).unwrap_or_else(|_| "{}".into());
                json_stamped(200, &body, model.as_deref())
            }
            Err(e) => {
                let body = serde_json::json!({ "error": e.message });
                json_response(e.status, &body.to_string())
            }
        };
    }

    let params = match graph::GraphParams::from_query(&query) {
        Ok(p) => p,
        Err(e) => {
            let body = serde_json::json!({ "error": e.message });
            return json_response(e.status, &body.to_string());
        }
    };

    let records = load_active_records(state);

    match graph::build_graph(&records, model.as_deref(), &params) {
        Ok(resp) => {
            let body = serde_json::to_string(&resp).unwrap_or_else(|_| "{}".into());
            json_stamped(200, &body, model.as_deref())
        }
        Err(e) => {
            let body = serde_json::json!({ "error": e.message });
            json_response(e.status, &body.to_string())
        }
    }
}

/// `GET /api/entities` — the Tier-0 URL entity index (id/kind/url/count).
fn handle_entities_api(state: &AppState) -> Response<std::io::Cursor<Vec<u8>>> {
    let Some(model) = state.current_model() else {
        return json_response(503, r#"{"error":"index not available"}"#);
    };
    json_stamped(
        200,
        &bodies::entities_body(&model).to_string(),
        Some(&model),
    )
}

/// `GET /api/entity/:id` — one entity's mentioning sources + citing claims.
fn handle_entity_api(state: &AppState, url: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    // Strip any query string before the id so `?x=1` never lands in it.
    let path = url.split('?').next().unwrap_or(url);
    let id = url_decode(path.strip_prefix("/api/entity/").unwrap_or(""));
    if id.is_empty() {
        return json_response(400, r#"{"error":"missing entity id"}"#);
    }
    let Some(model) = state.current_model() else {
        return json_response(503, r#"{"error":"index not available"}"#);
    };
    match bodies::entity_body(&model, &id) {
        Some(v) => json_stamped(200, &v.to_string(), Some(&model)),
        None => json_response(404, r#"{"error":"entity not found"}"#),
    }
}

fn handle_claim(state: &AppState, url: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let id = url.strip_prefix("/api/claim/").unwrap_or("");
    let id = url_decode(id);
    if id.is_empty() {
        return json_response(400, r#"{"error":"missing claim id"}"#);
    }

    // Read the model BEFORE the ledger records so a claim's citations resolve
    // their source metadata against the SAME freshness the claim came from
    // (torn-read fix): the auto-freshen keeps them paired, and the stamp on the
    // response lets the client see the pairing.
    let model = state.current_model();
    let (records, lineage) = state.crystal_projections();
    let reader_root = state.vault_root.join(state.layout.reader_root());
    match bodies::claim_body_with_lineage(
        &records,
        model.as_deref(),
        &reader_root,
        &id,
        true,
        Some(&lineage),
    ) {
        Some(mut v) => {
            // Shadow per-citation support answers (INV-1422), live view only.
            bodies::annotate_citation_support(
                &mut v,
                &state.vault_root.join(state.layout.crystal_store_dir()),
            );
            // Rebuildable bilingual projection — authority claim stays English.
            if let Some(obj) = v.as_object_mut() {
                // Same key rule as /api/model (claim_key, else claim_id) —
                // the two endpoints must agree on whether a zh exists; and
                // the mtime-cached file, not a per-request disk parse.
                let key = claim_zh_lookup_key(obj);
                let en = obj
                    .get("claim")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let claims_zh_path = state.vault_root.join(ovp_memory::bilingual::CLAIMS_ZH_REL);
                let claims_zh_exists = claims_zh_path.is_file();
                let claims_zh_file = state.current_claims_zh();
                let is_corrupt = claims_zh_exists && claims_zh_file.is_none();
                let view = if is_corrupt {
                    ovp_memory::bilingual::ClaimProjectionView {
                        status: ovp_memory::bilingual::ProjectionStatus::Corrupt,
                        text_zh: None,
                        en_hash: ovp_memory::bilingual::text_hash(&en),
                        stored_en_hash: None,
                        error: Some("projection file corrupt".into()),
                    }
                } else if let Some(ref zh_f) = claims_zh_file {
                    ovp_memory::bilingual::evaluate_claim_projection_from_file(
                        Ok(zh_f.as_ref()),
                        claims_zh_exists,
                        &key,
                        &en,
                    )
                } else {
                    ovp_memory::bilingual::evaluate_claim_projection_from_file(
                        Err("missing"),
                        claims_zh_exists,
                        &key,
                        &en,
                    )
                };
                obj.insert("claim_zh_status".into(), serde_json::json!(view.status));
                if let Some(zh) = view.text_zh {
                    obj.insert("claim_zh".into(), serde_json::json!(zh));
                }
            }
            json_stamped(200, &v.to_string(), model.as_deref())
        }
        None => json_response(404, r#"{"error":"claim not found"}"#),
    }
}

/// GET /api/source/<sha256> — JSON for the portal's three-layer source
/// detail page (B2): full SourceRow meta, the memory layer (cards + grounded
/// units from the evidence sidecar), crystal claims citing this source, and
/// the raw source markdown (size-capped, traversal-safe). The markdown is
/// DATA in a JSON string — the client renders it safely; nothing here emits
/// HTML.
fn handle_source_api(state: &AppState, url: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let model = match state.current_model() {
        Some(m) => m,
        None => return json_response(503, r#"{"error":"index not available"}"#),
    };

    let raw = url.split('?').next().unwrap_or(url);
    let sha = url_decode(
        raw.strip_prefix("/api/source/")
            .unwrap_or("")
            .trim_end_matches('/'),
    );
    if sha.is_empty() {
        return json_response(400, r#"{"error":"missing source sha"}"#);
    }

    // Read the doc via the shared reader (needs the source's rel_path). The
    // live server ships the full markdown; the publisher passes `None` for a
    // lite page. Missing sha → None doc → 404 from the builder below.
    let doc = model
        .sources
        .iter()
        .find(|s| s.sha256 == sha)
        .map(|source| {
            let (markdown, truncated, error) = readers::read_source_doc(
                &state.vault_root,
                &state.layout,
                source.rel_path.as_deref(),
                Some(&source.sha256),
            );
            bodies::SourceDoc {
                markdown,
                truncated,
                error,
            }
        });

    let evidence = state.current_evidence();
    match bodies::source_body(&model, evidence.as_deref(), &sha, doc) {
        Some(mut v) => {
            splice_source_memory_zh(state, evidence.as_deref(), &sha, &mut v);
            json_response(200, &v.to_string())
        }
        None => {
            let body = serde_json::json!({ "error": format!("source not found: {sha}") });
            json_response(404, &body.to_string())
        }
    }
}

/// Attach card_zh fields when `.ovp/crystal/cards_zh.json` has a fresh entry.
fn splice_source_memory_zh(
    state: &AppState,
    evidence: Option<&ovp_index::EvidenceModel>,
    sha: &str,
    body: &mut serde_json::Value,
) {
    let pack_dir = body
        .get("source")
        .and_then(|s| s.get("pack_dir"))
        .and_then(|p| p.as_str())
        .map(|s| s.to_string());

    let cards_zh_path = state.vault_root.join(ovp_memory::bilingual::CARDS_ZH_REL);
    let cards_zh_exists = cards_zh_path.is_file();
    let cards_zh_file = state.current_cards_zh();
    let cards_is_corrupt = cards_zh_exists && cards_zh_file.is_none();

    let mut enriched_cards = Vec::new();
    if let Some(ev) = evidence {
        for c in ev.cards.iter().filter(|c| {
            c.source_sha256.as_deref() == Some(sha)
                || pack_dir.as_deref() == Some(c.pack_dir.as_str())
        }) {
            let view = if cards_is_corrupt {
                ovp_memory::bilingual::CardProjectionView {
                    status: ovp_memory::bilingual::ProjectionStatus::Corrupt,
                    title_zh: None,
                    content_zh: None,
                    en_hash: ovp_memory::bilingual::card_en_hash(&c.title, &c.content),
                    stored_en_hash: None,
                    error: Some("projection file corrupt".into()),
                }
            } else if let Some(ref zh_f) = cards_zh_file {
                ovp_memory::bilingual::evaluate_card_projection_from_file(
                    Ok(zh_f.as_ref()),
                    cards_zh_exists,
                    &c.id,
                    &c.title,
                    &c.content,
                )
            } else {
                ovp_memory::bilingual::evaluate_card_projection_from_file(
                    Err("missing"),
                    cards_zh_exists,
                    &c.id,
                    &c.title,
                    &c.content,
                )
            };
            let mut card = serde_json::json!({
                "id": c.id,
                "title": c.title,
                "content": c.content,
                "card_zh_status": view.status,
            });
            if let (Some(tzh), Some(czh)) = (view.title_zh, view.content_zh)
                && let Some(o) = card.as_object_mut()
            {
                o.insert("title_zh".into(), serde_json::json!(tzh));
                o.insert("content_zh".into(), serde_json::json!(czh));
            }
            enriched_cards.push(card);
        }
    }

    let Some(obj) = body.as_object_mut() else {
        return;
    };
    if !enriched_cards.is_empty()
        && let Some(memory) = obj.get_mut("memory").and_then(|m| m.as_object_mut())
            && let Some(cards_val) = memory.get_mut("cards") {
                *cards_val = serde_json::Value::Array(enriched_cards);
            }
    // citing_claims claim_zh & status
    if let Some(claims) = obj.get_mut("citing_claims").and_then(|c| c.as_array_mut()) {
        let claims_zh_path = state.vault_root.join(ovp_memory::bilingual::CLAIMS_ZH_REL);
        let claims_zh_exists = claims_zh_path.is_file();
        let claims_zh_file = state.current_claims_zh();
        let claims_is_corrupt = claims_zh_exists && claims_zh_file.is_none();
        for c in claims.iter_mut() {
            if let Some(cobj) = c.as_object_mut() {
                let key = cobj
                    .get("claim_key")
                    .or_else(|| cobj.get("claim_id"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let en = cobj
                    .get("claim")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let view = if claims_is_corrupt {
                    ovp_memory::bilingual::ClaimProjectionView {
                        status: ovp_memory::bilingual::ProjectionStatus::Corrupt,
                        text_zh: None,
                        en_hash: ovp_memory::bilingual::text_hash(&en),
                        stored_en_hash: None,
                        error: Some("projection file corrupt".into()),
                    }
                } else if let Some(ref zh_f) = claims_zh_file {
                    ovp_memory::bilingual::evaluate_claim_projection_from_file(
                        Ok(zh_f.as_ref()),
                        claims_zh_exists,
                        &key,
                        &en,
                    )
                } else {
                    ovp_memory::bilingual::evaluate_claim_projection_from_file(
                        Err("missing"),
                        claims_zh_exists,
                        &key,
                        &en,
                    )
                };
                cobj.insert("claim_zh_status".into(), serde_json::json!(view.status));
                if let Some(zh) = view.text_zh {
                    cobj.insert("claim_zh".into(), serde_json::json!(zh));
                } else {
                    cobj.remove("claim_zh");
                }
            }
        }
    }
}

/// Parse `/api/source/<sha>/<action>` → sha (action already matched by caller).
fn source_sha_from_action_path(path: &str, action: &str) -> Option<String> {
    let rest = path
        .trim_start_matches("/api/source/")
        .trim_end_matches('/')
        .strip_suffix(action)?
        .trim_end_matches('/');
    if rest.is_empty() || rest.contains('/') {
        return None;
    }
    Some(url_decode(rest))
}

#[allow(clippy::type_complexity)]
fn source_markdown_for(
    state: &AppState,
    model: &IndexModel,
    sha: &str,
) -> Result<(String, Option<String>, Option<String>), Response<std::io::Cursor<Vec<u8>>>> {
    let Some(source) = model.sources.iter().find(|s| s.sha256 == sha) else {
        return Err(json_response(
            404,
            &serde_json::json!({ "error": format!("source not found: {sha}") }).to_string(),
        ));
    };
    let (markdown, _trunc, error) = readers::read_source_doc(
        &state.vault_root,
        &state.layout,
        source.rel_path.as_deref(),
        Some(&source.sha256),
    );
    if let Some(err) = error {
        return Err(json_response(
            500,
            &serde_json::json!({ "error": err }).to_string(),
        ));
    }
    let Some(md) = markdown.filter(|s| !s.trim().is_empty()) else {
        return Err(json_response(400, r#"{"error":"source has no markdown body"}"#));
    };
    Ok((md, source.title.clone(), source.url.clone()))
}

/// Caps for the source-grounded chat pack (body + memory + crystal).
const FOCUS_BODY_CHARS: usize = 18_000;
const FOCUS_CARD_MAX: usize = 8;
const FOCUS_CARD_CHARS: usize = 900;
const FOCUS_UNIT_MAX: usize = 12;
const FOCUS_UNIT_CHARS: usize = 420;
const FOCUS_CLAIM_MAX: usize = 8;

/// Build the auto-injected context pack for "chat on this source":
/// document body + memory cards/units + citing crystal claims.
/// Returns `(pack, focus_meta)`. Missing body still yields a pack from memory
/// when present so chat-on remains useful for thin/empty sources.
fn build_source_focus_pack(
    state: &AppState,
    model: &IndexModel,
    sha: &str,
) -> Option<(String, ChatFocusMeta)> {
    let source = model.sources.iter().find(|s| s.sha256 == sha)?;
    let title = source
        .title
        .clone()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| "(untitled)".into());
    let url = source
        .url
        .clone()
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(|| "(none)".into());
    let body = source_markdown_for(state, model, sha)
        .ok()
        .map(|(md, _, _)| md)
        .unwrap_or_default();
    let body_clip: String = body.chars().take(FOCUS_BODY_CHARS).collect();
    let body_note = if body.chars().count() > FOCUS_BODY_CHARS {
        "\n…(body truncated for context window)"
    } else {
        ""
    };

    let evidence = state.current_evidence();
    let pack_dir = source.pack_dir.as_deref();
    let belongs =
        |row_sha: Option<&str>, row_pack: &str| row_sha == Some(sha) || pack_dir == Some(row_pack);

    let mut cards_block = String::new();
    let mut card_n = 0usize;
    if let Some(ev) = evidence.as_deref() {
        for c in ev
            .cards
            .iter()
            .filter(|c| belongs(c.source_sha256.as_deref(), &c.pack_dir))
            .take(FOCUS_CARD_MAX)
        {
            card_n += 1;
            let content: String = c.content.chars().take(FOCUS_CARD_CHARS).collect();
            cards_block.push_str(&format!(
                "### {}\n{}\n\n",
                if c.title.trim().is_empty() {
                    "(card)"
                } else {
                    c.title.trim()
                },
                content
            ));
        }
    }
    if cards_block.is_empty() {
        cards_block.push_str("(no memory cards for this source)\n");
    }

    let mut units_block = String::new();
    let mut unit_n = 0usize;
    if let Some(ev) = evidence.as_deref() {
        for u in ev
            .units
            .iter()
            .filter(|u| belongs(u.source_sha256.as_deref(), &u.pack_dir))
            .take(FOCUS_UNIT_MAX)
        {
            unit_n += 1;
            let quote = if !u.quote.trim().is_empty() {
                u.quote.as_str()
            } else {
                u.text.as_str()
            };
            let clip: String = quote.chars().take(FOCUS_UNIT_CHARS).collect();
            let line = u
                .line
                .map(|n| format!("L{n}"))
                .unwrap_or_else(|| "L?".into());
            units_block.push_str(&format!(
                "- [unit:{}] ({line}) {clip}\n",
                u.unit_id
            ));
        }
    }
    if units_block.is_empty() {
        units_block.push_str("(no grounded units for this source)\n");
    }

    let case_id = pack_dir.and_then(|d| {
        let s = d.trim_end_matches(['/', '\\']);
        s.rsplit(['/', '\\']).next().filter(|p| !p.is_empty())
    });
    let mut claims: Vec<&ovp_index::ClaimRow> = match case_id {
        Some(case) => model
            .claims
            .iter()
            .filter(|c| c.sources.iter().any(|s| s == case))
            .collect(),
        None => Vec::new(),
    };
    claims.sort_by_key(|c| {
        (
            match c.status {
                ovp_index::ClaimStatus::Durable => 0u8,
                ovp_index::ClaimStatus::Caveated => 1,
                _ => 2,
            },
            c.claim_id.clone(),
        )
    });
    let mut claims_block = String::new();
    let mut claim_n = 0usize;
    for c in claims.into_iter().take(FOCUS_CLAIM_MAX) {
        claim_n += 1;
        let key = c
            .claim_key
            .as_deref()
            .filter(|k| !k.is_empty())
            .unwrap_or(c.claim_id.as_str());
        let status = match c.status {
            ovp_index::ClaimStatus::Durable => "durable",
            ovp_index::ClaimStatus::Caveated => "caveated",
            _ => "other",
        };
        claims_block.push_str(&format!(
            "- [claim:{key}] ({status}) {}\n",
            c.claim.trim()
        ));
    }
    if claims_block.is_empty() {
        claims_block.push_str("(no crystal claims cite this source yet)\n");
    }

    let pack = format!(
        "[FOCUS CONTEXT — source-grounded chat]\n\
You are answering questions about ONE library source. Prefer the packs below \
(body, memory cards/units, citing crystals). Cite with [source:{sha}], [unit:…], \
[card:…], or [claim:…] when used. Vault-wide tools are allowed for comparison, \
but the primary answer must stay grounded in this source.\n\n\
## Source\n\
sha: {sha}\n\
title: {title}\n\
url: {url}\n\n\
## Body\n\
{body_clip}{body_note}\n\n\
## Memory cards ({card_n})\n\
{cards_block}\n\
## Grounded units ({unit_n})\n\
{units_block}\n\
## Citing crystals ({claim_n})\n\
{claims_block}"
    );

    let meta = ChatFocusMeta {
        source_sha: sha.to_string(),
        title: source.title.clone(),
        theme: None,
    };
    Some((pack, meta))
}

/// Caps for the theme-grounded chat pack — the claims ARE the content here,
/// so the claim budget is far larger than the source pack's.
const FOCUS_THEME_CLAIM_MAX: usize = 40;
const FOCUS_THEME_SOURCE_MAX: usize = 24;

/// Build the auto-injected context pack for "chat on this crystal theme":
/// the grounded topic-page synthesis (when one exists) + the theme's active
/// claims + the distinct sources they cite. Mirrors `build_source_focus_pack`.
/// Returns None for a theme with no active claims (nothing to ground on).
fn build_theme_focus_pack(
    state: &AppState,
    model: &IndexModel,
    theme: &str,
) -> Option<(String, ChatFocusMeta)> {
    let mut claims: Vec<&ovp_index::ClaimRow> = model
        .claims
        .iter()
        .filter(|c| {
            c.theme.as_deref() == Some(theme)
                && matches!(
                    c.status,
                    ovp_index::ClaimStatus::Durable | ovp_index::ClaimStatus::Caveated
                )
        })
        .collect();
    if claims.is_empty() {
        return None;
    }
    claims.sort_by_key(|c| {
        (
            match c.status {
                ovp_index::ClaimStatus::Durable => 0u8,
                _ => 1,
            },
            c.claim_id.clone(),
        )
    });
    let claim_total = claims.len();

    // case id → source row, for the distinct-source roster.
    let by_sha: HashMap<&str, &ovp_index::SourceRow> =
        model.sources.iter().map(|s| (s.sha256.as_str(), s)).collect();
    let case_to_sha: HashMap<&str, &str> = model
        .packs
        .iter()
        .filter_map(|p| {
            let case = p
                .pack_dir
                .trim_end_matches(['/', '\\'])
                .rsplit(['/', '\\'])
                .next()?;
            Some((case, p.source_sha256.as_deref()?))
        })
        .collect();

    let mut claims_block = String::new();
    let mut seen_sources: Vec<&str> = Vec::new();
    for c in claims.iter().take(FOCUS_THEME_CLAIM_MAX) {
        let key = c
            .claim_key
            .as_deref()
            .filter(|k| !k.is_empty())
            .unwrap_or(c.claim_id.as_str());
        let status = match c.status {
            ovp_index::ClaimStatus::Durable => "durable",
            _ => "caveated",
        };
        claims_block.push_str(&format!("- [claim:{key}] ({status}) {}\n", c.claim.trim()));
        for case in &c.sources {
            if let Some(sha) = case_to_sha.get(case.as_str())
                && !seen_sources.contains(sha)
            {
                seen_sources.push(sha);
            }
        }
    }
    let claim_note = if claim_total > FOCUS_THEME_CLAIM_MAX {
        format!("…({} more claims omitted)\n", claim_total - FOCUS_THEME_CLAIM_MAX)
    } else {
        String::new()
    };

    let mut sources_block = String::new();
    let source_n = seen_sources.len();
    for sha in seen_sources.iter().take(FOCUS_THEME_SOURCE_MAX) {
        let title = by_sha
            .get(*sha)
            .and_then(|s| s.title.as_deref())
            .filter(|t| !t.trim().is_empty())
            .unwrap_or("(untitled)");
        sources_block.push_str(&format!("- [source:{sha}] {title}\n"));
    }
    if sources_block.is_empty() {
        sources_block.push_str("(no linked sources)\n");
    }

    // Grounded topic-page synthesis, when crystal-theme-pages has woven one.
    let page_block = ovp_domain::crystal::theme_pages::ThemePagesFile::load(
        &state
            .vault_root
            .join(".ovp")
            .join("crystal")
            .join("theme_pages.json"),
    )
    .ok()
    .flatten()
    .and_then(|f| f.pages.into_iter().find(|p| p.label == theme))
    .map(|p| {
        let mut out = String::new();
        for sec in &p.sections {
            out.push_str(&format!("### {}\n{}\n\n", sec.heading, sec.body));
        }
        out
    })
    .filter(|s| !s.trim().is_empty())
    .unwrap_or_else(|| "(no synthesized topic page yet — reason from the claims)\n".into());

    let pack = format!(
        "[FOCUS CONTEXT — theme-grounded chat]\n\
You are answering questions about ONE crystal knowledge theme. Prefer the \
material below (topic-page synthesis, active claims, their sources). Cite \
with [claim:…] or [source:…] when used. Vault-wide tools are allowed for \
comparison, but the primary answer must stay grounded in this theme.\n\n\
## Theme\n\
{theme}\n\n\
## Topic page\n\
{page_block}\n\
## Active claims ({claim_total})\n\
{claims_block}{claim_note}\n\
## Cited sources ({source_n})\n\
{sources_block}"
    );

    let meta = ChatFocusMeta {
        source_sha: String::new(),
        title: Some(theme.to_string()),
        theme: Some(theme.to_string()),
    };
    Some((pack, meta))
}

/// `GET /api/source/:sha/work` — translation/summary archive status.
fn handle_source_work_get(state: &AppState, path: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let Some(sha) = source_sha_from_action_path(path, "work") else {
        return json_response(400, r#"{"error":"missing source sha"}"#);
    };
    let Some(model) = state.current_model() else {
        return json_response(503, r#"{"error":"index not available"}"#);
    };
    let (md, title, _url) = match source_markdown_for(state, &model, &sha) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let st = ovp_memory::source_work::load_status(
        &state.vault_root,
        &sha,
        title.as_deref(),
        &md,
    );
    let zh = ovp_memory::source_work::read_work_file(&state.vault_root, &st.work_rel, "zh.md");
    let summary =
        ovp_memory::source_work::read_work_file(&state.vault_root, &st.work_rel, "summary.md");
    json_response(
        200,
        &serde_json::json!({
            "work_rel": st.work_rel,
            "has_original": st.has_original,
            "has_zh": st.has_zh,
            "has_summary": st.has_summary,
            "primarily_english": st.primarily_english,
            "meta": st.meta,
            "zh": zh,
            "summary": summary,
        })
        .to_string(),
    )
}

fn parse_force_flag(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("force")?.as_bool())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Source-work queue (per-article translate/summarize)
// ---------------------------------------------------------------------------

fn handle_source_work_queue_get(state: &AppState) -> Response<std::io::Cursor<Vec<u8>>> {
    let snap = state.source_work_queue.snapshot();
    let notify = state.source_work_queue.take_notify_batch();
    let owner_pid = state.source_work_queue.worker_owner_pid();
    json_response(
        200,
        &serde_json::json!({
            "schema": snap.schema,
            "items": snap.items,
            "notify": notify,
            "worker": {
                "active_here": state.source_work_worker_here,
                "owner_pid": owner_pid,
                "this_pid": std::process::id(),
            },
        })
        .to_string(),
    )
}

fn handle_source_work_queue_enqueue(
    state: &AppState,
    body: &str,
) -> Response<std::io::Cursor<Vec<u8>>> {
    let parsed: ovp_memory::source_work_queue::EnqueueRequest = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(e) => {
            return json_response(
                400,
                &serde_json::json!({ "error": format!("invalid body: {e}") }).to_string(),
            );
        }
    };
    match state.source_work_queue.enqueue(parsed) {
        Ok(item) => json_response(200, &serde_json::json!({ "ok": true, "item": item }).to_string()),
        Err(e) => json_response(400, &serde_json::json!({ "error": e }).to_string()),
    }
}

fn handle_source_work_queue_reorder(
    state: &AppState,
    body: &str,
) -> Response<std::io::Cursor<Vec<u8>>> {
    let ids: Vec<String> = match serde_json::from_str::<serde_json::Value>(body) {
        Ok(v) => v
            .get("ids")
            .and_then(|a| a.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        Err(e) => {
            return json_response(
                400,
                &serde_json::json!({ "error": format!("invalid body: {e}") }).to_string(),
            );
        }
    };
    match state.source_work_queue.reorder(&ids) {
        Ok(snap) => json_response(200, &serde_json::json!({ "ok": true, "items": snap.items }).to_string()),
        Err(e) => json_response(400, &serde_json::json!({ "error": e }).to_string()),
    }
}

fn handle_source_work_queue_cancel(
    state: &AppState,
    path: &str,
) -> Response<std::io::Cursor<Vec<u8>>> {
    let id = path
        .trim_start_matches("/api/source-work/queue/")
        .trim_end_matches("/cancel")
        .trim_matches('/');
    if id.is_empty() {
        return json_response(400, r#"{"error":"missing id"}"#);
    }
    match state.source_work_queue.cancel(id) {
        Ok(item) => json_response(200, &serde_json::json!({ "ok": true, "item": item }).to_string()),
        Err(e) => json_response(400, &serde_json::json!({ "error": e }).to_string()),
    }
}

fn handle_source_work_queue_delete(
    state: &AppState,
    path: &str,
) -> Response<std::io::Cursor<Vec<u8>>> {
    let id = path.trim_start_matches("/api/source-work/queue/").trim_matches('/');
    if id.is_empty() || id.contains('/') {
        return json_response(400, r#"{"error":"missing id"}"#);
    }
    match state.source_work_queue.remove(id) {
        Ok(()) => json_response(200, r#"{"ok":true}"#),
        Err(e) => json_response(400, &serde_json::json!({ "error": e }).to_string()),
    }
}

/// Background loop: claim one article, run its wanted tasks (parallel), finish.
fn source_work_queue_worker(state: Arc<AppState>) {
    loop {
        state
            .source_work_queue
            .wait_for_work(std::time::Duration::from_secs(2));
        let Some(item) = state.source_work_queue.claim_next() else {
            continue;
        };
        let id = item.id.clone();
        // Every exit path of the item (early error returns AND a panic
        // anywhere in its lifecycle) falls through to the terminal cleanup
        // below. A panic must not kill this thread either: the process would
        // stay alive, keeping WORKER_LOCK and its claim, with no worker left
        // to claim anything (INV-686).
        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_source_work_item(&state, item)
        }));
        if run.is_err() {
            eprintln!("source-work-queue: worker panicked on {id}; recording failure");
        }
        // Ensure item status recomputed if both skipped oddly.
        state
            .source_work_queue
            .mark_task_skipped_if_not_wanted(&id);
        // Belt-and-suspenders: never leave a claimed article as `running`
        // after the worker moves on (panic / missing finish_task / etc.).
        // Do NOT move on until that terminal state is on disk. Recovery only
        // covers dead claimers, so an item this live process leaves `running`
        // would close claim_next's one-article gate for good (INV-686).
        while let Err(e) = state
            .source_work_queue
            .fail_still_running(&id, "worker finished without task result")
        {
            eprintln!("source-work-queue: cannot record the end of {id} yet ({e}); retrying");
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
    }
}

/// Run one claimed article's tasks to completion. Returns early on setup
/// errors after recording them; the caller does the terminal cleanup.
fn run_source_work_item(
    state: &Arc<AppState>,
    item: ovp_memory::source_work_queue::QueueItem,
) {
    use ovp_memory::source_work_queue::{TaskKind, TaskStatus};
    // Setup errors fail ONLY the tasks claim_next armed (wanted + Running),
    // the same gate the launch path uses below: an unwanted task or a
    // terminal sibling of a partial retry must keep its result (CodeRabbit
    // on #506).
    let armed_t = item.translate.wanted && item.translate.status == TaskStatus::Running;
    let armed_s = item.summarize.wanted && item.summarize.status == TaskStatus::Running;
    let fail_armed = |err: &str| {
        if armed_t {
            let _ = state
                .source_work_queue
                .finish_task(&item.id, TaskKind::Translate, Err(err.to_string()));
        }
        if armed_s {
            let _ = state
                .source_work_queue
                .finish_task(&item.id, TaskKind::Summarize, Err(err.to_string()));
        }
    };
    let Some(factory) = state.ask_client.clone() else {
        fail_armed("llm not configured");
        return;
    };
    let Some(model) = state.current_model() else {
        fail_armed("index not available");
        return;
    };
    let (md, title, url) = match source_markdown_for(state, &model, &item.sha256) {
        Ok(v) => v,
        Err(_) => {
            fail_armed("source markdown unavailable");
            return;
        }
    };
    // Prefer live title from the note when the queue item has none.
    let title = title.or(item.title.clone());
    let model_name = ovp_memory::ask::AskArgs::default().model_name;
    let vault = state.vault_root.clone();
    let q = Arc::clone(&state.source_work_queue);
    let id = item.id.clone();
    let sha = item.sha256.clone();
    let md_t = md.clone();
    let md_s = md;
    let title_t = title.clone();
    let title_s = title;
    let url_t = url.clone();
    let url_s = url;
    let force_t = item.translate.force;
    let force_s = item.summarize.force;
    // Run ONLY the tasks claim_next armed (Running): after a partial
    // retry the terminal sibling (Done / permanently Failed) must not
    // execute again — with force=true that would repeat a paid LLM call,
    // and a permanent sibling would be retried despite first-failure
    // terminal semantics (codex P2 on PR #411).
    let do_t = item.translate.wanted && item.translate.status == TaskStatus::Running;
    let do_s = item.summarize.wanted && item.summarize.status == TaskStatus::Running;
    let factory_t = factory.clone();
    let factory_s = factory;

    let mut handles = Vec::new();
    if do_t {
        let q = Arc::clone(&q);
        let id = id.clone();
        let vault = vault.clone();
        let sha = sha.clone();
        let model_name = model_name.clone();
        // Builder::spawn returns Err instead of panicking, so a refused
        // thread cannot unwind past an already-running sibling task (which
        // `handles` joins below) and free the one-article gate early.
        let spawned = std::thread::Builder::new().spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (|| {
                    let mut client = factory_t()?;
                    ovp_memory::source_work::translate_source(
                        &vault,
                        &sha,
                        title_t.as_deref(),
                        url_t.as_deref(),
                        &md_t,
                        client.as_mut(),
                        &model_name,
                        force_t,
                    )
                    .map(|_| ())
                })()
            }));
            let result = match result {
                Ok(r) => r,
                Err(_) => Err("translate task panicked".into()),
            };
            let _ = q.finish_task(&id, TaskKind::Translate, result);
        });
        match spawned {
            Ok(h) => handles.push(h),
            Err(e) => {
                let _ = state.source_work_queue.finish_task(
                    &item.id,
                    TaskKind::Translate,
                    Err(format!("cannot start task thread: {e}")),
                );
            }
        }
    } else {
        state
            .source_work_queue
            .mark_task_skipped_if_not_wanted(&id);
    }
    if do_s {
        let q = Arc::clone(&q);
        let id = id.clone();
        let vault = vault.clone();
        let sha = sha.clone();
        let model_name = model_name.clone();
        // Builder::spawn returns Err instead of panicking, so a refused
        // thread cannot unwind past an already-running sibling task (which
        // `handles` joins below) and free the one-article gate early.
        let spawned = std::thread::Builder::new().spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (|| {
                    let mut client = factory_s()?;
                    ovp_memory::source_work::summarize_source(
                        &vault,
                        &sha,
                        title_s.as_deref(),
                        url_s.as_deref(),
                        &md_s,
                        client.as_mut(),
                        &model_name,
                        force_s,
                    )
                    .map(|_| ())
                })()
            }));
            let result = match result {
                Ok(r) => r,
                Err(_) => Err("summarize task panicked".into()),
            };
            let _ = q.finish_task(&id, TaskKind::Summarize, result);
        });
        match spawned {
            Ok(h) => handles.push(h),
            Err(e) => {
                let _ = state.source_work_queue.finish_task(
                    &item.id,
                    TaskKind::Summarize,
                    Err(format!("cannot start task thread: {e}")),
                );
            }
        }
    } else {
        state
            .source_work_queue
            .mark_task_skipped_if_not_wanted(&id);
    }
    for h in handles {
        let _ = h.join();
    }
}

/// `POST /api/source/:sha/translate` — refined EN→zh archive (LLM).
fn handle_source_translate(
    state: &AppState,
    path: &str,
    body: &str,
) -> Response<std::io::Cursor<Vec<u8>>> {
    let Some(sha) = source_sha_from_action_path(path, "translate") else {
        return json_response(400, r#"{"error":"missing source sha"}"#);
    };
    let Some(factory) = state.ask_client.clone() else {
        return json_response(
            503,
            r#"{"error":"llm not configured","code":"llm_not_configured"}"#,
        );
    };
    let Some(model) = state.current_model() else {
        return json_response(503, r#"{"error":"index not available"}"#);
    };
    let (md, title, url) = match source_markdown_for(state, &model, &sha) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let force = parse_force_flag(body);
    let mut client = match factory() {
        Ok(c) => c,
        Err(e) => {
            return json_response(
                503,
                &serde_json::json!({ "error": e, "code": "llm_unavailable" }).to_string(),
            );
        }
    };
    let model_name = ovp_memory::ask::AskArgs::default().model_name;
    match ovp_memory::source_work::translate_source(
        &state.vault_root,
        &sha,
        title.as_deref(),
        url.as_deref(),
        &md,
        client.as_mut(),
        &model_name,
        force,
    ) {
        Ok(st) => {
            let zh =
                ovp_memory::source_work::read_work_file(&state.vault_root, &st.work_rel, "zh.md");
            json_response(
                200,
                &serde_json::json!({
                    "ok": true,
                    "work_rel": st.work_rel,
                    "has_zh": st.has_zh,
                    "meta": st.meta,
                    "zh": zh,
                })
                .to_string(),
            )
        }
        Err(e) => json_response(400, &serde_json::json!({ "error": e }).to_string()),
    }
}

/// `POST /api/source/:sha/summarize` — deep reading note (LLM).
fn handle_source_summarize(
    state: &AppState,
    path: &str,
    body: &str,
) -> Response<std::io::Cursor<Vec<u8>>> {
    let Some(sha) = source_sha_from_action_path(path, "summarize") else {
        return json_response(400, r#"{"error":"missing source sha"}"#);
    };
    let Some(factory) = state.ask_client.clone() else {
        return json_response(
            503,
            r#"{"error":"llm not configured","code":"llm_not_configured"}"#,
        );
    };
    let Some(model) = state.current_model() else {
        return json_response(503, r#"{"error":"index not available"}"#);
    };
    let (md, title, url) = match source_markdown_for(state, &model, &sha) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let force = parse_force_flag(body);
    let mut client = match factory() {
        Ok(c) => c,
        Err(e) => {
            return json_response(
                503,
                &serde_json::json!({ "error": e, "code": "llm_unavailable" }).to_string(),
            );
        }
    };
    let model_name = ovp_memory::ask::AskArgs::default().model_name;
    match ovp_memory::source_work::summarize_source(
        &state.vault_root,
        &sha,
        title.as_deref(),
        url.as_deref(),
        &md,
        client.as_mut(),
        &model_name,
        force,
    ) {
        Ok(st) => {
            let summary = ovp_memory::source_work::read_work_file(
                &state.vault_root,
                &st.work_rel,
                "summary.md",
            );
            json_response(
                200,
                &serde_json::json!({
                    "ok": true,
                    "work_rel": st.work_rel,
                    "has_summary": st.has_summary,
                    "meta": st.meta,
                    "summary": summary,
                })
                .to_string(),
            )
        }
        Err(e) => json_response(400, &serde_json::json!({ "error": e }).to_string()),
    }
}

fn handle_flow(state: &AppState) -> Response<std::io::Cursor<Vec<u8>>> {
    let model = match state.current_model() {
        Some(m) => m,
        None => return json_response(503, r#"{"error":"index not available"}"#),
    };

    json_response(200, &bodies::flow_body(&model).to_string())
}

/// GET /api/settings — read-only server/vault configuration for the System
/// page (B5, v1). Everything here is display data: the vault path, the index
/// projection's schema/date/counts (null when no index is built yet), whether
/// ask has an LLM behind it, the ask guardrails, and the server version.
/// Nothing is writable over HTTP — settings changes happen at the CLI.
fn handle_settings(state: &AppState) -> Response<std::io::Cursor<Vec<u8>>> {
    let model = state.current_model();
    let body = serde_json::json!({
        "vault_root": state.vault_root.display().to_string(),
        "schema_version": model.as_deref().map(|m| m.schema.clone()),
        "index_date": model.as_deref().map(|m| m.date.clone()),
        // Provenance stamp (P1): the wall-clock build instant, its run id, and
        // the server-computed age. The System page shows "as of <built_at> ·
        // N min ago" so `index_date` (a day string) can no longer stand in for
        // freshness.
        "built_at": model.as_deref().and_then(|m| m.built_at.clone()),
        "run_id": model.as_deref().and_then(|m| m.run_id.clone()),
        // Stage-4 observation window: which store served the model. Reading
        // it AFTER current_model() above means it reflects this very load.
        "serving_backend": *state.serving_backend.read().unwrap(),
        "age_seconds": model.as_deref().and_then(|m| age_seconds(m.built_at.as_deref())),
        "counts": model.as_deref().map(|m| serde_json::json!({
            "sources": m.totals.sources,
            "packs": m.totals.packs,
            "claims": m.totals.claims_durable + m.totals.claims_caveated,
        })),
        // LIVE queued backlog (01-Raw walk, TTL-cached) — the authoritative-now
        // figure the portal shows as "Queued", ticking down as a run drains the
        // inbox. `queued_at_build` is the projection's frozen end-of-run value,
        // kept for provenance ("live 159 · projection 175 as of <date>"); the
        // two legitimately differ mid-run. `queued_at_build` is null pre-index.
        "queued_live": state.live_queued_count(model.as_deref()),
        "queued_at_build": model.as_deref().map(|m| m.totals.queued),
        // Factory present (anthropic feature) AND a non-empty key in env or
        // providers.toml — matches when POST /api/ask will accept work.
        "llm_configured": state.ask_client.is_some()
            && api_key_configured(&state.vault_root),
        "ask_limits": {
            "timeout_secs": state.ask_timeout.as_secs(),
            "max_concurrent": state.ask_slots.max,
        },
        // Run-liveness heartbeat (OVP2 observability P0) so `schedule status`
        // and any client read the same last-run block uniformly. Read LIVE from
        // `.ovp/last-run.json` (NOT the baked index snapshot, which can be a
        // stale "running"). Null on a fresh vault. The client derives age from
        // started_at/ended_at + now — the server ships no `minutes_since`.
        "last_run": state.current_last_run(),
        // Build identity (operator finding: stale builds were undiagnosable):
        // was a bare package version; now version+git+built.
        "version": server_version(),
    });
    json_stamped(200, &body.to_string(), model.as_deref())
}

/// The request headers `POST /api/ask` validates — the endpoint triggers
/// paid LLM calls, so it gets cross-site hardening (see `handle_ask`).
struct AskHeaders {
    content_type: Option<String>,
    origin: Option<String>,
    /// Raw `Host` header (`hostname:port` or `[ipv6]:port`) for true
    /// same-origin checks when serving on a Tailscale / LAN IP.
    host: Option<String>,
}

impl AskHeaders {
    fn of(request: &tiny_http::Request) -> Self {
        let get = |name: &str| {
            request
                .headers()
                .iter()
                .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
                .map(|h| h.value.as_str().to_string())
        };
        Self {
            content_type: get("content-type"),
            origin: get("origin"),
            host: get("host"),
        }
    }
}

/// Split `host[:port]` or `[ipv6][:port]` into `(host, optional port)`.
fn split_host_port(authority: &str) -> Option<(String, Option<u16>)> {
    let authority = authority.trim();
    if authority.is_empty() {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (addr, after) = rest.split_once(']')?;
        if addr.is_empty() {
            return None;
        }
        let port = if after.is_empty() {
            None
        } else {
            let p = after.strip_prefix(':')?;
            if p.is_empty() {
                return None;
            }
            Some(p.parse().ok()?)
        };
        Some((addr.to_string(), port))
    } else {
        match authority.rsplit_once(':') {
            Some((h, p))
                if !h.is_empty() && !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) =>
            {
                Some((h.to_string(), Some(p.parse().ok()?)))
            }
            _ => Some((authority.to_string(), None)),
        }
    }
}

/// True when `Origin`'s host+port matches the request `Host` header
/// (case-insensitive host). Origin port defaults to 80/443 from the scheme
/// when omitted; a Host without an explicit port only matches those defaults.
fn origin_matches_host(origin: &str, host_header: &str) -> bool {
    let is_https = origin.starts_with("https://");
    let Some(rest) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let Some((o_host, o_port_opt)) = split_host_port(authority) else {
        return false;
    };
    let o_port = o_port_opt.unwrap_or(if is_https { 443 } else { 80 });

    let Some((h_host, h_port_opt)) = split_host_port(host_header) else {
        return false;
    };
    if !o_host.eq_ignore_ascii_case(&h_host) {
        return false;
    }
    match h_port_opt {
        Some(h_port) => h_port == o_port,
        // Browsers omit Host port for 80/443; reject non-default Origin ports.
        None => o_port == 80 || o_port == 443,
    }
}

/// `Origin` values a locally-served page legitimately sends: http(s) on a
/// loopback host. Any PORT is accepted — the vite dev server proxies /api
/// from its own port, so pinning the serve port would break `npm run dev`.
/// The trust boundary is "pages served from this machine"; `null` and
/// foreign hosts are rejected. Tailscale / LAN Origins are accepted via
/// [`origin_matches_host`] instead.
fn is_loopback_origin(origin: &str) -> bool {
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"));
    let Some(rest) = rest else {
        return false;
    };
    let host_port = rest.split('/').next().unwrap_or(rest);
    let host = if let Some(v6) = host_port.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

/// Bounded admission for `/api/ask` — the slot is acquired BEFORE any body
/// bytes are read (slow-loris posts must not pin reader threads), and a
/// saturated server answers 429 without spawning or reading anything.
fn admit_ask_slot(state: &AppState) -> Result<AskSlot, Response<std::io::Cursor<Vec<u8>>>> {
    state
        .ask_slots
        .try_acquire()
        .ok_or_else(|| json_response(429, r#"{"error":"ask busy","code":"ask_busy"}"#))
}

/// POST /api/ask `{"question": "..."}` — the portal Ask page (design §3.5).
/// Runs the `ovp-memory::ask` pipeline against the cached model/evidence
/// with the injected LLM client factory, saves the chat like `ovp2 ask
/// --save`, and answers `{answer, citations, verified, context_hits, chat}`.
/// The LLM call runs on a worker thread with a wall-clock guard; the whole
/// handler already sits on a detached thread (see `serve_loop`), so a slow
/// provider can never stall other requests.
///
/// Cross-site hardening (a webpage anywhere can POST at this host): the
/// body must be declared `application/json` — a CORS-"simple" text/plain
/// POST is refused with 415, and a real JSON POST from a foreign origin
/// needs a CORS preflight this server never grants. Belt-and-braces, any
/// attached `Origin` must be loopback OR match the request `Host`
/// (true same-origin — covers Tailscale / LAN IPs) — 403 otherwise.
/// The mutation-route guard: JSON content type + same-origin. A browser
/// will happily SEND a cross-site `text/plain` simple POST even though it
/// can't read the response — every state-changing route (ask, tag
/// decisions, source tag writes) must pass this first.
fn guard_json_same_origin(headers: &AskHeaders) -> Option<Response<std::io::Cursor<Vec<u8>>>> {
    let is_json = headers
        .content_type
        .as_deref()
        .and_then(|v| v.split(';').next())
        .map(|v| v.trim().eq_ignore_ascii_case("application/json"))
        .unwrap_or(false);
    if !is_json {
        return Some(json_response(
            415,
            r#"{"error":"content-type must be application/json"}"#,
        ));
    }
    if let Some(origin) = headers.origin.as_deref() {
        let same_origin = is_loopback_origin(origin)
            || headers
                .host
                .as_deref()
                .is_some_and(|h| origin_matches_host(origin, h));
        if !same_origin {
            return Some(json_response(
                403,
                r#"{"error":"cross-origin write rejected"}"#,
            ));
        }
    }
    None
}

fn handle_ask(
    state: &AppState,
    headers: &AskHeaders,
    body: &str,
    slot: AskSlot,
) -> Response<std::io::Cursor<Vec<u8>>> {
    if let Some(resp) = guard_json_same_origin(headers) {
        return resp;
    }
    if body.len() > MAX_POST_BODY_BYTES {
        return json_response(400, r#"{"error":"request body too large"}"#);
    }
    let parsed: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(e) => {
            let body = serde_json::json!({ "error": format!("invalid JSON body: {e}") });
            return json_response(400, &body.to_string());
        }
    };
    let question_raw = parsed
        .get("question")
        .and_then(|q| q.as_str())
        .map(str::trim)
        .unwrap_or("");
    if question_raw.is_empty() {
        return json_response(
            400,
            r#"{"error":"body must be {\"question\": \"<non-empty string>\"}"}"#,
        );
    }
    // Optional chat-on-this: auto-inject body + memory + crystal; keep the
    // user-visible question separate so history never stores the full pack.
    let focus_source = parsed
        .get("focus_source")
        .and_then(|s| s.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .map(str::to_string);
    // Theme-grounded variant ("chat on this knowledge"): claims + topic page
    // instead of one document. focus_source wins when both are sent.
    let focus_theme = parsed
        .get("focus_theme")
        .and_then(|s| s.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .map(str::to_string);
    let focus_built = focus_source
        .as_deref()
        .and_then(|sha| {
            state
                .current_model()
                .and_then(|model| build_source_focus_pack(state, &model, sha))
        })
        .or_else(|| {
            focus_theme.as_deref().and_then(|theme| {
                state
                    .current_model()
                    .and_then(|model| build_theme_focus_pack(state, &model, theme))
            })
        });
    let focus_meta = focus_built.as_ref().map(|(_, m)| m.clone());
    // Agent path: full pack + user question as one user message (tools still
    // available). Legacy path: pack goes in context_prefix so retrieval still
    // scores the raw question.
    let question_for_agent = if let Some((pack, _)) = focus_built.as_ref() {
        format!("{pack}\n\n[USER QUESTION]\n{question_raw}")
    } else {
        question_raw.to_string()
    };
    let question = question_for_agent.as_str();
    let context_prefix = focus_built
        .as_ref()
        .map(|(pack, _)| pack.clone())
        .filter(|_| !state.ask_agent); // only used on legacy path
    // Optional session stem: continue an existing `.ovp/chats/<chat>.md`
    // (append + multi-turn context). Invalid stems are ignored (new chat).
    let chat = parsed
        .get("chat")
        .and_then(|c| c.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && valid_chat_stem(s))
        .map(str::to_string);
    // Prior turns for LLM continuity (client-owned live thread). Cap so a
    // runaway body cannot blow the request.
    const MAX_HISTORY_TURNS: usize = 32;
    let history: Vec<AskHistoryTurn> = parsed
        .get("history")
        .and_then(|h| h.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let q = item.get("question")?.as_str()?.trim();
                    let a = item.get("answer")?.as_str()?.trim();
                    if q.is_empty() || a.is_empty() {
                        return None;
                    }
                    Some(AskHistoryTurn {
                        question: q.to_string(),
                        answer: a.to_string(),
                    })
                })
                .take(MAX_HISTORY_TURNS)
                .collect()
        })
        .unwrap_or_default();

    // Fail-loud config checks BEFORE spawning anything. The `code` field is
    // a stable machine-readable discriminator for the portal (the human
    // `error` text may change).
    let Some(factory) = state.ask_client.clone() else {
        return json_response(
            503,
            r#"{"error":"llm not configured","code":"llm_not_configured"}"#,
        );
    };
    // A3b (`ask_product_wiring-v1`): the FLAG-GATED agent path — BEFORE the
    // index check: a zero-tool capability turn must work on a fresh/unindexed
    // vault (tools report the missing index as honest unavailable coverage).
    if state.ask_agent {
        // The agent's session-id rules are STRICTER than the legacy chat-stem
        // rules — a supplied-but-invalid id must fail loudly, not silently
        // land in a fresh generated session (which would break replay).
        // ANY supplied non-null `chat` must be a valid session id — numbers,
        // empty strings, and malformed ids all fail loudly (silently landing
        // in a generated session would break continuation and replay).
        if let Some(raw) = parsed.get("chat")
            && !raw.is_null()
            && !raw
                .as_str()
                .map(str::trim)
                .is_some_and(ovp_memory::agent_transcript::valid_session_id)
        {
            return json_response(
                400,
                r#"{"error":"invalid chat session id (want [A-Za-z0-9_-]{1,64})","code":"invalid_chat"}"#,
            );
        }
        // Client retry key (A0 §3.7): a resend after a dropped response or
        // 504 replays the completed turn instead of paying for a second one.
        // Replay lookup is SESSION-LOCAL, so a key without a stable session
        // could never be found again — require `chat` alongside the key (a
        // chatless retry would silently bill a second turn otherwise). A
        // PRESENT but malformed key is a loud 400: silently dropping it would
        // strip the caller's replay protection.
        let raw_key = parsed.get("idempotency_key");
        let idempotency_key = raw_key
            .and_then(|k| k.as_str())
            .map(str::trim)
            .filter(|k| !k.is_empty() && k.len() <= 128)
            .map(str::to_string);
        if raw_key.is_some() && !raw_key.is_some_and(|k| k.is_null()) && idempotency_key.is_none()
        {
            return json_response(
                400,
                r#"{"error":"idempotency_key must be a non-empty string of at most 128 chars","code":"invalid_idempotency_key"}"#,
            );
        }
        if idempotency_key.is_some() && chat.is_none() {
            return json_response(
                400,
                r#"{"error":"idempotency_key requires a stable `chat` session id","code":"idempotency_needs_chat"}"#,
            );
        }
        return handle_ask_agent(
            state,
            question,
            question_raw,
            focus_meta,
            chat.as_deref(),
            idempotency_key.as_deref(),
            slot,
            factory,
        );
    }
    let Some(model) = state.current_model() else {
        return json_response(
            503,
            r#"{"error":"index not available","code":"index_unavailable"}"#,
        );
    };

    // The slot was acquired at admission (before the body was even read —
    // see serve_loop) and moves INTO the pipeline thread: even after the
    // guard 504s below, the still-running provider call keeps its slot
    // until it returns. Validation failures above drop it immediately.

    let evidence = state.current_evidence();
    let vault_root = state.vault_root.clone();
    // Legacy path: raw question for retrieval/intent; pack only for the LLM.
    let question = question_raw.to_string();

    let progress_session = chat.clone().unwrap_or_else(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        format!("rag-{now}")
    });
    let progress_map = Arc::clone(&state.ask_progress);
    {
        let mut feeds = progress_map.lock().unwrap();
        const MAX_RETAINED_FEEDS: usize = 64;
        if feeds.len() >= MAX_RETAINED_FEEDS {
            feeds.retain(|_, f| !f.done);
        }
        feeds.insert(
            progress_session.clone(),
            AskProgressFeed {
                events: vec![serde_json::json!({
                    "event": "stage",
                    "stage": "retrieving",
                    "summary": "Retrieving relevant knowledge...",
                })],
                done: false,
                generation: 1,
                started: true,
                stage: Some("retrieving".to_string()),
            },
        );
    }

    let p_map = Arc::clone(&progress_map);
    let p_sess = progress_session.clone();
    let on_stage = move |stage: &str, summary: &str| {
        let mut feeds = p_map.lock().unwrap();
        if let Some(feed) = feeds.get_mut(&p_sess) {
            feed.stage = Some(stage.to_string());
            feed.events.push(serde_json::json!({
                "event": "stage",
                "stage": stage,
                "summary": summary,
            }));
            if stage == "completed" {
                feed.done = true;
            }
        }
    };

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _slot = slot; // held for the WHOLE pipeline, freed on drop
        let result = run_ask(
            &factory,
            &model,
            evidence.as_deref(),
            &question,
            chat.as_deref(),
            &history,
            context_prefix.as_deref(),
            focus_meta.as_ref(),
            &vault_root,
            Some(&on_stage),
        );
        let _ = tx.send(result);
    });

    match rx.recv_timeout(state.ask_timeout) {
        Ok(Ok(payload)) => json_response(200, &payload.to_string()),
        Ok(Err(e)) if e == LLM_NOT_CONFIGURED => {
            // Factory is installed (feature on) but no key in env / providers.toml.
            json_response(
                503,
                r#"{"error":"llm not configured","code":"llm_not_configured"}"#,
            )
        }
        Ok(Err(e)) => {
            let body = serde_json::json!({ "error": e });
            json_response(502, &body.to_string())
        }
        Err(_) => {
            // Honest 504: recv_timeout does NOT cancel the provider call —
            // it finishes in the background (and still saves the chat).
            let body = serde_json::json!({
                "error": format!(
                    "no answer within {}s; the request was not cancelled and may \
                     still complete in the background",
                    state.ask_timeout.as_secs()
                ),
                "code": "ask_timeout",
            });
            json_response(504, &body.to_string())
        }
    }
}

/// The agent-path worker for /api/ask (candidate `ask_product_wiring-v1`).
///
/// Sessions live under `<vault>/.ovp/ask-sessions/`; the transcript is the
/// audit authority (A1b). The agent deadline is derived UNDER the HTTP guard
/// (`deadline_under_guard`): the loop's own timeout fires and the turn
/// commits BEFORE the transport guard abandons the request.
#[allow(clippy::too_many_arguments)]
fn handle_ask_agent(
    state: &AppState,
    // Full message for the model (may include focus pack).
    question: &str,
    // User-visible question saved to `.ovp/chats` (never the focus pack).
    display_question: &str,
    focus_meta: Option<ChatFocusMeta>,
    chat: Option<&str>,
    idempotency_key: Option<&str>,
    slot: AskSlot,
    factory: AskClientFactory,
) -> Response<std::io::Cursor<Vec<u8>>> {
    use ovp_memory::agent::{
        run_agent_turn_with_progress, AgentConfig, AgentError, AgentProgress,
    };
    use ovp_memory::agent_transcript::{valid_session_id, SessionStore};
    use ovp_memory::vault_tools::VaultTools;

    // Session id: the caller's (validated) or a generated one — returned in
    // the response so the client can continue the session
    // (`session_id_discipline`). A client that wants to POLL PROGRESS during
    // its FIRST turn should supply its own fresh id (any [A-Za-z0-9_-]{1,64}
    // string works; the store creates the session on first use) — the
    // generated id is only knowable from the blocking response. The atomic
    // counter makes same-millisecond generated ids collision-safe.
    static SESSION_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let session = match chat {
        Some(c) if valid_session_id(c) => c.to_string(),
        Some(_) | None => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let seq = SESSION_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // pid entropy: two server processes on one vault must not mint
            // the same id in the same millisecond.
            format!("agent-{now}-{}-{seq}", std::process::id())
        }
    };

    // Feed ownership belongs to the worker that actually ACQUIRES the session
    // lock: the engine emits `Started` only after lock+reload, so the sink
    // creates the feed there — a concurrent request that loses the lock never
    // emits and never touches the feed (its 409 carries no feed side effects).
    // The generation token guards the worker's final cleanup against a NEWER
    // turn having replaced the feed meanwhile.
    static FEED_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let generation =
        FEED_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // PENDING feed at admission: a poll during the pre-lock setup interval
    // must see a live feed for this session (done:false), not a stale or
    // missing one. Never touch a LIVE feed (a busy session's running turn
    // owns it; our 409 exits without side effects — cleanup is
    // generation-guarded).
    {
        let mut feeds = state.ask_progress.lock().unwrap();
        let stale = feeds.get(&session).is_none_or(|f| f.done);
        if stale {
            const MAX_RETAINED_FEEDS: usize = 64;
            if feeds.len() >= MAX_RETAINED_FEEDS {
                feeds.retain(|_, f| !f.done);
            }
            feeds.insert(
                session.clone(),
                AskProgressFeed {
                    events: vec![],
                    done: false,
                    generation,
                    started: false,
                    stage: Some("retrieving".to_string()),
                },
            );
        }
    }

    // Deadline strictly under the HTTP guard so the turn always CONCLUDES
    // (and commits its transcript) before the transport gives up. KNOWN
    // BOUND (ask_agent-v1 `deferred_to_model_surface`): a blocking live
    // model call cannot be interrupted mid-flight — transport retries can in
    // the worst case outlive this guard; the engine then discards the late
    // reply, commits an honest timeout turn, and releases the slot/lock when
    // the call returns. Propagating the remaining budget INTO the transport
    // is the ask_tool_protocol-v2 (model surface) work.
    let guard = state.ask_timeout;
    let admitted = std::time::Instant::now();

    let vault_root = state.vault_root.clone();
    let sessions_dir = vault_root.join(".ovp/ask-sessions");
    let progress_map = Arc::clone(&state.ask_progress);
    let chat_saves = Arc::clone(&state.chat_saves);
    let progress_session = session.clone();
    let question = question.to_string();
    let display_question = display_question.to_string();
    let response_session = session.clone();
    let request_key = idempotency_key.map(str::to_string);

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _slot = slot; // held for the WHOLE turn, freed on drop
        let result = (|| -> Result<serde_json::Value, String> {
            let mut store = SessionStore::open(&sessions_dir, &progress_session)
                .map_err(|e| e.to_string())?;
            // Durable replay BEFORE building the model client: a keyed retry
            // of a completed turn needs no provider access — it must succeed
            // even after credentials were removed.
            if let Some(key) = request_key.as_deref()
                && let Some(done) = store.completed_turn_for_key(key)
            {
                let trace: Vec<serde_json::Value> = store
                    .tool_trail_for_turn(&done.turn_id)
                    .into_iter()
                    .map(|(tool, _id, is_error, summary, arguments, note, hits)| {
                        serde_json::json!({
                            "tool": tool, "summary": summary, "ok": !is_error,
                            "args": args_brief(&arguments), "note": note,
                            "hits": ovp_memory::agent::progress_hits_json(&hits),
                        })
                    })
                    .collect();
                // Receipts recompute fine without a client (ledger + index
                // reads only) — a replayed response keeps the full shape.
                let records = ovp_api_projection::readers::load_active_records(
                    &vault_root,
                    &VaultLayout::new(),
                );
                let evidence = ovp_index::read_evidence(&vault_root).ok();
                let citations = match read_index(&vault_root).ok() {
                    Some(m) => agent_citations(&done.answer, &m, &records, evidence.as_ref()),
                    None => agent_citations_unindexed(&done.answer, &records),
                };
                // Export REPAIR: a committed turn whose chat save failed
                // would otherwise stay missing from History forever — every
                // keyed retry returns here, before the live path's save. If
                // the surface has no file at all for this session, save now
                // (same deliverable-only rule as the live path).
                let mut replay_save_error = None;
                if matches!(done.stopped_reason.as_str(), "final" | "need_user" | "refusal")
                    && !done.answer.is_empty()
                    && !ovp_memory::ask::agent_chat_contains_question(
                        &vault_root,
                        &response_session,
                        &display_question,
                    )
                {
                    let _save_guard = chat_saves.lock().unwrap();
                    if let Err(e) = ovp_memory::ask::save_agent_chat_turn_with_focus(
                        &vault_root,
                        &response_session,
                        &display_question,
                        &done.answer,
                        focus_meta.as_ref(),
                    ) {
                        replay_save_error = Some(e);
                    }
                }
                // Coverage is an EXECUTION artifact the transcript does not
                // persist — a replay reports null (unknown), never a
                // fabricated all-not_queried that would misdescribe the
                // original turn.
                let mut body = serde_json::json!({
                    "agent": true,
                    "answer": done.answer,
                    "citations": citations,
                    "coverage": serde_json::Value::Null,
                    "tool_trace": trace,
                    "chat": response_session,
                    "turn_id": done.turn_id,
                    "stopped_reason": done.stopped_reason,
                    // Replay does not re-derive the class (execution artifact
                    // — same rule as coverage): null, keeping the wire shape
                    // identical to the live path.
                    "failure_class": serde_json::Value::Null,
                    "idempotent_replay": true,
                    "usage": {
                        "input_tokens": done.input_tokens_total,
                        "output_tokens": done.output_tokens_total,
                    },
                });
                if let (Some(e), Some(obj)) = (replay_save_error, body.as_object_mut()) {
                    obj.insert("chat_save_error".into(), serde_json::json!(e));
                }
                return Ok(body);
            }
            let mut client = factory()?;
            // `coordinated cap`: the tools refuse anything the agent's
            // per-result budget would blind-truncate.
            // Deadline shares the ADMISSION clock with the HTTP guard: the
            // preprocessing above (client build, store open) already spent
            // from it, so the loop's timeout still fires before the guard.
            // No floor — a guard shorter than the margin yields a near-zero
            // budget and an honest immediate timeout turn, never a 504
            // before the commit.
            let deadline = guard
                .saturating_sub(Duration::from_secs(15))
                .saturating_sub(admitted.elapsed());
            let cfg = AgentConfig {
                model: ovp_memory::ask::AskArgs::default().model_name,
                system: ovp_memory::agent_policy::AGENT_POLICY.to_string(),
                // Agent answers synthesize across layers (multi-section,
                // bilingual) and routinely overflow the legacy 2048 cap —
                // a MaxTokens final reply surfaces as an honest model_error,
                // so headroom here is product quality, not cosmetics.
                max_tokens: 4096,
                // Recall investigations legitimately chain search → get →
                // read → verify; the engine default (6) ended a live turn
                // mid-investigation as max_rounds. The wall-clock deadline
                // stays the authority — rounds are the auxiliary bound.
                max_rounds: 10,
                deadline,
                ..AgentConfig::default()
            };
            let mut tools = VaultTools::new(&vault_root)
                .with_result_cap(cfg.max_result_bytes.saturating_sub(2 * 1024));
            if let Some(settings) = ovp_app::decisions::load_optional_settings(&vault_root).map_err(|e|e.to_string())? {
                tools = tools.with_decision_reranker(ovp_memory::decision_rerank::DecisionReranker::new(
                    &vault_root, settings, Arc::new(ovp_app::decisions::SearchDecisionFactory),
                    response_session.clone(),
                ).map_err(|e|e.to_string())?);
            }
            const MAX_PROGRESS_EVENTS: usize = 256;
            let sink = |ev: AgentProgress| {
                let json = match &ev {
                    AgentProgress::Started { turn_id } => {
                        serde_json::json!({"event": "started", "turn_id": turn_id})
                    }
                    AgentProgress::ToolStarted { tool_call_id, tool, arguments } => {
                        serde_json::json!({
                            "event": "tool_started", "tool": tool,
                            "tool_call_id": tool_call_id,
                            // Display-only narration ("what am I searching"),
                            // derived server-side — never the raw args object.
                            "args": args_brief(arguments),
                        })
                    }
                    AgentProgress::ToolFinished {
                        tool_call_id,
                        tool,
                        is_error,
                        summary,
                        note,
                        hits,
                    } => {
                        // Compact involved-entity nodes for the live process
                        // graph during search.
                        serde_json::json!({
                            "event": "tool_finished", "tool": tool,
                            "tool_call_id": tool_call_id, "ok": !is_error,
                            "summary": summary, "note": note,
                            "hits": ovp_memory::agent::progress_hits_json(hits),
                        })
                    }
                    // The advertised terminal protocol is final | error: a
                    // deliverable stop (final answer, refusal, best-effort
                    // round cap) is `final`; runtime failures are `error` —
                    // both carry stopped_reason for precise clients.
                    AgentProgress::Finished { turn_id, stopped_reason } => {
                        use ovp_memory::agent::StoppedReason as SR;
                        let event = match stopped_reason {
                            SR::Final | SR::NeedUser | SR::Refusal | SR::MaxRounds => "final",
                            SR::Timeout | SR::ToolError | SR::ModelError => "error",
                        };
                        serde_json::json!({
                            "event": event, "turn_id": turn_id,
                            "stopped_reason": stopped_reason.as_str()
                        })
                    }
                };
                let mut feeds = progress_map.lock().unwrap();
                if matches!(ev, AgentProgress::Started { .. }) {
                    // We hold the session lock (Started fires after
                    // acquisition) — take over the feed: our own pending one,
                    // another admission's pending one (it lost the lock), or
                    // a finished turn's. A live STARTED feed cannot belong to
                    // anyone else while we hold the lock.
                    feeds.insert(
                        progress_session.clone(),
                        AskProgressFeed {
                            events: vec![json],
                            done: false,
                            generation,
                            started: true,
                            stage: Some("retrieving".to_string()),
                        },
                    );
                    return;
                }
                let Some(feed) = feeds.get_mut(&progress_session) else {
                    return;
                };
                if feed.generation != generation {
                    return; // a newer turn owns this feed now
                }
                match &ev {
                    AgentProgress::ToolStarted { .. } => {
                        feed.stage = Some("retrieving".to_string());
                    }
                    AgentProgress::ToolFinished { .. } => {
                        feed.stage = Some("ranking".to_string());
                    }
                    AgentProgress::Finished { .. } => {
                        feed.stage = Some("completed".to_string());
                    }
                    _ => {}
                }
                let terminal = matches!(ev, AgentProgress::Finished { .. });
                // The terminal event ALWAYS lands — nonterminal events keep
                // one slot reserved for it.
                if terminal {
                    if feed.events.len() >= MAX_PROGRESS_EVENTS {
                        feed.events.pop();
                    }
                    feed.events.push(json);
                    feed.done = true;
                } else if feed.events.len() < MAX_PROGRESS_EVENTS - 1 {
                    feed.events.push(json);
                }
            };
            let outcome = run_agent_turn_with_progress(
                client.as_mut(),
                &mut tools,
                &mut store,
                &question,
                request_key.as_deref(),
                &cfg,
                Some(&sink),
            )
            .map_err(|e| match e {
                AgentError::SessionBusy => "session busy".to_string(),
                AgentError::Store(d) => d,
            })?;

            let records = ovp_api_projection::readers::load_active_records(
                &vault_root,
                &VaultLayout::new(),
            );
            // Verify against the SAME index snapshot the tools served from —
            // a mid-turn rebuild must not let verification disagree with what
            // the model actually saw. No snapshot (unindexed vault) → source
            // citations resolve as unverified, honestly.
            let snapshot = tools.index_snapshot();
            let evidence_for_receipts = ovp_index::read_evidence(&vault_root).ok();
            let citations = match snapshot.as_deref() {
                Some(m) => agent_citations(&outcome.answer, m, &records, evidence_for_receipts.as_ref()),
                None => agent_citations_unindexed(&outcome.answer, &records),
            };
            let coverage = tools.coverage();
            let trace: Vec<serde_json::Value> = outcome
                .tool_trace
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "tool": t.tool, "summary": t.summary, "ok": !t.is_error,
                        // 复盘 detail: what was asked, what came back — the
                        // post-answer trail must not degrade to bare names.
                        "args": args_brief(&t.arguments),
                        "note": t.result_note,
                        "hits": ovp_memory::agent::progress_hits_json(&t.hits),
                    })
                })
                .collect();
            // History parity (A3d gate P1): the JSONL session transcript is
            // the audit record, but /api/chats and the Ask history rail read
            // `.ovp/chats/*.md` — an answered turn lands there too. Only a
            // turn that actually RAN saves (the replay branch above returns
            // earlier, so a keyed retry never double-appends). A save
            // failure is reported, never silent and never fatal.
            let mut body = serde_json::json!({
                "agent": true,
                "answer": outcome.answer,
                "citations": citations,
                "coverage": coverage,
                "tool_trace": trace,
                "chat": response_session,
                "turn_id": outcome.turn_id,
                "stopped_reason": outcome.stopped_reason.as_str(),
                // Set on model_error only: ovp_llm::failure_class slug so the
                // portal can show a targeted fix hint (auth/rate_limited/…)
                // instead of a bare "model error".
                "failure_class": outcome.failure_class,
                "usage": {
                    "input_tokens": outcome.input_tokens_total,
                    "output_tokens": outcome.output_tokens_total,
                },
            });
            // Only DELIVERABLE outcomes enter saved history: replay cannot
            // restore stopped_reason, so a timeout narration or truncated
            // model_error text would read as a successful answer after
            // refresh. Failed turns stay visible live (trail + stop note)
            // and in the audit transcript.
            let deliverable = matches!(
                outcome.stopped_reason,
                ovp_memory::agent::StoppedReason::Final
                    | ovp_memory::agent::StoppedReason::NeedUser
                    | ovp_memory::agent::StoppedReason::Refusal
            );
            // An engine-level replay (a racing request completed this keyed
            // turn mid-flight) ran nothing here — the racer owns the save.
            if deliverable && !outcome.idempotent_replay && !outcome.answer.is_empty() {
                let _save_guard = chat_saves.lock().unwrap();
                if let Err(e) = ovp_memory::ask::save_agent_chat_turn_with_focus(
                    &vault_root,
                    &response_session,
                    &display_question,
                    &outcome.answer,
                    focus_meta.as_ref(),
                ) && let Some(obj) = body.as_object_mut()
                {
                    obj.insert("chat_save_error".into(), serde_json::json!(e));
                }
            }
            Ok(body)
        })();
        // Whatever happened, OUR turn's feed must not stay live forever —
        // guarded by the generation token so a newer turn's feed (same
        // session) is never stomped, and a lock-losing worker (never
        // Started) touches nothing.
        {
            let mut feeds = progress_map.lock().unwrap();
            if let Some(feed) = feeds.get_mut(&progress_session)
                && feed.generation == generation
            {
                feed.done = true;
                if result.is_err() {
                    feed.events.push(serde_json::json!({"event": "error"}));
                }
            }
        }
        let _ = tx.send(result);
    });

    match rx.recv_timeout(state.ask_timeout) {
        Ok(Ok(payload)) => json_response(200, &payload.to_string()),
        Ok(Err(e)) if e == LLM_NOT_CONFIGURED => json_response(
            503,
            r#"{"error":"llm not configured","code":"llm_not_configured"}"#,
        ),
        Ok(Err(e)) if e == "session busy" => json_response(
            409,
            r#"{"error":"a turn is already running on this session","code":"ask_session_busy"}"#,
        ),
        Ok(Err(e)) => {
            let body = serde_json::json!({ "error": e });
            json_response(502, &body.to_string())
        }
        Err(_) => {
            // The agent deadline sits under this guard, so reaching here means
            // something pathological — the honest message matches the legacy
            // path (the turn is not cancelled; the transcript still commits).
            let body = serde_json::json!({
                "error": format!(
                    "no answer within {}s; the turn was not cancelled and its \
                     transcript will still commit",
                    state.ask_timeout.as_secs()
                ),
                "code": "ask_timeout",
            });
            json_response(504, &body.to_string())
        }
    }
}

/// The server's build identity: package version + git hash (+dirty) + build
/// instant, stamped by build.rs. Every surface that wonders "am I stale?"
/// reads this — /api/ask/status (index-free) and /api/settings both carry it.
fn server_version() -> serde_json::Value {
    serde_json::json!({
        "server": env!("CARGO_PKG_VERSION"),
        "git": env!("OVP_GIT_HASH"),
        "built": env!("OVP_BUILD_TIME"),
    })
}

/// `GET /api/ask/session/<chat>` — the saved-chat surface's bridge to the
/// AUDIT transcript: every completed turn with its question, answer, stop
/// status, and per-call trail (args narration + result stats). History
/// replay renders agent conversations from this instead of the minimal
/// markdown, so the 复盘 detail survives a reload. Unknown/legacy chats
/// answer empty turns (the UI falls back to markdown parsing).
fn handle_ask_session(state: &AppState, path: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    // Session ids are [A-Za-z0-9_-] — nothing to percent-decode.
    let chat = path.trim_start_matches("/api/ask/session/").to_string();
    if !ovp_memory::agent_transcript::valid_session_id(&chat) {
        return json_response(
            400,
            r#"{"error":"invalid chat session id","code":"invalid_chat"}"#,
        );
    }
    let sessions_dir = state.vault_root.join(".ovp").join("ask-sessions");
    // No session file = a legacy (markdown-only) chat — an empty reply, not
    // an error, and nothing is created on disk for a read.
    if !sessions_dir.join(format!("{chat}.jsonl")).is_file() {
        return json_response(200, r#"{"turns":[]}"#);
    }
    let store = match ovp_memory::agent_transcript::SessionStore::open(&sessions_dir, &chat) {
        Ok(s) => s,
        Err(e) => {
            return json_response(
                500,
                &format!(r#"{{"error":{}}}"#, json_str(&format!("session read: {e}"))),
            );
        }
    };
    // Server-resolved citation receipts per turn — the SAME resolver as the
    // live answer path. Replay surfaces must never reconstruct citations
    // from answer text with weaker data (2026-08-07 operator report: every
    // client-side reconstruction showed raw unit ids / dead links; this is
    // the one-resolver consolidation).
    let records = ovp_api_projection::readers::load_active_records(
        &state.vault_root,
        &VaultLayout::new(),
    );
    let model = state.current_model();
    let evidence = state.current_evidence();
    let turns: Vec<serde_json::Value> = store
        .completed_turns()
        .into_iter()
        .map(|(turn_id, question, answer, stopped_reason)| {
            let trail: Vec<serde_json::Value> = store
                .tool_trail_for_turn(&turn_id)
                .into_iter()
                .map(|(tool, _id, is_error, summary, arguments, note, hits)| {
                    serde_json::json!({
                        "tool": tool, "ok": !is_error, "summary": summary,
                        "args": args_brief(&arguments), "note": note,
                        "hits": ovp_memory::agent::progress_hits_json(&hits),
                    })
                })
                .collect();
            // Transcript may hold the full focus pack (model input). Product
            // surfaces only the human question after `[USER QUESTION]`.
            let visible_q = user_visible_ask_question(&question);
            let citations = match model.as_deref() {
                Some(m) => agent_citations(&answer, m, &records, evidence.as_deref()),
                None => agent_citations_unindexed(&answer, &records),
            };
            serde_json::json!({
                "turn_id": turn_id,
                "question": visible_q,
                "answer": answer,
                "stopped_reason": stopped_reason,
                "citations": citations,
                "tool_trace": trail,
            })
        })
        .collect();
    json_response(200, &serde_json::json!({"turns": turns}).to_string())
}

/// Strip server-injected focus pack from a transcript question for product UI.
fn user_visible_ask_question(raw: &str) -> String {
    const MARKER: &str = "[USER QUESTION]";
    if let Some(idx) = raw.find(MARKER) {
        return raw[idx + MARKER.len()..].trim().to_string();
    }
    if raw.trim_start().starts_with("[FOCUS CONTEXT") {
        return String::new();
    }
    raw.to_string()
}

/// `GET /api/ask/progress?chat=<session>` — the minimal A0 §3.7 progress feed.
/// Unknown or finished sessions answer an EMPTY done feed (no 404 fishing on
/// session ids).
fn handle_ask_progress(state: &AppState, url: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let chat = url
        .split_once('?')
        .map(|(_, q)| q)
        .and_then(|q| {
            q.split('&')
                .find_map(|kv| kv.strip_prefix("chat="))
                .map(str::to_string)
        })
        .unwrap_or_default();
    let feeds = state.ask_progress.lock().unwrap();
    let body = match feeds.get(&chat) {
        // `started` distinguishes a PENDING admission (setup/lock phase)
        // from a running turn — a poller can show "connecting…" vs live
        // tool activity.
        Some(feed) => {
            let stage = feed.stage.as_deref().unwrap_or(if feed.done {
                "completed"
            } else if feed.started {
                "retrieving"
            } else {
                "pending"
            });
            serde_json::json!({
                "events": feed.events,
                "done": feed.done,
                "started": feed.started,
                "stage": stage,
            })
        }
        None => serde_json::json!({
            "events": [],
            "done": true,
            "started": false,
            "stage": "completed",
        }),
    };
    json_response(200, &body.to_string())
}

/// The worker side of /api/ask: build the client, run the pipeline (chat
/// always saved — parity with `ovp2 ask --save`), shape the JSON payload.
/// `chat` + `history` continue a multi-turn session (one history entry).
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn run_ask(
    factory: &AskClientFactory,
    model: &IndexModel,
    evidence: Option<&EvidenceModel>,
    question: &str,
    chat: Option<&str>,
    history: &[AskHistoryTurn],
    context_prefix: Option<&str>,
    focus: Option<&ChatFocusMeta>,
    vault_root: &std::path::Path,
    on_stage: Option<&dyn Fn(&str, &str)>,
) -> Result<serde_json::Value, String> {
    let mut client = factory()?;
    let args = AskArgs {
        question: question.to_string(),
        save_chat: true,
        chat: chat.map(str::to_string),
        history: history.to_vec(),
        context_prefix: context_prefix.map(str::to_string),
        focus: focus.cloned(),
        ..Default::default()
    };
    let result = ovp_memory::ask::ask_with_optional_evidence_with_progress(
        model,
        evidence,
        client.as_mut(),
        &args,
        vault_root,
        on_stage,
    )?;
    Ok(ask_response_json(model, &result))
}

/// Shape the /api/ask response. `citations` lists the keys the answer
/// actually cites, in first-appearance order (the UI numbers its `[1][2]`
/// markers by this order); each entry resolves to the evidence item behind
/// it, with a portal deep link: claims → `/knowledge#<claim_id>`,
/// cards/units → `/library/<sha>` via the pack lookup. Legacy packs without
/// a source sha get NO link (never a 404 target); citations the verifier
/// could not back get `verified: false`.
fn ask_response_json(model: &IndexModel, result: &AskResult) -> serde_json::Value {
    let pack_sha: HashMap<&str, &str> = model
        .packs
        .iter()
        .filter_map(|p| Some((p.pack_dir.as_str(), p.source_sha256.as_deref()?)))
        .collect();
    let missing: HashSet<&str> = result
        .verification
        .as_ref()
        .map(|r| r.missing.iter().map(String::as_str).collect())
        .unwrap_or_default();

    let citations: Vec<serde_json::Value> = citations_in_order(&result.answer)
        .into_iter()
        .map(|key| {
            let item = result.evidence.iter().find(|e| citation_key(e) == key);
            let verified = item.is_some() && !missing.contains(key.as_str());
            match item {
                Some(item) => serde_json::json!({
                    "id": key,
                    "kind": kind_str(item.kind),
                    "title": item.title,
                    "snippet": citation_snippet(item),
                    "link_target": citation_link(item, &pack_sha, model),
                    "verified": verified,
                }),
                // Cited but never supplied as evidence — surfaced so the UI
                // can render the warn pill instead of dropping the marker.
                None => serde_json::json!({
                    "id": key,
                    "kind": key.split(':').next().unwrap_or(""),
                    "title": serde_json::Value::Null,
                    "snippet": serde_json::Value::Null,
                    "link_target": serde_json::Value::Null,
                    "verified": false,
                }),
            }
        })
        .collect();

    serde_json::json!({
        "answer": result.answer,
        "citations": citations,
        "verified": result.verification,
        "context_hits": result.context_hits,
        "intent": result.intent.as_str(),
        "chat": result
            .chat_file
            .as_deref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str()),
    })
}

fn kind_str(kind: EvidenceKind) -> &'static str {
    match kind {
        EvidenceKind::Unit => "unit",
        EvidenceKind::Card => "card",
        EvidenceKind::Claim => "claim",
        EvidenceKind::Source => "source",
    }
}

/// Short display text for a citation panel entry: the exact quote for
/// units, the body payload (sans the `Content:`/`Claim:` field prefix) for
/// cards and claims. Char-safe clipped.
fn citation_snippet(item: &EvidenceItem) -> String {
    const MAX: usize = 240;
    let raw = match (&item.quote, item.kind) {
        (Some(quote), EvidenceKind::Unit) => quote.as_str(),
        _ => item
            .body
            .lines()
            .next()
            .map(|l| {
                l.strip_prefix("Claim: ")
                    .or_else(|| l.strip_prefix("Content: "))
                    .or_else(|| l.strip_prefix("Text: "))
                    .unwrap_or(l)
            })
            .unwrap_or(""),
    };
    if raw.chars().count() <= MAX {
        return raw.to_string();
    }
    let mut clipped: String = raw.chars().take(MAX - 1).collect();
    clipped.push('…');
    clipped
}

/// Portal deep link for a citation (or None — the sha-guard: legacy packs
/// without a source sha must not produce a dead `/library/...` link).
fn citation_link(
    item: &EvidenceItem,
    pack_sha: &HashMap<&str, &str>,
    model: &IndexModel,
) -> Option<String> {
    match item.kind {
        EvidenceKind::Claim => {
            // Claim evidence ids are now the STABLE ck- ledger key, but the
            // portal's claim-card anchors are keyed by claim_id — resolve the
            // key back through the model so the link lands on the card
            // instead of an unknown anchor (codex P1). Older indexes (no
            // claim_key) pass the id through unchanged. When the RESOLVED
            // claim_id is shared by several rows the anchor is ambiguous and
            // could open the wrong claim — no link then (round-3 P1; the
            // citation stays visible and auditable, just unclickable — same
            // degradation the theme-page chips use).
            let anchor = model
                .claims
                .iter()
                .find(|c| c.claim_key.as_deref() == Some(item.id.as_str()))
                .map(|c| c.claim_id.as_str())
                .unwrap_or(item.id.as_str());
            let occurrences = model.claims.iter().filter(|c| c.claim_id == anchor).count();
            if occurrences > 1 {
                return None;
            }
            Some(format!("/knowledge#{anchor}"))
        }
        EvidenceKind::Source => {
            // id is the source sha256 for find-source hits.
            if item.id.trim().is_empty() {
                None
            } else {
                Some(format!("/library/{}", item.id))
            }
        }
        EvidenceKind::Card | EvidenceKind::Unit => {
            let pack_dir = item.path.as_deref()?.strip_suffix("/reader.md")?;
            let sha = pack_sha.get(pack_dir)?;
            Some(format!("/library/{sha}"))
        }
    }
}

fn chats_dir(state: &AppState) -> PathBuf {
    // Same location `ovp-memory::ask` writes to (`.ovp/chats/<ts>.md`).
    state.vault_root.join(".ovp").join("chats")
}

/// GET /api/chats — saved ask transcripts, newest first:
/// `[{name, mtime, focus_source?, focus_title?, preview?}]`.
/// A vault without any chats answers an empty list, not an error.
fn handle_chats_list(state: &AppState) -> Response<std::io::Cursor<Vec<u8>>> {
    let mut rows: Vec<(u64, String, PathBuf)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(chats_dir(state)) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let mtime = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            rows.push((mtime, name.to_string(), path));
        }
    }
    rows.sort_by_key(|b| std::cmp::Reverse(b.0));
    let list: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|(mtime, name, path)| {
            let (focus_source, focus_theme, focus_title, preview) =
                std::fs::read_to_string(&path)
                    .ok()
                    .map(|md| parse_chat_surface_meta(&md))
                    .unwrap_or((None, None, None, None));
            let mut obj = serde_json::json!({ "name": name, "mtime": mtime });
            if let Some(map) = obj.as_object_mut() {
                if let Some(sha) = focus_source {
                    map.insert("focus_source".into(), serde_json::json!(sha));
                }
                if let Some(theme) = focus_theme {
                    map.insert("focus_theme".into(), serde_json::json!(theme));
                }
                if let Some(title) = focus_title {
                    map.insert("focus_title".into(), serde_json::json!(title));
                }
                if let Some(p) = preview {
                    map.insert("preview".into(), serde_json::json!(p));
                }
            }
            obj
        })
        .collect();
    let body = serde_json::to_string(&list).unwrap_or_else(|_| "[]".into());
    json_response(200, &body)
}

/// GET /api/chats/:name — one saved transcript as raw markdown (the client
/// renders it with the same escape-first renderer as source bodies). Names
/// are single path components; anything else is rejected, never joined.
fn handle_chat_detail(state: &AppState, path: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let name = url_decode(path.strip_prefix("/api/chats/").unwrap_or(""));
    let name = name.strip_suffix(".md").unwrap_or(&name);
    let valid = !name.is_empty()
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !valid {
        return json_response(400, r#"{"error":"invalid chat name"}"#);
    }
    match std::fs::read_to_string(chats_dir(state).join(format!("{name}.md"))) {
        Ok(md) => {
            let header =
                Header::from_bytes("Content-Type", "text/markdown; charset=utf-8").unwrap();
            Response::from_data(md.into_bytes())
                .with_header(header)
                .with_status_code(200)
        }
        Err(_) => json_response(404, r#"{"error":"chat not found"}"#),
    }
}

/// Result of static-path resolution — kept separate from `Response` so the
/// routing precedence is testable on content, not just status codes.
enum Resolved {
    File {
        body: Vec<u8>,
        content_type: &'static str,
    },
    BadRequest,
    NotFound,
}

fn serve_static(state: &AppState, url_path: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    match resolve_static(state, url_path) {
        Resolved::File { body, content_type } => {
            // HTML (the SPA shell + legacy console pages) must NEVER be cached:
            // the browser has to re-fetch index.html on every load so it picks
            // up the new content-hashed asset URLs after a rebuild/deploy —
            // otherwise a stale cached shell keeps pointing at old JS and the
            // portal "won't update" until a manual hard reload. Content-hashed
            // assets (assets/index-<hash>.js|css, fonts) are immutable: their
            // URL changes when content changes, so cache them for a year.
            let cache_control = if content_type.starts_with("text/html") {
                "no-cache, must-revalidate"
            } else {
                "public, max-age=31536000, immutable"
            };
            // Vite emits `crossorigin` on module scripts / stylesheets. In the
            // desktop WKWebView that forces CORS mode even for same-origin
            // loads — without ACAO the JS never executes and the portal is a
            // blank white page (Chrome is more lenient; 2026-07-31 repro).
            Response::from_data(body)
                .with_header(Header::from_bytes("Content-Type", content_type).unwrap())
                .with_header(Header::from_bytes("Cache-Control", cache_control).unwrap())
                .with_header(Header::from_bytes("Access-Control-Allow-Origin", "*").unwrap())
                .with_status_code(200)
        }
        Resolved::BadRequest => text_response(400, "Bad Request"),
        Resolved::NotFound => text_response(404, "Not Found"),
    }
}

/// Static routing precedence (portal v2 B1) — the SPA owns the site root,
/// legacy generated pages stay reachable by exact filename:
///
/// 1. `/api/*` never reaches here (dispatched in `run_server` first).
/// 2. `/legacy-index.html` → the OLD generated console index
///    (`<vault>/.ovp/console/index.html`), kept reachable after the SPA
///    took over `/`.
/// 3. SPA app build, exact file: deployed `<vault>/.ovp/console/app/`
///    first, then the `--viz-dir` overlay. `/` maps to `index.html`, so
///    the portal is the root whenever an app build is present.
/// 4. Legacy console file under `<vault>/.ovp/console/` by exact filename
///    (`ops.html`, `audit.html`, `candidates.html`, pre-B1 `/viz/*`
///    assets, …). Without any app build this also serves the old console
///    index at `/` — backward compatible.
/// 5. Extensionless paths are SPA client routes (`/library`,
///    `/library/:sha`, `/search`, old `/viz/graph` deep links) → the SPA
///    `index.html`; the router takes over. Paths WITH an extension that
///    missed on disk are plain 404s.
fn resolve_static(state: &AppState, url_path: &str) -> Resolved {
    let console_dir = state.console_dir();

    // Deep links like /library?c=pinboard carry a query string; file
    // lookup (and client-route detection) must see the path only.
    let url_path = url_path.split('?').next().unwrap_or(url_path);
    let relative = if url_path == "/" || url_path.is_empty() {
        "index.html"
    } else {
        url_path.trim_start_matches('/')
    };

    // Prevent directory traversal / absolute-path escape. `Path::join`
    // DISCARDS the base when the RHS is absolute — including Windows
    // prefixes (`C:\evil`, `\\server\share`) that `is_absolute()` on Unix
    // and a plain `..` substring check both miss.
    if !is_plain_relative(relative) {
        return Resolved::BadRequest;
    }

    if relative == "legacy-index.html" {
        return match std::fs::read(console_dir.join("index.html")) {
            Ok(body) => Resolved::File {
                body,
                content_type: "text/html; charset=utf-8",
            },
            Err(_) => Resolved::NotFound,
        };
    }

    if let Some(body) = read_app_file(state, relative) {
        return Resolved::File {
            body,
            content_type: content_type_for(relative),
        };
    }

    let file_path = console_dir.join(relative);
    let file_path = if file_path.is_dir() {
        file_path.join("index.html")
    } else {
        file_path
    };
    if let Ok(body) = std::fs::read(&file_path) {
        let fname = file_path.to_string_lossy().to_string();
        return Resolved::File {
            body,
            content_type: content_type_for(&fname),
        };
    }

    if is_client_route(relative)
        && let Some(body) = read_app_file(state, "index.html")
    {
        return Resolved::File {
            body,
            content_type: "text/html; charset=utf-8",
        };
    }

    Resolved::NotFound
}

/// `GET /api/file/<vault-relative path>[?note=<rel>]` — serve an image
/// attachment straight from the vault. Clipped articles reference
/// vault-relative paths (`50-Inbox/01-Raw/attachments/2026-05/img-….png`)
/// that can NEVER resolve against the note's source URL (2026-07-30: the
/// Dynamic Workflows page showed a broken-image icon for every inline
/// figure). `?note=` adds the note's own directory as a second resolution
/// base (Obsidian-style note-relative references). Guards: plain-relative
/// only, image extensions only, size ≤ `MAX_VAULT_FILE_BYTES`, canonicalized
/// path must stay under the canonicalized vault root (symlinks can't escape).
fn handle_vault_file(state: &AppState, url: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let not_found = || json_response(404, r#"{"error":"not found"}"#);
    let path_part = url.split('?').next().unwrap_or(url);
    let rel = url_decode(path_part.trim_start_matches("/api/file/"));
    if !is_plain_relative(&rel) {
        return not_found();
    }
    let mime = match rel.rsplit('.').next().unwrap_or("").to_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "avif" => "image/avif",
        _ => return not_found(),
    };
    let mut candidates = vec![state.vault_root.join(&rel)];
    // parse_query_string already url-decodes its values.
    if let Some(note) = parse_query_string(url).get("note")
        && is_plain_relative(note)
        && let Some(parent) = std::path::Path::new(note).parent()
    {
        candidates.push(state.vault_root.join(parent).join(&rel));
    }
    let Ok(canon_vault) = state.vault_root.canonicalize() else {
        return not_found();
    };
    for cand in candidates {
        let Ok(canon) = cand.canonicalize() else {
            continue;
        };
        if !canon.starts_with(&canon_vault) || !canon.is_file() {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&canon) else {
            continue;
        };
        if meta.len() > MAX_VAULT_FILE_BYTES {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&canon) {
            return Response::from_data(bytes)
                .with_header(Header::from_bytes("Content-Type", mime.as_bytes()).unwrap())
                .with_header(
                    Header::from_bytes("Cache-Control", "private, max-age=3600").unwrap(),
                )
                .with_header(Header::from_bytes("X-Content-Type-Options", "nosniff").unwrap())
                .with_status_code(200);
        }
    }
    not_found()
}

/// True when a portal search term is worth the full-text body scan.
/// Pure-ASCII 1–2 char queries (`AI`, `ab`) are too noisy/cheap for a
/// corpus walk; 2+ char CJK (or other non-ASCII) and any 3+ char term pass.
fn fulltext_term_worth_scanning(term: &str) -> bool {
    let n = term.chars().count();
    if n < 2 {
        return false;
    }
    if n >= 3 {
        return true;
    }
    !term.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Read a root-relative asset from the SPA app build: the deployed
/// `<vault>/.ovp/console/app/` wins, then the `--viz-dir` overlay — so a
/// dev checkout can serve ANY vault without copying the build in.
/// resolve_static already rejects unsafe paths, but this is the function
/// that joins request input onto a directory, so it guards independently.
fn read_app_file(state: &AppState, rest: &str) -> Option<Vec<u8>> {
    if !is_plain_relative(rest) {
        return None;
    }
    let rel = std::path::Path::new(rest);
    let deployed = state.console_dir().join("app").join(rel);
    if let Ok(body) = std::fs::read(&deployed) {
        return Some(body);
    }
    let dir = state.viz_dir.as_ref()?;
    std::fs::read(dir.join(rel)).ok()
}

/// Extensionless path = SPA client route. Malformed paths (leading slash
/// remnants, empty segments) are not client routes — they must 404, never
/// get a 200 SPA shell.
fn is_client_route(relative: &str) -> bool {
    if relative.is_empty() || relative.starts_with('/') || relative.contains("//") {
        return false;
    }
    let last = relative.rsplit('/').next().unwrap_or(relative);
    !last.contains('.')
}

fn json_response(status: u16, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let data = body.as_bytes().to_vec();
    let header = Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap();
    Response::from_data(data)
        .with_header(header)
        .with_status_code(status)
}

/// Seconds since an RFC3339 `built_at` instant, per the server's wall clock.
/// `None` when the stamp is absent (pre-P1 index) or unparseable — the client
/// then shows "unknown age" rather than a fabricated 0. Clamped at 0 so a
/// slight clock skew never reports a negative age.
fn age_seconds(built_at: Option<&str>) -> Option<i64> {
    let built = chrono::DateTime::parse_from_rfc3339(built_at?).ok()?;
    Some((chrono::Utc::now().timestamp() - built.timestamp()).max(0))
}

/// `json_response` plus provenance HEADERS (`X-OVP-Built-At`, `X-OVP-Run-Id`,
/// `X-OVP-Age-Seconds`) — so array-bodied routes (`/api/find|search|graph|
/// claim|themes`) still echo which build answered. Absent fields are omitted;
/// the header set is the client's pairing signal that ledger reads and model
/// reads in one handler came from the same freshness.
fn json_stamped(
    status: u16,
    body: &str,
    model: Option<&IndexModel>,
) -> Response<std::io::Cursor<Vec<u8>>> {
    let mut resp = json_response(status, body);
    if let Some(m) = model {
        if let Some(built) = m.built_at.as_deref()
            && let Ok(h) = Header::from_bytes("X-OVP-Built-At", built.as_bytes())
        {
            resp.add_header(h);
        }
        if let Some(run) = m.run_id.as_deref()
            && let Ok(h) = Header::from_bytes("X-OVP-Run-Id", run.as_bytes())
        {
            resp.add_header(h);
        }
        if let Some(age) = age_seconds(m.built_at.as_deref())
            && let Ok(h) = Header::from_bytes("X-OVP-Age-Seconds", age.to_string().as_bytes())
        {
            resp.add_header(h);
        }
    }
    resp
}

fn text_response(status: u16, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let data = body.as_bytes().to_vec();
    let header = Header::from_bytes("Content-Type", "text/plain; charset=utf-8").unwrap();
    Response::from_data(data)
        .with_header(header)
        .with_status_code(status)
}

fn content_type_for(path: &str) -> &'static str {
    if path.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if path.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if path.ends_with(".js") {
        "application/javascript; charset=utf-8"
    } else if path.ends_with(".json") {
        "application/json; charset=utf-8"
    } else if path.ends_with(".svg") {
        "image/svg+xml"
    } else if path.ends_with(".woff2") {
        "font/woff2"
    } else if path.ends_with(".png") {
        "image/png"
    } else if path.ends_with(".txt") {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

fn parse_query_string(url: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    if let Some(qs) = url.split('?').nth(1) {
        for pair in qs.split('&') {
            let mut kv = pair.splitn(2, '=');
            if let (Some(k), Some(v)) = (kv.next(), kv.next()) {
                let key = url_decode(k);
                let val = url_decode(v);
                map.insert(key, val);
            }
        }
    }
    map
}

fn url_decode(s: &str) -> String {
    // Decode into BYTES first, then re-validate as UTF-8: percent-escaped
    // multibyte sequences (e.g. Chinese theme labels — `%E6%99%BA…`) are one
    // character across SEVERAL escapes, so pushing each decoded byte as a
    // `char` would produce mojibake and break exact theme matching.
    let mut bytes = Vec::with_capacity(s.len());
    let mut iter = s.bytes();
    while let Some(b) = iter.next() {
        if b == b'%' {
            let hi = iter.next().unwrap_or(b'0');
            let lo = iter.next().unwrap_or(b'0');
            bytes.push(hex_val(hi) * 16 + hex_val(lo));
        } else if b == b'+' {
            bytes.push(b' ');
        } else {
            bytes.push(b);
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn hex_val(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terrain_shape_ok_gates_corrupt_projections() {
        assert!(terrain_shape_ok(
            r#"{"schema":"ovp.crystal.terrain/v1","points":[]}"#
        ));
        assert!(!terrain_shape_ok("{}")); // wrong shape
        assert!(!terrain_shape_ok(r#"{"schema":"ovp.crystal.terrain/v1"}"#)); // no points
        assert!(!terrain_shape_ok(r#"{"points":[]}"#)); // no schema
        assert!(!terrain_shape_ok(r#"{"schema":"other","points":[]}"#)); // wrong schema
        assert!(!terrain_shape_ok(
            r#"{"schema":"ovp.crystal.terrain/v1","points":{}}"#
        )); // points not array
        assert!(!terrain_shape_ok("{truncated")); // unparseable
    }

    fn temp_root(name: &str) -> PathBuf {
        // Gitignored repo-local artifact root (never /tmp — repo rule).
        // Canonicalized: handlers legitimately reject paths containing `..`
        // (the publish out-dir guard), and static resolution compares
        // absolute forms.
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.run/server-tests");
        std::fs::create_dir_all(&base).unwrap();
        let base = base.canonicalize().expect("canonicalize test root");
        let dir = base.join(format!("{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn state(vault: PathBuf, viz_dir: Option<PathBuf>) -> AppState {
        let source_work_queue =
            Arc::new(ovp_memory::source_work_queue::SourceWorkQueue::open(&vault));
        AppState {
            vault_root: vault,
            layout: VaultLayout::new(),
            model: RwLock::new(Cached::default()),
            evidence: RwLock::new(Cached::default()),
            crystal: RwLock::new(CrystalCache::default()),
            serving_backend: RwLock::new("unloaded"),
            sqlite_error: RwLock::new(None),
            index_rebuild: Arc::new(std::sync::Mutex::new(IndexRebuild::default())),
            cards_zh: RwLock::new(Cached::default()),
            claims_zh: RwLock::new(Cached::default()),
            last_run: RwLock::new(Cached::default()),
            viz_dir,
            ask_client: None,
            // Fixed (not env-derived) so tests stay deterministic on
            // machines that export OVP_LLM_TIMEOUT_SECS.
            ask_timeout: Duration::from_secs(60),
            ask_slots: AskSlots::new(DEFAULT_MAX_CONCURRENT_ASKS),
            live_queued: RwLock::new(LiveQueued::default()),
            tags_write_lock: std::sync::Mutex::new(()),
            publish_job: Arc::new(std::sync::Mutex::new(PublishJob::default())),
            manual_run: Arc::new(std::sync::Mutex::new(ManualRun::default())),
            ovp2_bin: None,
            acks_write_lock: std::sync::Mutex::new(()),
            projection_build_lock: std::sync::Mutex::new(()),
            ask_agent: false,
            ask_progress: Arc::new(std::sync::Mutex::new(HashMap::new())),
            chat_saves: Arc::new(std::sync::Mutex::new(())),
            source_work_queue,
            _source_work_worker_lock: None,
            source_work_worker_here: false,
        }
    }

    /// Read a response header value (test helper).
    fn header_value(resp: &Response<std::io::Cursor<Vec<u8>>>, name: &str) -> String {
        resp.headers()
            .iter()
            .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str().to_string())
            .unwrap_or_default()
    }

    /// A ModelClient that replies with a fixed answer (or blocks) — the
    /// /api/ask tests never touch a real transport.
    struct ScriptedClient {
        text: String,
        delay: Duration,
    }

    impl ModelClient for ScriptedClient {
        fn call(
            &mut self,
            request: &ovp_llm::ModelRequest,
        ) -> Result<ovp_llm::ModelReply, ovp_llm::CallError> {
            std::thread::sleep(self.delay);
            Ok(ovp_llm::ModelReply {
                model: request.model.clone(),
                text: self.text.clone(),
                stop_reason: ovp_llm::StopReason::EndTurn,
                usage: ovp_llm::Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                },
                blocks: None,
                raw_stop_reason: None,
            })
        }
    }

    fn scripted_factory(text: &str, delay: Duration) -> AskClientFactory {
        let text = text.to_string();
        Arc::new(move || {
            Ok(Box::new(ScriptedClient {
                text: text.clone(),
                delay,
            }) as Box<dyn ModelClient>)
        })
    }

    /// The headers a well-behaved local client (the portal fetch) sends.
    fn json_headers() -> AskHeaders {
        AskHeaders {
            content_type: Some("application/json".into()),
            origin: None,
            host: None,
        }
    }

    /// Drive the full admission + handle path like serve_loop does.
    fn ask_with(
        st: &AppState,
        headers: &AskHeaders,
        body: &str,
    ) -> Response<std::io::Cursor<Vec<u8>>> {
        match admit_ask_slot(st) {
            Ok(slot) => handle_ask(st, headers, body, slot),
            Err(resp) => resp,
        }
    }

    /// Drive handle_ask like serve_loop's worker does, with good headers.
    fn ask(st: &AppState, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
        ask_with(st, &json_headers(), body)
    }

    /// Unwrap the resolved body for content assertions.
    fn body(r: Resolved) -> Vec<u8> {
        match r {
            Resolved::File { body, .. } => body,
            Resolved::BadRequest => panic!("expected file, got 400"),
            Resolved::NotFound => panic!("expected file, got 404"),
        }
    }

    fn is_not_found(r: Resolved) -> bool {
        matches!(r, Resolved::NotFound)
    }

    #[test]
    fn spa_owns_root_and_client_routes_legacy_by_exact_filename() {
        let root = temp_root("precedence");
        let vault = root.join("vault");
        std::fs::create_dir_all(vault.join(".ovp/console")).unwrap();
        std::fs::write(vault.join(".ovp/console/index.html"), "legacy-index").unwrap();
        std::fs::write(vault.join(".ovp/console/ops.html"), "legacy-ops").unwrap();
        let overlay = root.join("dist");
        std::fs::create_dir_all(overlay.join("assets")).unwrap();
        std::fs::write(overlay.join("index.html"), "spa").unwrap();
        std::fs::write(overlay.join("assets/app.js"), "js").unwrap();

        let st = state(vault.clone(), Some(overlay));

        // The SPA owns the portal root and /index.html…
        assert_eq!(body(resolve_static(&st, "/")), b"spa");
        assert_eq!(body(resolve_static(&st, "/index.html")), b"spa");
        // …and every client route (query strings stripped).
        assert_eq!(body(resolve_static(&st, "/library")), b"spa");
        assert_eq!(body(resolve_static(&st, "/library/84fbf6dc")), b"spa");
        assert_eq!(body(resolve_static(&st, "/search?lang=zh")), b"spa");
        // Pre-B1 deep links are client routes too (router redirects).
        assert_eq!(body(resolve_static(&st, "/viz/graph")), b"spa");
        // Hashed assets come from the overlay.
        assert_eq!(body(resolve_static(&st, "/assets/app.js")), b"js");
        // Legacy generated pages stay reachable by exact filename, and the
        // old console index moves to /legacy-index.html.
        assert_eq!(body(resolve_static(&st, "/ops.html")), b"legacy-ops");
        assert_eq!(
            body(resolve_static(&st, "/legacy-index.html")),
            b"legacy-index"
        );
        // A missed path WITH an extension is a plain 404, not the SPA shell.
        assert!(is_not_found(resolve_static(&st, "/nope.js")));
        assert!(is_not_found(resolve_static(&st, "/nope.html")));
        // Traversal / malformed paths never resolve.
        assert!(matches!(
            resolve_static(&st, "/../secret.txt"),
            Resolved::BadRequest
        ));
        // Windows-absolute forms would replace the join base entirely on a
        // Windows host (`is_absolute()` on Unix misses them) — rejected.
        assert!(matches!(
            resolve_static(&st, "/C:\\windows\\system32"),
            Resolved::BadRequest
        ));
        assert!(matches!(
            resolve_static(&st, "/\\\\srv\\share"),
            Resolved::BadRequest
        ));
        std::fs::write(root.join("secret.txt"), "nope").unwrap();
        // An absolute path smuggled in behind `/viz/`. What this asserts is
        // that the file is never SERVED; the refusal code legitimately differs,
        // because the smuggled path itself does. On Unix it is
        // `/viz//tmp/…/secret.txt` — plain-relative, so it survives the guard
        // and simply misses on disk (404). On Windows it is
        // `/viz/C:\…\secret.txt`, whose drive prefix trips `is_plain_relative`
        // first — a stricter refusal, one step earlier.
        let abs = format!("/viz/{}", root.join("secret.txt").display());
        assert!(
            !matches!(resolve_static(&st, &abs), Resolved::File { .. }),
            "an absolute path behind /viz must never be served: {abs}"
        );
        assert!(is_not_found(resolve_static(&st, "/viz//etc/hosts")));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn deployed_app_dir_wins_over_overlay() {
        let root = temp_root("app-dir");
        let vault = root.join("vault");
        std::fs::create_dir_all(vault.join(".ovp/console/app")).unwrap();
        std::fs::write(vault.join(".ovp/console/app/index.html"), "deployed").unwrap();
        let overlay = root.join("dist");
        std::fs::create_dir_all(&overlay).unwrap();
        std::fs::write(overlay.join("index.html"), "overlay").unwrap();

        let st = state(vault.clone(), Some(overlay));
        assert_eq!(body(resolve_static(&st, "/")), b"deployed");
        assert_eq!(body(resolve_static(&st, "/library")), b"deployed");

        // Deployed app also works with no overlay configured at all.
        let st = state(vault, None);
        assert_eq!(body(resolve_static(&st, "/")), b"deployed");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn without_app_build_legacy_console_stays_root() {
        let root = temp_root("no-app");
        let vault = root.join("vault");
        std::fs::create_dir_all(vault.join(".ovp/console")).unwrap();
        std::fs::write(vault.join(".ovp/console/index.html"), "legacy-index").unwrap();
        std::fs::write(vault.join(".ovp/console/ops.html"), "legacy-ops").unwrap();

        let st = state(vault, None);
        // Backward compatible: the old console remains the root…
        assert_eq!(body(resolve_static(&st, "/")), b"legacy-index");
        assert_eq!(body(resolve_static(&st, "/ops.html")), b"legacy-ops");
        assert_eq!(
            body(resolve_static(&st, "/legacy-index.html")),
            b"legacy-index"
        );
        // …and client routes have no SPA to fall back to.
        assert!(is_not_found(resolve_static(&st, "/library")));
        assert!(is_not_found(resolve_static(&st, "/viz/graph")));

        let _ = std::fs::remove_dir_all(&root);
    }

    fn body_json(resp: Response<std::io::Cursor<Vec<u8>>>) -> serde_json::Value {
        use std::io::Read;
        let mut out = Vec::new();
        resp.into_reader().read_to_end(&mut out).unwrap();
        serde_json::from_slice(&out).expect("response body must be valid JSON")
    }

    /// Vault with one processed source (hostile markdown body), its pack,
    /// evidence sidecar (one card + one grounded unit) and one claim citing
    /// the case — the /api/source three-layer fixture.
    fn portal_vault(name: &str, rel_path: &str, body: &str) -> PathBuf {
        use ovp_index::evidence::{CardEvidenceRow, UnitEvidenceRow};
        use ovp_index::{
            ClaimRow, ClaimStatus, EvidenceModel, OpsState, PackRow, SourceRow, SourceStatus,
            Totals,
        };
        let root = temp_root(name);
        let vault = root.join("vault");
        std::fs::create_dir_all(vault.join("50-Inbox/03-Processed")).unwrap();
        std::fs::write(vault.join("50-Inbox/03-Processed/good.md"), body).unwrap();

        let model = IndexModel {
            schema: "ovp.index/v2".into(),
            date: "2026-07-09".into(),
            // Provenance stamp present so the P1 echo tests have a value; the
            // instant is fixed 1s in the past so `age_seconds` is a small,
            // stable, non-negative number.
            built_at: Some("2026-07-09T00:00:00Z".into()),
            run_id: Some("daily-2026-07-09".into()),
            totals: Totals {
                sources: 1,
                processed: 1,
                packs: 1,
                ..Default::default()
            },
            sources: vec![SourceRow {
                link_titles: Vec::new(),
                sha256: "aaaa1111".into(),
                status: SourceStatus::Processed,
                title: Some("Good Article".into()),
                author: None,
                url: Some("https://example.com/good".into()),
                origin: None,
                annotation: None,
                meta: Default::default(),
                capture_path: None,
                rel_path: Some(rel_path.into()),
                date: Some("2026-07-09".into()),
                content_date: None,
                captured_on: None,
                processed_on: None,
                last_run_id: None,
                pack_dir: Some("40-Resources/Reader/good".into()),
                fail_count: 0,
                last_reason: None,
                tags: Vec::new(),
                tags_inferred: Vec::new(),
                tags_implied: Vec::new(),
                entities: Vec::new(),
                xy: None,
            }],
            packs: vec![PackRow {
                pack_dir: "40-Resources/Reader/good".into(),
                title: "Good Article".into(),
                date: Some("2026-07-09".into()),
                units: 1,
                cards: 1,
                json_repaired: false,
                card_titles: vec!["Card One".into()],
                source_sha256: Some("aaaa1111".into()),
            }],
            claims: vec![ClaimRow {
                claim_id: "c01".into(),
                claim_key: None,
                claim: "Filesystem works as memory.".into(),
                theme: Some("memory".into()),
                theme_id: None,
                status: ClaimStatus::Durable,
                sources: vec!["good".into()],
                strength: Some("supported".into()),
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
            runs: vec![],
            ops: OpsState::default(),
        };
        ovp_index::write_index(&vault, &model).unwrap();

        let evidence = EvidenceModel {
            schema: "ovp.index.evidence/v1".into(),
            date: "2026-07-09".into(),
            cards: vec![CardEvidenceRow {
                id: "card:40-Resources/Reader/good:0".into(),
                pack_dir: "40-Resources/Reader/good".into(),
                source_sha256: Some("aaaa1111".into()),
                source_title: "Good Article".into(),
                title: "Card One".into(),
                content: "Body of card one.".into(),
                unit_type: None,
                cited_unit_ids: vec!["u-001".into()],
            }],
            units: vec![UnitEvidenceRow {
                id: "unit:40-Resources/Reader/good:u-001".into(),
                pack_dir: "40-Resources/Reader/good".into(),
                source_sha256: Some("aaaa1111".into()),
                source_title: "Good Article".into(),
                unit_id: "u-001".into(),
                text: "The unit text.".into(),
                quote: "the exact quote".into(),
                line: Some(14),
                attribution: "author".into(),
                modality: "asserted".into(),
            }],
            warnings: vec![],
        };
        ovp_index::write_evidence(&vault, &evidence).unwrap();
        vault
    }

    #[test]
    fn agent_citations_resolve_units_and_cards_via_evidence() {
        // The one-resolver consolidation (2026-08-07): unit/card cites get
        // titles + memory-tab links from the evidence sidecar — no focus
        // context needed, fail-closed on unknown ids.
        let vault = portal_vault(
            "citations-evidence",
            "50-Inbox/03-Processed/good.md",
            "# Good\n\nbody\n",
        );
        let model = ovp_index::read_index(&vault).unwrap();
        let evidence = ovp_index::read_evidence(&vault).unwrap();
        let cits = agent_citations(
            "[unit:u-001] [card:40-Resources/Reader/good:0] [unit:u-nope]",
            &model,
            &[],
            Some(&evidence),
        );
        assert_eq!(cits[0]["kind"], "unit");
        assert_eq!(cits[0]["title"], "the exact quote");
        assert_eq!(cits[0]["link_target"], "/library/aaaa1111?tab=memory");
        assert_eq!(cits[0]["verified"], true);
        assert_eq!(cits[1]["kind"], "card");
        assert_eq!(cits[1]["title"], "Card One");
        assert_eq!(cits[1]["link_target"], "/library/aaaa1111?tab=memory");
        assert_eq!(cits[1]["verified"], true);
        // Unknown unit: honest non-receipt, no fabricated link.
        assert_eq!(cits[2]["verified"], false);
        assert_eq!(cits[2]["link_target"], serde_json::Value::Null);
    }

    #[test]
    fn theme_focus_pack_grounds_on_claims_sources_and_topic_page() {
        let vault = portal_vault(
            "theme-focus",
            "50-Inbox/03-Processed/good.md",
            "# Good\n\nbody text\n",
        );
        std::fs::create_dir_all(vault.join(".ovp/crystal")).unwrap();
        std::fs::write(
            vault.join(".ovp/crystal/theme_pages.json"),
            serde_json::json!({
                "schema": "ovp.theme_pages/v1",
                "pages": [{
                    "community_id": 1,
                    "label": "memory",
                    "label_zh": "",
                    "claim_keys": ["c01"],
                    "sections": [{
                        "heading": "Overview",
                        "body": "Filesystems act as memory [claim:c01]."
                    }]
                }]
            })
            .to_string(),
        )
        .unwrap();
        let st = state(vault, None);
        let model = st.current_model().expect("fixture model");

        let (pack, meta) =
            build_theme_focus_pack(&st, &model, "memory").expect("theme has claims");
        // Claims block with status + stable key fallback (claim_id here).
        assert!(pack.contains("[claim:c01] (durable)"), "{pack}");
        // Distinct-source roster resolved case -> sha -> title.
        assert!(pack.contains("[source:aaaa1111] Good Article"), "{pack}");
        // Topic-page synthesis included verbatim.
        assert!(pack.contains("Filesystems act as memory [claim:c01]."));
        // Meta tags the transcript as theme-focused, never source-focused.
        assert_eq!(meta.theme.as_deref(), Some("memory"));
        assert!(meta.source_sha.is_empty());

        // A theme with no active claims has nothing to ground on.
        assert!(build_theme_focus_pack(&st, &model, "no-such-theme").is_none());
    }

    #[test]
    fn source_api_returns_three_layers_as_json_data() {
        // Hostile markdown must pass through as DATA in the JSON payload —
        // never HTML-escaped (the client renders it safely), never live.
        let vault = portal_vault(
            "source-api",
            "50-Inbox/03-Processed/good.md",
            "# Heading\n\nbody with <script>alert(1)</script>\n",
        );
        let st = state(vault.clone(), None);

        let resp = handle_source_api(&st, "/api/source/aaaa1111");
        assert_eq!(resp.status_code(), 200);
        let ct = resp
            .headers()
            .iter()
            .find(|h| {
                h.field
                    .as_str()
                    .as_str()
                    .eq_ignore_ascii_case("content-type")
            })
            .map(|h| h.value.as_str().to_string());
        assert_eq!(ct.as_deref(), Some("application/json; charset=utf-8"));

        let v = body_json(resp);
        assert_eq!(v["source"]["sha256"], "aaaa1111");
        assert_eq!(v["source"]["title"], "Good Article");
        assert_eq!(v["memory"]["evidence_available"], true);
        assert_eq!(v["memory"]["cards"][0]["title"], "Card One");
        assert_eq!(v["memory"]["units"][0]["unit_id"], "u-001");
        assert_eq!(v["memory"]["units"][0]["line"], 14);
        assert_eq!(v["citing_claims"][0]["claim_id"], "c01");
        assert_eq!(v["citing_claims"][0]["status"], "durable");
        // The XSS payload survives as a JSON string, exactly as written.
        let md = v["doc"]["markdown"].as_str().unwrap();
        assert!(md.contains("<script>alert(1)</script>"));
        assert!(!md.contains("&lt;script&gt;"));
        assert_eq!(v["doc"]["truncated"], false);
        assert!(v["doc"]["error"].is_null());

        // Unknown sha → JSON 404, not HTML.
        let missing = handle_source_api(&st, "/api/source/deadbeef");
        assert_eq!(missing.status_code(), 404);
        let v = body_json(missing);
        assert!(v["error"].as_str().unwrap().contains("deadbeef"));

        // Missing sha segment → 400.
        assert_eq!(handle_source_api(&st, "/api/source/").status_code(), 400);

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn source_api_follows_lifecycle_move_raw_to_processed() {
        // rel_path records the intake location, but the daily lifecycle step
        // moved the file to the processed dir (same month + filename). The
        // doc must still resolve — via VaultLayout, not the stale path.
        let vault = portal_vault(
            "source-moved",
            "50-Inbox/01-Raw/2026-06/good.md",
            "unused body\n",
        );
        assert!(!vault.join("50-Inbox/01-Raw/2026-06/good.md").exists());
        std::fs::create_dir_all(vault.join("50-Inbox/03-Processed/2026-06")).unwrap();
        std::fs::write(
            vault.join("50-Inbox/03-Processed/2026-06/good.md"),
            "# Moved\n\nlifecycle-moved body\n",
        )
        .unwrap();

        let st = state(vault.clone(), None);
        let v = body_json(handle_source_api(&st, "/api/source/aaaa1111"));
        let md = v["doc"]["markdown"].as_str().expect("markdown resolved");
        assert!(md.contains("lifecycle-moved body"));
        assert!(v["doc"]["error"].is_null());

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    /// Write a two-theme crystal ledger into the vault so the scoped
    /// /api/graph endpoints have real records to shape.
    fn write_ledger(vault: &std::path::Path) {
        use ovp_domain::crystal::{
            CrystalStatus, DurableCitation, FinalClass, ProvenanceClass, StoreEvent, StoreOp,
            StrengthClass,
        };
        let rec = |key: &str, theme: &str, case: &str, unit: &str| DurableRecord {
            claim_key: key.into(),
            claim_id: format!("id-{key}"),
            claim: format!("claim text for {key}"),
            theme: theme.into(),
            theme_id: None,
            source_cases: vec![case.into()],
            citations: vec![DurableCitation {
                case_id: case.into(),
                unit_id: unit.into(),
                quote: format!("quote {unit}"),
                resolved_line: None,
            }],
            provenance_score: 0.8,
            provenance_class: ProvenanceClass::Durable,
            strength: StrengthClass::Supported,
            strength_rationale: "test".into(),
            final_class: FinalClass::Durable,
            run_id: "r1".into(),
            status: CrystalStatus::Active,
        };
        let events = [
            StoreEvent {
                op: StoreOp::Write,
                record: rec("a", "alpha", "good", "u-001"),
                supersedes: None,
                reason: None,
            },
            StoreEvent {
                op: StoreOp::Write,
                record: rec("b", "beta", "good", "u-002"),
                supersedes: None,
                reason: None,
            },
        ];
        let dir = vault.join(VaultLayout::new().crystal_store_dir());
        std::fs::create_dir_all(&dir).unwrap();
        let lines: Vec<String> = events
            .iter()
            .map(|e| serde_json::to_string(e).unwrap())
            .collect();
        std::fs::write(dir.join("ledger.jsonl"), lines.join("\n") + "\n").unwrap();
    }

    #[test]
    fn graph_scope_global_returns_overview_shape() {
        let vault = portal_vault("graph-global", "50-Inbox/03-Processed/good.md", "body\n");
        write_ledger(&vault);
        let st = state(vault.clone(), None);

        let resp = dispatch(&st, Method::Get, "/api/graph?scope=global", "");
        assert_eq!(resp.status_code(), 200);
        let v = body_json(resp);
        assert_eq!(v["mode"], "overview");
        // Overview = claims only, with community metadata alongside.
        let nodes = v["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 2);
        assert!(nodes.iter().all(|n| n["type"] == "claim"));
        assert!(v["communities"].is_array());
        assert_eq!(v["truncated"], false);
        assert!(v["total_nodes"].as_u64().unwrap() >= 2);

        // limit is honored and flags truncation.
        let v = body_json(dispatch(
            &st,
            Method::Get,
            "/api/graph?scope=global&limit=1",
            "",
        ));
        assert_eq!(v["nodes"].as_array().unwrap().len(), 1);
        assert_eq!(v["truncated"], true);

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn graph_scope_theme_filters_and_unknown_theme_is_404() {
        let vault = portal_vault("graph-theme", "50-Inbox/03-Processed/good.md", "body\n");
        write_ledger(&vault);
        let st = state(vault.clone(), None);

        let resp = dispatch(&st, Method::Get, "/api/graph?scope=theme&theme=alpha", "");
        assert_eq!(resp.status_code(), 200);
        let v = body_json(resp);
        assert_eq!(v["mode"], "theme");
        let ids: Vec<&str> = v["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["id"].as_str().unwrap())
            .collect();
        // Theme alpha's claim + its source (case `good` → sha aaaa1111 via
        // the pack lookup); theme beta's claim stays out.
        assert!(ids.contains(&"claim:a"));
        assert!(ids.contains(&"source:aaaa1111"));
        assert!(!ids.contains(&"claim:b"));

        // Unknown theme → 404; missing/unknown scope params → 400.
        let resp = dispatch(&st, Method::Get, "/api/graph?scope=theme&theme=nope", "");
        assert_eq!(resp.status_code(), 404);
        let resp = dispatch(&st, Method::Get, "/api/graph?scope=theme", "");
        assert_eq!(resp.status_code(), 400);
        let resp = dispatch(&st, Method::Get, "/api/graph?scope=galaxy", "");
        assert_eq!(resp.status_code(), 400);

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn attention_ack_persists_and_overlays_the_model() {
        let vault = portal_vault("attn-ack", "50-Inbox/03-Processed/good.md", "body\n");
        let st = state(vault.clone(), None);

        // Unknown sha → 404 (typos must not append).
        let resp = dispatch(
            &st,
            Method::Post,
            "/api/attention/ack",
            r#"{"sha":"nope","status":"needs_content"}"#,
        );
        assert_eq!(resp.status_code(), 404);
        // Missing fields → 400.
        assert_eq!(
            dispatch(&st, Method::Post, "/api/attention/ack", "{}").status_code(),
            400
        );

        // A real source acks fine and shows up in the /api/model overlay.
        let sha = body_json(dispatch(&st, Method::Get, "/api/model", ""))["sources"][0]["sha256"]
            .as_str()
            .unwrap()
            .to_string();
        let resp = dispatch(
            &st,
            Method::Post,
            "/api/attention/ack",
            &format!(r#"{{"sha":"{sha}","status":"needs_content"}}"#),
        );
        assert_eq!(resp.status_code(), 200);
        let v = body_json(dispatch(&st, Method::Get, "/api/model", ""));
        let acks = v["attention_acks"].as_array().unwrap();
        assert_eq!(acks.len(), 1);
        assert_eq!(acks[0]["sha"], sha.as_str());
        assert_eq!(acks[0]["status"], "needs_content");

        // Append-only storage: ONE create-once file per (sha,status) ack.
        let ack_file = vault
            .join(".ovp/attention-acks")
            .join(format!("{sha}-needs_content.json"));
        assert!(ack_file.exists(), "per-ack file must exist");
        let written = std::fs::read_to_string(&ack_file).unwrap();

        // Re-ack is idempotent: still 200, still one overlay entry, and the
        // existing file is NOT modified (another app's file must never be
        // opened for writing — macOS provenance protection EPERMs that).
        let resp = dispatch(
            &st,
            Method::Post,
            "/api/attention/ack",
            &format!(r#"{{"sha":"{sha}","status":"needs_content"}}"#),
        );
        assert_eq!(resp.status_code(), 200);
        assert_eq!(std::fs::read_to_string(&ack_file).unwrap(), written);
        let v = body_json(dispatch(&st, Method::Get, "/api/model", ""));
        assert_eq!(v["attention_acks"].as_array().unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn search_falls_back_to_fulltext_body_hits() {
        // A phrase that lives ONLY in the article body — title/url/path
        // don't contain it, so the metadata query alone returns nothing.
        let vault = portal_vault(
            "search-fulltext",
            "50-Inbox/03-Processed/good.md",
            "# Good Article\n\nLLMs compressed the internet into weights.\n",
        );
        let st = state(vault.clone(), None);

        // Body-only phrase → one source hit carrying the snippet in `line`.
        let v = body_json(dispatch(
            &st,
            Method::Get,
            "/api/search?q=LLMs%20compressed%20the%20internet",
            "",
        ));
        let hits = v.as_array().unwrap();
        assert_eq!(hits.len(), 1, "expected exactly the body hit: {hits:?}");
        assert_eq!(hits[0]["kind"], "source");
        assert_eq!(hits[0]["id"], "aaaa1111");
        assert_eq!(hits[0]["status"], "processed");
        assert_eq!(
            hits[0]["path"].as_str().unwrap(),
            "50-Inbox/03-Processed/good.md"
        );
        let line = hits[0]["line"].as_str().unwrap();
        assert!(line.contains("Good Article"), "line carries title: {line}");
        assert!(
            line.contains("compressed"),
            "line carries the body snippet: {line}"
        );

        // A title phrase still hits via metadata and must NOT duplicate via
        // the body scan (the body heading also contains it — dedupe by id).
        let v = body_json(dispatch(&st, Method::Get, "/api/search?q=Good%20Article", ""));
        let hits = v.as_array().unwrap();
        assert_eq!(
            hits.iter().filter(|h| h["id"] == "aaaa1111").count(),
            1,
            "metadata hit must not be re-added by fulltext: {hits:?}"
        );

        // Short pure-ASCII terms must NOT trigger a corpus scan (noise).
        // Body-only "LL" is not in title/url/path → empty without fulltext.
        let v = body_json(dispatch(&st, Method::Get, "/api/search?q=LL", ""));
        assert!(
            v.as_array().unwrap().is_empty(),
            "2-char ASCII must skip fulltext: {v}"
        );

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn fulltext_term_gate_keeps_cjk_short_queries() {
        assert!(fulltext_term_worth_scanning("记忆"));
        assert!(fulltext_term_worth_scanning("LLM"));
        assert!(fulltext_term_worth_scanning("compressed"));
        assert!(!fulltext_term_worth_scanning(""));
        assert!(!fulltext_term_worth_scanning("a"));
        assert!(!fulltext_term_worth_scanning("AI"));
        assert!(!fulltext_term_worth_scanning("ab"));
    }

    #[test]
    fn vault_file_serves_attachments_and_refuses_traversal() {
        let root = temp_root("vault-file");
        let vault = root.join("vault");
        // Vault-root-relative attachment (the Dynamic Workflows shape).
        let att = vault.join("50-Inbox/01-Raw/attachments/2026-05");
        std::fs::create_dir_all(&att).unwrap();
        std::fs::write(att.join("img-1.png"), b"PNG-BYTES").unwrap();
        // Note-relative attachment (Obsidian style: note dir + filename).
        let note_dir = vault.join("50-Inbox/03-Processed/2026-05");
        std::fs::create_dir_all(&note_dir).unwrap();
        std::fs::write(note_dir.join("local.png"), b"LOCAL-PNG").unwrap();
        std::fs::write(note_dir.join("secret.md"), "not an image").unwrap();
        // Oversize image: present on disk but must not be loaded into memory.
        {
            let huge_path = att.join("huge.png");
            let f = std::fs::File::create(&huge_path).unwrap();
            f.set_len(MAX_VAULT_FILE_BYTES + 1).unwrap();
        }
        let st = state(vault.clone(), None);

        // Root-relative hit.
        let resp = dispatch(
            &st,
            Method::Get,
            "/api/file/50-Inbox/01-Raw/attachments/2026-05/img-1.png",
            "",
        );
        assert_eq!(resp.status_code(), 200);
        assert_eq!(header_value(&resp, "Content-Type"), "image/png");
        assert_eq!(header_value(&resp, "Cache-Control"), "private, max-age=3600");
        assert_eq!(header_value(&resp, "X-Content-Type-Options"), "nosniff");

        // Note-relative fallback via ?note=.
        let resp = dispatch(
            &st,
            Method::Get,
            "/api/file/local.png?note=50-Inbox/03-Processed/2026-05/n.md",
            "",
        );
        assert_eq!(resp.status_code(), 200);

        // Traversal, absolute paths, and non-image extensions are refused.
        for bad in [
            "/api/file/../secret.md",
            "/api/file/50-Inbox/03-Processed/2026-05/secret.md",
            "/api/file/%2e%2e/%2e%2e/etc/passwd.png",
        ] {
            assert_eq!(
                dispatch(&st, Method::Get, bad, "").status_code(),
                404,
                "{bad} must 404"
            );
        }
        // Missing file 404s.
        assert_eq!(
            dispatch(&st, Method::Get, "/api/file/nope.png", "").status_code(),
            404
        );
        // Oversize image 404s (size guard before read).
        assert_eq!(
            dispatch(
                &st,
                Method::Get,
                "/api/file/50-Inbox/01-Raw/attachments/2026-05/huge.png",
                ""
            )
            .status_code(),
            404
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn attention_acks_merge_the_legacy_single_file_read_only() {
        let vault = portal_vault("attn-ack-legacy", "50-Inbox/03-Processed/good.md", "body\n");
        // A legacy `attention-acks.json` written by an older binary: folded
        // into the read model, NEVER modified or migrated.
        let legacy_path = vault.join(".ovp/attention-acks.json");
        let legacy = r#"{"acks":[{"sha":"abc123","status":"needs_content","acked_at":"2026-07-20T00:00:00Z"}]}"#;
        std::fs::write(&legacy_path, legacy).unwrap();

        let acks = read_attention_acks(&vault);
        assert_eq!(acks.acks.len(), 1);
        assert_eq!(acks.acks[0].sha, "abc123");
        assert_eq!(acks.acks[0].status, "needs_content");
        assert_eq!(
            std::fs::read_to_string(&legacy_path).unwrap(),
            legacy,
            "the legacy file must be left byte-for-byte untouched"
        );

        // A dir ack for the same (sha,status) dedupes against the legacy entry.
        let dir = vault.join(".ovp/attention-acks");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("abc123-needs_content.json"),
            r#"{"sha":"abc123","status":"needs_content","acked_at":"2026-07-21T00:00:00Z"}"#,
        )
        .unwrap();
        let acks = read_attention_acks(&vault);
        assert_eq!(acks.acks.len(), 1, "dir + legacy duplicates must collapse");

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn providers_endpoints_mask_secrets_and_merge_saves() {
        let vault = portal_vault("providers-ep", "50-Inbox/03-Processed/good.md", "body\n");
        std::fs::write(
            vault.join(".ovp/providers.toml"),
            "[env]\nANTHROPIC_API_KEY = \"sk-secret-1234\"\nGITHUB_TOKEN = \"ghp-tok-5678\"\nOVP_LLM_MODEL = \"m-1\"\n",
        ).unwrap();
        let st = state(vault.clone(), None);

        let v = body_json(dispatch(&st, Method::Get, "/api/providers", ""));
        let key = v["env"]["ANTHROPIC_API_KEY"].as_str().unwrap();
        assert!(
            key.ends_with("1234") && key.starts_with('\u{2022}'),
            "masked: {key}"
        );
        assert_eq!(
            v["env"]["OVP_LLM_MODEL"], "m-1",
            "non-secret values are plain"
        );

        // Round-tripping the masked key keeps the stored secret; new values
        // write; empty removes; unrelated keys survive.
        let body = format!(
            r#"{{"set":{{"ANTHROPIC_API_KEY":{},"OVP_LLM_MODEL":"m-2","OVP_LLM_NO_PROXY":"1","ANTHROPIC_BASE_URL":""}}}}"#,
            serde_json::json!(key)
        );
        let resp = dispatch(&st, Method::Post, "/api/providers", &body);
        assert_eq!(resp.status_code(), 200);
        let saved = ovp_domain::providers::read_providers_file(&vault).unwrap();
        assert_eq!(
            saved.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("sk-secret-1234")
        );
        assert_eq!(saved.get("OVP_LLM_MODEL").map(String::as_str), Some("m-2"));
        assert_eq!(saved.get("OVP_LLM_NO_PROXY").map(String::as_str), Some("1"));
        assert_eq!(
            saved.get("GITHUB_TOKEN").map(String::as_str),
            Some("ghp-tok-5678")
        );
        assert!(
            !saved.contains_key("ANTHROPIC_BASE_URL"),
            "empty value removes the key"
        );

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn attention_retry_grants_only_blocked_sources() {
        let vault = portal_vault("attn-retry", "50-Inbox/03-Processed/good.md", "body\n");
        let ledger = vault.join(".ovp/daily-runs.jsonl");
        let fail = |sha: &str| ovp_daily::DailyRunRecord {
            schema: ovp_daily::DAILY_SCHEMA.into(),
            run_id: "daily-2026-11-16".into(),
            date: "2026-11-16".into(),
            source_path: format!("50-Inbox/01-Raw/{sha}.md"),
            source_sha256: sha.into(),
            status: ovp_daily::RunStatus::Failed,
            pack_dir: None,
            moved_to: None,
            units: 0,
            cards: 0,
            reason: Some("provider error rate_limit_error".into()),
        };
        for sha in ["b10c4ed1", "b10c4ed1", "b10c4ed1", "fa11ed01"] {
            ovp_daily::append_daily_record(&ledger, &fail(sha)).unwrap();
        }
        let st = state(vault.clone(), None);
        let post = |body: &str| body_json(dispatch(&st, Method::Post, "/api/attention/retry", body));

        let v = post(r#"{"shas":["b10c4ed1","fa11ed01","0000beef"],"reason":"quota restored"}"#);
        assert_eq!(v["granted"], 1);
        assert_eq!(v["skipped"], serde_json::json!(["fa11ed01", "0000beef"]));
        assert_eq!(v["already_queued"], serde_json::json!([]));
        let grants = ovp_daily::read_retry_grants(&vault);
        assert_eq!(grants.get("b10c4ed1"), Some(&3));
        // Already re-admitted → a second click grants nothing and says so.
        let v = post(r#"{"shas":["b10c4ed1"]}"#);
        assert_eq!(v["granted"], 0);
        assert_eq!(v["already_queued"], serde_json::json!(["b10c4ed1"]));
        assert_eq!(v["skipped"], serde_json::json!([]));

        assert_eq!(
            dispatch(&st, Method::Post, "/api/attention/retry", r#"{"shas":[]}"#).status_code(),
            400
        );
        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn llm_profile_endpoints_save_activate_and_mask() {
        let vault = portal_vault("llm-profiles", "50-Inbox/03-Processed/good.md", "body\n");
        std::fs::write(
            vault.join(".ovp/providers.toml"),
            "[env]\nANTHROPIC_API_KEY = \"sk-mm-1111\"\nOVP_LLM_MODEL = \"MiniMax-M3\"\nGITHUB_TOKEN = \"ghp-2222\"\n",
        )
        .unwrap();
        let st = state(vault.clone(), None);
        let post = |path: &str, body: serde_json::Value| {
            dispatch(&st, Method::Post, path, &body.to_string())
        };

        // "Save current as profile": the form echoes the LIVE key masked; the
        // new profile adopts the live value → it is the active one.
        let live = body_json(dispatch(&st, Method::Get, "/api/providers", ""));
        let live_masked = live["env"]["ANTHROPIC_API_KEY"].clone();
        let r = post("/api/providers/profiles", serde_json::json!({"id": "minimax", "label": "MiniMax",
            "set": {"ANTHROPIC_API_KEY": live_masked, "OVP_LLM_MODEL": "MiniMax-M3"}}));
        assert_eq!(r.status_code(), 200);
        let r = post("/api/providers/profiles", serde_json::json!({"id": "openai", "label": "OpenAI",
            "set": {"OVP_LLM_PROVIDER": "openai", "OPENAI_API_KEY": "sk-oai-3333", "OVP_LLM_MODEL": "gpt-6-luna"}}));
        assert_eq!(r.status_code(), 200);
        let v = body_json(dispatch(&st, Method::Get, "/api/providers", ""));
        assert_eq!(v["active_profile"], "minimax");
        let oai = v["profiles"].as_array().unwrap().iter().find(|p| p["id"] == "openai").unwrap().clone();
        let masked = oai["env"]["OPENAI_API_KEY"].as_str().unwrap().to_string();
        assert!(masked.ends_with("3333") && masked.starts_with('\u{2022}'), "{masked}");
        assert_eq!(oai["active"], false);

        // Switch → [env] follows, unrelated tokens stay.
        assert_eq!(post("/api/providers/profiles/activate", serde_json::json!({"id": "openai"})).status_code(), 200);
        let env = ovp_domain::providers::read_providers_file(&vault).unwrap();
        assert_eq!(env.get("OVP_LLM_PROVIDER").map(String::as_str), Some("openai"));
        assert!(!env.contains_key("ANTHROPIC_API_KEY"));
        assert_eq!(env.get("GITHUB_TOKEN").map(String::as_str), Some("ghp-2222"));

        // Editing the ACTIVE profile with its masked key round-tripped keeps
        // the secret and re-applies the change to [env].
        let r = post("/api/providers/profiles", serde_json::json!({"id": "openai",
            "set": {"OPENAI_API_KEY": masked, "OVP_LLM_MODEL": "gpt-6-sol"}}));
        assert_eq!(r.status_code(), 200);
        let env = ovp_domain::providers::read_providers_file(&vault).unwrap();
        assert_eq!(env.get("OVP_LLM_MODEL").map(String::as_str), Some("gpt-6-sol"));
        assert_eq!(env.get("OPENAI_API_KEY").map(String::as_str), Some("sk-oai-3333"));

        // Switching a setup's provider without a new key is refused, and the
        // stored setup is left intact.
        let r = post("/api/providers/profiles", serde_json::json!({"id": "minimax",
            "set": {"OVP_LLM_PROVIDER": "openai", "ANTHROPIC_API_KEY": "", "OPENAI_API_KEY": ""}}));
        assert_eq!(r.status_code(), 400);
        let kept = ovp_domain::providers::read_llm_profiles(&vault).unwrap();
        assert_eq!(kept["minimax"].env.get("ANTHROPIC_API_KEY").map(String::as_str), Some("sk-mm-1111"));

        // Guard rails.
        assert_eq!(post("/api/providers/profiles", serde_json::json!({"id": "Bad Id", "set": {}})).status_code(), 400);
        assert_eq!(post("/api/providers/profiles", serde_json::json!({"id": "x", "set": {"GITHUB_TOKEN": "t"}})).status_code(), 400);
        assert_eq!(post("/api/providers/profiles", serde_json::json!({"id": "nokey", "set": {"OVP_LLM_MODEL": "m"}})).status_code(), 400);
        assert_eq!(post("/api/providers/profiles/activate", serde_json::json!({"id": "nope"})).status_code(), 404);

        // Deleting the active profile leaves the live [env] configured.
        assert_eq!(post("/api/providers/profiles/delete", serde_json::json!({"id": "openai"})).status_code(), 200);
        let env = ovp_domain::providers::read_providers_file(&vault).unwrap();
        assert_eq!(env.get("OVP_LLM_PROVIDER").map(String::as_str), Some("openai"));
        let v = body_json(dispatch(&st, Method::Get, "/api/providers", ""));
        assert_eq!(v["profiles"].as_array().unwrap().len(), 1);
        assert!(v["active_profile"].is_null());

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn schedule_endpoint_lists_registry_jobs_and_features() {
        let vault = portal_vault("sched-list", "50-Inbox/03-Processed/good.md", "body\n");
        let st = state(vault.clone(), None);

        // Missing registry → present:false, empty jobs (still 200).
        let v = body_json(dispatch(&st, Method::Get, "/api/schedule", ""));
        assert_eq!(v["present"], false);
        assert_eq!(v["jobs"].as_array().unwrap().len(), 0);
        assert_eq!(v["registry_rel"], ".ovp/schedule.json");

        // Seed a daily job with enrich flags + a crystallize job, and a
        // seeded last-run so due/next_run stay well-defined.
        let reg = ovp_scheduler::default_registry("live", (9, 0), true, Some(40));
        ovp_scheduler::save_registry(&vault, &reg).unwrap();
        let mut state_file = ovp_scheduler::State::default();
        state_file.record(
            "daily",
            chrono::NaiveDateTime::parse_from_str("2026-07-01T09:00:00", "%Y-%m-%dT%H:%M:%S")
                .unwrap(),
            "seeded",
        );
        ovp_scheduler::save_state(&vault, &state_file).unwrap();

        let v = body_json(dispatch(&st, Method::Get, "/api/schedule", ""));
        assert_eq!(v["present"], true);
        let jobs = v["jobs"].as_array().unwrap();
        // daily + weekly crystallize + weekly themes (2026-08-06).
        assert_eq!(jobs.len(), 3);
        let themes = jobs.iter().find(|j| j["id"] == "themes").unwrap();
        assert_eq!(themes["cadence"], "weekly Sun 09:30");
        let daily = jobs.iter().find(|j| j["id"] == "daily").unwrap();
        assert_eq!(daily["cadence"], "daily 09:00");
        assert_eq!(daily["enabled"], true);
        assert_eq!(daily["features"]["web_fetch_live"], true);
        assert_eq!(daily["features"]["github_live"], true);
        assert_eq!(daily["features"]["pinboard_live"], true);
        assert_eq!(daily["features"]["max_sources"], 40);
        assert_eq!(daily["last_status"], "seeded");
        assert!(daily["next_run"].as_str().unwrap().contains("T09:00:00"));
        let crystal = jobs.iter().find(|j| j["id"] == "crystallize").unwrap();
        assert_eq!(crystal["cadence"], "weekly Sun 10:00");

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn schedule_features_takes_the_scheduler_lock() {
        let vault = portal_vault("sched-feat-lock", "50-Inbox/03-Processed/good.md", "body\n");
        let st = state(vault.clone(), None);
        let reg = ovp_scheduler::default_registry("live", (9, 0), false, None);
        ovp_scheduler::save_registry(&vault, &reg).unwrap();
        let before = std::fs::read_to_string(vault.join(".ovp/schedule.json")).unwrap();
        let body = r#"{"job":"daily","pinboard_live":true}"#;

        // A tick / CLI edit holds scheduler.lock → busy, registry untouched.
        let held = ovp_intake::RunLock::acquire_named(&vault, "scheduler.lock").unwrap();
        let resp = dispatch(&st, Method::Post, "/api/schedule/features", body);
        assert_eq!(resp.status_code(), 409);
        assert_eq!(body_json(resp)["code"], "scheduler_busy");
        assert_eq!(std::fs::read_to_string(vault.join(".ovp/schedule.json")).unwrap(), before);

        // Released → the edit lands.
        drop(held);
        let resp = dispatch(&st, Method::Post, "/api/schedule/features", body);
        assert_eq!(resp.status_code(), 200);
        let saved = ovp_scheduler::load_registry(&vault).unwrap().unwrap().as_written;
        assert!(saved.get("daily").unwrap().argv.iter().any(|a| a == "--pinboard-live"));

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn manual_run_rejects_overlap_and_unknown_jobs() {
        let vault = portal_vault("run-now-ep", "50-Inbox/03-Processed/good.md", "body\n");
        let st = state(vault.clone(), None);

        // Unknown job → 400.
        let resp = dispatch(&st, Method::Post, "/api/schedule/run", r#"{"job":"nuke"}"#);
        assert_eq!(resp.status_code(), 400);

        // A LIVE heartbeat run → 409 (the automatic schedule already runs).
        std::fs::write(
            vault.join(".ovp/last-run.json"),
            serde_json::json!({
                "schema": "ovp.last-run/v1",
                "run_id": "r-test",
                "status": "running",
                "started_at": ovp_index::now_rfc3339(),
                // Our own pid: alive and probe-able, so effective_status()
                // keeps the record `running` instead of downgrading it.
                "pid": std::process::id(),
            })
            .to_string(),
        )
        .unwrap();
        let resp = dispatch(&st, Method::Post, "/api/schedule/run", r#"{"job":"daily"}"#);
        assert_eq!(resp.status_code(), 409);
        let v = body_json(resp);
        assert_eq!(v["code"], "run_in_progress");

        // Endpoint slot busy → 409 even without a heartbeat.
        std::fs::remove_file(vault.join(".ovp/last-run.json")).unwrap();
        st.manual_run.lock().unwrap().running = Some("daily".into());
        let resp = dispatch(&st, Method::Post, "/api/schedule/run", r#"{"job":"daily"}"#);
        assert_eq!(resp.status_code(), 409);
        let v = body_json(resp);
        assert_eq!(v["code"], "manual_run_running");
        // Status reflects the slot.
        let v = body_json(dispatch(&st, Method::Get, "/api/schedule/run/status", ""));
        assert_eq!(v["running"], "daily");

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn publish_endpoints_report_config_state_and_run_in_background() {
        let vault = portal_vault("publish-ep", "50-Inbox/03-Processed/good.md", "body\n");
        let st = state(vault.clone(), None);

        // Unconfigured: status says so, POST is a 400 naming the config file.
        let v = body_json(dispatch(&st, Method::Get, "/api/publish/status", ""));
        assert_eq!(v["configured"], false);
        assert_eq!(v["running"], false);
        let resp = dispatch(&st, Method::Post, "/api/publish", "");
        assert_eq!(resp.status_code(), 400);
        let v = body_json(resp);
        assert_eq!(v["code"], "publish_not_configured");

        // Configure via .ovp/publish.toml (relative out resolves against the
        // vault) and run one background publish to completion.
        std::fs::write(
            vault.join(".ovp/publish.toml"),
            "out = \"../publish-site\"\n",
        )
        .unwrap();
        // `..` in the configured out is rejected by the run guard — use an
        // absolute sibling path instead.
        let site = vault.parent().unwrap().join("publish-site");
        std::fs::write(
            vault.join(".ovp/publish.toml"),
            // A TOML BASIC string treats `\` as an escape, so an unescaped
            // Windows path (`C:\Users\…`) is a parse error, not a path. The
            // loader reports that honestly — as a 400 whose body names the file
            // — which is why this test failed with `publish_not_configured`
            // rather than publishing to the wrong place. Escape it here; the
            // same trap is waiting for any operator hand-writing publish.toml
            // on Windows (see docs/windows-port.md).
            format!("out = \"{}\"\n", site.display().to_string().replace('\\', "\\\\")),
        )
        .unwrap();
        let resp = dispatch(&st, Method::Post, "/api/publish", "");
        assert_eq!(resp.status_code(), 202);
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let last = loop {
            let v = body_json(dispatch(&st, Method::Get, "/api/publish/status", ""));
            if v["running"] == false && !v["last"].is_null() {
                break v["last"].clone();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "publish never finished"
            );
            std::thread::sleep(Duration::from_millis(100));
        };
        assert_eq!(last["ok"], true, "{last}");
        assert!(site.join("api/model.json").is_file(), "site tree written");
        assert!(last["pushed"].is_null(), "no repo configured → no deploy");

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn theme_pages_endpoint_serves_pages_with_claim_lookup_and_degrades() {
        let vault = portal_vault("theme-pages-ep", "50-Inbox/03-Processed/good.md", "body\n");
        write_ledger(&vault);
        let store = vault.join(VaultLayout::new().crystal_store_dir());
        std::fs::write(
            store.join("theme_pages.json"),
            serde_json::json!({
                "schema": "ovp.theme_pages/v1",
                "pages": [
                    {"community_id": 0, "label": "Agent memory", "label_zh": "智能体记忆",
                     "claim_keys": ["a"],
                     "sections": [{"heading": "H", "body": "Grounded [claim:a]."}]},
                    // Cites an unknown key — dropped whole from the body.
                    {"community_id": 1, "label": "Ghost", "label_zh": "鬼",
                     "claim_keys": ["nope"],
                     "sections": [{"heading": "G", "body": "X [claim:nope]."}]}
                ]
            })
            .to_string(),
        )
        .unwrap();
        let st = state(vault.clone(), None);

        let v = body_json(dispatch(&st, Method::Get, "/api/theme-pages", ""));
        let pages = v["pages"].as_array().unwrap();
        assert_eq!(pages.len(), 1, "ghost-claim page must drop: {v}");
        assert_eq!(pages[0]["label"], "Agent memory");
        assert_eq!(pages[0]["sections"][0]["body"], "Grounded [claim:a].");
        assert_eq!(v["claims"]["a"]["claim_id"], "id-a");
        assert_eq!(v["claims"]["a"]["sources"][0], "good");

        // Missing projection → empty body, still 200 (portal hides the wiki).
        std::fs::remove_file(store.join("theme_pages.json")).unwrap();
        let v = body_json(dispatch(&st, Method::Get, "/api/theme-pages", ""));
        assert_eq!(v["pages"].as_array().unwrap().len(), 0);
        // Corrupt projection degrades the same way (logged, never a 500).
        std::fs::write(store.join("theme_pages.json"), "not json").unwrap();
        let resp = dispatch(&st, Method::Get, "/api/theme-pages", "");
        assert_eq!(resp.status_code(), 200);
        let v = body_json(resp);
        assert_eq!(v["pages"].as_array().unwrap().len(), 0);

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn themes_json_projects_record_themes_and_utf8_query_params_decode() {
        let vault = portal_vault("themes-proj", "50-Inbox/03-Processed/good.md", "body\n");
        write_ledger(&vault);
        // Both ledger claims cite case `good`; the projection maps it to a
        // bilingual community label, overriding the baked alpha/beta themes.
        let store = vault.join(VaultLayout::new().crystal_store_dir());
        std::fs::write(
            store.join("themes.json"),
            serde_json::json!({
                "schema": "ovp.themes/v1",
                "model": "test-model",
                "params": {"k": 10, "cosine_threshold": 0.5, "resolution": 1.5,
                            "seed": 42, "text_prefix": "", "head_chars": 1500},
                "generated_from": "deadbeef",
                "packs": {"good": 0},
                "communities": [{"id": 0, "label": "智能体记忆 Agent memory",
                                  "label_zh": "智能体记忆", "keywords": ["memory"],
                                  "size": 1}]
            })
            .to_string(),
        )
        .unwrap();
        let st = state(vault.clone(), None);

        // /api/themes reflects the projection, not the ledger themes.
        let v = body_json(dispatch(&st, Method::Get, "/api/themes", ""));
        let themes: Vec<&str> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["theme"].as_str().unwrap())
            .collect();
        assert_eq!(themes, vec!["智能体记忆 Agent memory"]);

        // A percent-encoded multibyte theme (what the portal's
        // encodeURIComponent produces) round-trips into the exact label.
        let url = "/api/graph?scope=theme&theme=%E6%99%BA%E8%83%BD%E4%BD%93%E8%AE%B0%E5%BF%86%20Agent%20memory";
        let resp = dispatch(&st, Method::Get, url, "");
        assert_eq!(resp.status_code(), 200);
        let v = body_json(resp);
        let ids: Vec<&str> = v["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"claim:a"), "{ids:?}");
        assert!(ids.contains(&"claim:b"), "{ids:?}");

        // The retired ledger theme no longer resolves.
        let resp = dispatch(&st, Method::Get, "/api/graph?scope=theme&theme=alpha", "");
        assert_eq!(resp.status_code(), 404);

        // Corrupt themes.json degrades to ledger passthrough (server keeps
        // serving; the index build is where corruption fails loud).
        std::fs::write(store.join("themes.json"), "not json").unwrap();
        let v = body_json(dispatch(&st, Method::Get, "/api/themes", ""));
        let themes: Vec<&str> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["theme"].as_str().unwrap())
            .collect();
        assert_eq!(themes, vec!["alpha", "beta"]);

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn portal_summary_is_live_and_agrees_with_api_themes() {
        // #525 served a file written only by index/console/daily, so the
        // knowledge wall lagged behind crystallize/review writes. The summary
        // is now computed per request from the same pair /api/themes reads.
        let vault = portal_vault("portal-summary-live", "50-Inbox/03-Processed/good.md", "body\n");
        write_ledger(&vault);
        let st = state(vault.clone(), None);
        let labels = |v: &serde_json::Value, list: &str, field: &str| -> Vec<(String, u64)> {
            let arr = if list.is_empty() { v.as_array() } else { v[list].as_array() };
            let mut out: Vec<(String, u64)> = arr
                .unwrap()
                .iter()
                .map(|t| (t[field].as_str().unwrap().to_string(),
                          t[if list.is_empty() { "count" } else { "claim_count" }].as_u64().unwrap()))
                .collect();
            out.sort();
            out
        };
        let summary = body_json(dispatch(&st, Method::Get, "/api/portal-summary", ""));
        let themes = body_json(dispatch(&st, Method::Get, "/api/themes", ""));
        assert_eq!(labels(&summary, "themes", "label"), labels(&themes, "", "theme"));
        assert_eq!(labels(&summary, "themes", "label"),
                   vec![("alpha".to_string(), 1), ("beta".to_string(), 1)]);

        // A ledger-side change with NO reindex shows up immediately.
        let store = vault.join(VaultLayout::new().crystal_store_dir());
        std::fs::write(
            store.join("themes.json"),
            serde_json::json!({
                "schema": "ovp.themes/v1", "model": "m",
                "params": {"k": 10, "cosine_threshold": 0.5, "resolution": 1.5,
                            "seed": 42, "text_prefix": "", "head_chars": 1500},
                "generated_from": "deadbeef", "packs": {"good": 0},
                "communities": [{"id": 0, "label": "Agent memory", "label_zh": "智能体记忆",
                                  "keywords": ["memory"], "size": 1}]
            })
            .to_string(),
        )
        .unwrap();
        let summary = body_json(dispatch(&st, Method::Get, "/api/portal-summary", ""));
        assert_eq!(labels(&summary, "themes", "label"), vec![("Agent memory".to_string(), 2)]);

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn url_decode_handles_multibyte_utf8() {
        assert_eq!(url_decode("%E6%99%BA%E8%83%BD"), "智能");
        assert_eq!(url_decode("a+b%20c"), "a b c");
        assert_eq!(url_decode("plain"), "plain");
    }

    #[test]
    fn graph_neighborhood_includes_memory_cards_from_evidence() {
        // The portal_vault fixture ships one card for source aaaa1111 in the
        // evidence sidecar; the neighborhood must surface it (B5).
        let vault = portal_vault("graph-cards", "50-Inbox/03-Processed/good.md", "body\n");
        write_ledger(&vault);
        let st = state(vault.clone(), None);

        let resp = dispatch(
            &st,
            Method::Get,
            "/api/graph?scope=neighborhood&source=aaaa1111",
            "",
        );
        assert_eq!(resp.status_code(), 200);
        let v = body_json(resp);
        let nodes = v["nodes"].as_array().unwrap();
        let card = nodes
            .iter()
            .find(|n| n["type"] == "card")
            .expect("card node from the evidence sidecar");
        assert_eq!(card["label"], "Card One");
        assert!(
            v["edges"].as_array().unwrap().iter().any(|e| {
                e["type"] == "has_memory"
                    && e["source"] == "source:aaaa1111"
                    && e["target"] == card["id"]
            }),
            "has_memory edge from the focus source to its card"
        );

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn settings_endpoint_reports_readonly_config_shape() {
        let vault = portal_vault("settings", "50-Inbox/03-Processed/good.md", "body\n");
        let mut st = state(vault.clone(), None);

        // No LLM configured, index present.
        let resp = dispatch(&st, Method::Get, "/api/settings", "");
        assert_eq!(resp.status_code(), 200);
        let v = body_json(resp);
        assert_eq!(
            v["vault_root"].as_str().unwrap(),
            vault.display().to_string()
        );
        assert_eq!(v["schema_version"], "ovp.index/v2");
        assert_eq!(v["index_date"], "2026-07-09");
        // P1 provenance: the instant, its producer, and a non-negative age.
        assert_eq!(v["built_at"], "2026-07-09T00:00:00Z");
        assert_eq!(v["run_id"], "daily-2026-07-09");
        assert!(
            v["age_seconds"].as_i64().unwrap() >= 0,
            "age is present and non-negative"
        );
        assert_eq!(v["counts"]["sources"], 1);
        assert_eq!(v["counts"]["packs"], 1);
        assert!(v["counts"]["claims"].is_u64());
        assert_eq!(v["llm_configured"], false);
        assert_eq!(v["ask_limits"]["timeout_secs"], st.ask_timeout.as_secs());
        assert_eq!(
            v["ask_limits"]["max_concurrent"],
            DEFAULT_MAX_CONCURRENT_ASKS
        );
        assert_eq!(v["version"]["server"], env!("CARGO_PKG_VERSION"));
        assert!(v["version"]["git"].is_string());
        assert!(v["version"]["built"].is_string());

        // Factory alone is not enough — product surface needs a key in
        // providers.toml (or env). Seed the file the System page writes.
        st.ask_client = Some(scripted_factory("answer", Duration::ZERO));
        let v = body_json(dispatch(&st, Method::Get, "/api/settings", ""));
        assert_eq!(
            v["llm_configured"], false,
            "factory without key still reports unconfigured"
        );
        std::fs::create_dir_all(vault.join(".ovp")).unwrap();
        std::fs::write(
            vault.join(".ovp/providers.toml"),
            "[env]\nANTHROPIC_API_KEY = \"sk-test\"\n",
        )
        .unwrap();
        let v = body_json(dispatch(&st, Method::Get, "/api/settings", ""));
        assert_eq!(v["llm_configured"], true);

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn settings_endpoint_answers_without_an_index() {
        // A vault with no index projection still gets settings (nulls, not
        // a 503) — the System page must render the panel with guidance.
        let root = temp_root("settings-no-index");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let st = state(vault, None);

        let resp = dispatch(&st, Method::Get, "/api/settings", "");
        assert_eq!(resp.status_code(), 200);
        let v = body_json(resp);
        assert!(v["schema_version"].is_null());
        assert!(v["index_date"].is_null());
        // No index → provenance is uniformly null (client shows "unknown age").
        assert!(v["built_at"].is_null());
        assert!(v["run_id"].is_null());
        assert!(v["age_seconds"].is_null());
        assert!(v["counts"].is_null());
        assert_eq!(v["llm_configured"], false);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Write `n` markdown source files under `01-Raw/<month>/` (plus a dotfile
    /// and a non-md file that must NOT be counted). Returns the raw dir.
    fn seed_raw_inbox(vault: &Path, n: usize) -> PathBuf {
        let raw = vault.join("50-Inbox/01-Raw/2026-07");
        std::fs::create_dir_all(&raw).unwrap();
        for i in 0..n {
            std::fs::write(raw.join(format!("src-{i}.md")), format!("body {i}\n")).unwrap();
        }
        // Noise that the queued walk must ignore (mirrors ovp-index::walk).
        std::fs::write(raw.join(".hidden.md"), "x").unwrap();
        std::fs::write(raw.join("notes.txt"), "x").unwrap();
        raw
    }

    #[test]
    fn live_queued_matches_raw_inbox_file_count() {
        let root = temp_root("live-queued-count");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        seed_raw_inbox(&vault, 3);
        let st = state(vault.clone(), None);

        // Direct accessor (no projection → nothing to subtract): 3 md files →
        // 3, ignoring the dotfile and .txt.
        assert_eq!(st.live_queued_count(None), 3);

        // Surfaced on /api/settings as the authoritative-now figure.
        let v = body_json(dispatch(&st, Method::Get, "/api/settings", ""));
        assert_eq!(v["queued_live"], 3);
        // No index built → the projection value is null, but live still answers.
        assert!(v["queued_at_build"].is_null());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn live_queued_reflects_a_drain_without_a_projection_rebuild() {
        let root = temp_root("live-queued-drain");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let raw = seed_raw_inbox(&vault, 4);

        // Bake a STALE projection: totals.queued frozen at 4 (end of last run).
        let mut baked = index_dated("2026-07-12");
        baked.totals.queued = 4;
        ovp_index::write_index(&vault, &baked).unwrap();
        let st = state(vault.clone(), None);

        let v = body_json(dispatch(&st, Method::Get, "/api/settings", ""));
        assert_eq!(v["queued_live"], 4);
        assert_eq!(v["queued_at_build"], 4, "projection and live agree at rest");

        // A run drains two sources out of 01-Raw. The projection is NOT rebuilt.
        std::fs::remove_file(raw.join("src-0.md")).unwrap();
        std::fs::remove_file(raw.join("src-1.md")).unwrap();
        // Bust the TTL cache the way real elapsed time would.
        st.live_queued.write().unwrap().computed_at = None;

        let v = body_json(dispatch(&st, Method::Get, "/api/settings", ""));
        assert_eq!(
            v["queued_live"], 2,
            "live count ticked down as 01-Raw drained"
        );
        assert_eq!(
            v["queued_at_build"], 4,
            "projection stays frozen — the whole point of the live overlay"
        );

        // /api/model carries the same live overlay while totals.queued stays 4.
        let m = body_json(dispatch(&st, Method::Get, "/api/model", ""));
        assert_eq!(m["queued_live"], 2);
        assert_eq!(
            m["totals"]["queued"], 4,
            "projection value untouched for other readers"
        );
        assert_eq!(m["queued_at_build"], 4);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn live_queued_is_zero_on_a_vault_with_no_raw_inbox() {
        let root = temp_root("live-queued-empty");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let st = state(vault, None);
        assert_eq!(st.live_queued_count(None), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A raw-inbox SourceRow with the given status, rel_path under 01-Raw.
    fn raw_source(sha: &str, status: ovp_index::SourceStatus, file: &str) -> ovp_index::SourceRow {
        ovp_index::SourceRow {
            link_titles: Vec::new(),
            sha256: sha.into(),
            status,
            title: None,
            author: None,
            url: None,
            origin: None,
            annotation: None,
            meta: Default::default(),
            capture_path: None,
            rel_path: Some(format!("50-Inbox/01-Raw/2026-07/{file}")),
            date: None,
            content_date: None,
            captured_on: None,
            processed_on: None,
            last_run_id: None,
            pack_dir: None,
            fail_count: 0,
            last_reason: None,
            tags: Vec::new(),
            tags_inferred: Vec::new(),
            tags_implied: Vec::new(),
            entities: Vec::new(),
            xy: None,
        }
    }

    /// The P2 fix: at a quiescent vault, `queued_live` MUST equal the
    /// projection's `totals.queued` — a naive raw-file walk over-counts because
    /// blocked / duplicate sources keep files in 01-Raw yet are NOT queued.
    /// Fixture: 3 queued + 1 blocked + 1 duplicate ALL physically in 01-Raw
    /// (5 files) → the projection's queued is 3, and `queued_live` must be 3,
    /// NOT 5.
    #[test]
    fn processed_source_with_stale_raw_rel_path_is_not_double_subtracted() {
        // The real bug: a Processed source's rel_path still points at
        // 50-Inbox/01-Raw after the lifecycle move to 03-Processed, but its
        // FILE is gone from 01-Raw. A rel_path-prefix subtrahend counted it
        // and drove queued_live to 0 with 100+ real queued files present.
        // Basename-intersection must ignore it (not in 01-Raw physically).
        use ovp_index::{SourceStatus, Totals};
        let root = temp_root("live-queued-stale-relpath");
        let vault = root.join("vault");
        let raw = vault.join("50-Inbox/01-Raw/2026-07");
        std::fs::create_dir_all(&raw).unwrap();
        // 2 real queued files physically in 01-Raw. NO processed file here.
        for f in ["q0.md", "q1.md"] {
            std::fs::write(raw.join(f), "body\n").unwrap();
        }
        // Projection: 2 queued (present) + 3 Processed whose rel_path STILL
        // says 01-Raw but whose files already moved to 03-Processed (absent
        // from 01-Raw on disk).
        let mut sources = vec![
            raw_source("h0", SourceStatus::Queued, "q0.md"),
            raw_source("h1", SourceStatus::Queued, "q1.md"),
        ];
        for name in ["gone0.md", "gone1.md", "gone2.md"] {
            sources.push(raw_source("x", SourceStatus::Processed, name));
        }
        let mut baked = index_dated("2026-07-12");
        baked.sources = sources;
        baked.totals = Totals {
            queued: 2,
            ..Default::default()
        };
        ovp_index::write_index(&vault, &baked).unwrap();

        let st = state(vault, None);
        let live = st.live_queued_count(st.current_model().as_deref());
        assert_eq!(
            live, 2,
            "the 3 departed Processed rows must NOT be subtracted"
        );
    }

    #[test]
    fn live_queued_equals_projection_queued_at_rest() {
        use ovp_index::{SourceStatus, Totals};
        let root = temp_root("live-queued-at-rest");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let raw = vault.join("50-Inbox/01-Raw/2026-07");
        std::fs::create_dir_all(&raw).unwrap();
        // 6 real files in 01-Raw: 3 queued, 1 blocked, 1 parked dup, and 1
        // Processed file that stayed (the --no-lifecycle / failed-move case).
        for f in ["q0.md", "q1.md", "q2.md", "blocked.md", "dup.md", "proc.md"] {
            std::fs::write(raw.join(f), "body\n").unwrap();
        }
        assert_eq!(
            markdown_basenames(&raw).len(),
            6,
            "6 files physically present"
        );

        // Projection mirroring what build_sources would classify for these
        // files: 3 Queued, 1 Blocked, 1 Duplicate — all rel_path under 01-Raw.
        let sources = vec![
            raw_source("h0", SourceStatus::Queued, "q0.md"),
            raw_source("h1", SourceStatus::Queued, "q1.md"),
            raw_source("h2", SourceStatus::Queued, "q2.md"),
            raw_source("hb", SourceStatus::Blocked, "blocked.md"),
            raw_source("hd", SourceStatus::Duplicate, "dup.md"),
            // Processed but still in 01-Raw (no-lifecycle) — must NOT count.
            raw_source("hp", SourceStatus::Processed, "proc.md"),
        ];
        let queued = sources
            .iter()
            .filter(|s| s.status == SourceStatus::Queued)
            .count();
        let mut baked = index_dated("2026-07-12");
        baked.sources = sources;
        baked.totals = Totals {
            queued,
            ..Default::default()
        };
        ovp_index::write_index(&vault, &baked).unwrap();

        let st = state(vault.clone(), None);
        let live = st.live_queued_count(st.current_model().as_deref());
        assert_eq!(
            live, 3,
            "6 files − (blocked + dup + processed-in-raw) = 3 queued"
        );
        assert_eq!(
            live,
            st.current_model().unwrap().totals.queued,
            "at rest, queued_live MUST equal the projection's totals.queued"
        );

        // And through the API surface.
        let v = body_json(dispatch(&st, Method::Get, "/api/settings", ""));
        assert_eq!(v["queued_live"], 3);
        assert_eq!(v["queued_at_build"], 3);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The live count ticks down as QUEUED sources drain, while the stable
    /// non-queued subtrahend (blocked/dup lingering in 01-Raw) keeps the number
    /// honest — it does not double-drop when a queued file leaves.
    #[test]
    fn live_queued_subtracts_non_queued_while_draining() {
        use ovp_index::{SourceStatus, Totals};
        let root = temp_root("live-queued-drain-nonqueued");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let raw = vault.join("50-Inbox/01-Raw/2026-07");
        std::fs::create_dir_all(&raw).unwrap();
        for f in ["q0.md", "q1.md", "blocked.md"] {
            std::fs::write(raw.join(f), "body\n").unwrap();
        }
        let mut baked = index_dated("2026-07-12");
        baked.sources = vec![
            raw_source("h0", SourceStatus::Queued, "q0.md"),
            raw_source("h1", SourceStatus::Queued, "q1.md"),
            raw_source("hb", SourceStatus::Blocked, "blocked.md"),
        ];
        baked.totals = Totals {
            queued: 2,
            ..Default::default()
        };
        ovp_index::write_index(&vault, &baked).unwrap();
        let st = state(vault.clone(), None);

        // At rest: 3 files − 1 blocked = 2 queued.
        assert_eq!(st.live_queued_count(st.current_model().as_deref()), 2);

        // A run processes one queued source: its file leaves 01-Raw. The
        // projection is NOT rebuilt (blocked row still known).
        std::fs::remove_file(raw.join("q0.md")).unwrap();
        st.live_queued.write().unwrap().computed_at = None;
        // 2 files (q1 + blocked) − 1 blocked = 1 queued. Not 2, not 0.
        assert_eq!(st.live_queued_count(st.current_model().as_deref()), 1);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Value of a response header, case-insensitive, or `None`.
    fn header_of(resp: &Response<std::io::Cursor<Vec<u8>>>, name: &str) -> Option<String> {
        resp.headers()
            .iter()
            .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str().to_string())
    }

    #[test]
    fn model_endpoint_carries_built_at_run_id_and_age() {
        let vault = portal_vault(
            "model-provenance",
            "50-Inbox/03-Processed/good.md",
            "body\n",
        );
        let st = state(vault.clone(), None);

        let resp = dispatch(&st, Method::Get, "/api/model", "");
        assert_eq!(resp.status_code(), 200);
        // Provenance headers pair the body with the build that produced it.
        assert_eq!(
            header_of(&resp, "X-OVP-Built-At").as_deref(),
            Some("2026-07-09T00:00:00Z")
        );
        assert_eq!(
            header_of(&resp, "X-OVP-Run-Id").as_deref(),
            Some("daily-2026-07-09")
        );
        assert!(
            header_of(&resp, "X-OVP-Age-Seconds").is_some(),
            "age header present"
        );

        let v = body_json(resp);
        assert_eq!(v["built_at"], "2026-07-09T00:00:00Z");
        assert_eq!(v["run_id"], "daily-2026-07-09");
        assert!(
            v["age_seconds"].as_i64().unwrap() >= 0,
            "server-computed age spliced in"
        );

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn claim_endpoint_resolves_a_fresh_sources_metadata_without_a_dangling_citation() {
        // Torn-read guard: a claim cites case `good`, whose pack links source
        // `aaaa1111`, which is present in the freshly-loaded index. handle_claim
        // reads the model ONCE (before the ledger) so the citation joins the
        // SAME freshness — the source title/url/sha resolve, never a dangling
        // citation. write_ledger's claim `a` cites case `good`, unit `u-001`.
        let vault = portal_vault("claim-torn-read", "50-Inbox/03-Processed/good.md", "body\n");
        write_ledger(&vault);
        let st = state(vault.clone(), None);

        let resp = dispatch(&st, Method::Get, "/api/claim/a", "");
        assert_eq!(resp.status_code(), 200);
        // Response is paired with the projection it resolved against.
        assert_eq!(
            header_of(&resp, "X-OVP-Built-At").as_deref(),
            Some("2026-07-09T00:00:00Z")
        );
        let v = body_json(resp);
        assert_eq!(v["claim_id"], "a");
        let cit = &v["citations"][0];
        assert_eq!(cit["case_id"], "good");
        // The fresh source's metadata resolved from the SAME-freshness index —
        // NOT a dangling citation (case `good` → sha aaaa1111 via the pack).
        assert_eq!(
            cit["source_sha256"], "aaaa1111",
            "source sha resolved from the index"
        );
        assert_eq!(cit["source_title"], "Good Article", "source title resolved");
        assert_eq!(cit["source_url"], "https://example.com/good");

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn html_is_no_cache_hashed_assets_are_immutable() {
        // Regression: serve sent no Cache-Control, so browsers cached the SPA
        // shell and kept loading stale JS after a rebuild ("portal won't
        // update"). index.html must revalidate; hashed assets stay immutable.
        let root = temp_root("cache-headers");
        let vault = root.join("vault");
        let app = vault.join(".ovp/console/app/assets");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(vault.join(".ovp/console/app/index.html"), "<!doctype html>").unwrap();
        std::fs::write(app.join("index-abc123.js"), "console.log(1)").unwrap();
        let st = state(vault, None);

        let html = dispatch(&st, Method::Get, "/", "");
        let hv = header_value(&html, "Cache-Control");
        assert!(
            hv.contains("no-cache"),
            "index.html must not be cached, got {hv:?}"
        );

        let js = dispatch(&st, Method::Get, "/assets/index-abc123.js", "");
        let jv = header_value(&js, "Cache-Control");
        assert!(
            jv.contains("immutable"),
            "hashed asset should be immutable, got {jv:?}"
        );
    }

    #[test]
    fn unknown_api_routes_are_json_404_not_spa() {
        // With an SPA overlay present, a bad /api/* path used to fall through
        // to the extensionless-client-route rule and answer 200 + index.html.
        let root = temp_root("api-404");
        let vault = root.join("vault");
        std::fs::create_dir_all(vault.join(".ovp/console")).unwrap();
        let overlay = root.join("dist");
        std::fs::create_dir_all(&overlay).unwrap();
        std::fs::write(overlay.join("index.html"), "spa").unwrap();
        let st = state(vault, Some(overlay));

        for path in ["/api/nonexistent", "/api", "/api/", "/api/nope?x=1"] {
            let resp = dispatch(&st, Method::Get, path, "");
            assert_eq!(resp.status_code(), 404, "path {path}");
            let v = body_json(resp);
            assert_eq!(v["error"], "unknown api route", "path {path}");
        }

        // Non-API client routes still reach the SPA shell…
        assert_eq!(
            dispatch(&st, Method::Get, "/library", "").status_code(),
            200
        );
        // …exact API routes keep working even with a query string…
        let resp = dispatch(&st, Method::Get, "/api/refresh?x=1", "");
        assert_eq!(resp.status_code(), 200);
        // …and non-GET stays 405.
        assert_eq!(
            dispatch(&st, Method::Post, "/api/model", "").status_code(),
            405
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn source_api_rejects_traversal_paths() {
        let vault = portal_vault("source-traversal", "../secret.md", "body\n");
        // A secret OUTSIDE the vault that `..` would reach.
        std::fs::write(vault.parent().unwrap().join("secret.md"), "TOP SECRET").unwrap();
        let st = state(vault.clone(), None);

        let resp = handle_source_api(&st, "/api/source/aaaa1111");
        assert_eq!(resp.status_code(), 200); // meta still served
        let v = body_json(resp);
        assert!(v["doc"]["markdown"].is_null());
        assert_eq!(v["doc"]["error"], "source path rejected");

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn source_api_rejects_windows_absolute_rel_path() {
        // `C:\evil` is NOT absolute per is_absolute() on Unix, but on a
        // Windows host Path::join would discard the vault root — rejected.
        let vault = portal_vault("source-win-abs", "C:\\evil", "body\n");
        let st = state(vault.clone(), None);

        let v = body_json(handle_source_api(&st, "/api/source/aaaa1111"));
        assert!(v["doc"]["markdown"].is_null());
        assert_eq!(v["doc"]["error"], "source path rejected");

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn source_api_truncates_oversized_markdown() {
        let big = "x".repeat(MAX_SOURCE_DOC_BYTES + 100);
        let vault = portal_vault("source-big", "50-Inbox/03-Processed/good.md", &big);
        let st = state(vault.clone(), None);

        let v = body_json(handle_source_api(&st, "/api/source/aaaa1111"));
        assert_eq!(v["doc"]["truncated"], true);
        assert_eq!(
            v["doc"]["markdown"].as_str().unwrap().len(),
            MAX_SOURCE_DOC_BYTES
        );

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn source_api_without_evidence_reports_unavailable() {
        let vault = portal_vault(
            "source-no-evidence",
            "50-Inbox/03-Processed/good.md",
            "body\n",
        );
        std::fs::remove_file(vault.join(".ovp/index/evidence.json")).unwrap();
        let st = state(vault.clone(), None);

        let v = body_json(handle_source_api(&st, "/api/source/aaaa1111"));
        assert_eq!(v["memory"]["evidence_available"], false);
        assert!(v["memory"]["cards"].as_array().unwrap().is_empty());
        assert!(v["memory"]["units"].as_array().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn ask_without_llm_config_is_503_json() {
        let vault = portal_vault("ask-no-llm", "50-Inbox/03-Processed/good.md", "body\n");
        let st = state(vault.clone(), None); // ask_client: None

        let resp = ask(&st, r#"{"question":"anything"}"#);
        assert_eq!(resp.status_code(), 503);
        let v = body_json(resp);
        assert_eq!(v["error"], "llm not configured");
        assert_eq!(v["code"], "llm_not_configured");

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn ask_503s_disambiguate_missing_index_from_missing_llm() {
        // An LLM IS configured but the vault has no index — the portal
        // must be able to tell this apart from the missing-key case, so
        // the `code` field differs.
        let root = temp_root("ask-no-index");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let mut st = state(vault, None);
        st.ask_client = Some(scripted_factory("answer", Duration::ZERO));

        let resp = ask(&st, r#"{"question":"anything"}"#);
        assert_eq!(resp.status_code(), 503);
        let v = body_json(resp);
        assert_eq!(v["code"], "index_unavailable");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ask_guard_derives_from_transport_timeout_env() {
        let with = |v: Option<&str>| {
            ask_guard(|k| {
                assert_eq!(k, "OVP_LLM_TIMEOUT_SECS");
                v.map(str::to_string)
            })
        };
        // Absent → provider default (180s) + margin.
        assert_eq!(
            with(None),
            Duration::from_secs(DEFAULT_TRANSPORT_TIMEOUT_SECS + ASK_GUARD_MARGIN_SECS)
        );
        // Runbook value 480 → 480 + margin: the guard must outlive the
        // billable call, never 504 while the transport is still waiting.
        assert_eq!(with(Some("480")), Duration::from_secs(480 + 30));
        // 0 = transport timeout disabled → the guard becomes the only
        // bound, at its own generous cap.
        assert_eq!(
            with(Some("0")),
            Duration::from_secs(ASK_GUARD_NO_TRANSPORT_TIMEOUT_SECS)
        );
        // Garbage falls back to the default (the CLIENT fails loud on it).
        assert_eq!(
            with(Some("lots")),
            Duration::from_secs(DEFAULT_TRANSPORT_TIMEOUT_SECS + ASK_GUARD_MARGIN_SECS)
        );
    }

    #[test]
    fn ask_concurrency_cap_answers_429_and_slot_survives_the_504() {
        use std::time::Instant;

        let vault = portal_vault("ask-429", "50-Inbox/03-Processed/good.md", "body\n");
        let mut st = state(vault.clone(), None);
        st.ask_client = Some(scripted_factory("answer", Duration::from_millis(400)));
        st.ask_timeout = Duration::from_millis(50); // guard fires mid-pipeline
        st.ask_slots = AskSlots::new(1);
        let st = Arc::new(st);

        // First ask: the guard 504s, but the pipeline is still running…
        let body = r#"{"question":"memory"}"#;
        assert_eq!(ask(&st, body).status_code(), 504);

        // …so its slot is STILL taken: the next ask is refused immediately
        // (429, no queue) — a timed-out billable call must keep counting
        // against the cap until the provider returns.
        let started = Instant::now();
        let resp = ask(&st, body);
        assert_eq!(resp.status_code(), 429);
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "429 must be immediate, not queued"
        );
        let v = body_json(resp);
        assert_eq!(v["code"], "ask_busy");

        // Once the pipeline actually finishes, the slot frees: the next
        // ask gets a real attempt again (504 via the tiny guard — the
        // point is it is NOT a 429).
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(ask(&st, body).status_code(), 504);

        // Let that last pipeline drain before removing its vault.
        std::thread::sleep(Duration::from_millis(600));
        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn ask_malformed_body_is_400() {
        let vault = portal_vault("ask-bad-body", "50-Inbox/03-Processed/good.md", "body\n");
        let st = state(vault.clone(), None);

        // Not JSON / wrong shape / blank question — all 400 with a JSON
        // error, and all checked BEFORE the llm-config 503.
        for body in [
            "not json",
            "{}",
            r#"{"question":"   "}"#,
            r#"{"question":7}"#,
        ] {
            let resp = ask(&st, body);
            assert_eq!(resp.status_code(), 400, "body {body}");
            let v = body_json(resp);
            assert!(v["error"].is_string(), "body {body}");
        }

        // Oversize bodies are rejected, not silently truncated.
        let huge = format!(
            r#"{{"question":"{}"}}"#,
            "x".repeat(MAX_POST_BODY_BYTES + 10)
        );
        assert_eq!(ask(&st, &huge).status_code(), 400);

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn ask_answers_with_ordered_citations_and_saves_chat() {
        let vault = portal_vault("ask-e2e", "50-Inbox/03-Processed/good.md", "body\n");
        let answer = "Filesystem is memory [claim:c01], grounded \
                      [unit:unit:40-Resources/Reader/good:u-001], and a ghost [card:nope].";
        let mut st = state(vault.clone(), None);
        st.ask_client = Some(scripted_factory(answer, Duration::ZERO));

        let body = r#"{"question":"filesystem memory card unit text"}"#;
        let resp = ask(&st, body);
        assert_eq!(resp.status_code(), 200);
        let v = body_json(resp);
        assert_eq!(v["answer"], answer);
        assert!(v["context_hits"].as_u64().unwrap() >= 3);

        // Citations come back in first-appearance order with deep links.
        let cits = v["citations"].as_array().unwrap();
        assert_eq!(cits.len(), 3);
        assert_eq!(cits[0]["id"], "claim:c01");
        assert_eq!(cits[0]["kind"], "claim");
        assert_eq!(cits[0]["link_target"], "/knowledge#c01");
        assert_eq!(cits[0]["verified"], true);
        assert_eq!(cits[1]["kind"], "unit");
        // Unit resolves through the pack lookup to the source page…
        assert_eq!(cits[1]["link_target"], "/library/aaaa1111");
        assert_eq!(cits[1]["snippet"], "the exact quote");
        assert_eq!(cits[1]["verified"], true);
        // …and a citation that was never in evidence is kept, unverified,
        // with no link (never a dead target).
        assert_eq!(cits[2]["id"], "card:nope");
        assert_eq!(cits[2]["verified"], false);
        assert!(cits[2]["link_target"].is_null());

        assert_eq!(v["verified"]["cited"], 3);
        assert_eq!(v["verified"]["verified"], 2);
        assert_eq!(v["verified"]["missing"][0], "card:nope");

        // The chat was saved like `ovp2 ask --save` and is listed + readable.
        let chat = v["chat"].as_str().expect("chat name").to_string();
        assert!(
            vault
                .join(".ovp/chats")
                .join(format!("{chat}.md"))
                .is_file()
        );

        let list = body_json(dispatch(&st, Method::Get, "/api/chats", ""));
        let rows = list.as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["name"], chat.as_str());
        assert!(rows[0]["mtime"].as_u64().unwrap() > 0);

        let detail = dispatch(&st, Method::Get, &format!("/api/chats/{chat}"), "");
        assert_eq!(detail.status_code(), 200);
        let ct = detail
            .headers()
            .iter()
            .find(|h| {
                h.field
                    .as_str()
                    .as_str()
                    .eq_ignore_ascii_case("content-type")
            })
            .map(|h| h.value.as_str().to_string());
        assert_eq!(ct.as_deref(), Some("text/markdown; charset=utf-8"));
        use std::io::Read;
        let mut md = String::new();
        detail.into_reader().read_to_string(&mut md).unwrap();
        assert!(md.contains("filesystem memory card unit text"));
        assert!(md.contains("[claim:c01]"));

        // Multi-turn: continue the same chat → still one history entry.
        st.ask_client = Some(scripted_factory("follow-up answer", Duration::ZERO));
        let cont = serde_json::json!({
            "question": "and the follow-up?",
            "chat": chat,
            "history": [{
                "question": "filesystem memory card unit text",
                "answer": answer,
            }],
        })
        .to_string();
        let resp2 = ask(&st, &cont);
        assert_eq!(resp2.status_code(), 200);
        let v2 = body_json(resp2);
        assert_eq!(v2["chat"], chat.as_str());
        assert_eq!(v2["answer"], "follow-up answer");
        let list2 = body_json(dispatch(&st, Method::Get, "/api/chats", ""));
        assert_eq!(
            list2.as_array().unwrap().len(),
            1,
            "continued turns stay one history row"
        );
        let mut md2 = String::new();
        dispatch(&st, Method::Get, &format!("/api/chats/{chat}"), "")
            .into_reader()
            .read_to_string(&mut md2)
            .unwrap();
        assert!(md2.contains("and the follow-up?"));
        assert!(md2.contains("follow-up answer"));

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn ask_timeout_guard_answers_504() {
        let vault = portal_vault("ask-timeout", "50-Inbox/03-Processed/good.md", "body\n");
        let mut st = state(vault.clone(), None);
        st.ask_client = Some(scripted_factory("late", Duration::from_millis(300)));
        st.ask_timeout = Duration::from_millis(50);

        let resp = ask(&st, r#"{"question":"memory"}"#);
        assert_eq!(resp.status_code(), 504);
        let v = body_json(resp);
        assert_eq!(v["code"], "ask_timeout");
        // Honest copy: the guard does NOT cancel the provider call.
        assert!(v["error"].as_str().unwrap().contains("not cancelled"));

        // Let the detached worker finish before tearing the vault down.
        std::thread::sleep(Duration::from_millis(400));
        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn ask_rejects_non_json_content_type_with_415() {
        // A cross-origin CORS-"simple" POST (text/plain, form enctype, or
        // no content-type at all) must never reach the paid LLM pipeline.
        let vault = portal_vault("ask-415", "50-Inbox/03-Processed/good.md", "body\n");
        let mut st = state(vault.clone(), None);
        st.ask_client = Some(scripted_factory("answer", Duration::ZERO));

        let body = r#"{"question":"memory"}"#;
        for ct in [
            None,
            Some("text/plain"),
            Some("text/plain;charset=UTF-8"),
            Some("application/x-www-form-urlencoded"),
            Some("multipart/form-data"),
        ] {
            let headers = AskHeaders {
                content_type: ct.map(str::to_string),
                origin: None,
                host: None,
            };
            let resp = ask_with(&st, &headers, body);
            assert_eq!(resp.status_code(), 415, "content-type {ct:?}");
        }
        // …while a charset suffix on real JSON is fine (reaches the
        // pipeline and answers 200).
        let headers = AskHeaders {
            content_type: Some("application/json; charset=utf-8".into()),
            origin: None,
            host: None,
        };
        assert_eq!(ask_with(&st, &headers, body).status_code(), 200);

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn ask_rejects_foreign_origins_and_allows_loopback() {
        let vault = portal_vault("ask-origin", "50-Inbox/03-Processed/good.md", "body\n");
        let st = state(vault.clone(), None); // no LLM: pass-through = 503

        let body = r#"{"question":"memory"}"#;
        let with_origin = |origin: &str| AskHeaders {
            content_type: Some("application/json".into()),
            origin: Some(origin.into()),
            host: None,
        };

        // Foreign / opaque origins are refused before ANY other work.
        for evil in [
            "https://evil.example",
            "http://localhost.evil.example",
            "http://127.0.0.1.evil.example",
            "null",
            "file://",
        ] {
            let resp = ask_with(&st, &with_origin(evil), body);
            assert_eq!(resp.status_code(), 403, "origin {evil}");
        }

        // Loopback origins (any port — the vite dev proxy) pass the gate:
        // with no LLM configured they fall through to the 503, not a 403.
        for ok in [
            "http://localhost:5173",
            "http://127.0.0.1:8794",
            "http://[::1]:3141",
            "https://localhost",
        ] {
            let resp = ask_with(&st, &with_origin(ok), body);
            assert_eq!(resp.status_code(), 503, "origin {ok}");
        }
        // Absent Origin (curl, same-origin GET-navigations) also passes.
        assert_eq!(ask(&st, body).status_code(), 503);

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    /// P1 regression: a slow ask must NOT block the accept loop. Drives the
    /// real serve_loop over TCP: fire an ask whose scripted client sleeps
    /// 1.2s (saturating the 1-slot cap), then a concurrent GET /api/model
    /// AND a second ask — the GET must answer well before the first ask
    /// completes, and the second ask must be refused (429) immediately
    /// instead of queueing behind the paid call.
    /// A3b: the flag-gated agent path serves a full turn — response shape,
    /// resolved citations, executor coverage, durable transcript, progress
    /// feed. The scripted client answers with no tool calls (0-tool final).
    #[test]
    fn decision_relevance_replay_reaches_portal_agent_context() {
        #[allow(dead_code)]
        mod fixture { include!("../../../fixtures/decision-rerank-v1/support.rs"); }
        for mode in [ovp_llm::decision::runtime::DecisionMode::Off, ovp_llm::decision::runtime::DecisionMode::Shadow, ovp_llm::decision::runtime::DecisionMode::Enabled] {
            let tmp = tempfile::tempdir().unwrap();
            fixture::install(tmp.path(), mode);
            let enabled = mode == ovp_llm::decision::runtime::DecisionMode::Enabled;
            let mut st = state(tmp.path().to_path_buf(), None);
            st.ask_agent = true;
            st.ask_client = Some(Arc::new(move || Ok(Box::new(fixture::AgentClient(enabled)) as Box<dyn ModelClient>)));
            let response = ask(&st, r#"{"question":"retrieval","chat":"relevance-test"}"#);
            assert_eq!(response.status_code(), 200);
            let value: serde_json::Value = serde_json::from_slice(response.into_reader().get_ref()).unwrap();
            assert_eq!(value["stopped_reason"], "final", "{value}");
            assert!(value.to_string().contains("verified order"));
        }
    }

    #[test]
    fn agent_ask_serves_a_full_turn_with_receipts() {
        let vault = portal_vault("agent-turn", "50-Inbox/03-Processed/good.md", "body\n");
        let mut st = state(vault.clone(), None);
        st.ask_agent = true;
        st.ask_client = Some(scripted_factory(
            // One resolvable source ref (fixture sha) + one fabricated claim
            // key: the server must verify the first and flag the second.
            "answer [source:aaaa1111] and [claim:ck-fabricated]",
            Duration::from_millis(10),
        ));
        let resp = ask(&st, r#"{"question":"what do we know?"}"#);
        assert_eq!(resp.status_code(), 200);
        let v: serde_json::Value =
            serde_json::from_slice(resp.into_reader().get_ref()).unwrap();
        assert_eq!(v["agent"], true);
        assert_eq!(v["stopped_reason"], "final");
        assert_eq!(v["turn_id"], "t1");
        let chat = v["chat"].as_str().unwrap().to_string();
        assert!(chat.starts_with("agent-"), "{chat}");
        // 0-tool turn → every layer honestly not_queried, model never fills it.
        assert_eq!(v["coverage"]["sources"], "not_queried");
        assert_eq!(v["coverage"]["claims"], "not_queried");
        assert_eq!(v["coverage"]["body"], "not_queried");
        // Citations: resolved receipt vs flagged fabrication.
        let cits = v["citations"].as_array().unwrap();
        let src = cits.iter().find(|c| c["kind"] == "source").unwrap();
        assert_eq!(src["verified"], true);
        assert_eq!(src["link_target"], "/library/aaaa1111");
        let claim = cits.iter().find(|c| c["kind"] == "claim").unwrap();
        assert_eq!(claim["verified"], false);
        // The transcript committed durably under .ovp/ask-sessions/.
        let transcript = vault.join(format!(".ovp/ask-sessions/{chat}.jsonl"));
        let body = std::fs::read_to_string(&transcript).unwrap();
        assert!(body.contains("turn_finished"), "{body}");
        // History parity (A3d): the answered turn also lands on the saved-
        // chat surface the /api/chats rail reads.
        let chat_md = vault.join(format!(".ovp/chats/{chat}.md"));
        let md = std::fs::read_to_string(&chat_md).unwrap();
        assert!(md.contains("**Q:** what do we know?"), "{md}");
        assert!(md.contains("**A:** answer"), "{md}");
        // Progress feed: started + final, done.
        let resp = dispatch(
            &st,
            Method::Get,
            &format!("/api/ask/progress?chat={chat}"),
            "",
        );
        let v: serde_json::Value =
            serde_json::from_slice(resp.into_reader().get_ref()).unwrap();
        assert_eq!(v["done"], true);
        assert_eq!(v["stage"], "completed");
        let events: Vec<&str> = v["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["event"].as_str().unwrap())
            .collect();
        assert_eq!(events.first().copied(), Some("started"));
        assert_eq!(events.last().copied(), Some("final"));
    }

    /// A3c: /api/model advertises the agent flag so the SPA knows to mint a
    /// session id and poll the live feed; args_brief narrates scalar
    /// arguments (priority keys first) and never echoes nested structures.
    #[test]
    fn agent_mode_discovery_and_args_narration() {
        let vault = portal_vault("agent-disc", "50-Inbox/03-Processed/good.md", "body\n");
        let mut st = state(vault, None);
        st.ask_agent = true;
        let v = body_json(dispatch(&st, Method::Get, "/api/model", ""));
        assert_eq!(v["ask_agent"], true);
        // The canonical discovery endpoint works WITHOUT an index (parity
        // with the agent path itself — /api/model 503s on a fresh vault).
        let v = body_json(dispatch(&st, Method::Get, "/api/ask/status", ""));
        assert_eq!(v["agent"], true);
        let bare = std::env::temp_dir()
            .join(format!("ovp-server-test-{}-agent-disc-bare", std::process::id()));
        std::fs::create_dir_all(&bare).unwrap();
        let mut unindexed = state(bare, None);
        unindexed.ask_agent = true;
        let resp = dispatch(&unindexed, Method::Get, "/api/model", "");
        assert_eq!(resp.status_code(), 503);
        let resp = dispatch(&unindexed, Method::Get, "/api/ask/status", "");
        assert_eq!(resp.status_code(), 200);
        assert_eq!(body_json(resp)["agent"], true);
        st.ask_agent = false;
        let v = body_json(dispatch(&st, Method::Get, "/api/model", ""));
        assert_eq!(v["ask_agent"], false);
        let v = body_json(dispatch(&st, Method::Get, "/api/ask/status", ""));
        assert_eq!(v["agent"], false);

        let brief = args_brief(&serde_json::json!({
            "limit": 10, "query": "agent memory", "filters": {"deep": true}
        }));
        assert_eq!(brief, "query=agent memory · limit=10");
        assert_eq!(args_brief(&serde_json::json!({"nested": {"x": 1}})), serde_json::Value::Null);
        assert_eq!(args_brief(&serde_json::json!("free text")), serde_json::Value::Null);
        let long = args_brief(&serde_json::json!({"query": "q".repeat(300)}));
        assert!(long.as_str().unwrap().chars().count() <= 120);
    }

    /// A3b round-1 gate: idempotent retries replay the completed turn (no
    /// second paid call), generated session ids never collide, and ambiguous
    /// legacy claim_ids get NO anchor link (fail-closed, legacy-path parity).
    #[test]
    fn agent_ask_idempotent_retry_and_collision_safe_ids() {
        let vault = portal_vault("agent-idem", "50-Inbox/03-Processed/good.md", "body\n");
        let mut st = state(vault, None);
        st.ask_agent = true;
        st.ask_client = Some(scripted_factory("first answer", Duration::from_millis(5)));
        let resp = ask(
            &st,
            r#"{"question":"q","chat":"idem-s","idempotency_key":"key-1"}"#,
        );
        assert_eq!(resp.status_code(), 200);
        let first: serde_json::Value =
            serde_json::from_slice(resp.into_reader().get_ref()).unwrap();
        // Retry with the same key: same turn, no second model call (the
        // scripted factory would answer differently is irrelevant — the
        // replay never invokes it; assert the SAME turn id + answer).
        let resp = ask(
            &st,
            r#"{"question":"q","chat":"idem-s","idempotency_key":"key-1"}"#,
        );
        assert_eq!(resp.status_code(), 200);
        let retry: serde_json::Value =
            serde_json::from_slice(resp.into_reader().get_ref()).unwrap();
        assert_eq!(retry["turn_id"], first["turn_id"]);
        assert_eq!(retry["answer"], "first answer");

        // Two chat-less asks get DISTINCT generated session ids.
        let r1 = ask(&st, r#"{"question":"a"}"#);
        let r2 = ask(&st, r#"{"question":"b"}"#);
        let v1: serde_json::Value =
            serde_json::from_slice(r1.into_reader().get_ref()).unwrap();
        let v2: serde_json::Value =
            serde_json::from_slice(r2.into_reader().get_ref()).unwrap();
        assert_ne!(v1["chat"], v2["chat"], "generated ids must never collide");
    }

    /// A3b round-1 gate: the ambiguity rule on claim anchors, unit-level.
    #[test]
    fn agent_citations_fail_closed_on_ambiguous_claim_ids() {
        use ovp_domain::crystal::{
            CrystalStatus, DurableRecord, FinalClass, ProvenanceClass, StrengthClass,
        };
        let record = |key: &str, id: &str| DurableRecord {
            claim_key: key.into(),
            claim_id: id.into(),
            claim: "text".into(),
            theme: String::new(),
            theme_id: None,
            source_cases: vec![],
            citations: vec![],
            provenance_score: 1.0,
            provenance_class: ProvenanceClass::Durable,
            strength: StrengthClass::Supported,
            strength_rationale: String::new(),
            final_class: FinalClass::Durable,
            run_id: "r".into(),
            status: CrystalStatus::Active,
        };
        let records = vec![record("ck-a", "dup"), record("ck-b", "dup"), record("ck-c", "uniq")];
        // A real (fixture-built) index: agent_citations only reads sources.
        let vault = portal_vault("agent-ambig", "50-Inbox/03-Processed/good.md", "body\n");
        let model = read_index(&vault).unwrap();
        let cits = agent_citations("[claim:ck-a] [claim:ck-c]", &model, &records, None);
        let a = &cits[0];
        assert_eq!(a["verified"], true, "the key resolved uniquely");
        assert!(a["link_target"].is_null(), "shared claim_id anchor must be omitted");
        let c = &cits[1];
        assert_eq!(c["link_target"], "/knowledge#uniq");

        // Paired-eval finding: models decorate ids — titles after the sha,
        // angle brackets, leading spaces. The verifier extracts the first
        // bare token; RESOLUTION stays exact (garbage still fails).
        let decorated = agent_citations(
            "[source:aaaa1111 Some Article Title | Site] [source: <aaaa1111>] \
             [claim: <ck-c> trailing words] [claim:xxxx]",
            &model,
            &records,
            None,
        );
        assert_eq!(decorated[0]["verified"], true, "title-decorated sha resolves");
        assert_eq!(decorated[0]["link_target"], "/library/aaaa1111");
        assert_eq!(decorated[0]["id"], "source:aaaa1111", "stable bare id for UI match");
        // Prefer index title; when missing, fall back to the model decoration
        // so the citations rail never shows only a raw hash.
        let title0 = decorated[0]["title"].as_str().unwrap_or("");
        assert!(
            !title0.is_empty() && !title0.starts_with("source:aaaa"),
            "operator-facing title, got {title0:?}"
        );
        assert_eq!(decorated[1]["verified"], true, "angle-bracketed sha resolves");
        assert_eq!(decorated[2]["verified"], true, "decorated claim key resolves");
        assert_eq!(decorated[3]["verified"], false, "placeholder still fails");
    }

    /// A3b: a busy session answers 409 without touching the model, and an
    /// unknown session's progress is an empty done feed (no 404 fishing).
    #[test]
    fn agent_ask_busy_session_and_unknown_progress() {
        let vault = portal_vault("agent-busy", "50-Inbox/03-Processed/good.md", "body\n");
        let mut st = state(vault.clone(), None);
        st.ask_agent = true;
        st.ask_client = Some(scripted_factory("unused", Duration::from_millis(5)));
        // Hold the session lock like an in-flight turn would.
        let store = ovp_memory::agent_transcript::SessionStore::open(
            &vault.join(".ovp/ask-sessions"),
            "held",
        )
        .unwrap();
        let _lock = store.lock().unwrap();
        let resp = ask(&st, r#"{"question":"q","chat":"held"}"#);
        assert_eq!(resp.status_code(), 409);

        let resp = dispatch(&st, Method::Get, "/api/ask/progress?chat=nope", "");
        let v: serde_json::Value =
            serde_json::from_slice(resp.into_reader().get_ref()).unwrap();
        assert_eq!(v["done"], true);
        assert_eq!(v["events"].as_array().unwrap().len(), 0);
    }

    /// A3b round-3 gate: an idempotency_key without a stable session is a
    /// contract error (session-local replay could never find it — the retry
    /// would silently bill a second turn).
    #[test]
    fn agent_ask_idempotency_requires_chat() {
        let vault = portal_vault("agent-idemchat", "50-Inbox/03-Processed/good.md", "body\n");
        let mut st = state(vault, None);
        st.ask_agent = true;
        st.ask_client = Some(scripted_factory("x", Duration::from_millis(5)));
        let resp = ask(&st, r#"{"question":"q","idempotency_key":"k"}"#);
        assert_eq!(resp.status_code(), 400);
        let v: serde_json::Value =
            serde_json::from_slice(resp.into_reader().get_ref()).unwrap();
        assert_eq!(v["code"], "idempotency_needs_chat");
    }

    /// A3b round-4 gate: a keyed replay succeeds WITHOUT provider access
    /// (credentials removed after the first turn), and malformed inputs are
    /// loud 400s (invalid chat id; invalid idempotency key).
    #[test]
    fn agent_ask_replay_without_provider_and_strict_validation() {
        let vault = portal_vault("agent-replay", "50-Inbox/03-Processed/good.md", "body\n");
        let mut st = state(vault, None);
        st.ask_agent = true;
        st.ask_client = Some(scripted_factory("paid answer", Duration::from_millis(5)));
        let resp = ask(
            &st,
            r#"{"question":"q","chat":"replay-s","idempotency_key":"rk"}"#,
        );
        assert_eq!(resp.status_code(), 200);
        // Credentials vanish: the factory now fails…
        st.ask_client = Some(Arc::new(|| Err("no key".to_string())));
        // …but the keyed retry replays the durable turn without a provider.
        let resp = ask(
            &st,
            r#"{"question":"q","chat":"replay-s","idempotency_key":"rk"}"#,
        );
        assert_eq!(resp.status_code(), 200, "replay must not need the provider");
        let v: serde_json::Value =
            serde_json::from_slice(resp.into_reader().get_ref()).unwrap();
        assert_eq!(v["answer"], "paid answer");
        assert_eq!(v["idempotent_replay"], true);

        // Strict validation: a supplied-but-invalid chat id is a loud 400
        // (silently regenerating would break replay)…
        let resp = ask(&st, r#"{"question":"q","chat":"has.dots"}"#);
        assert_eq!(resp.status_code(), 400);
        let v: serde_json::Value =
            serde_json::from_slice(resp.into_reader().get_ref()).unwrap();
        assert_eq!(v["code"], "invalid_chat");
        // …and so is a present-but-malformed idempotency key.
        let long_key = "k".repeat(200);
        let body = format!(
            r#"{{"question":"q","chat":"replay-s","idempotency_key":"{long_key}"}}"#
        );
        let resp = ask(&st, &body);
        assert_eq!(resp.status_code(), 400);
        let v: serde_json::Value =
            serde_json::from_slice(resp.into_reader().get_ref()).unwrap();
        assert_eq!(v["code"], "invalid_idempotency_key");
    }

    /// A3b round-2 gate: a fresh/unindexed vault still serves a zero-tool
    /// agent turn (no 503), with coverage reporting the missing layers.
    #[test]
    fn agent_ask_works_without_an_index() {
        let vault = temp_root("agent-noindex");
        let mut st = state(vault, None);
        st.ask_agent = true;
        st.ask_client = Some(scripted_factory(
            "I can search sources and claims.",
            Duration::from_millis(5),
        ));
        let resp = ask(&st, r#"{"question":"what can you do?"}"#);
        assert_eq!(resp.status_code(), 200, "capability turns must not need an index");
        let v: serde_json::Value =
            serde_json::from_slice(resp.into_reader().get_ref()).unwrap();
        assert_eq!(v["stopped_reason"], "final");
        assert_eq!(v["coverage"]["sources"], "not_queried");
    }

    /// A3b: flag OFF keeps the legacy path — the response carries the legacy
    /// shape (no agent marker), proving the default is byte-compatible.
    #[test]
    fn agent_flag_off_serves_legacy_shape() {
        let vault = portal_vault("agent-off", "50-Inbox/03-Processed/good.md", "body\n");
        let mut st = state(vault, None);
        st.ask_client = Some(scripted_factory("plain answer", Duration::from_millis(5)));
        let resp = ask(&st, r#"{"question":"q"}"#);
        assert_eq!(resp.status_code(), 200);
        let v: serde_json::Value =
            serde_json::from_slice(resp.into_reader().get_ref()).unwrap();
        assert!(v.get("agent").is_none(), "legacy path must not carry the agent marker");
    }

    #[test]
    fn ask_does_not_block_the_accept_loop() {
        use std::io::{Read, Write};
        use std::net::TcpStream;
        use std::time::Instant;

        let vault = portal_vault("ask-nonblock", "50-Inbox/03-Processed/good.md", "body\n");
        let mut st = state(vault.clone(), None);
        const ASK_DELAY: Duration = Duration::from_millis(1200);
        st.ask_client = Some(scripted_factory("answer [claim:c01]", ASK_DELAY));
        st.ask_slots = AskSlots::new(1);
        let state = Arc::new(st);

        let server = Arc::new(Server::http("127.0.0.1:0").expect("bind ephemeral port"));
        let port = server.server_addr().to_ip().expect("ip listener").port();
        {
            let server = Arc::clone(&server);
            let state = Arc::clone(&state);
            std::thread::spawn(move || serve_loop(&server, &state));
        }

        // Fire the slow ask; don't read its response yet.
        let ask_started = Instant::now();
        let body = r#"{"question":"memory"}"#;
        let mut ask_conn = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            ask_conn,
            "POST /api/ask HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        ask_conn.flush().unwrap();

        // Give the loop a beat to hand the ask to its worker…
        std::thread::sleep(Duration::from_millis(150));

        // …then the concurrent GET must answer while the ask is in flight.
        let get_started = Instant::now();
        let mut get_conn = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            get_conn,
            "GET /api/model HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut get_resp = String::new();
        get_conn.read_to_string(&mut get_resp).unwrap();
        let get_elapsed = get_started.elapsed();
        assert!(get_resp.starts_with("HTTP/1.1 200"), "{get_resp}");
        assert!(
            get_elapsed < Duration::from_millis(800),
            "GET /api/model blocked behind the ask: {get_elapsed:?}"
        );
        assert!(
            ask_started.elapsed() < ASK_DELAY,
            "ask finished too early to prove anything"
        );

        // A second ask while the slot is taken: refused fast with 429 —
        // never queued behind the in-flight paid call.
        let busy_started = Instant::now();
        let mut busy_conn = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            busy_conn,
            "POST /api/ask HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut busy_resp = String::new();
        busy_conn.read_to_string(&mut busy_resp).unwrap();
        assert!(busy_resp.starts_with("HTTP/1.1 429"), "{busy_resp}");
        assert!(busy_resp.contains("ask_busy"), "{busy_resp}");
        assert!(
            busy_started.elapsed() < Duration::from_millis(500),
            "429 must be immediate while saturated"
        );

        // The first ask itself still completes fine after its delay.
        let mut ask_resp = String::new();
        ask_conn.read_to_string(&mut ask_resp).unwrap();
        assert!(ask_resp.starts_with("HTTP/1.1 200"), "{ask_resp}");
        assert!(ask_started.elapsed() >= ASK_DELAY);

        server.unblock(); // let the loop thread exit
        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn loopback_origin_matcher() {
        assert!(is_loopback_origin("http://localhost:5173"));
        assert!(is_loopback_origin("http://127.0.0.1:8794"));
        assert!(is_loopback_origin("https://localhost"));
        assert!(is_loopback_origin("http://[::1]:3141"));
        assert!(!is_loopback_origin("https://evil.example"));
        assert!(!is_loopback_origin("http://localhost.evil.example"));
        assert!(!is_loopback_origin("null"));
        assert!(!is_loopback_origin("file://"));
        assert!(!is_loopback_origin(""));
        // Tailscale / LAN are not loopback — they need Host matching.
        assert!(!is_loopback_origin("http://100.114.30.43:3141"));
    }

    #[test]
    fn origin_matches_host_tailscale_and_rejects_evil() {
        // INV-6: portal opened at Tailscale IP must pass when Origin host
        // matches Host (including port).
        assert!(origin_matches_host(
            "http://100.114.30.43:3141",
            "100.114.30.43:3141"
        ));
        assert!(origin_matches_host(
            "http://100.114.30.43:3141/",
            "100.114.30.43:3141"
        ));
        // Case-insensitive host.
        assert!(origin_matches_host(
            "http://LocalHost:5173",
            "localhost:5173"
        ));
        // Default ports when omitted on Origin / Host.
        assert!(origin_matches_host("http://example.test", "example.test"));
        assert!(origin_matches_host("https://example.test", "example.test"));
        assert!(origin_matches_host(
            "http://example.test:80",
            "example.test"
        ));

        // Foreign Origin must not match a Tailscale Host.
        assert!(!origin_matches_host(
            "http://evil.example:3141",
            "100.114.30.43:3141"
        ));
        assert!(!origin_matches_host(
            "https://evil.example",
            "100.114.30.43:3141"
        ));
        // Same host, wrong port.
        assert!(!origin_matches_host(
            "http://100.114.30.43:9999",
            "100.114.30.43:3141"
        ));
        // Host without port must not accept a non-default Origin port.
        assert!(!origin_matches_host(
            "http://100.114.30.43:3141",
            "100.114.30.43"
        ));
        assert!(!origin_matches_host("null", "100.114.30.43:3141"));
        assert!(!origin_matches_host("file://", "100.114.30.43:3141"));
        assert!(!origin_matches_host("", "100.114.30.43:3141"));
    }

    #[test]
    fn guard_allows_tailscale_origin_matching_host() {
        let vault = portal_vault("ask-ts-origin", "50-Inbox/03-Processed/good.md", "body\n");
        let st = state(vault.clone(), None); // no LLM → 503 after guard

        let body = r#"{"question":"memory"}"#;
        let ok = AskHeaders {
            content_type: Some("application/json".into()),
            origin: Some("http://100.114.30.43:3141".into()),
            host: Some("100.114.30.43:3141".into()),
        };
        assert_eq!(ask_with(&st, &ok, body).status_code(), 503);

        let evil = AskHeaders {
            content_type: Some("application/json".into()),
            origin: Some("http://evil.example:3141".into()),
            host: Some("100.114.30.43:3141".into()),
        };
        assert_eq!(ask_with(&st, &evil, body).status_code(), 403);

        // Non-loopback Origin without Host still rejected.
        let no_host = AskHeaders {
            content_type: Some("application/json".into()),
            origin: Some("http://100.114.30.43:3141".into()),
            host: None,
        };
        assert_eq!(ask_with(&st, &no_host, body).status_code(), 403);

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }


    #[test]
    fn chats_list_is_empty_without_dir_and_detail_rejects_bad_names() {
        let vault = portal_vault("chats-empty", "50-Inbox/03-Processed/good.md", "body\n");
        let st = state(vault.clone(), None);

        // No .ovp/chats dir yet — empty list, not an error.
        let list = body_json(dispatch(&st, Method::Get, "/api/chats", ""));
        assert_eq!(list.as_array().unwrap().len(), 0);

        // Traversal-ish names are rejected outright; unknown names are 404.
        for bad in [
            "/api/chats/..%2f..%2fsecret",
            "/api/chats/../secret",
            "/api/chats/a%2Fb",
            "/api/chats/",
        ] {
            let resp = dispatch(&st, Method::Get, bad, "");
            assert_eq!(resp.status_code(), 400, "path {bad}");
        }
        assert_eq!(
            dispatch(&st, Method::Get, "/api/chats/1751812345", "").status_code(),
            404
        );

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn client_route_detection() {
        assert!(is_client_route("library"));
        assert!(is_client_route("library/84fbf6dc"));
        assert!(is_client_route("search"));
        assert!(is_client_route("viz/graph"));
        // Extensions (missed files) and malformed paths are not routes.
        assert!(!is_client_route("index.html"));
        assert!(!is_client_route("assets/app.js"));
        assert!(!is_client_route("library/file.md"));
        assert!(!is_client_route(""));
        assert!(!is_client_route("/etc/hosts"));
        assert!(!is_client_route("viz//etc"));
    }

    #[test]
    fn plain_relative_rejects_windows_prefixes_and_traversal() {
        assert!(is_plain_relative("index.html"));
        assert!(is_plain_relative("assets/app.js"));
        assert!(is_plain_relative("library/84fbf6dc"));
        // Traversal and Unix-absolute.
        assert!(!is_plain_relative(""));
        assert!(!is_plain_relative("../secret.txt"));
        assert!(!is_plain_relative("a/../../b"));
        assert!(!is_plain_relative("/etc/hosts"));
        // Windows prefix / rootdir forms — one Normal component on Unix,
        // absolute on Windows, so raw-byte checks must catch them.
        assert!(!is_plain_relative("C:\\windows\\system32"));
        assert!(!is_plain_relative("C:/windows/system32"));
        assert!(!is_plain_relative("\\\\srv\\share"));
        assert!(!is_plain_relative("\\evil"));
    }

    // ---- mtime-based cache auto-reload (fix/serve-mtime-reload) ----

    #[test]
    fn claim_endpoint_zh_lookup_uses_the_same_key_rule_as_model() {
        // write_ledger records carry DISTINCT claim_key ("a") and claim_id
        // ("id-a") — the regression CodeRabbit asked for: both endpoints
        // must key zh by claim_key first, or /api/model shows a translation
        // /api/claim/{id} omits.
        let vault = portal_vault("claim-zh-key", "50-Inbox/03-Processed/good.md", "body\n");
        write_ledger(&vault);
        let st = state(vault.clone(), None);
        let v = body_json(dispatch(&st, Method::Get, "/api/claim/a", ""));
        let key = v["claim_key"].as_str().expect("claim_key in body").to_string();
        let en = v["claim"].as_str().expect("claim text").to_string();
        // The fixture's UNDERLYING record has claim_id "id-a" ≠ claim_key
        // "a"; the body's public `claim_id` field historically carries the
        // KEY (see claim_body) — the explicit claim_key field states it.
        assert_eq!(key, "a");
        assert!(v.get("claim_zh").is_none(), "no zh yet");

        let mut zh = ovp_memory::bilingual::ClaimsZhFile::default();
        zh.entries.insert(
            key,
            ovp_memory::bilingual::ClaimZhEntry {
                claim_zh: "键一致性翻译".into(),
                en_hash: ovp_intake::vaultops::hex_sha256(en.trim().as_bytes())[..16].to_string(),
                model: None,
                translated_at: None,
            },
        );
        zh.save(&vault).unwrap();

        // Fresh state (the zh cache is mtime-keyed; a new file loads clean).
        let st = state(vault.clone(), None);
        let v = body_json(dispatch(&st, Method::Get, "/api/claim/a", ""));
        assert_eq!(v["claim_zh"], serde_json::json!("键一致性翻译"));

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn claim_endpoint_carries_citation_support_answers() {
        // INV-1422: the live claim view shows the shadow answer per citation.
        let vault = portal_vault("claim-support", "50-Inbox/03-Processed/good.md", "body\n");
        write_ledger(&vault);
        let st = state(vault.clone(), None);
        let v = body_json(dispatch(&st, Method::Get, "/api/claim/a", ""));
        assert!(v["citations"][0].get("support").is_none(), "no answers yet");

        let c = &v["citations"][0];
        let s = |x: &serde_json::Value| x.as_str().unwrap().to_string();
        let fp = ovp_domain::citation_support::fingerprint(
            &s(&v["claim"]),
            &s(&c["case_id"]),
            &s(&c["unit_id"]),
            &s(&c["quote"]),
        );
        let row = serde_json::json!({"claim_key":"a","citation":0,"status":"judged",
                                     "support":"says_nothing","confidence":0.92,"fingerprint":fp});
        std::fs::write(
            vault.join(".ovp/crystal/citation-support.jsonl"),
            row.to_string() + "\n",
        )
        .unwrap();
        let v = body_json(dispatch(&st, Method::Get, "/api/claim/a", ""));
        let support = &v["citations"][0]["support"];
        assert_eq!(support["flagged"], serde_json::json!(true));
        assert_eq!(support["support"], serde_json::json!("says_nothing"));

        let _ = std::fs::remove_dir_all(vault.parent().unwrap());
    }

    #[test]
    fn model_splices_claim_zh_on_every_row_including_unclassified() {
        let root = temp_root("claim-zh-splice");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();

        let mut model = index_dated("2026-08-06");
        model.claims = vec![
            ovp_index::ClaimRow {
                claim_id: "m1-01".into(),
                claim_key: Some("ck-fresh".into()),
                claim: "Agents need memory".into(),
                theme: Some("Unclassified".into()),
                theme_id: None,
                status: ovp_index::ClaimStatus::Durable,
                sources: vec![],
                strength: None,
                run_id: None,
                run_date: None,
                lane: None,
                patched_by: None,
            origin_source: None,
            adoption_timeline: Vec::new(),
            adoption_count: None,
            credit_rate: None,
            xy: None,
            },
            ovp_index::ClaimRow {
                claim_id: "m1-02".into(),
                claim_key: Some("ck-stale".into()),
                claim: "This text was edited after translation".into(),
                theme: Some("Unclassified".into()),
                theme_id: None,
                status: ovp_index::ClaimStatus::Caveated,
                sources: vec![],
                strength: None,
                run_id: None,
                run_date: None,
                lane: None,
                patched_by: None,
            origin_source: None,
            adoption_timeline: Vec::new(),
            adoption_count: None,
            credit_rate: None,
            xy: None,
            },
        ];
        ovp_index::write_index(&vault, &model).unwrap();

        let mut zh = ovp_memory::bilingual::ClaimsZhFile::default();
        let hash =
            |en: &str| ovp_intake::vaultops::hex_sha256(en.trim().as_bytes())[..16].to_string();
        zh.entries.insert(
            "ck-fresh".into(),
            ovp_memory::bilingual::ClaimZhEntry {
                claim_zh: "智能体需要记忆".into(),
                en_hash: hash("Agents need memory"),
                model: None,
                translated_at: None,
            },
        );
        // Stale: en_hash no longer matches the live claim text — must NOT
        // splice (fresh-by-en_hash is the honesty contract).
        zh.entries.insert(
            "ck-stale".into(),
            ovp_memory::bilingual::ClaimZhEntry {
                claim_zh: "过期翻译".into(),
                en_hash: hash("some OLD text"),
                model: None,
                translated_at: None,
            },
        );
        zh.save(&vault).unwrap();

        let st = state(vault.clone(), None);
        let body = body_json(handle_model(&st));
        let claims = body["claims"].as_array().expect("claims");
        // Unclassified membership is irrelevant: the splice is row-level,
        // not routed through theme-page citation.
        assert_eq!(claims[0]["claim_zh"], serde_json::json!("智能体需要记忆"));
        assert!(claims[1].get("claim_zh").is_none(), "stale zh must not splice");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn repair_rechecks_running_heartbeat_even_when_mtime_is_unchanged() {
        let root = temp_root("repair-heartbeat");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let st = state(vault.clone(), None);
        let (_guard, warning) = ovp_daily::HeartbeatGuard::start(&vault, "test-repair");
        assert!(warning.is_none());
        let path = st.last_run_path();
        let stamp = mtime_of(&path).unwrap();
        assert_eq!(st.current_last_run().unwrap().status, "running");
        assert_eq!(handle_index_rebuild_start(&st).status_code(), 409);

        // Simulate a vanished owner while keeping the cache key unchanged.
        let mut hb: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        hb["pid"] = serde_json::json!(0);
        std::fs::write(&path, hb.to_string()).unwrap();
        set_mtime(&path, stamp);
        assert_eq!(mtime_of(&path), Some(stamp));
        assert_eq!(st.current_last_run().unwrap().status, "aborted");
        drop(_guard);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn index_health_detects_fallback_and_verifies_repair() {
        ovp_index::sqlite::override_cache_base(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.run/stage4-tests-server"),
        );
        let root = temp_root("index-repair");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let model = index_dated("2026-03-03");
        let evidence = evidence_dated("2026-03-03");
        ovp_index::write_index(&vault, &model).unwrap();
        ovp_index::write_evidence(&vault, &evidence).unwrap();
        let st = state(vault.clone(), None);
        let status = || body_json(dispatch(&st, Method::Get, "/api/model", ""));
        let db = ovp_index::sqlite::sqlite_path(&vault).unwrap();
        assert_eq!(status()["search_index_issue"], "missing");
        assert!(!db.exists(), "polling must never create a database");
        assert!(verify_index_repair(&vault).is_err());
        let rebuild = || ovp_index::sqlite::write_shadow(&vault, &model, Some(&evidence)).unwrap();
        rebuild();
        verify_index_repair(&vault).unwrap();
        assert!(status()["search_index_issue"].is_null());
        // Same generation metadata, different content, last-good DB retained.
        let mut changed = evidence.clone();
        changed.date = "2026-03-04".into();
        ovp_index::write_evidence(&vault, &changed).unwrap();
        set_mtime(&evidence_path(&vault), SystemTime::now() + Duration::from_secs(1));
        assert_eq!(status()["search_index_issue"], "stale");
        assert!(verify_index_repair(&vault).is_err());
        ovp_index::write_evidence(&vault, &evidence).unwrap();
        verify_index_repair(&vault).unwrap();
        std::fs::remove_file(&db).unwrap();
        assert_eq!(status()["sqlite_error"], "missing");
        std::fs::write(&db, "broken").unwrap();
        assert_eq!(status()["search_index_issue"], "unreadable");
        rebuild();
        assert!(status()["sqlite_error"].is_null());
        ovp_index::write_index(&vault, &index_dated("2026-04-04")).unwrap();
        set_mtime(&vault.join(".ovp/index/index.json"), SystemTime::now() + Duration::from_secs(3));
        assert_eq!(status()["search_index_issue"], "stale");
        assert!(verify_index_repair(&vault).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn serves_from_sqlite_shadow_even_without_json() {
        // Stage 4: the sqlite shadow is the serving store. Keep the test
        // cache out of the developer's real platform cache (OnceLock,
        // first-call-wins; other tests resolve misses to the JSON fallback
        // either way).
        ovp_index::sqlite::override_cache_base(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.run/stage4-tests-server"),
        );
        let root = temp_root("sqlite-serving");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();

        let model = index_dated("2026-03-03");
        let evidence = evidence_dated("2026-03-03");
        ovp_index::write_index(&vault, &model).unwrap();
        ovp_index::write_evidence(&vault, &evidence).unwrap();
        // Round-trip through the JSON readers so the shadow is built from
        // the EXACT on-disk generation (write normalizes formatting).
        let model = read_index(&vault).unwrap();
        let evidence = ovp_index::read_evidence(&vault).unwrap();
        ovp_index::sqlite::write_shadow(&vault, &model, Some(&evidence)).unwrap();

        // Remove the JSON projections: only the shadow can serve now.
        std::fs::remove_file(vault.join(".ovp/index/index.json")).unwrap();
        std::fs::remove_file(vault.join(".ovp/index/evidence.json")).unwrap();

        let st = state(vault.clone(), None);
        assert_eq!(st.current_model().expect("model from sqlite").date, "2026-03-03");
        assert_eq!(
            st.current_evidence().expect("evidence from sqlite").date,
            "2026-03-03"
        );
        assert_eq!(*st.serving_backend.read().unwrap(), "sqlite");

        // A JSON-only rebuild (the tag-curation path re-writes index.json
        // without re-shadowing) must flip serving to the NEWER JSON — a
        // valid but OLDER shadow generation must not shadow it.
        ovp_index::write_index(&vault, &index_dated("2026-04-04")).unwrap();
        set_mtime(
            &vault.join(".ovp/index/index.json"),
            SystemTime::now() + Duration::from_secs(5),
        );
        assert_eq!(
            st.current_model().expect("model from json").date,
            "2026-04-04",
            "newer JSON must win over an older valid shadow"
        );
        assert_eq!(*st.serving_backend.read().unwrap(), "json");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A minimal index whose `date` field labels the version, so tests can
    /// assert WHICH on-disk model an accessor returned.
    fn index_dated(date: &str) -> IndexModel {
        use ovp_index::{OpsState, Totals};
        IndexModel {
            schema: "ovp.index/v2".into(),
            date: date.into(),
            built_at: Some(format!("{date}T00:00:00Z")),
            run_id: None,
            totals: Totals::default(),
            sources: vec![],
            packs: vec![],
            claims: vec![],
            runs: vec![],
            ops: OpsState::default(),
        }
    }

    /// A minimal evidence sidecar whose `date` field labels the version.
    fn evidence_dated(date: &str) -> EvidenceModel {
        EvidenceModel {
            schema: "ovp.index.evidence/v1".into(),
            date: date.into(),
            cards: vec![],
            units: vec![],
            warnings: vec![],
        }
    }

    /// Pin a file's mtime explicitly (std 1.75+ `File::set_modified`) — mtime
    /// resolution is coarse, so tests advance/hold it deterministically
    /// rather than sleeping.
    fn set_mtime(path: &Path, t: SystemTime) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    #[test]
    fn current_model_reloads_after_index_mtime_advances() {
        let root = temp_root("model-mtime-reload");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let st = state(vault.clone(), None);
        let index = st.index_path();

        // v1 on disk, stamped at t0.
        ovp_index::write_index(&vault, &index_dated("2026-01-01")).unwrap();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        set_mtime(&index, t0);
        assert_eq!(st.current_model().unwrap().date, "2026-01-01");

        // A separate `daily` process rewrites the index with a NEWER model
        // and a bumped mtime — the running server must pick it up.
        ovp_index::write_index(&vault, &index_dated("2026-02-02")).unwrap();
        set_mtime(&index, t0 + Duration::from_secs(60));
        assert_eq!(st.current_model().unwrap().date, "2026-02-02");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn crystal_projections_cache_by_ledger_mtime() {
        let root = temp_root("crystal-mtime");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let st = state(vault.clone(), None);

        // Absent ledger caches empty — and the appearance of one reloads.
        assert_eq!(st.crystal_projections().0.len(), 0);
        write_ledger(&vault);
        let ledger = vault
            .join(VaultLayout::new().crystal_store_dir())
            .join("ledger.jsonl");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        set_mtime(&ledger, t0);
        let (records, lineage) = st.crystal_projections();
        assert_eq!(records.len(), 2);
        assert!(!lineage.is_empty());

        // Unchanged mtime → the SAME Arc back, no refold.
        let again = st.crystal_projections();
        assert!(Arc::ptr_eq(&records, &again.0));
        assert!(Arc::ptr_eq(&lineage, &again.1));

        // A crystal-synth run rewrites the ledger with a bumped mtime — the
        // running server must refold.
        std::fs::write(&ledger, "").unwrap();
        set_mtime(&ledger, t0 + Duration::from_secs(60));
        assert_eq!(st.crystal_projections().0.len(), 0);

        // A SAME-mtime rewrite is invisible to the stamp — /api/refresh must
        // force the refold (the case the endpoint exists for).
        write_ledger(&vault);
        set_mtime(&ledger, t0 + Duration::from_secs(60));
        assert_eq!(st.crystal_projections().0.len(), 0, "stamp hides the rewrite");
        st.refresh_model();
        assert_eq!(st.crystal_projections().0.len(), 2, "refresh forces the refold");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn current_model_does_not_reload_when_mtime_unchanged() {
        let root = temp_root("model-mtime-hold");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let st = state(vault.clone(), None);
        let index = st.index_path();

        ovp_index::write_index(&vault, &index_dated("2026-01-01")).unwrap();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000);
        set_mtime(&index, t0);
        assert_eq!(st.current_model().unwrap().date, "2026-01-01");

        // Corrupt the bytes but KEEP the mtime equal: a freshness check that
        // re-stat's (not re-parses) still serves the cached good model. If it
        // re-read on every call this would panic/None on the garbage.
        std::fs::write(&index, b"{ not json").unwrap();
        set_mtime(&index, t0);
        assert_eq!(st.current_model().unwrap().date, "2026-01-01");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn current_evidence_reloads_after_evidence_mtime_advances() {
        let root = temp_root("evidence-mtime-reload");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let st = state(vault.clone(), None);
        let ev_path = st.evidence_path();

        ovp_index::write_evidence(&vault, &evidence_dated("2026-01-01")).unwrap();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(3_000_000);
        set_mtime(&ev_path, t0);
        assert_eq!(st.current_evidence().unwrap().date, "2026-01-01");

        ovp_index::write_evidence(&vault, &evidence_dated("2026-02-02")).unwrap();
        set_mtime(&ev_path, t0 + Duration::from_secs(60));
        assert_eq!(st.current_evidence().unwrap().date, "2026-02-02");

        // mtime held → cached (corrupt bytes, same mtime, still good).
        let t1 = t0 + Duration::from_secs(60);
        std::fs::write(&ev_path, b"{ not json").unwrap();
        set_mtime(&ev_path, t1);
        assert_eq!(st.current_evidence().unwrap().date, "2026-02-02");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn api_refresh_forces_reload_even_when_mtime_unchanged() {
        let root = temp_root("refresh-forces-reload");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let st = state(vault.clone(), None);
        let index = st.index_path();

        ovp_index::write_index(&vault, &index_dated("2026-01-01")).unwrap();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(4_000_000);
        set_mtime(&index, t0);
        assert_eq!(st.current_model().unwrap().date, "2026-01-01");

        // Rewrite the model but PIN the mtime unchanged — auto-reload would
        // (correctly) not fire, but /api/refresh must still force it in.
        ovp_index::write_index(&vault, &index_dated("2026-09-09")).unwrap();
        set_mtime(&index, t0);
        assert_eq!(
            dispatch(&st, Method::Get, "/api/refresh", "").status_code(),
            200
        );
        assert_eq!(st.current_model().unwrap().date, "2026-09-09");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn absent_index_stays_none_without_rereading_until_it_appears() {
        let root = temp_root("model-absent-then-appears");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let st = state(vault.clone(), None);

        // No index yet → None (as before), and the miss is cached.
        assert!(st.current_model().is_none());
        assert!(st.current_model().is_none());

        // The first run writes the index — the next accessor picks it up
        // (absent-file stamp was None; a present file's stamp differs).
        ovp_index::write_index(&vault, &index_dated("2026-03-03")).unwrap();
        assert_eq!(st.current_model().unwrap().date, "2026-03-03");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// P1 regression: the index bakes `ops.last_run` at build time, so a crash
    /// after the heartbeat starts but before the index rebuild leaves the baked
    /// copy saying "running" forever. The server MUST read the sidecar LIVE and
    /// report the finalized status — never the stale baked snapshot.
    #[test]
    fn server_prefers_live_heartbeat_over_stale_baked_last_run() {
        let root = temp_root("live-heartbeat-overlay");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let st = state(vault.clone(), None);

        // Bake an index whose ops.last_run says "running" (the stale snapshot).
        let mut baked = index_dated("2026-07-12");
        baked.ops.last_run = Some(LastRunModel {
            run_id: "daily-2026-07-12".into(),
            started_at: "2026-07-12T09:00:00Z".into(),
            ended_at: None,
            status: "running".into(),
            processed: None,
            failed: None,
            blocked: None,
            capped: None,
            queued_after: None,
            processed_so_far: None,
            total_planned: None,
            current: None,
            recent: vec![],
            error: None,
        });
        ovp_index::write_index(&vault, &baked).unwrap();

        // On disk the run actually FINISHED — write a finalized sidecar.
        let (g, _) = ovp_daily::HeartbeatGuard::start(&vault, "daily-2026-07-12");
        g.finalize_completed(ovp_daily::RunCounts {
            processed: 8,
            queued_after: 180,
            ..Default::default()
        });

        // /api/model overlays the live sidecar over the baked "running".
        let live = st.model_with_live_last_run().unwrap();
        let lr = live.ops.last_run.expect("live last_run present");
        assert_eq!(
            lr.status, "completed",
            "must reflect the finalized sidecar, not baked 'running'"
        );
        assert_eq!(lr.processed, Some(8));

        // /api/settings reads the same live value.
        let resp = dispatch(&st, Method::Get, "/api/settings", "");
        assert_eq!(resp.status_code(), 200);
        let v = body_json(resp);
        assert_eq!(v["last_run"]["status"], "completed");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A still-running index snapshot with NO sidecar (e.g. sidecar deleted)
    /// overlays to None — the server never re-serves the stale baked value.
    #[test]
    fn live_overlay_nulls_baked_last_run_when_sidecar_absent() {
        let root = temp_root("live-heartbeat-absent");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let st = state(vault.clone(), None);

        let mut baked = index_dated("2026-07-12");
        baked.ops.last_run = Some(LastRunModel {
            run_id: "r".into(),
            started_at: "2026-07-12T09:00:00Z".into(),
            ended_at: None,
            status: "running".into(),
            processed: None,
            failed: None,
            blocked: None,
            capped: None,
            queued_after: None,
            processed_so_far: None,
            total_planned: None,
            current: None,
            recent: vec![],
            error: None,
        });
        ovp_index::write_index(&vault, &baked).unwrap();

        let live = st.model_with_live_last_run().unwrap();
        assert!(
            live.ops.last_run.is_none(),
            "no sidecar → live overlay is None, not the stale baked snapshot"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The T2 curation loop end-to-end at the dispatch level: GET /api/tags
    /// lists the vocabulary+proposals; POST /api/tags/decision records into
    /// the MACHINE-owned decisions.toml (operator aliases.toml untouched) and
    /// the rebuilt index reflects the merge; POST /api/source/:sha/tags is
    /// the sanctioned frontmatter write and retires inferred tags.
    #[test]
    fn tag_curation_endpoints_round_trip() {
        let root = temp_root("tag-curation");
        let vault = root.join("vault");
        std::fs::create_dir_all(vault.join("50-Inbox/01-Raw/2026-07")).unwrap();
        let note = vault.join("50-Inbox/01-Raw/2026-07/n.md");
        std::fs::write(
            &note,
            "---\ntitle: N\nsource: https://e.x/n\ntags:\n  - ai-agents\n---\nbody\n",
        )
        .unwrap();
        // A proposals file with one pending merge.
        std::fs::create_dir_all(vault.join(".ovp/tags")).unwrap();
        std::fs::write(
            vault.join(".ovp/tags/proposals.json"),
            r#"{"schema":"ovp.tags-proposals/v1","proposals":[{"alias":"ai-agents","alias_count":1,"canonical":"agent","canonical_count":9,"cosine":0.93}]}"#,
        )
        .unwrap();
        let model = ovp_index::build_index(&vault, "2026-07-16", None).unwrap();
        ovp_index::write_index(&vault, &model).unwrap();
        let st = state(vault.clone(), None);

        // GET: the pending proposal + the tag counts are visible.
        let v = body_json(dispatch(&st, Method::Get, "/api/tags", ""));
        assert_eq!(v["proposals"][0]["alias"], "ai-agents");
        assert_eq!(v["tags"][0]["tag"], "ai-agents");

        // POST accept: decisions.toml written, index rebuilt with the merge.
        let resp = dispatch(
            &st,
            Method::Post,
            "/api/tags/decision",
            r#"{"action":"accept","alias":"ai-agents","canonical":"agent"}"#,
        );
        assert_eq!(resp.status_code(), 200);
        assert!(vault.join(".ovp/tags/decisions.toml").exists());
        assert!(
            !vault.join(".ovp/tags/aliases.toml").exists(),
            "operator file untouched"
        );
        let v = body_json(dispatch(&st, Method::Get, "/api/tags", ""));
        assert_eq!(v["tags"][0]["tag"], "agent", "merge applied on rebuild");
        assert!(
            v["proposals"].as_array().unwrap().is_empty(),
            "decided card retired"
        );

        // POST reject: the card retires IMMEDIATELY (proposals.json is only
        // regenerated by tags-suggest, so /api/tags must filter decisions).
        std::fs::write(
            vault.join(".ovp/tags/proposals.json"),
            r#"{"schema":"ovp.tags-proposals/v1","proposals":[{"alias":"crypto","alias_count":4,"canonical":"benchmark","canonical_count":5,"cosine":0.79}]}"#,
        )
        .unwrap();
        let resp = dispatch(
            &st,
            Method::Post,
            "/api/tags/decision",
            r#"{"action":"reject","alias":"crypto","canonical":"benchmark"}"#,
        );
        assert_eq!(resp.status_code(), 200);
        let v = body_json(dispatch(&st, Method::Get, "/api/tags", ""));
        assert!(
            v["proposals"].as_array().unwrap().is_empty(),
            "rejected card retired"
        );

        // POST source tags: the one sanctioned frontmatter write. Editing a
        // QUEUED note changes its content hash — the response must carry the
        // sha the source now lives under.
        let old_sha = model.sources[0].sha256.clone();
        let resp = dispatch(
            &st,
            Method::Post,
            &format!("/api/source/{old_sha}/tags"),
            r#"{"tags":["Memory Systems"]}"#,
        );
        assert_eq!(resp.status_code(), 200);
        let v = body_json(resp);
        let new_sha = v["sha"].as_str().unwrap();
        assert_ne!(new_sha, old_sha, "queued edit re-keys the row");
        let text = std::fs::read_to_string(&note).unwrap();
        assert!(text.contains("- \"memory-systems\""), "{text}");
        let rebuilt = ovp_index::read_index(&vault).unwrap();
        assert!(rebuilt.sources.iter().any(|s| s.sha256 == new_sha));

        // Bad requests fail loud, not silently.
        assert_eq!(
            dispatch(&st, Method::Post, "/api/tags/decision", "{}").status_code(),
            400
        );
        assert_eq!(
            dispatch(
                &st,
                Method::Post,
                "/api/source/nope/tags",
                r#"{"tags":["x"]}"#
            )
            .status_code(),
            404
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
