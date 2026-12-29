use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[macro_use]
mod progress;
mod commands;

#[derive(Debug)]
pub enum CliError {
    Io(String),
    Core(ovp_core::CoreError),
    Assembly(ovp_app::AssemblyError),
    /// A gate command produced its report but the gate did NOT pass (non-zero
    /// exit so CI / a durable writer can't treat it as success).
    Gate(String),
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CliError::Io(s) => write!(f, "io: {s}"),
            CliError::Core(e) => write!(f, "{e}"),
            CliError::Assembly(e) => write!(f, "assembly: {e}"),
            CliError::Gate(s) => write!(f, "gate: {s}"),
        }
    }
}

#[derive(Parser, Debug)]
// `--version` carries the build's commit, because that is what tells four
// independently-built copies of this binary apart. `artifacts` parses it.
#[command(
    name = "ovp2",
    // The dirty flag rides along: without it every OTHER artifact reads as
    // clean, because the reader can only see what --version prints.
    version = concat!(
        env!("CARGO_PKG_VERSION"),
        " (", env!("OVP2_GIT_SHA"),
        env!("OVP2_GIT_DIRTY_SUFFIX"),
        ")"
    ),
    about = "OVP Next — clean-core Rust pipeline"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// DEMOTED — M7–M13 substrate, off the blessed path (builds + tests, kept for reference).
    /// Parse a pipeline manifest and print its nodes, edges, and topological order.
    Graph {
        #[arg(long)]
        manifest: PathBuf,
    },
    /// DEMOTED — M7–M13 substrate, off the blessed path (builds + tests, kept for reference).
    /// Execute a pipeline with the v0.1 in-tree fake filters; dump plan + events to disk.
    Run {
        #[arg(long)]
        manifest: PathBuf,
        /// Required: opt-in flag so this command is never confused with a real run.
        #[arg(long)]
        fake: bool,
        /// Identifier stamped onto every event + the plan file name.
        #[arg(long, default_value = "demo")]
        run_id: String,
        /// Directory where `plans/` and `events/` will be written.
        #[arg(long, default_value = ".run")]
        out: PathBuf,
    },
    /// DEMOTED — M7–M13 substrate, off the blessed path (builds + tests, kept for reference).
    /// Apply a serialized WritePlan to a filesystem vault. Reads the
    /// plan JSON, runs VaultFsPlanApplier, prints the report.
    ApplyPlan {
        #[arg(long)]
        plan: PathBuf,
        #[arg(long)]
        vault_root: PathBuf,
        /// Walk the plan without writing anything; report-only.
        #[arg(long)]
        dry_run: bool,
        /// Optional path for an ApplyReport JSON dump.
        #[arg(long)]
        report: Option<PathBuf>,
    },
    /// DIAGNOSTIC — experimental/eval harness; not a product path.
    /// M14a.4 (experimental): copy-only probe — does the model verbatim-copy a
    /// substring from rendered spans? Diagnostic; writes no vault.
    CopyProbe {
        #[arg(long)]
        input: PathBuf,
        #[arg(long, default_value = ".run/m14/copyprobe")]
        out: PathBuf,
        #[arg(long, default_value = ".run/m14/cassettes")]
        cache_dir: PathBuf,
        #[arg(long, value_enum, default_value_t = ClientKindArg::Replay)]
        client: ClientKindArg,
        #[arg(long, default_value_t = 20)]
        max_spans: usize,
    },
    /// DIAGNOSTIC — experimental/eval harness; not a product path.
    /// M14a (experimental): extract grounded knowledge **Units** from a source
    /// and write a review pack to `--out`. Hand-harness — does NOT go through a
    /// manifest / GraphAssembler / RunCycle, writes no vault. Default client is
    /// replay-only; `--client live` records cassettes under `unit_extract/v1`.
    ExtractUnits {
        #[arg(long)]
        input: PathBuf,
        #[arg(long, default_value = ".run/m14/case")]
        out: PathBuf,
        #[arg(long, default_value = ".run/m14/cassettes")]
        cache_dir: PathBuf,
        #[arg(long, value_enum, default_value_t = ClientKindArg::Replay)]
        client: ClientKindArg,
        /// M14a.8: after the frozen-v5 base extract, run the independent critic
        /// (`unit_critic/v1`) + bounded TRIM/ADD repair, re-validated once. The
        /// base ALWAYS replays from `--cache-dir` (frozen v5); `--client live`
        /// applies to the CRITIC call only (records under `--critic-cache-dir`).
        #[arg(long)]
        repair: bool,
        /// Where the critic cassette lives. Defaults to `--cache-dir` so the v5
        /// base and the `unit_critic/v1` critic share one cassette root.
        #[arg(long)]
        critic_cache_dir: Option<PathBuf>,
    },
    /// PRODUCT — reader/crystal trunk (the blessed path).
    /// M17 Grounded Reader Trunk: Source → Grounded Units → Critic Repair → Reader
    /// Cards → a human-usable reader pack (collapsible HTML + flat MD, provenance
    /// intact). Fail-loud on truth-layer errors. NOT canonical/evergreen/RAG/Referent.
    /// `--render-only` renders a pack from existing --units-json + --cards-json.
    ReadSource {
        #[arg(long)]
        input: PathBuf,
        #[arg(long, default_value = ".run/reader/case")]
        out: PathBuf,
        #[arg(long, default_value = ".run/reader/cassettes")]
        cache_dir: PathBuf,
        #[arg(long)]
        critic_cache_dir: Option<PathBuf>,
        #[arg(long, value_enum, default_value_t = ClientKindArg::Replay)]
        client: ClientKindArg,
        #[arg(long)]
        render_only: bool,
        #[arg(long)]
        units_json: Option<PathBuf>,
        #[arg(long)]
        cards_json: Option<PathBuf>,
    },
    /// PRODUCT — the blessed daily operator loop (M30/M31): optional pinboard
    /// capture → intake sweep (Clippings/00-Capture/02-Pinboard → 01-Raw with
    /// URL/content dedup) → grounded reader trunk per NEW source → lifecycle
    /// move to 03-Processed → durable run report (`.ovp/reports/`) → read
    /// model + console refresh. Every attempt lands in the append-only
    /// ledger; every write is logged to `60-Logs/pipeline.jsonl` BEFORE its
    /// success record (OVP_RULES). Per-source failures are retried next run;
    /// 3 failures block a source pending review. Exit is non-zero if any
    /// source failed.
    Daily {
        /// The real vault root (e.g. ~/Documents/ovp-vault).
        #[arg(long)]
        vault_root: PathBuf,
        /// Inbox to sweep. Default: `<vault-root>/50-Inbox/01-Raw`.
        #[arg(long)]
        inbox: Option<PathBuf>,
        /// Cassette root for model calls. Default: `<vault-root>/.ovp/cassettes/daily`.
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        #[arg(long, value_enum, default_value_t = ClientKindArg::Replay)]
        client: ClientKindArg,
        /// ISO-8601 date stamped on records + pack dirs. Defaults to today.
        #[arg(long)]
        date: Option<String>,
        /// Run id stamped on ledger records. Defaults to `daily-<date>`.
        #[arg(long)]
        run_id: Option<String>,
        /// Plan only: print what would be processed; write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Max sources processed in one run (LLM-loop rate limit per
        /// OVP_RULES). 0 = unlimited.
        #[arg(long, default_value_t = 10)]
        max_sources: usize,
        /// Rebuild the read-model projection (index/evidence/console) every N
        /// processed sources DURING the run, so the portal's Library facets,
        /// counts, and "as of" age refresh mid-run instead of showing the
        /// pre-run projection for the whole (multi-hour) run. 0 = rebuild only
        /// at the end (the old behavior). A debounce skips a rebuild that would
        /// fire too soon after the previous one.
        #[arg(long, default_value_t = 10)]
        refresh_every: usize,
        /// Skip the capture/intake sweep phase.
        #[arg(long)]
        no_intake: bool,
        /// Pinboard capture from a JSON export file (offline).
        #[arg(long)]
        pinboard_fixture: Option<PathBuf>,
        /// Pinboard capture from the live API (requires `--features
        /// pinboard-live` build + PINBOARD_TOKEN).
        #[arg(long)]
        pinboard_live: bool,
        /// Pinboard capture: only materialize bookmarks posted on/after this
        /// date (YYYY-MM-DD), or `auto` to resume from the last sync's high
        /// watermark (the newest bookmark day already materialized). With no
        /// watermark yet, `auto` skips the phase with guidance — seed once
        /// via `ovp2 pinboard-sync --since <YYYY-MM-DD>`. The Pinboard API
        /// returns the account's ENTIRE history, so a first sync can flood
        /// the vault with tens of thousands of notes.
        #[arg(long)]
        pinboard_since: Option<String>,
        /// Pinboard capture: materialize at most N of the NEWEST new
        /// bookmarks (older ones wait for later runs). Guards a first sync
        /// against an old account from flooding the vault.
        #[arg(long)]
        pinboard_max: Option<usize>,
        /// Leave succeeded sources in 01-Raw instead of moving them to
        /// 03-Processed.
        #[arg(long)]
        no_lifecycle: bool,
        /// Also retry sources blocked by the 3-failure cap.
        #[arg(long)]
        retry_blocked: bool,
        /// Also re-offer captures closed as content-unavailable (enrichment
        /// fetch failed 3 times or for 72h) to the enrichment phases.
        #[arg(long)]
        retry_unavailable: bool,
        /// Capture thrift before the `$` reader trunk: `focused` (long body),
        /// `balanced` (default, ≥200 chars), or `comprehensive` (thinner notes).
        /// Low-signal sources close as index-only (Succeeded, 0 units) without
        /// an LLM call.
        #[arg(long, default_value = "balanced")]
        capture_tier: String,
        /// Web fetch enrichment from a fixture directory (offline testing).
        #[arg(long)]
        web_fetch_fixture: Option<PathBuf>,
        /// Enrich needs-content sources via live HTTP fetch (requires
        /// `--features web-fetch-live` build).
        #[arg(long)]
        web_fetch_live: bool,
        /// GitHub enrichment from a fixture directory (offline testing).
        #[arg(long)]
        github_fixture: Option<PathBuf>,
        /// Enrich GitHub repo URLs via live API (requires `--features
        /// github-live` build + GITHUB_TOKEN env).
        #[arg(long)]
        github_live: bool,
        /// Skip image download post-processing for reader packs.
        #[arg(long)]
        no_images: bool,
        /// Image download fixture directory (offline testing).
        #[arg(long)]
        image_fixture: Option<PathBuf>,
        /// Download pack images via live HTTP (requires `--features
        /// web-fetch-live` build).
        #[arg(long)]
        image_live: bool,
        /// Skip daily digest generation.
        #[arg(long)]
        no_digest: bool,
    },
    /// PRODUCT — run the capture/intake sweep alone (no model calls):
    /// normalize + dedup Clippings/00-Capture/02-Pinboard into 01-Raw, with
    /// duplicates parked, thin files flagged needs-content, and every
    /// disposition appended to `.ovp/intake.jsonl`.
    Intake {
        #[arg(long)]
        vault_root: PathBuf,
        /// ISO-8601 date stamp. Defaults to today.
        #[arg(long)]
        date: Option<String>,
        /// Run id for the ledger records. Defaults to `intake-<date>`.
        #[arg(long)]
        run_id: Option<String>,
        /// Plan only: print dispositions; move/write nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// OPS — late URL dedup for pre-intake legacy sources: processed copies
    /// sharing a URL are parked under the duplicates dir (oldest copy kept),
    /// with normal Duplicate ledger records. Packs and crystal citations stay
    /// resolvable. Dry-run by default; pass --apply to move files.
    IntakeDedupUrls {
        #[arg(long)]
        vault_root: PathBuf,
        /// Actually move files and append ledger records (default: plan only).
        #[arg(long)]
        apply: bool,
    },
    /// PRODUCT — materialize Pinboard bookmarks as notes in
    /// `50-Inbox/02-Pinboard/` (URL-deduped against `.ovp/pinboard-sync.jsonl`
    /// and the intake ledger). Offline via `--fixture <export.json>`; live API
    /// via `--live` (needs a `--features pinboard-live` build + PINBOARD_TOKEN
    /// env var — never stored, never logged).
    PinboardSync {
        #[arg(long)]
        vault_root: PathBuf,
        /// Pinboard JSON export file (posts/all format).
        #[arg(long)]
        fixture: Option<PathBuf>,
        /// Call the live Pinboard API.
        #[arg(long)]
        live: bool,
        #[arg(long)]
        date: Option<String>,
        #[arg(long)]
        run_id: Option<String>,
        #[arg(long)]
        dry_run: bool,
        /// Only materialize bookmarks posted on/after this date (YYYY-MM-DD),
        /// or `auto` to resume from the last sync's high watermark (the
        /// newest bookmark day in `.ovp/pinboard-sync.jsonl`). The API returns
        /// the account's ENTIRE history, so a first sync against an old
        /// account otherwise floods the vault with tens of thousands of
        /// notes.
        #[arg(long)]
        since: Option<String>,
        /// Only materialize bookmarks posted on/before this date
        /// (YYYY-MM-DD). With --since this makes an explicit day window.
        #[arg(long)]
        until: Option<String>,
        /// Materialize at most N of the NEWEST new bookmarks; older ones wait
        /// for later runs (first-sync flood guard).
        #[arg(long)]
        max: Option<usize>,
        /// Deliberately materialize EVERYTHING. Without --since/--until/--max,
        /// a run that would create more than 500 new notes aborts before
        /// writing anything (first-sync flood guard); this flag overrides the
        /// guard.
        #[arg(long)]
        yes_all: bool,
        /// Backfill ONE day-window below the coverage floor (the lowest day
        /// already materialized), then record the window in
        /// `.ovp/pinboard-backfill.jsonl`. Repeat to walk history down day by
        /// day; empty days advance the floor, a --max-truncated window does
        /// not (it is retried instead). Requires an existing sync watermark —
        /// seed one with an explicit --since (or --max) run first.
        #[arg(long, conflicts_with_all = ["since", "until", "yes_all"])]
        backfill: bool,
        /// Days per backfill window (default 1).
        #[arg(long, default_value_t = 1, requires = "backfill")]
        backfill_days: u32,
    },
    /// PRODUCT — rebuild the persistent read model
    /// (`.ovp/index/index.json`) from the ledgers, reader packs, crystal
    /// store, and run reports. Always a FULL deterministic rebuild
    /// (rebuilding IS the migration story); the projection is never
    /// authoritative.
    Index {
        #[arg(long)]
        vault_root: PathBuf,
        #[arg(long)]
        date: Option<String>,
        /// Verify the CURRENT sqlite shadow against the CURRENT JSON
        /// projections without rebuilding anything (stage-3 soak check).
        /// Any divergence exits non-zero naming the first mismatch.
        #[arg(long)]
        verify_sqlite: bool,
    },
    /// PRODUCT — query the read model: list/search/filter sources, reader
    /// packs, crystal claims, runs, and deep evidence cards/units.
    /// `ovp2 find --vault-root V chunks`
    /// or `--kind sources --status blocked`. Run `index` (or `daily`) first.
    Find {
        #[arg(long)]
        vault_root: PathBuf,
        /// Case-insensitive substring over titles/URLs/paths/cards/claims.
        term: Option<String>,
        /// Restrict to one kind: sources|packs|claims|runs|cards|units|tags|
        /// entities (`tags`/`entities` list the vocabulary with source counts).
        #[arg(long)]
        kind: Option<String>,
        /// Status filter (queued|processed|failed|blocked|needs_content|
        /// unparseable|duplicate|durable|caveated|…).
        #[arg(long)]
        status: Option<String>,
        /// Date prefix filter (2026 / 2026-06 / 2026-06-09).
        #[arg(long)]
        date: Option<String>,
        /// Canonical tag filter over sources (variant spellings and aliases
        /// resolve via `.ovp/tags/aliases.toml` before matching).
        #[arg(long)]
        tag: Option<String>,
        /// URL entity id filter over sources (`github:owner/repo`,
        /// `arxiv:2504.19413`). `--kind entities` lists the entity index.
        #[arg(long)]
        entity: Option<String>,
        /// Custom frontmatter filter over sources, `key=value`, exact on both
        /// halves. Repeatable; several are ANDed. Keys are what the capture
        /// source wrote (`x_*`, `capture_*`, `clipped_from`), e.g.
        /// `--meta clipped_from=pinboard --meta x_capture_id=abc`.
        #[arg(long = "meta", value_name = "KEY=VALUE")]
        meta: Vec<String>,
        /// Emit JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// PRODUCT — the evidence closure of one durable claim: text, gate
    /// verdicts, and every citation resolved to its source. Same payload as
    /// the MCP `claim` tool / `ovp://claim/<key>`, for scripts and CI.
    /// `ovp2 claim --vault-root V <claim_key|claim_id|ovp://claim/KEY> [--json]`
    Claim {
        #[arg(long)]
        vault_root: PathBuf,
        /// A claim_key, a claim_id (when unambiguous), or an
        /// `ovp://claim/<key>` URI.
        key: String,
        /// Emit the closure JSON (pretty-printed) instead of text.
        #[arg(long)]
        json: bool,
    },
    /// PRODUCT — refresh the bilingual product console
    /// (`.ovp/console/index.html`) from product state: attention feed, runs,
    /// sources, reader packs, crystal claims. Also persists the read model so
    /// console and `find` agree.
    Console {
        #[arg(long)]
        vault_root: PathBuf,
        #[arg(long)]
        date: Option<String>,
    },
    /// PRODUCT — publish durable knowledge + visualizations to a static site.
    /// Snapshots the public-safe /api/* surface (durable claims, themes, terrain,
    /// lite source pages) to `<out>/api/*.json`, copies the static SPA bundle,
    /// and (optionally) pushes to a public GitHub Pages repo. Rebuilds the index
    /// first unless `--no-rebuild`; skips a no-op publish via `.ovp/publish.jsonl`.
    Publish {
        #[arg(long)]
        vault_root: PathBuf,
        /// Output site directory (the API tree lands under `<out>/api/`).
        /// Falls back to `out` in `.ovp/publish.toml`.
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        date: Option<String>,
        /// Build the model in memory WITHOUT persisting index.json/evidence.json
        /// back to the vault (a read-only publish). The model is still freshly
        /// built so it matches the ledger.
        #[arg(long)]
        no_rebuild: bool,
        /// A pre-built static SPA bundle to copy into `<out>/` (from
        /// `VITE_OVP_STATIC=1 npm run build`). Falls back to `spa_dir` in
        /// `.ovp/publish.toml`; absent in both → API JSON only.
        #[arg(long)]
        spa_dir: Option<PathBuf>,
        /// Publish even when the content hash is unchanged since the last run.
        #[arg(long)]
        force: bool,
        /// Public git repo URL to push the built site to (GitHub Pages).
        /// Falls back to `repo` in `.ovp/publish.toml`.
        #[arg(long)]
        repo: Option<String>,
        /// Branch to publish (falls back to `branch` in `.ovp/publish.toml`,
        /// then `gh-pages`).
        #[arg(long)]
        branch: Option<String>,
    },
    /// PRODUCT — Projection Lanes: view claims by routing lane (durable/review),
    /// or write durable claims as vault notes (`--write` / `--rebuild`).
    Project {
        #[arg(long)]
        vault_root: PathBuf,
        /// Filter to a specific lane: `durable` or `review`. Omit to show all.
        #[arg(long)]
        lane: Option<String>,
        /// Show extra detail per claim (provenance score, sources, rationale).
        #[arg(long)]
        verbose: bool,
        /// Write durable claims as vault notes in 10-Knowledge/Crystal/.
        #[arg(long)]
        write: bool,
        /// Delete all managed projections and rebuild from the full ledger.
        /// Only files marked `<!-- crystal-managed -->` are deleted — these
        /// are fully machine-owned and must not contain human edits.
        #[arg(long)]
        rebuild: bool,
    },
    /// PRODUCT — generate daily digest (`.ovp/digests/<date>.md`): summarize
    /// today's new packs, crystal status, attention items. Ephemeral reuse
    /// surface — never enters ledger. Uses LLM synthesis when available.
    Digest {
        #[arg(long)]
        vault_root: PathBuf,
        /// Override the date (default: today). Format: YYYY-MM-DD.
        #[arg(long)]
        date: Option<String>,
        /// Skip LLM synthesis and produce plain text only.
        #[arg(long)]
        no_llm: bool,
    },
    /// PRODUCT — retrieval-augmented Q&A over OVP product state. Queries
    /// the evidence index for claim/card/unit context, sends to LLM, prints a cited answer.
    /// Ephemeral reuse surface — never enters ledger.
    Ask {
        #[arg(long)]
        vault_root: PathBuf,
        /// The question to answer.
        question: String,
        #[arg(long, value_enum, default_value_t = ClientKindArg::Replay)]
        client: ClientKindArg,
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        /// Save the Q&A to `.ovp/chats/<timestamp>.md`.
        #[arg(long)]
        save: bool,
        /// Fail if the answer has no citations or cites ids not present in the supplied evidence.
        #[arg(long)]
        strict_ask: bool,
    },
    /// PRODUCT — read-only LLM usage report from the metering ledger
    /// (`.ovp/usage/llm-usage-YYYY-MM.jsonl`): day × lane token rollup,
    /// soft daily-budget line (`.ovp/providers.toml` `[budget]`), and a
    /// source-work queue drain estimate. Only metered (wired) entry points
    /// are covered — the report says which.
    Usage {
        #[arg(long)]
        vault_root: PathBuf,
        /// Days of history to roll up (default 7).
        #[arg(long, default_value_t = 7)]
        days: usize,
    },
    /// PRODUCT — health checks over OVP vault state: ledger↔fs consistency,
    /// orphan packs, stale index, crystal integrity, disk usage. Exits non-zero
    /// if any check FAILs. `--fix` applies safe repairs (rebuild index, etc.).
    Doctor {        #[arg(long)]
        vault_root: PathBuf,
        /// Apply safe fixes (rebuild stale index, etc.). Never deletes.
        #[arg(long)]
        fix: bool,
        /// Emit JSON instead of text.
        #[arg(long)]
        json: bool,
        /// Emit the shared DiagnosticReport JSON (same schema as `lint
        /// --diagnostics` and `crystal-lint --diagnostics`). PASS lines are
        /// not diagnostics and are omitted. Exit code unchanged.
        #[arg(long, conflicts_with = "json")]
        diagnostics: bool,
        /// Run-recency staleness threshold in HOURS (default 26 — one schedule
        /// interval + slack). The recency check FAILs when the last run
        /// (heartbeat or report) is older than this.
        #[arg(long = "since")]
        since_hours: Option<u64>,
    },
    /// PRODUCT — start the OVP MCP server (stdio JSON-RPC, synchronous).
    /// Exposes OVP tools (find/search/claim/theme_page/status/doctor) and
    /// resources (ovp://index, ovp://working-memory, ovp://claim/<key>,
    /// ovp://source/<sha>) to any MCP-compatible client.
    /// Level 3+ integration surface — not a daily pipeline blocker.
    Mcp {
        #[arg(long)]
        vault_root: PathBuf,
    },
    /// PRODUCT — write the "when to consult the OVP vault" section into the
    /// vault's CLAUDE.md and AGENTS.md (idempotent, marker-delimited; content
    /// outside the markers is never touched), so MCP-capable agents actually
    /// reach for the vault's tools.
    McpGuidance {
        #[arg(long)]
        vault_root: PathBuf,
    },
    /// PRODUCT — start the OVP console HTTP server (synchronous, localhost-only
    /// by default). Serves `.ovp/console/` HTML pages + JSON API endpoints
    /// (`/api/find`, `/api/search`, `/api/model`, `/api/refresh`). The portal
    /// auto-reflects the latest completed `daily`/`crystal-synth` run
    /// (index.json mtime is polled per request); `/api/refresh` still
    /// force-reloads but is now optional.
    Serve {
        #[arg(long)]
        vault_root: PathBuf,
        /// Port to listen on.
        #[arg(long, default_value_t = 3141)]
        port: u16,
        /// Host to bind. Default: 127.0.0.1 (localhost only).
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Fallback dir for the portal SPA build (e.g. <repo>/console-ui/dist).
        /// Serves the portal at `/` when the vault has no deployed
        /// `.ovp/console/app/` — a dev checkout can serve any vault without
        /// copying the build in.
        #[arg(long)]
        viz_dir: Option<PathBuf>,
    },
    /// PRODUCT — source-work enrichment: deep summary + refined EN→zh queue,
    /// historical backfill, and bilingual claim/memory projections.
    /// Config: `.ovp/source-work.toml`. Queue: `.ovp/source-work-queue.json`
    /// (executed by `serve` / desktop worker). Ledger stays English; zh is
    /// rebuildable projection under Source-Work / `.ovp/crystal/*_zh.json`.
    SourceWork {
        #[command(subcommand)]
        action: SourceWorkAction,
    },
    /// PRODUCT — put the daily loop on the OS scheduler (launchd on macOS,
    /// systemd user timer on Linux) so the pipeline heartbeat never depends
    /// on a human remembering to run `ovp2 daily`. `install` writes the unit
    /// file(s) + an env-file template and loads the job; `status` shows job
    /// health + last-run staleness; `uninstall` removes the job (logs and
    /// env file stay). No daemon by decision (M32 §9) — the OS owns the clock.
    Schedule {
        #[command(subcommand)]
        action: ScheduleAction,
    },
    /// PRODUCT — which build is each installed copy actually running?
    /// This repo ships four independently-built copies (app sidecar, desktop
    /// shell, the vault's portal copy, a dev build) and CLAUDE.md names
    /// "changed A but only rebuilt B" the most expensive failure here. Reports
    /// what each copy says it was built from. Read-only; rebuilds nothing.
    Artifacts {
        #[arg(long)]
        vault_root: PathBuf,
        /// Installed app directory. Default: /Applications/OVP2.app (macOS).
        #[arg(long)]
        app: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// PRODUCT — staleness recheck over ALREADY-durable claims: re-run the
    /// citation linter against the CURRENT reader packs and report which
    /// durable claims no longer ground, plus how old their evidence is.
    /// READ-ONLY — never rewrites a claim. A stale claim is not a wrong claim;
    /// it is one whose evidence can no longer be assumed without looking.
    CrystalRecheck {
        #[arg(long)]
        vault_root: PathBuf,
        /// Reader packs to re-lint against. Default: `<vault>/40-Resources/Reader`.
        #[arg(long)]
        packs_dir: Option<PathBuf>,
        /// Durable ledger. Default: `<vault>/.ovp/crystal/ledger.jsonl`.
        #[arg(long)]
        ledger: Option<PathBuf>,
        /// Write the JSON report here (the summary always prints).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Cap the per-claim listing in the printed summary.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Send durable claims that only reached two sources on duplicate packs of
    /// ONE source (the `crystal-recheck` duplicate_identity list) back through
    /// the gate. Dry-run by default; `--apply` retracts them in the ledger
    /// (append-only) and queues them in review.json in the lane the current
    /// gate routes them to; `--rollback <run>` undoes one applied run.
    CrystalRegateSources {
        #[arg(long)]
        vault_root: PathBuf,
        #[arg(long, conflicts_with = "rollback")]
        apply: bool,
        /// Run id printed by `--apply` (plan in `.ovp/crystal/regate/<run>.json`).
        #[arg(long)]
        rollback: Option<String>,
        /// Cap the per-claim listing in the printed plan.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Send durable claims back to review when fewer than two sources still
    /// support them once the citations a per-citation support verdict judged
    /// unsupported (at confidence 0.8 or more) are set aside. Dry-run by
    /// default and prints a plan id; `--apply <plan-id>` runs that exact plan
    /// or refuses; `--rollback <run-id>` undoes one applied run.
    CrystalCitationReview {
        #[arg(long)]
        vault_root: PathBuf,
        /// JSONL, one verdict per line: claim_key, citation_index, case_id,
        /// unit_id, quote, choice (supports|contradicts|says_nothing), confidence.
        #[arg(long, required_unless_present = "rollback")]
        verdicts: Option<PathBuf>,
        /// Plan id printed by the dry-run; anything else is refused.
        #[arg(long, conflicts_with = "rollback")]
        apply: Option<String>,
        /// Run id printed by `--apply` (plan in `.ovp/crystal/citation-review/<run>.json`).
        #[arg(long)]
        rollback: Option<String>,
        /// Cap the per-claim listing in the printed plan.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// PRODUCT — reader/crystal trunk (the blessed path).
    /// M22 Crystal pre-write gate: lint a structured-citation synthesis candidate
    /// against the grounded units and score provenance. Mechanical, fail-loud, no
    /// model call, NO durable write. See `docs/stage-m22-crystal-gates.md`.
    CrystalLint {
        /// Candidate JSON: `{ "items": [ { id, claim, citations:[{case_id,unit_id,quote}] } ] }`.
        #[arg(long)]
        candidate: PathBuf,
        /// Directory with one subdir per case holding `units.accepted.json`.
        #[arg(long)]
        packs_dir: PathBuf,
        #[arg(long, default_value = ".run/m22/crystal-lint.json")]
        out: PathBuf,
        /// Optional claim-strength verdicts JSON (the labeled LLM gate's output);
        /// when given, each claim gets a final durable/caveated/reject routing.
        #[arg(long)]
        strength: Option<PathBuf>,
        /// Print the shared DiagnosticReport JSON (one entry per citation
        /// defect) to stdout instead of the text summary. The `--out` report
        /// is still written and the gate exit code is unchanged.
        #[arg(long)]
        diagnostics: bool,
    },
    /// PRODUCT — reader/crystal trunk (the blessed path).
    /// M23 durable Crystal write: run the FULL pre-write gate and, only if
    /// durable-eligible, append `Durable` claims to an append-only store +
    /// render `crystal.md`. Refuses on any gate gap. No graph. For the M31
    /// product surface pass `--store <vault>/.ovp/crystal` (the console and
    /// `find` read ONLY that location); the `.run` default is diagnostic.
    CrystalWrite {
        #[arg(long)]
        candidate: PathBuf,
        #[arg(long)]
        packs_dir: PathBuf,
        /// Claim-strength verdicts (REQUIRED — a durable write is a full pre-write run).
        #[arg(long)]
        strength: PathBuf,
        /// Durable store directory (append-only ledger.jsonl + crystal.md + review.json).
        #[arg(long, default_value = ".run/m23/store")]
        store: PathBuf,
        #[arg(long)]
        run_id: Option<String>,
        /// Crystal view header: title / scope / what-it-is-not-claiming (for crystal.md).
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        not_claiming: Option<String>,
    },
    /// PRODUCT — reader/crystal trunk (the blessed path).
    /// M32/M34 Stage 3a turnkey Crystal synthesis: reader packs → units catalog,
    /// keyword theme clusters, deterministic full-coverage sub-batches,
    /// cross-source synthesis (`crystal_synth/v1`), grounded filter,
    /// conservative citation-set dedup, chunked claim-strength
    /// (`crystal_strength/v1`), and durable write (delegates to
    /// `crystal-write`). Offline by default
    /// (`--client replay`); reuses every gate/store fn so it cannot drift from
    /// `crystal-write`. NOT graph/canonical/evergreen/Referent.
    CrystalSynth {
        /// Glob root of reader packs. Default: `<vault-root>/40-Resources/Reader`
        /// when `--vault-root` is set, else `<work-dir>/packs-src`.
        #[arg(long)]
        reader_dir: Option<PathBuf>,
        /// Optional vault root; when set, derives reader-dir + store + cache-dir
        /// and enables `--refresh`.
        #[arg(long)]
        vault_root: Option<PathBuf>,
        /// Scratch for units-catalog.json, packs/, candidate*.json, strength.json.
        #[arg(long, default_value = ".run/crystal-synth")]
        work_dir: PathBuf,
        /// Durable store. Default: `<vault-root>/.ovp/crystal` (product) or
        /// `<work-dir>/store` (diagnostic).
        #[arg(long)]
        store: Option<PathBuf>,
        /// Semantic themes projection used to group synthesis batches.
        /// Default: `<vault-root>/.ovp/crystal/themes.json`. When the file is
        /// absent, batches fall back to deterministic date order (run
        /// `ovp2 crystal-themes` to build the projection).
        #[arg(long)]
        themes_file: Option<PathBuf>,
        #[arg(long, value_enum, default_value_t = ClientKindArg::Replay)]
        client: ClientKindArg,
        /// Cassette root. Default: `<vault-root>/.ovp/cassettes/crystal` or
        /// `<work-dir>/cassettes`.
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        #[arg(long, default_value_t = 16)]
        max_cases_per_cluster: usize,
        #[arg(long, default_value_t = 22)]
        max_units_per_case: usize,
        #[arg(long)]
        run_id: Option<String>,
        /// Crystal view header (forwarded to the durable write).
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        not_claiming: Option<String>,
        /// After the write, refresh the index + console (requires --vault-root + --date).
        #[arg(long)]
        refresh: bool,
        /// Date for --refresh (index/console are date-stamped).
        #[arg(long)]
        date: Option<String>,
        /// Strict CI gate: fail the run if any claim routes to caveated/review.
        /// Default OFF — caveated claims go to review.json and the run succeeds.
        #[arg(long)]
        strict: bool,
        /// Enforce the per-model-call case cap after Stage 3a sub-batching.
        /// Large clusters are split and fully synthesized; this flag fails only
        /// if an internal batching bug would send an oversized request.
        #[arg(long)]
        strict_cluster_cap: bool,
        /// L3: how synthesis inputs are grouped. `llm` (default since the
        /// 2026-07-10 A/B GO: 2.63x durable yield/synth call, 2.20 mean
        /// sources, 42 vs cap-51 calls — all three pre-registered criteria)
        /// runs the coverage-first sweep — one cluster_select/v1 call per
        /// uncovered pack picks 3..cap case ids (or refuses), the superset
        /// guard skips clusters an active claim already covers, then the
        /// UNCHANGED crystal_synth/v1 + gates + idempotent write run per
        /// wave. Needs cached embeddings (`ovp2 crystal-themes` warms them);
        /// `batch` keeps the deterministic themes/date batching (and remains
        /// the automatic fallback when embeddings are unavailable).
        #[arg(long, value_enum, default_value_t = ClusterModeArg::Auto)]
        cluster_mode: ClusterModeArg,
        /// llm mode: per-run budget cap on cluster_select/v1 calls.
        #[arg(long, default_value_t = 25)]
        max_seeds: usize,
        /// llm mode: kNN neighborhood size offered alongside each seed.
        #[arg(long, default_value_t = 12)]
        neighborhood: usize,
        /// llm mode: embedding cache root. Default:
        /// `<vault-root>/.ovp/cache/embeddings`.
        #[arg(long)]
        embed_cache_dir: Option<PathBuf>,
        /// L3 A/B harness: sample a deterministic seeded slice of UNCOVERED
        /// packs and run arm A (batch) vs arm B (llm) against the SAME packs
        /// with fresh stores + separate cassette dirs; prints a comparison
        /// table and writes comparison.json. The real store is only read.
        #[arg(long)]
        experiment: bool,
        /// Experiment slice size (uncovered packs sampled).
        #[arg(long, default_value_t = 30)]
        experiment_slice: usize,
        /// Experiment sampling seed.
        #[arg(long, default_value_t = 42)]
        experiment_seed: u64,
    },
    /// PRODUCT — build the knowledge-terrain projection (`.ovp/crystal/terrain.json`):
    /// a 2D layout that places theme islands by a semantic force layout over
    /// community centroids, then scatters each pack within its island by
    /// theme-fit, for the portal's terrain view. Reuses crystal-themes'
    /// embeddings + labels; warm cache only.
    CrystalTerrain {
        #[arg(long)]
        vault_root: PathBuf,
    },
    /// Build the semantic display-theme projection (.ovp/crystal/themes.json)
    /// over all reader packs: multilingual embeddings (cached) → Louvain
    /// communities → c-TF-IDF keywords → bilingual labels. Rebuildable
    /// projection; never touches the crystal ledger. Offline/no-model runs
    /// skip gracefully (everything stays Unclassified).
    CrystalThemes {
        #[arg(long)]
        vault_root: PathBuf,
        /// `replay` (default) labels communities from their keywords; `live`
        /// adds one cached bilingual theme_label/v3 LLM call per community
        /// whose membership changed (stable communities keep their name).
        #[arg(long, value_enum, default_value_t = ClientKindArg::Replay)]
        client: ClientKindArg,
        /// Cassette root for theme_label/v3. Default:
        /// `<vault-root>/.ovp/cassettes/crystal`.
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        /// Recompute even when themes.json matches the current pack set.
        #[arg(long)]
        refresh: bool,
        /// kNN neighbors per doc (spike-validated default).
        #[arg(long, default_value_t = 10)]
        knn_k: usize,
        /// Cosine edge threshold for the kNN graph.
        #[arg(long, default_value_t = 0.5)]
        cosine_threshold: f64,
        /// Louvain resolution (higher → more, smaller communities).
        #[arg(long, default_value_t = 1.5)]
        resolution: f64,
        /// Louvain shuffle seed (pinned for reproducibility).
        #[arg(long, default_value_t = 42)]
        seed: u64,
        /// Compute and print the old → new theme table (ids carried over,
        /// names kept / renamed / new / retired) without writing themes.json.
        #[arg(long)]
        dry_run: bool,
    },
    /// PRODUCT — weave each theme's ACTIVE durable claims into a grounded
    /// topic page (.ovp/crystal/theme_pages.json): claims grouped by majority
    /// community → theme_page/v1 narrative → deterministic page gate (every
    /// sentence cites a known [claim:<key>]; failing drafts get one bounded
    /// repair call). Rebuildable projection; pages with an unchanged claim
    /// set are kept without an LLM call. Run `crystal-themes` first.
    CrystalThemePages {
        #[arg(long)]
        vault_root: PathBuf,
        /// `replay` (default) serves cassette replies; `live` calls the API
        /// and records one theme_page/v1 exchange per stale theme.
        #[arg(long, value_enum, default_value_t = ClientKindArg::Replay)]
        client: ClientKindArg,
        /// Cassette root for theme_page/v1. Default:
        /// `<vault-root>/.ovp/cassettes/crystal`.
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        /// Regenerate every page even when its claim set is unchanged.
        #[arg(long)]
        refresh: bool,
        /// Themes with fewer active durable claims get no page.
        #[arg(long, default_value_t = ovp_domain::crystal::theme_pages::MIN_PAGE_CLAIMS)]
        min_claims: usize,
    },
    /// Cold-start tagging for vaults without a curated vocabulary: theme
    /// communities seed a closed vocabulary (.ovp/tags/vocabulary.toml) and a
    /// deterministic keyword floor; `--client live` adds batched LLM
    /// classification INTO that vocabulary (capped new-name proposals).
    /// Output lands in tags_inferred, never frontmatter. Run `index` and
    /// `crystal-themes` first.
    TagsBootstrap {
        #[arg(long)]
        vault_root: PathBuf,
        /// `replay` (default) = deterministic floor only; `live` adds the
        /// cassette-cached classification pass.
        #[arg(long, value_enum, default_value_t = ClientKindArg::Replay)]
        client: ClientKindArg,
        /// Cassette root for tag_classify/v1. Default:
        /// `<vault-root>/.ovp/cassettes/tags`.
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        /// Sources per classification call.
        #[arg(long, default_value_t = 20)]
        batch_size: usize,
        /// New-name proposals admitted per batch.
        #[arg(long, default_value_t = 2)]
        max_new_per_batch: usize,
        /// Redo bootstrap-method entries (kNN entries are never touched).
        #[arg(long)]
        refresh: bool,
    },
    /// Propose tag curation over the embedding layer: merge candidates for
    /// near-duplicate tags (→ .ovp/tags/proposals.md, paste into aliases.toml
    /// after review) and kNN-voted backfill tags for untagged sources
    /// (→ .ovp/tags/inferred.json, surfaced as tags_inferred). Deterministic,
    /// no LLM; reuses the crystal-themes embedding cache. Run `index` first.
    TagsSuggest {
        #[arg(long)]
        vault_root: PathBuf,
        /// Cosine floor for a merge proposal to enter the report.
        #[arg(long, default_value_t = 0.75)]
        merge_threshold: f64,
        /// Tagged neighbors consulted per untagged source.
        #[arg(long, default_value_t = 10)]
        knn_k: usize,
        /// Minimum share of neighbor similarity weight a tag needs (0..1).
        #[arg(long, default_value_t = 0.35)]
        vote_threshold: f64,
        /// Minimum number of neighbors carrying the tag.
        #[arg(long, default_value_t = 2)]
        min_support: usize,
        /// Cap on inferred tags per source.
        #[arg(long, default_value_t = 5)]
        max_tags: usize,
    },
    /// PRODUCT — reader/crystal trunk (the blessed path).
    /// M25 Crystal Review Workbench: apply human review decisions over caveated
    /// claims into a REVISED structured candidate. The decision authors a
    /// candidate; it does NOT decide durability — the revised candidate must
    /// re-enter the strength gate + crystal-write. Fail-loud on unknown claim ids.
    CrystalReview {
        #[arg(long)]
        candidate: PathBuf,
        /// Reviewer decisions JSON: [{ claim_id, action, revisions, note }].
        #[arg(long)]
        decisions: PathBuf,
        #[arg(long, default_value = ".run/m25/revised-candidate.json")]
        out: PathBuf,
    },
    /// PRODUCT — prepare a bounded human review session from the vault-local
    /// Crystal review queue. Writes a review sheet, decisions template, and
    /// selected ids. This does not run the strength gate or write durable truth.
    CrystalReviewSession {
        #[arg(long)]
        vault_root: PathBuf,
        #[arg(long, default_value_t = 20)]
        batch: usize,
        #[arg(long)]
        out: PathBuf,
        /// Also emit zero-LLM backfill candidates per entry (top corpus units
        /// from not-yet-cited cases, via the evidence sidecar).
        #[arg(long)]
        suggest: bool,
    },
    /// PRODUCT — apply a filled review-session decisions file against the
    /// vault-local review queue: decisions → revised claims → strength gate →
    /// durable write (reviewed entries retire from the queue) → optional
    /// project/index/console refresh. Human decisions NEVER bypass the gate.
    /// Malformed decisions and citation defects fail LOUD before anything is
    /// mutated; revisions that pass grounding but fail strength route back
    /// into the review queue with their rationale.
    CrystalReviewSessionApply {
        #[arg(long)]
        vault_root: PathBuf,
        /// Filled decisions JSON (from `crystal-review-session`'s template).
        #[arg(long)]
        decisions: PathBuf,
        #[arg(long, value_enum, default_value_t = ClientKindArg::Replay)]
        client: ClientKindArg,
        /// Cassette root. Default: `<vault-root>/.ovp/cassettes/crystal`.
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        #[arg(long)]
        run_id: Option<String>,
        /// Crystal view header title (forwarded to the durable write).
        #[arg(long)]
        title: Option<String>,
        /// After the write, refresh Crystal Notes + index + console (requires --date).
        #[arg(long)]
        refresh: bool,
        #[arg(long)]
        date: Option<String>,
    },
    /// PRODUCT (M37) — Human Patch Ledger: append-only human adjustments,
    /// revision history, unified diffs, and one-click rollback.
    CrystalPatch {
        #[arg(long)]
        vault_root: PathBuf,
        #[command(subcommand)]
        action: commands::crystal_patch::CrystalPatchSubcommand,
    },
    /// DIAGNOSTIC — experimental/eval harness; not a product path.
    /// M14b (experimental): classify the OBJECTS that M14a.8 accepted Units talk
    /// about into LOCAL ReferentCandidates and write a review pack to `--out`.
    /// Hand-harness — NOT canonicalization, no manifest / GraphAssembler /
    /// RunCycle / vault. `--client live` records cassettes under
    /// `referent_classify/v1`.
    ExtractReferents {
        /// An M14a.8 `units.accepted.json`.
        #[arg(long)]
        units: PathBuf,
        #[arg(long, default_value = ".run/m14b/case")]
        out: PathBuf,
        #[arg(long, default_value = ".run/m14b/cassettes")]
        cache_dir: PathBuf,
        #[arg(long, value_enum, default_value_t = ClientKindArg::Replay)]
        client: ClientKindArg,
    },
    /// DEMOTED — M7–M13 substrate, off the blessed path (builds + tests, kept for reference).
    /// Interpret a single article from disk through the v1 article pipeline.
    /// Default client is replay-only against `--cache-dir`; no network.
    InterpretArticle {
        #[arg(long, default_value = "manifests/article.pipeline.toml")]
        manifest: PathBuf,
        #[arg(long)]
        input: PathBuf,
        #[arg(long, default_value = ".run/article")]
        out: PathBuf,
        #[arg(long, default_value = "crates/ovp-domain/tests/cassettes")]
        cache_dir: PathBuf,
        #[arg(long, default_value = "demo-article")]
        run_id: String,
        /// Which ModelClient to wire. `replay` (default) reads committed
        /// cassettes, no network. `live` calls Anthropic and captures the
        /// reply into --cache-dir; requires `--features anthropic` +
        /// ANTHROPIC_API_KEY (errors with guidance otherwise).
        #[arg(long, value_enum, default_value_t = ClientKindArg::Replay)]
        client: ClientKindArg,
        /// PARA area to stamp on the InterpretedDoc. `ai` for article_clean.
        #[arg(long, default_value = "ai")]
        area: String,
        /// ISO-8601 date stamped onto the InterpretedDoc. Defaults to today.
        #[arg(long)]
        date: Option<String>,
        /// Path to a ConceptRegistry JSON ({canonical:[...],aliases:{...}}).
        /// Absent → a small default seed.
        #[arg(long)]
        concept_registry: Option<PathBuf>,
    },
    /// DEMOTED — M7–M13 substrate, off the blessed path (builds + tests, kept for reference).
    /// Run one full operational cycle (L4): assemble + run the manifest, apply
    /// the plan (vault + canonical), then rebuild the MOC and knowledge index.
    /// Idempotent on re-run. Default client is replay-only; no network.
    RunCycle {
        #[arg(long, default_value = "manifests/article_evergreen.pipeline.toml")]
        manifest: PathBuf,
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        vault_root: PathBuf,
        #[arg(long)]
        canonical_root: PathBuf,
        #[arg(long, default_value = "crates/ovp-domain/tests/cassettes")]
        cache_dir: PathBuf,
        #[arg(long)]
        concept_registry: Option<PathBuf>,
        #[arg(long, default_value = "run-cycle")]
        run_id: String,
        /// ISO-8601 date stamped onto interpreted docs. Defaults to today.
        #[arg(long)]
        date: Option<String>,
        #[arg(long, value_enum, default_value_t = ClientKindArg::Replay)]
        client: ClientKindArg,
        /// Preview only: apply nothing, report what would happen.
        #[arg(long)]
        dry_run: bool,
        /// Optional path to dump the RunCycleReport JSON.
        #[arg(long)]
        report: Option<PathBuf>,
    },
    /// DEMOTED — M7–M13 substrate, off the blessed path (builds + tests, kept for reference).
    /// Read-only query (L5) over the canonical store + knowledge index.
    /// `list` / `get <slug>` / `search <term>` / `backlinks <slug>` / `stats`.
    Query {
        #[arg(long)]
        vault_root: PathBuf,
        #[arg(long)]
        canonical_root: PathBuf,
        #[arg(value_enum)]
        kind: QueryKindArg,
        /// Slug (get/backlinks) or substring (search). Ignored for list/stats.
        term: Option<String>,
        /// Emit JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// DEMOTED — M7–M13 substrate, off the blessed path (builds + tests, kept for reference).
    /// Read-only health checks (L5) over the canonical store + vault + index.
    /// Reports findings; never fixes. Exits non-zero at/above `--max-severity`.
    Lint {
        #[arg(long)]
        vault_root: PathBuf,
        #[arg(long)]
        canonical_root: PathBuf,
        /// Fail (non-zero exit) if any finding is at or above this severity.
        #[arg(long, value_enum, default_value_t = SeverityArg::Error)]
        max_severity: SeverityArg,
        /// Emit JSON instead of text.
        #[arg(long)]
        json: bool,
        /// Emit the shared DiagnosticReport JSON (same schema as `doctor
        /// --diagnostics`). Exit code unchanged.
        #[arg(long, conflicts_with = "json")]
        diagnostics: bool,
    },
    /// DEMOTED — M7–M13 substrate, off the blessed path (builds + tests, kept for reference).
    /// Automation sweep (L6): discover markdown under `--inbox-root`, run the L4
    /// run-cycle on each input, then the L5 lint gate; print an operational
    /// report. Exits non-zero if any cycle failed or lint failed at
    /// `--max-severity`. Default client is replay-only; no network.
    AutoRun {
        #[arg(long)]
        inbox_root: PathBuf,
        #[arg(long)]
        vault_root: PathBuf,
        #[arg(long)]
        canonical_root: PathBuf,
        #[arg(long, default_value = "manifests/article_evergreen.pipeline.toml")]
        manifest: PathBuf,
        #[arg(long, default_value = "crates/ovp-domain/tests/cassettes")]
        cache_dir: PathBuf,
        #[arg(long)]
        concept_registry: Option<PathBuf>,
        #[arg(long, default_value = "auto-run")]
        run_id: String,
        /// ISO-8601 date stamped onto interpreted docs. Defaults to today.
        #[arg(long)]
        date: Option<String>,
        #[arg(long, value_enum, default_value_t = ClientKindArg::Replay)]
        client: ClientKindArg,
        /// Fail (non-zero exit) if lint reports any finding at or above this.
        #[arg(long, value_enum, default_value_t = SeverityArg::Error)]
        max_severity: SeverityArg,
        /// Preview only: each cycle applies nothing (dry-run). The lint pass
        /// then checks the CURRENT on-disk state, not a post-apply simulation.
        #[arg(long)]
        dry_run: bool,
        /// Emit JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// PRODUCT — Evolution Kernel governance: component registry, candidate
    /// validation, evolution ledger, root-cause diagnostics. Subcommands:
    /// `registry`, `validate`, `ab`, `ledger`, `diagnose`.
    Evolve {
        /// Subcommand: registry | validate | ab | ledger | diagnose
        #[arg(value_enum)]
        action: EvolveAction,
        /// Path to `evolution/components.json`.
        #[arg(long, default_value = "evolution/components.json")]
        registry_path: PathBuf,
        /// New evidence directory under .run or .ovp (for `ab`).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Candidate spec path (for `validate` or `ab`).
        #[arg(long)]
        candidate: Option<PathBuf>,
        /// Vault root (for `ledger`).
        #[arg(long)]
        vault_root: Option<PathBuf>,
        /// Run ID (for `diagnose`).
        #[arg(long)]
        run_id: Option<String>,
        /// Source name (for `diagnose`).
        #[arg(long)]
        source: Option<String>,
        /// Symptoms (for `diagnose`).
        #[arg(long)]
        symptom: Vec<String>,
    },
    /// Score completed Ask turns and trace tool calls. Offline replay uses
    /// a saved transcript. Live evaluation requires FTS and a configured model.
    AgentEval {
        #[arg(long)]
        vault_root: PathBuf,
        #[arg(long)]
        qrels: PathBuf,
        /// Only run these qrel ids (repeatable).
        #[arg(long = "id")]
        ids: Vec<String>,
        #[arg(long)]
        out: PathBuf,
        /// Cost guard: max questions actually run.
        #[arg(long, default_value_t = 10)]
        max_questions: usize,
        /// Score one saved single-turn Ask transcript locally, without calling a model.
        #[arg(long)]
        replay_transcript: Option<PathBuf>,
    },
    /// EXPERIMENT — dense-lane probe (Step 4): embed source titles + card
    /// contents with the local multilingual model, rank sources by cosine
    /// per query, dump top-30. Eval-only; requires --features embed.
    EmbedProbe {
        #[arg(long)]
        vault_root: PathBuf,
        /// JSON array of {id, question}.
        #[arg(long)]
        queries: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// DIAGNOSTIC — dump the evidence-fusion lane snapshot for one query
    /// (title lane + cards/units fts lanes SEPARATELY with raw bm25, pack
    /// metadata, saturation). Read-only; step-3a fusion-diagnosis tooling.
    EvidenceTrace {
        #[arg(long)]
        vault_root: PathBuf,
        #[arg(long)]
        query: String,
        /// Per-surface fts fetch depth.
        #[arg(long, default_value_t = 200)]
        fetch: usize,
    },
    /// PRODUCT — R0 retrieval baseline (docs/design/retrieval-eval.md): run
    /// each qrel question against the ask vault-tool surface (real dispatch,
    /// fts lane included when the shadow serves) and report bucketed
    /// candidate recall. Read-only; the report is a run artifact.
    RetrievalEval {
        #[arg(long)]
        vault_root: PathBuf,
        /// A qrel JSON file or a directory of qrel JSON files.
        #[arg(long)]
        qrels: PathBuf,
        /// Recall cutoffs (repeatable). Default: 10, 20.
        #[arg(long = "k")]
        ks: Vec<usize>,
        /// Only score records with confidence == "gold".
        #[arg(long)]
        gold_only: bool,
        /// Write the JSON report here (stdout when absent).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Query policy: verbatim question, or deterministic term extraction
        /// (the fast-planner experiment arm).
        #[arg(long, default_value = "verbatim")]
        query_mode: String,
        /// Exit nonzero after writing diagnostics for scan, tool errors or generation drift.
        #[arg(long)]
        require_fts: bool,
    },
    /// Read-only RAG retrieval (L6) over the canonical store + knowledge index +
    /// evergreen notes. Scores the query, ranks, and prints a bounded context.
    /// Read-only — never assembles, runs, applies, or writes.
    Rag {
        #[arg(long)]
        vault_root: PathBuf,
        #[arg(long)]
        canonical_root: PathBuf,
        /// The retrieval query.
        #[arg(long)]
        query: String,
        /// Max concepts to return.
        #[arg(long, default_value_t = 5)]
        limit: usize,
        /// Emit JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// DEMOTED — M7–M13 substrate, off the blessed path (builds + tests, kept for reference).
    /// Run one full cycle (L4) on a single input and produce a deterministic,
    /// human-inspectable review pack: processor chain, run report, apply
    /// summary, files written, canonical summary, L5 query stats + lint, and
    /// (optionally) an L6 RAG context and an `--expected-dir` comparison.
    /// Acts as a quality gate: exits non-zero if the cycle failed OR the output
    /// violates its `--expected-dir` contract MUST clauses (the pack is written
    /// either way). Read / orchestrate only — the only vault/canonical content
    /// writes go through the cycle; this writes just the pack (+ empty store
    /// roots). Default client is replay-only; no network.
    ReviewRun {
        #[arg(long, default_value = "manifests/article_evergreen.pipeline.toml")]
        manifest: PathBuf,
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        vault_root: PathBuf,
        #[arg(long)]
        canonical_root: PathBuf,
        #[arg(long, default_value = "crates/ovp-domain/tests/cassettes")]
        cache_dir: PathBuf,
        #[arg(long)]
        concept_registry: Option<PathBuf>,
        #[arg(long, default_value = "review")]
        run_id: String,
        /// ISO-8601 date stamped onto interpreted docs. Defaults to today.
        #[arg(long)]
        date: Option<String>,
        #[arg(long, value_enum, default_value_t = ClientKindArg::Replay)]
        client: ClientKindArg,
        /// Where to write the review pack.
        #[arg(long, default_value = ".run/review-pack")]
        out: PathBuf,
        /// Optional RAG query to retrieve over the result.
        #[arg(long)]
        rag_query: Option<String>,
        /// Max concepts in the RAG context.
        #[arg(long, default_value_t = 5)]
        rag_limit: usize,
        /// Optional directory of frozen expected artifacts to compare against.
        /// A contract.yaml here is evaluated by the contract engine; a MUST
        /// failure fails the review (non-zero exit) even if the cycle succeeded.
        #[arg(long)]
        expected_dir: Option<PathBuf>,
        /// Preview only: the cycle applies nothing. Read-back / lint /
        /// comparison reflect the CURRENT on-disk state, not a post-apply
        /// simulation.
        #[arg(long)]
        dry_run: bool,
    },
    /// DIAGNOSTIC — experimental/eval harness; not a product path.
    /// External E2E comparator (M8): run ONE input through both the ovp2
    /// pipeline (via the review harness) and the external Nowledge Mem HTTP
    /// service, normalize both, and write a deterministic comparison pack
    /// (concept overlap, claim diff, grounding, structure, retrieval). Nowledge
    /// Mem is an external reference system; nothing in the trunk depends on it.
    /// Real-LLM + the network call are explicit, manual operations.
    CompareRun {
        /// Remote URL to ingest on the Nowledge side (the service fetches it).
        #[arg(long)]
        url: Option<String>,
        /// Local markdown — drives the ovp side, and the Nowledge side when no
        /// --url is given. The ovp trunk cannot fetch URLs, so a URL-only run
        /// leaves the ovp side unavailable (loudly noted in the pack).
        #[arg(long)]
        input: Option<PathBuf>,
        #[arg(long, default_value = "http://127.0.0.1:14242")]
        nowledge_base_url: String,
        #[arg(long, default_value_t = 30)]
        nowledge_timeout_secs: u64,
        #[arg(long, default_value = "manifests/article_evergreen.pipeline.toml")]
        manifest: PathBuf,
        #[arg(long)]
        vault_root: PathBuf,
        #[arg(long)]
        canonical_root: PathBuf,
        #[arg(long, default_value = "crates/ovp-domain/tests/cassettes")]
        cache_dir: PathBuf,
        #[arg(long)]
        concept_registry: Option<PathBuf>,
        #[arg(long, default_value = "compare")]
        case_id: String,
        #[arg(long, default_value = "compare")]
        run_id: String,
        /// ISO-8601 date stamped onto interpreted docs. Defaults to today.
        #[arg(long)]
        date: Option<String>,
        #[arg(long, value_enum, default_value_t = ClientKindArg::Replay)]
        client: ClientKindArg,
        #[arg(long, default_value = ".run/eval/compare")]
        out: PathBuf,
        /// Fixed retrieval query (repeatable). Defaults to a 3-query probe set.
        #[arg(long = "query")]
        queries: Vec<String>,
        #[arg(long, default_value_t = 5)]
        rag_limit: usize,
        #[arg(long, default_value_t = 10)]
        search_limit: usize,
        #[arg(long, default_value = "default")]
        space_id: String,
        /// Token-overlap ratio above which a claim counts as grounded.
        #[arg(long, default_value_t = 0.5)]
        grounding_threshold: f64,
        #[arg(long, default_value_t = 3)]
        poll_interval_secs: u64,
        #[arg(long, default_value_t = 100)]
        poll_max_attempts: u32,
        /// Strict same-input mode: materialize Nowledge's parsed content to a
        /// shared markdown artifact and feed THAT to the ovp side, so both
        /// systems analyze byte-identical text (a URL becomes source metadata).
        #[arg(long)]
        materialize_from_nowledge: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum QueryKindArg {
    List,
    Get,
    Search,
    Backlinks,
    Stats,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum SeverityArg {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum ClientKindArg {
    Replay,
    Live,
}

#[derive(Subcommand, Debug)]
enum SourceWorkAction {
    /// Print `.ovp/source-work.toml` (or product defaults if missing).
    ShowConfig {
        #[arg(long)]
        vault_root: PathBuf,
    },
    /// Write a commented `.ovp/source-work.toml` template if absent.
    InitConfig {
        #[arg(long)]
        vault_root: PathBuf,
    },
    /// Enqueue historical sources missing deep summary and/or zh translation.
    /// Jobs execute when `ovp2 serve` / OVP2.app holds the worker lock.
    Backfill {
        #[arg(long)]
        vault_root: PathBuf,
        /// Max sources to enqueue this pass (0 = all missing).
        #[arg(long, default_value_t = 20)]
        max: usize,
        /// Only enqueue translate (default: both from config).
        #[arg(long)]
        translate: bool,
        /// Only enqueue summarize (default: both from config).
        #[arg(long)]
        summarize: bool,
        /// Re-enqueue even when artifacts already exist.
        #[arg(long)]
        force: bool,
        /// Plan only — print counts, write no queue.
        #[arg(long)]
        dry_run: bool,
    },
    /// Translate active durable claims → `.ovp/crystal/claims_zh.json`.
    ClaimsZh {
        #[arg(long)]
        vault_root: PathBuf,
        #[arg(long, value_enum, default_value_t = ClientKindArg::Replay)]
        client: ClientKindArg,
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        /// Max claims to translate this pass (0 = all missing).
        #[arg(long, default_value_t = 50)]
        max: usize,
        #[arg(long)]
        force: bool,
    },
    /// Translate memory cards + theme pages → cards_zh / theme_pages_zh.
    MemoryZh {
        #[arg(long)]
        vault_root: PathBuf,
        #[arg(long, value_enum, default_value_t = ClientKindArg::Replay)]
        client: ClientKindArg,
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        /// Max items this pass (0 = unlimited).
        #[arg(long, default_value_t = 30)]
        max: usize,
        #[arg(long)]
        force: bool,
        /// Only cards (default: both).
        #[arg(long)]
        cards: bool,
        /// Only theme pages (default: both).
        #[arg(long)]
        theme_pages: bool,
    },
}

#[derive(Subcommand, Debug)]
enum ScheduleAction {
    /// Write the scheduler unit(s) + env-file template (if missing) and load
    /// the job. Idempotent: re-running overwrites the previous install
    /// cleanly (same launchd label / unit names). The job pins the current
    /// `ovp2` binary path — re-run after moving the binary (brew upgrades
    /// keep the path stable).
    Install {
        /// The real vault root (e.g. ~/Documents/ovp-vault).
        #[arg(long)]
        vault_root: PathBuf,
        /// Local time of day to run, HH:MM (24h).
        #[arg(long, default_value = "09:00")]
        time: String,
        /// Passed through to `daily --max-sources`.
        #[arg(long)]
        max_sources: Option<usize>,
        /// Client for the scheduled run (live needs credentials in the env file).
        #[arg(long, value_enum, default_value_t = ClientKindArg::Live)]
        client: ClientKindArg,
        /// Env file sourced before each run (credentials live here, chmod 600).
        /// Default: `<vault>/.ovp/daily.env`; a commented template is created
        /// if the file does not exist.
        #[arg(long)]
        env_file: Option<PathBuf>,
        /// Live enrichment for the scheduled run (`--web-fetch-live
        /// --github-live`). Default: on.
        #[arg(long, overrides_with = "no_enrich")]
        enrich: bool,
        /// Disable live enrichment for the scheduled run.
        #[arg(long, overrides_with = "enrich")]
        no_enrich: bool,
    },
    /// Seed the registry + state (and env-file template) WITHOUT installing an
    /// OS unit — for a host that runs its own clock (the desktop app's in-app
    /// timer). `tick` errors on a missing registry, so a fresh vault must be
    /// `init`ialized first. Idempotent.
    Init {
        /// The real vault root (e.g. ~/Documents/ovp-vault).
        #[arg(long)]
        vault_root: PathBuf,
        /// Local time of day for the daily job, HH:MM (24h).
        #[arg(long, default_value = "09:00")]
        time: String,
        /// Passed through to `daily --max-sources`.
        #[arg(long)]
        max_sources: Option<usize>,
        /// Client for the seeded jobs (live needs credentials in the env file).
        #[arg(long, value_enum, default_value_t = ClientKindArg::Live)]
        client: ClientKindArg,
        /// Env file the jobs source. Default: `<vault>/.ovp/daily.env`.
        #[arg(long)]
        env_file: Option<PathBuf>,
        /// Live enrichment for the seeded daily job. Default: on.
        #[arg(long, overrides_with = "no_enrich")]
        enrich: bool,
        /// Disable live enrichment for the seeded daily job.
        #[arg(long, overrides_with = "enrich")]
        no_enrich: bool,
    },
    /// Unload/disable the job and remove the unit file(s). Logs and the env
    /// file are left untouched.
    Uninstall,
    /// Show whether the job is loaded/enabled, the schedule, the target
    /// vault + env file, the last log lines, and last-run staleness.
    Status,
    /// List the registered jobs, their cadences, last run, and next due.
    List {
        /// The vault whose `.ovp/schedule.json` to read.
        #[arg(long)]
        vault_root: PathBuf,
    },
    /// Run every enabled job that is due now. This is what the single OS
    /// entry invokes on its interval — you rarely call it by hand.
    Tick {
        #[arg(long)]
        vault_root: PathBuf,
    },
    /// Force one job to run immediately, ignoring its cadence.
    RunNow {
        /// Skip (exit 0) when the job already ran within this many seconds —
        /// closes the race between an overlap check and dispatch (the check
        /// happens INSIDE the dispatch lock). Portal-triggered runs pass 120.
        #[arg(long)]
        unless_ran_within_secs: Option<u64>,
        #[arg(long)]
        vault_root: PathBuf,
        /// Job id (see `schedule list`), e.g. `daily` or `crystallize`.
        id: String,
    },
    /// Enable a job in the registry (it resumes running on its cadence).
    Enable {
        #[arg(long)]
        vault_root: PathBuf,
        id: String,
    },
    /// Disable a job in the registry (skipped by `tick` until re-enabled).
    Disable {
        #[arg(long)]
        vault_root: PathBuf,
        id: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum ClusterModeArg {
    /// `llm` when the embed feature + warmed themes/embeddings are present,
    /// else `batch` with a stderr note — the safe default everywhere.
    Auto,
    /// Deterministic ≤cap batches (themes.json communities / date order).
    Batch,
    /// L3 coverage-first LLM cluster selection (cluster_select/v1) —
    /// explicit choice fails loud when embeddings are unavailable.
    Llm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum EvolveAction {
    Registry,
    Ab,
    Validate,
    Ledger,
    Diagnose,
}

/// Pre-parse peek at `--vault-root` so `.ovp/providers.toml` can seed the
/// environment BEFORE any command logic reads it. A peek (not clap) because
/// the vault path lives on ~40 different subcommand structs; failure mode of
/// a miss is simply "providers.toml not loaded" — the environment still
/// works exactly as before the file existed.
fn peek_vault_root() -> Option<std::path::PathBuf> {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--vault-root" {
            return args.next().map(std::path::PathBuf::from);
        }
        if let Some(v) = a.strip_prefix("--vault-root=") {
            return Some(std::path::PathBuf::from(v));
        }
    }
    None
}

fn main() -> ExitCode {
    // Providers config: applied before Cli::parse spawns nothing — set_var's
    // single-threaded-startup contract holds. A broken file fails the run
    // loud (a typo'd secrets file must not silently run unconfigured).
    if let Some(vault_root) = peek_vault_root() {
        match ovp_domain::providers::apply_providers_env(&vault_root) {
            Ok(applied) if !applied.applied.is_empty() => {
                eprintln!(
                    "providers: {} var(s) from .ovp/providers.toml ({} already set in env)",
                    applied.applied.len(),
                    applied.already_set.len()
                );
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("error: providers.toml: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    let cli = Cli::parse();
    let result = match cli.cmd {
        Cmd::Graph { manifest } => commands::graph::run(manifest),
        Cmd::ApplyPlan {
            plan,
            vault_root,
            dry_run,
            report,
        } => commands::apply_plan::run(commands::apply_plan::ApplyPlanArgs {
            plan_path: plan,
            vault_root,
            dry_run,
            report_path: report,
        }),
        Cmd::Run {
            manifest,
            fake,
            run_id,
            out,
        } => {
            if !fake {
                eprintln!("ovp2: v0.1 only supports --fake runs. Pass --fake to proceed.");
                return ExitCode::from(2);
            }
            commands::run::run(manifest, run_id, out)
        }
        Cmd::CopyProbe {
            input,
            out,
            cache_dir,
            client,
            max_spans,
        } => {
            use commands::client::ClientKind;
            use commands::copy_probe::CopyProbeArgs;
            let client_kind = match client {
                ClientKindArg::Replay => ClientKind::Replay,
                ClientKindArg::Live => ClientKind::Live,
            };
            commands::copy_probe::run(CopyProbeArgs {
                input_path: input,
                out_dir: out,
                cache_dir,
                client_kind,
                max_spans,
            })
        }
        Cmd::ExtractUnits {
            input,
            out,
            cache_dir,
            client,
            repair,
            critic_cache_dir,
        } => {
            use commands::client::ClientKind;
            use commands::extract_units::ExtractUnitsArgs;
            let client_kind = match client {
                ClientKindArg::Replay => ClientKind::Replay,
                ClientKindArg::Live => ClientKind::Live,
            };
            let critic_cache = critic_cache_dir.unwrap_or_else(|| cache_dir.clone());
            commands::extract_units::run(ExtractUnitsArgs {
                input_path: input,
                out_dir: out,
                cache_dir,
                client_kind,
                repair,
                critic_cache_dir: critic_cache,
            })
        }
        Cmd::ReadSource {
            input,
            out,
            cache_dir,
            critic_cache_dir,
            client,
            render_only,
            units_json,
            cards_json,
        } => {
            use commands::client::ClientKind;
            use commands::read_source::ReadSourceArgs;
            let client_kind = match client {
                ClientKindArg::Replay => ClientKind::Replay,
                ClientKindArg::Live => ClientKind::Live,
            };
            let critic_cache = critic_cache_dir.unwrap_or_else(|| cache_dir.clone());
            commands::read_source::run(ReadSourceArgs {
                input_path: input,
                out_dir: out,
                cache_dir,
                critic_cache_dir: critic_cache,
                client_kind,
                render_only,
                units_json,
                cards_json,
            })
        }
        Cmd::Daily {
            vault_root,
            inbox,
            cache_dir,
            client,
            date,
            run_id,
            dry_run,
            max_sources,
            refresh_every,
            no_intake,
            pinboard_fixture,
            pinboard_live,
            pinboard_since,
            pinboard_max,
            no_lifecycle,
            retry_blocked,
            retry_unavailable,
            capture_tier,
            web_fetch_fixture,
            web_fetch_live,
            github_fixture,
            github_live,
            no_images,
            image_fixture,
            image_live,
            no_digest,
        } => {
            use commands::client::ClientKind;
            use commands::daily::DailyArgs;
            let client_kind = match client {
                ClientKindArg::Replay => ClientKind::Replay,
                ClientKindArg::Live => ClientKind::Live,
            };
            let date = date.unwrap_or_else(today_iso);
            let run_id = run_id.unwrap_or_else(|| format!("daily-{date}"));
            let capture_tier = match ovp_daily::CaptureTier::parse(&capture_tier) {
                Some(t) => t,
                None => {
                    eprintln!(
                        "error: unknown --capture-tier '{capture_tier}' (expected focused|balanced|comprehensive)"
                    );
                    return ExitCode::from(2);
                }
            };
            commands::daily::run(DailyArgs {
                vault_root,
                inbox,
                cache_dir,
                client_kind,
                date,
                run_id,
                dry_run,
                max_sources,
                refresh_every,
                no_intake,
                pinboard_fixture,
                pinboard_live,
                pinboard_since,
                pinboard_max,
                no_lifecycle,
                retry_blocked,
                retry_unavailable,
                capture_tier,
                web_fetch_fixture,
                web_fetch_live,
                github_fixture,
                github_live,
                no_images,
                image_fixture,
                image_live,
                no_digest,
            })
        }
        Cmd::Intake {
            vault_root,
            date,
            run_id,
            dry_run,
        } => {
            let date = date.unwrap_or_else(today_iso);
            let run_id = run_id.unwrap_or_else(|| format!("intake-{date}"));
            commands::intake::run(commands::intake::IntakeArgs {
                vault_root,
                date,
                run_id,
                dry_run,
            })
        }
        Cmd::IntakeDedupUrls { vault_root, apply } => {
            commands::intake::run_dedup_urls(&vault_root, apply, today_iso())
        }
        Cmd::PinboardSync {
            vault_root,
            fixture,
            live,
            date,
            run_id,
            dry_run,
            since,
            until,
            max,
            yes_all,
            backfill,
            backfill_days,
        } => {
            let date = date.unwrap_or_else(today_iso);
            let run_id = run_id.unwrap_or_else(|| format!("pinboard-{date}"));
            commands::pinboard_sync::run(commands::pinboard_sync::PinboardSyncArgs {
                vault_root,
                fixture,
                live,
                date,
                run_id,
                dry_run,
                since,
                until,
                max,
                yes_all,
                backfill,
                backfill_days,
            })
        }
        Cmd::Index {
            vault_root,
            date,
            verify_sqlite,
        } => {
            if verify_sqlite {
                commands::index_cmd::run_verify_sqlite(&vault_root)
            } else {
                let date = date.unwrap_or_else(today_iso);
                commands::index_cmd::run_index(commands::index_cmd::IndexArgs { vault_root, date })
            }
        }
        Cmd::Find {
            vault_root,
            term,
            kind,
            status,
            date,
            tag,
            entity,
            meta,
            json,
        } => commands::index_cmd::run_find(commands::index_cmd::FindArgs {
            vault_root,
            term,
            kind,
            status,
            date,
            tag,
            entity,
            meta,
            json,
        }),
        Cmd::Claim { vault_root, key, json } => {
            commands::claim::run(commands::claim::ClaimArgs { vault_root, key, json })
        }
        Cmd::Console { vault_root, date } => {
            let date = date.unwrap_or_else(today_iso);
            commands::console_cmd::run(commands::console_cmd::ConsoleArgs { vault_root, date })
        }
        Cmd::Publish {
            vault_root,
            out,
            date,
            no_rebuild,
            spa_dir,
            force,
            repo,
            branch,
        } => {
            let date = date.unwrap_or_else(today_iso);
            commands::publish::run(commands::publish::PublishCmd {
                vault_root,
                out,
                date,
                no_rebuild,
                spa_dir,
                force,
                repo,
                branch,
            })
        }
        Cmd::Project {
            vault_root,
            lane,
            verbose,
            write,
            rebuild,
        } => {
            use commands::project::{LaneFilter, ProjectArgs};
            let lane = match lane.as_deref() {
                Some("durable") => LaneFilter::Durable,
                Some("review") => LaneFilter::Review,
                _ => LaneFilter::All,
            };
            commands::project::run(ProjectArgs {
                vault_root,
                lane,
                verbose,
                write,
                rebuild,
            })
        }
        Cmd::Digest {
            vault_root,
            date,
            no_llm,
        } => {
            let date = date.unwrap_or_else(today_iso);
            commands::digest::run(commands::digest::DigestArgs {
                vault_root,
                date,
                no_llm,
            })
        }
        Cmd::Ask {
            vault_root,
            question,
            client,
            cache_dir,
            save,
            strict_ask,
        } => {
            use commands::client::ClientKind;
            let client_kind = match client {
                ClientKindArg::Replay => ClientKind::Replay,
                ClientKindArg::Live => ClientKind::Live,
            };
            commands::ask::run(commands::ask::AskCliArgs {
                vault_root,
                question,
                client_kind,
                cache_dir,
                save,
                strict_ask,
            })
        }
        Cmd::Usage { vault_root, days } => {
            // A zero-day window is meaningless (the cutoff includes today, so
            // it would report nonzero usage as "0 days") — reject it here.
            if days == 0 {
                Err(CliError::Io(
                    "usage: --days must be ≥ 1 (default 7)".to_string(),
                ))
            } else {
                commands::usage_cmd::run(commands::usage_cmd::UsageArgs { vault_root, days })
            }
        }
        Cmd::Doctor {
            vault_root,
            fix,
            json,
            since_hours,
            diagnostics,
        } => commands::doctor::run(commands::doctor::DoctorArgs {
            vault_root,
            fix,
            json,
            diagnostics,
            since_hours,
        }),
        Cmd::Mcp { vault_root } => commands::mcp::run(commands::mcp::McpArgs { vault_root }),
        Cmd::McpGuidance { vault_root } => {
            commands::mcp_guidance::run(commands::mcp_guidance::McpGuidanceArgs { vault_root })
        }
        Cmd::Serve {
            vault_root,
            port,
            host,
            viz_dir,
        } => commands::serve::run(commands::serve::ServeArgs {
            vault_root,
            host,
            port,
            viz_dir,
        }),
        Cmd::SourceWork { action } => match action {
            SourceWorkAction::ShowConfig { vault_root } => {
                commands::source_work_cmd::show_config(commands::source_work_cmd::ShowConfigArgs {
                    vault_root,
                })
            }
            SourceWorkAction::InitConfig { vault_root } => {
                commands::source_work_cmd::init_config(commands::source_work_cmd::InitConfigArgs {
                    vault_root,
                })
            }
            SourceWorkAction::Backfill {
                vault_root,
                max,
                translate,
                summarize,
                force,
                dry_run,
            } => commands::source_work_cmd::backfill(commands::source_work_cmd::BackfillArgs {
                vault_root,
                max,
                translate,
                summarize,
                force,
                dry_run,
            }),
            SourceWorkAction::ClaimsZh {
                vault_root,
                client,
                cache_dir,
                max,
                force,
            } => {
                use commands::client::ClientKind;
                let client_kind = match client {
                    ClientKindArg::Replay => ClientKind::Replay,
                    ClientKindArg::Live => ClientKind::Live,
                };
                commands::source_work_cmd::claims_zh(commands::source_work_cmd::ClaimsZhArgs {
                    vault_root,
                    client_kind,
                    cache_dir,
                    max,
                    force,
                })
            }
            SourceWorkAction::MemoryZh {
                vault_root,
                client,
                cache_dir,
                max,
                force,
                cards,
                theme_pages,
            } => {
                use commands::client::ClientKind;
                let client_kind = match client {
                    ClientKindArg::Replay => ClientKind::Replay,
                    ClientKindArg::Live => ClientKind::Live,
                };
                commands::source_work_cmd::memory_zh(commands::source_work_cmd::MemoryZhArgs {
                    vault_root,
                    client_kind,
                    cache_dir,
                    max,
                    force,
                    cards,
                    theme_pages,
                })
            }
        },
        Cmd::Schedule { action } => match action {
            ScheduleAction::Install {
                vault_root,
                time,
                max_sources,
                client,
                env_file,
                enrich,
                no_enrich,
            } => commands::schedule::run_install(commands::schedule::InstallArgs {
                vault_root,
                time,
                max_sources,
                client: match client {
                    ClientKindArg::Live => commands::schedule::ScheduleClient::Live,
                    ClientKindArg::Replay => commands::schedule::ScheduleClient::Replay,
                },
                env_file,
                // Default on; `--no-enrich` turns it off, `--enrich` turns it
                // back on (clap `overrides_with` keeps only the last flag).
                enrich: enrich || !no_enrich,
            }),
            ScheduleAction::Init {
                vault_root,
                time,
                max_sources,
                client,
                env_file,
                enrich,
                no_enrich,
            } => commands::schedule::run_init(commands::schedule::InstallArgs {
                vault_root,
                time,
                max_sources,
                client: match client {
                    ClientKindArg::Live => commands::schedule::ScheduleClient::Live,
                    ClientKindArg::Replay => commands::schedule::ScheduleClient::Replay,
                },
                env_file,
                enrich: enrich || !no_enrich,
            }),
            ScheduleAction::Uninstall => commands::schedule::run_uninstall(),
            ScheduleAction::Status => commands::schedule::run_status(&today_iso()),
            ScheduleAction::List { vault_root } => commands::scheduler::run_list(&vault_root),
            ScheduleAction::Tick { vault_root } => commands::scheduler::run_tick(&vault_root),
            ScheduleAction::RunNow {
                vault_root,
                id,
                unless_ran_within_secs,
            } => commands::scheduler::run_run_now(&vault_root, &id, unless_ran_within_secs),
            ScheduleAction::Enable { vault_root, id } => {
                commands::scheduler::run_set_enabled(&vault_root, &id, true)
            }
            ScheduleAction::Disable { vault_root, id } => {
                commands::scheduler::run_set_enabled(&vault_root, &id, false)
            }
        },
        Cmd::Artifacts {
            vault_root,
            app,
            json,
        } => {
            use commands::artifacts::ArtifactsArgs;
            commands::artifacts::run(ArtifactsArgs {
                vault_root,
                app,
                json,
            })
        }
        Cmd::CrystalRecheck {
            vault_root,
            packs_dir,
            ledger,
            out,
            limit,
        } => {
            use commands::crystal_recheck::CrystalRecheckArgs;
            commands::crystal_recheck::run(CrystalRecheckArgs {
                vault_root,
                packs_dir,
                ledger,
                out,
                limit,
            })
        }
        Cmd::CrystalCitationReview {
            vault_root,
            verdicts,
            apply,
            rollback,
            limit,
        } => commands::crystal_citation_review::run(
            commands::crystal_citation_review::CrystalCitationReviewArgs {
                vault_root,
                verdicts,
                apply,
                rollback,
                limit,
            },
        ),
        Cmd::CrystalRegateSources {
            vault_root,
            apply,
            rollback,
            limit,
        } => commands::crystal_regate::run(commands::crystal_regate::CrystalRegateArgs {
            vault_root,
            apply,
            rollback,
            limit,
        }),
        Cmd::CrystalLint {
            candidate,
            packs_dir,
            out,
            strength,
            diagnostics,
        } => {
            use commands::crystal_lint::CrystalLintArgs;
            commands::crystal_lint::run(CrystalLintArgs {
                candidate,
                packs_dir,
                out,
                strength,
                diagnostics,
            })
        }
        Cmd::CrystalWrite {
            candidate,
            packs_dir,
            strength,
            store,
            run_id,
            title,
            scope,
            not_claiming,
        } => {
            use commands::crystal_write::CrystalWriteArgs;
            commands::crystal_write::run(CrystalWriteArgs {
                candidate,
                packs_dir,
                strength,
                store,
                run_id,
                title,
                scope,
                not_claiming,
            })
        }
        Cmd::CrystalSynth {
            reader_dir,
            vault_root,
            work_dir,
            store,
            themes_file,
            client,
            cache_dir,
            max_cases_per_cluster,
            max_units_per_case,
            run_id,
            title,
            scope,
            not_claiming,
            refresh,
            date,
            strict,
            strict_cluster_cap,
            cluster_mode,
            max_seeds,
            neighborhood,
            embed_cache_dir,
            experiment,
            experiment_slice,
            experiment_seed,
        } => {
            use commands::client::ClientKind;
            use commands::crystal_synth::{ClusterMode, CrystalSynthArgs};
            let client_kind = match client {
                ClientKindArg::Replay => ClientKind::Replay,
                ClientKindArg::Live => ClientKind::Live,
            };
            let cluster_mode = match cluster_mode {
                ClusterModeArg::Batch => ClusterMode::Batch,
                ClusterModeArg::Llm => ClusterMode::Llm,
                // Auto = llm where the L3 prerequisites exist (embed build +
                // a themes projection as the warmed-embeddings signal), else
                // the deterministic batcher. Explicit --cluster-mode llm
                // keeps its fail-loud contract.
                ClusterModeArg::Auto => {
                    let themes_present = vault_root
                        .as_ref()
                        .map(|v| v.join(".ovp/crystal/themes.json").is_file())
                        .unwrap_or(false);
                    if cfg!(feature = "embed") && themes_present {
                        ClusterMode::Llm
                    } else {
                        eprintln!(
                            "crystal-synth: auto cluster mode → batch (embed feature: {}, themes.json: {}) — run `ovp2 crystal-themes` with an embed build to enable llm clustering",
                            cfg!(feature = "embed"),
                            themes_present
                        );
                        ClusterMode::Batch
                    }
                }
            };
            if experiment {
                commands::crystal_synth_ab::run_experiment(
                    commands::crystal_synth_ab::ExperimentArgs {
                        reader_dir,
                        vault_root,
                        store,
                        themes_file,
                        embed_cache_dir,
                        work_dir,
                        client_kind,
                        slice: experiment_slice,
                        seed: experiment_seed,
                        max_seeds: 0, // per-arm default: the slice size
                        neighborhood,
                        max_cases_per_cluster,
                        max_units_per_case,
                    },
                )
            } else {
                commands::crystal_synth::run(CrystalSynthArgs {
                    reader_dir,
                    vault_root,
                    work_dir,
                    store,
                    themes_file,
                    client_kind,
                    cache_dir,
                    max_cases_per_cluster,
                    max_units_per_case,
                    run_id,
                    title,
                    scope,
                    not_claiming,
                    refresh,
                    date,
                    strict,
                    strict_cluster_cap,
                    cluster_mode,
                    max_seeds,
                    neighborhood,
                    embed_cache_dir,
                })
            }
        }
        Cmd::CrystalTerrain { vault_root } => {
            commands::crystal_terrain::run(commands::crystal_terrain::TerrainArgs { vault_root })
        }
        Cmd::CrystalThemes {
            vault_root,
            client,
            cache_dir,
            refresh,
            knn_k,
            cosine_threshold,
            resolution,
            seed,
            dry_run,
        } => {
            use commands::client::ClientKind;
            use commands::crystal_themes::CrystalThemesArgs;
            let client_kind = match client {
                ClientKindArg::Replay => ClientKind::Replay,
                ClientKindArg::Live => ClientKind::Live,
            };
            commands::crystal_themes::run(CrystalThemesArgs {
                vault_root,
                client_kind,
                cache_dir,
                refresh,
                k: knn_k,
                cosine_threshold,
                resolution,
                seed,
                dry_run,
            })
        }
        Cmd::CrystalThemePages { vault_root, client, cache_dir, refresh, min_claims } => {
            use commands::client::ClientKind;
            use commands::crystal_theme_pages::CrystalThemePagesArgs;
            let client_kind = match client {
                ClientKindArg::Replay => ClientKind::Replay,
                ClientKindArg::Live => ClientKind::Live,
            };
            commands::crystal_theme_pages::run(CrystalThemePagesArgs {
                vault_root,
                client_kind,
                cache_dir,
                refresh,
                min_claims,
            })
        }
        Cmd::TagsBootstrap {
            vault_root,
            client,
            cache_dir,
            batch_size,
            max_new_per_batch,
            refresh,
        } => {
            use commands::client::ClientKind;
            let client_kind = match client {
                ClientKindArg::Replay => ClientKind::Replay,
                ClientKindArg::Live => ClientKind::Live,
            };
            commands::tags_bootstrap::run(commands::tags_bootstrap::TagsBootstrapArgs {
                vault_root,
                client_kind,
                cache_dir,
                batch_size,
                max_new_per_batch,
                refresh,
            })
            .map(|_| ())
        }
        Cmd::TagsSuggest {
            vault_root,
            merge_threshold,
            knn_k,
            vote_threshold,
            min_support,
            max_tags,
        } => commands::tags_suggest::run(commands::tags_suggest::TagsSuggestArgs {
            vault_root,
            merge_threshold,
            knn: knn_k,
            vote_threshold,
            min_support,
            max_tags,
        }),
        Cmd::CrystalReview {
            candidate,
            decisions,
            out,
        } => {
            use commands::crystal_review::CrystalReviewArgs;
            commands::crystal_review::run(CrystalReviewArgs {
                candidate,
                decisions,
                out,
            })
        }
        Cmd::CrystalReviewSessionApply {
            vault_root,
            decisions,
            client,
            cache_dir,
            run_id,
            title,
            refresh,
            date,
        } => {
            use commands::client::ClientKind;
            use commands::crystal_review_session::CrystalReviewSessionApplyArgs;
            let client_kind = match client {
                ClientKindArg::Replay => ClientKind::Replay,
                ClientKindArg::Live => ClientKind::Live,
            };
            commands::crystal_review_session::run_apply(CrystalReviewSessionApplyArgs {
                vault_root,
                decisions,
                client_kind,
                cache_dir,
                run_id,
                title,
                refresh,
                date,
            })
        }
        Cmd::CrystalPatch { vault_root, action } => {
            use commands::crystal_patch::CrystalPatchArgs;
            commands::crystal_patch::run(CrystalPatchArgs { vault_root, action })
        }
        Cmd::CrystalReviewSession {
            vault_root,
            batch,
            out,
            suggest,
        } => {
            use commands::crystal_review_session::CrystalReviewSessionPrepareArgs;
            commands::crystal_review_session::run_prepare(CrystalReviewSessionPrepareArgs {
                suggest,
                vault_root,
                batch,
                out,
            })
        }
        Cmd::ExtractReferents {
            units,
            out,
            cache_dir,
            client,
        } => {
            use commands::client::ClientKind;
            use commands::extract_referents::ExtractReferentsArgs;
            let client_kind = match client {
                ClientKindArg::Replay => ClientKind::Replay,
                ClientKindArg::Live => ClientKind::Live,
            };
            commands::extract_referents::run(ExtractReferentsArgs {
                units_path: units,
                out_dir: out,
                cache_dir,
                client_kind,
            })
        }
        Cmd::InterpretArticle {
            manifest,
            input,
            out,
            cache_dir,
            run_id,
            client,
            area,
            date,
            concept_registry,
        } => {
            use commands::client::ClientKind;
            use commands::interpret_article::InterpretArticleArgs;
            let client_kind = match client {
                ClientKindArg::Replay => ClientKind::Replay,
                ClientKindArg::Live => ClientKind::Live,
            };
            let date_stamp = date.unwrap_or_else(today_iso);
            commands::interpret_article::run(InterpretArticleArgs {
                manifest_path: manifest,
                input_path: input,
                out_dir: out,
                cache_dir,
                run_id,
                client_kind,
                area,
                date_stamp,
                concept_registry,
            })
        }
        Cmd::RunCycle {
            manifest,
            input,
            vault_root,
            canonical_root,
            cache_dir,
            concept_registry,
            run_id,
            date,
            client,
            dry_run,
            report,
        } => {
            use commands::client::ClientKind;
            use commands::run_cycle::RunCycleArgs;
            let client_kind = match client {
                ClientKindArg::Replay => ClientKind::Replay,
                ClientKindArg::Live => ClientKind::Live,
            };
            let date_stamp = date.unwrap_or_else(today_iso);
            commands::run_cycle::run(RunCycleArgs {
                manifest_path: manifest,
                input_path: input,
                vault_root,
                canonical_root,
                cache_dir,
                concept_registry,
                run_id,
                date_stamp,
                client_kind,
                dry_run,
                report_path: report,
            })
        }
        Cmd::Query {
            vault_root,
            canonical_root,
            kind,
            term,
            json,
        } => {
            use commands::query::{QueryArgs, QueryKind};
            let kind = match kind {
                QueryKindArg::List => QueryKind::List,
                QueryKindArg::Get => QueryKind::Get,
                QueryKindArg::Search => QueryKind::Search,
                QueryKindArg::Backlinks => QueryKind::Backlinks,
                QueryKindArg::Stats => QueryKind::Stats,
            };
            commands::query::run(QueryArgs {
                vault_root,
                canonical_root,
                kind,
                term,
                json,
            })
        }
        Cmd::Lint {
            vault_root,
            canonical_root,
            max_severity,
            json,
            diagnostics,
        } => {
            use commands::lint::{LintArgs, SeverityArg as LintSeverity};
            let max_severity = match max_severity {
                SeverityArg::Info => LintSeverity::Info,
                SeverityArg::Warning => LintSeverity::Warning,
                SeverityArg::Error => LintSeverity::Error,
            };
            commands::lint::run(LintArgs {
                vault_root,
                canonical_root,
                max_severity,
                json,
                diagnostics,
            })
        }
        Cmd::AutoRun {
            inbox_root,
            vault_root,
            canonical_root,
            manifest,
            cache_dir,
            concept_registry,
            run_id,
            date,
            client,
            max_severity,
            dry_run,
            json,
        } => {
            use commands::auto_run::AutoRunArgs;
            use commands::client::ClientKind;
            let client_kind = match client {
                ClientKindArg::Replay => ClientKind::Replay,
                ClientKindArg::Live => ClientKind::Live,
            };
            let lint_threshold = match max_severity {
                SeverityArg::Info => ovp_lint::Severity::Info,
                SeverityArg::Warning => ovp_lint::Severity::Warning,
                SeverityArg::Error => ovp_lint::Severity::Error,
            };
            let date_stamp = date.unwrap_or_else(today_iso);
            commands::auto_run::run(AutoRunArgs {
                inbox_root,
                vault_root,
                canonical_root,
                manifest_path: manifest,
                cache_dir,
                concept_registry,
                run_id,
                date_stamp,
                client_kind,
                lint_threshold,
                dry_run,
                json,
            })
        }
        Cmd::Evolve {
            out,
            action,
            registry_path,
            candidate,
            vault_root,
            run_id,
            source,
            symptom,
        } => {
            use commands::evolve::{EvolveArgs, EvolveSubcmd};
            let sub = match action {
                EvolveAction::Registry => EvolveSubcmd::Registry,
                EvolveAction::Ab => EvolveSubcmd::Ab {
                    candidate: candidate.unwrap_or_else(|| { eprintln!("evolve ab requires --candidate"); std::process::exit(2) }),
                    output: out.unwrap_or_else(|| { eprintln!("evolve ab requires --out"); std::process::exit(2) }),
                },
                EvolveAction::Validate => {
                    let path = candidate.unwrap_or_else(|| {
                        eprintln!("evolve validate requires --candidate <path>");
                        std::process::exit(2);
                    });
                    EvolveSubcmd::Validate { candidate: path }
                }
                EvolveAction::Ledger => {
                    let vr = vault_root.unwrap_or_else(|| {
                        eprintln!("evolve ledger requires --vault-root <path>");
                        std::process::exit(2);
                    });
                    EvolveSubcmd::Ledger { vault_root: vr }
                }
                EvolveAction::Diagnose => {
                    let rid = run_id.unwrap_or_else(|| {
                        eprintln!("evolve diagnose requires --run-id <id>");
                        std::process::exit(2);
                    });
                    let src = source.unwrap_or_else(|| {
                        eprintln!("evolve diagnose requires --source <name>");
                        std::process::exit(2);
                    });
                    EvolveSubcmd::Diagnose {
                        run_id: rid,
                        source: src,
                        symptoms: symptom,
                    }
                }
            };
            commands::evolve::run(EvolveArgs { sub, registry_path })
        }
        Cmd::AgentEval {
            vault_root,
            qrels,
            ids,
            out,
            max_questions,
            replay_transcript,
        } => {
            use commands::agent_eval::AgentEvalArgs;
            commands::agent_eval::run(AgentEvalArgs {
                vault_root,
                qrels,
                ids,
                out,
                max_questions,
                replay_transcript,
            })
        }
        Cmd::EmbedProbe {
            vault_root,
            queries,
            out,
        } => commands::retrieval_eval::embed_probe(vault_root, queries, out),
        Cmd::EvidenceTrace {
            vault_root,
            query,
            fetch,
        } => commands::retrieval_eval::trace(vault_root, query, fetch),
        Cmd::RetrievalEval {
            vault_root,
            qrels,
            ks,
            gold_only,
            out,
            query_mode,
            require_fts,
        } => {
            use commands::retrieval_eval::{QueryMode, RetrievalEvalArgs};
            let mode = match query_mode.as_str() {
                "verbatim" => Ok(QueryMode::Verbatim),
                "terms" => Ok(QueryMode::Terms),
                other => Err(CliError::Io(format!(
                    "unknown --query-mode {other} (verbatim|terms)"
                ))),
            };
            mode.and_then(|query_mode| {
                commands::retrieval_eval::run(RetrievalEvalArgs {
                    vault_root,
                    qrels,
                    ks,
                    gold_only,
                    out,
                    query_mode,
                    require_fts,
                })
            })
        }
        Cmd::Rag {
            vault_root,
            canonical_root,
            query,
            limit,
            json,
        } => {
            use commands::rag::RagArgs;
            commands::rag::run(RagArgs {
                vault_root,
                canonical_root,
                query,
                limit,
                json,
            })
        }
        Cmd::ReviewRun {
            manifest,
            input,
            vault_root,
            canonical_root,
            cache_dir,
            concept_registry,
            run_id,
            date,
            client,
            out,
            rag_query,
            rag_limit,
            expected_dir,
            dry_run,
        } => {
            use commands::client::ClientKind;
            use commands::review_run::ReviewRunArgs;
            let client_kind = match client {
                ClientKindArg::Replay => ClientKind::Replay,
                ClientKindArg::Live => ClientKind::Live,
            };
            let date_stamp = date.unwrap_or_else(today_iso);
            commands::review_run::run(ReviewRunArgs {
                manifest_path: manifest,
                input_path: input,
                vault_root,
                canonical_root,
                cache_dir,
                concept_registry,
                run_id,
                date_stamp,
                client_kind,
                out_dir: out,
                rag_query,
                rag_limit,
                expected_dir,
                dry_run,
            })
        }
        Cmd::CompareRun {
            url,
            input,
            nowledge_base_url,
            nowledge_timeout_secs,
            manifest,
            vault_root,
            canonical_root,
            cache_dir,
            concept_registry,
            case_id,
            run_id,
            date,
            client,
            out,
            queries,
            rag_limit,
            search_limit,
            space_id,
            grounding_threshold,
            poll_interval_secs,
            poll_max_attempts,
            materialize_from_nowledge,
        } => {
            use commands::client::ClientKind;
            use commands::compare_run::CompareRunArgs;
            let client_kind = match client {
                ClientKindArg::Replay => ClientKind::Replay,
                ClientKindArg::Live => ClientKind::Live,
            };
            let date_stamp = date.unwrap_or_else(today_iso);
            commands::compare_run::run(CompareRunArgs {
                case_id,
                url,
                markdown_input: input,
                nowledge_base_url,
                nowledge_timeout_secs,
                manifest_path: manifest,
                vault_root,
                canonical_root,
                cache_dir,
                concept_registry,
                run_id,
                date_stamp,
                client_kind,
                out_dir: out,
                queries,
                rag_limit,
                search_limit,
                space_id,
                grounding_threshold,
                poll_interval_secs,
                poll_max_attempts,
                materialize_from_nowledge,
            })
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn today_iso() -> String {
    // Minimal ISO-8601 date generator without a chrono dep. Reads the
    // system clock as a Unix timestamp + a tiny month-length table.
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let (y, m, d) = days_to_ymd(days);
    format!("{y:04}-{m:02}-{d:02}")
}

fn days_to_ymd(mut days: i64) -> (i32, u32, u32) {
    // Days since 1970-01-01.
    let mut year: i32 = 1970;
    loop {
        let dy = if is_leap(year) { 366 } else { 365 };
        if days < dy {
            break;
        }
        days -= dy;
        year += 1;
    }
    let months: [i64; 12] = [
        31,
        if is_leap(year) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    for (idx, m) in months.iter().enumerate() {
        if days < *m {
            return (year, idx as u32 + 1, (days + 1) as u32);
        }
        days -= *m;
    }
    (year, 12, 31)
}

fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

#[cfg(test)]
mod arg_contract_tests {
    use super::*;
    use clap::Parser;

    // The `Cli` enum is huge; clap's generated parser recurses deep enough to
    // overflow the test harness's default 2 MB stack in an unoptimized build.
    // Run each parse on a roomy stack (the release binary is fine).
    fn on_big_stack<F: FnOnce() + Send + 'static>(f: F) {
        std::thread::Builder::new()
            .stack_size(32 * 1024 * 1024)
            .spawn(f)
            .unwrap()
            .join()
            .unwrap();
    }

    /// The EXACT argv the manual-run endpoint spawns (ovp-server
    /// `handle_run_start`). `<ID>` is a POSITIONAL arg on `schedule run-now`,
    /// so a `--id` flag is rejected. This guards that server↔CLI contract —
    /// the endpoint returns 202 before the child parses, so only a test like
    /// this catches an argv drift (the child failing at runtime otherwise).
    #[test]
    fn schedule_run_now_server_argv_parses() {
        on_big_stack(|| {
            let cli = Cli::try_parse_from([
                "ovp2", "schedule", "run-now", "--vault-root", "/tmp/vault", "daily",
                "--unless-ran-within-secs", "120",
            ])
            .expect("server's run-now argv must parse");
            match cli.cmd {
                Cmd::Schedule {
                    action:
                        ScheduleAction::RunNow {
                            id,
                            unless_ran_within_secs,
                            vault_root,
                        },
                } => {
                    assert_eq!(id, "daily");
                    assert_eq!(unless_ran_within_secs, Some(120));
                    assert_eq!(vault_root, PathBuf::from("/tmp/vault"));
                }
                _ => panic!("unexpected parse for run-now argv"),
            }
        });
    }

    /// The old bug: passing `--id` (flag) must FAIL, since id is positional.
    #[test]
    fn schedule_run_now_rejects_id_flag() {
        on_big_stack(|| {
            let parsed = Cli::try_parse_from([
                "ovp2", "schedule", "run-now", "--vault-root", "/tmp/vault", "--id", "daily",
            ]);
            assert!(parsed.is_err(), "--id flag must be rejected (id is positional)");
        });
    }
}
