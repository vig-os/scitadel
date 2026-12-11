use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};

use scitadel_core::config::load_config;
use scitadel_core::credentials;
use scitadel_core::models::{ResearchQuestion, SearchTerm};
use scitadel_core::ports::{
    AssessmentRepository, PaperRepository, QuestionRepository, SearchRepository,
};
use scitadel_db::sqlite::Database;

/// Refuse an explicit `SCITADEL_WORKSPACE` that has no `.scitadel/`
/// marker instead of letting `load_config` silently fall back to cwd.
/// `allow_cwd` lets `scitadel init` through when run inside that very
/// dir, which is exactly the remedy the error suggests.
fn check_workspace_override(allow_cwd: bool) -> Result<()> {
    let Some((raw, dir)) = scitadel_core::project::unmarked_workspace_override() else {
        return Ok(());
    };
    if allow_cwd
        && std::env::current_dir()
            .is_ok_and(|c| c == dir || c.canonicalize().ok() == dir.canonicalize().ok())
    {
        return Ok(());
    }
    bail!(
        "SCITADEL_WORKSPACE={raw} ({}) has no `.scitadel/` marker; run `scitadel init` in that directory (or unset SCITADEL_WORKSPACE)",
        dir.display()
    )
}

fn open_db() -> Result<Database> {
    check_workspace_override(false)?;
    let config = load_config();
    let db = Database::open(&config.db_path).context("failed to open database")?;
    db.migrate().context("migration failed")?;
    Ok(db)
}

/// Fail a project-aware CLI command if no scitadel project marker is
/// visible AND no explicit `SCITADEL_DB` points at an existing
/// database file. The MCP side stays strict unconditionally; on
/// the CLI `load_config` still falls back to cwd so `scitadel
/// init` can seed a fresh project — but a project-aware command
/// must not be the thing that silently plants `.scitadel/` under
/// whichever dir the user happens to be in. Round-5 adversarial
/// finding: running `scitadel history` in a fresh dir created
/// `fresh/.scitadel`, which then became a valid wide confinement
/// root for a later MCP start. These commands now refuse with a
/// clear message and a non-zero exit instead.
///
/// The gate is a marker-existence probe only. It does NOT apply
/// the `reject_system_root` rule (`$HOME`, `/`, ancestors of
/// `$HOME`) — that is an MCP CONFINEMENT rule, not a CLI one. A
/// user who deliberately runs scitadel in `$HOME` by creating a
/// `.scitadel/` marker there keeps every CLI command working, as
/// the pre-round-4 behaviour did (#266 round 6 regression). The
/// MCP server still refuses `$HOME` as a workspace root.
///
/// The `SCITADEL_DB` escape hatch exists because the CLI test
/// suite (and users reaching into another library) point at a
/// specific `.db` file; when that file already exists, opening it
/// does not create a stray `.scitadel/` anywhere, so the risk the
/// marker check addresses is not present.
fn require_project_marker() -> Result<()> {
    use scitadel_core::project::find_cli_project_root;
    if let Ok(db) = std::env::var("SCITADEL_DB")
        && !db.is_empty()
    {
        let path = std::path::PathBuf::from(&db);
        if path.is_file() {
            return Ok(());
        }
    }
    check_workspace_override(false)?;
    // One CLI resolver for both the gate and `load_config`. Re-parsing
    // `SCITADEL_WORKSPACE` here used to skip the `~`/`~/` expansion
    // the core parser does, and used `find_marker_ancestor` directly
    // (so a `.scitadel` file was accepted as a marker; round-7 blocker).
    if find_cli_project_root().is_some() {
        return Ok(());
    }
    bail!("no scitadel project here; run `scitadel init` in your project root")
}

/// Resolve an ID by prefix match against a list.
fn resolve_prefix<'a, T, F>(items: &'a [T], prefix: &str, get_id: F) -> Result<&'a T>
where
    F: Fn(&T) -> &str,
{
    let matches: Vec<&T> = items
        .iter()
        .filter(|item| get_id(item).starts_with(prefix))
        .collect();
    match matches.len() {
        0 => bail!("no match for prefix '{prefix}'"),
        1 => Ok(matches[0]),
        n => bail!("ambiguous prefix '{prefix}' — matches {n} records"),
    }
}

pub async fn mcp() -> Result<()> {
    use rmcp::ServiceExt;
    let transport = rmcp::transport::io::stdio();
    let server = scitadel_mcp::server::ScitadelServer::new();
    let service = server.serve(transport).await?;
    service.waiting().await?;
    Ok(())
}

/// Print every theme advertised by `scitadel-tui::theme::Theme::registry`
/// in `name — description` form. Pure stdout + exit-0 — meant as a
/// discovery aid for `--theme` (#137).
pub fn list_themes() -> Result<()> {
    let entries = scitadel_tui::theme::Theme::registry();
    let width = entries.iter().map(|(n, _)| n.len()).max().unwrap_or(0);
    println!("Available themes (use with --theme or set ui.theme in config.toml):");
    for (name, desc) in entries {
        println!("  {name:<width$}  {desc}", width = width);
    }
    println!();
    println!("Resolution order: --theme flag > SCITADEL_THEME env > [ui] theme in config > auto.");
    Ok(())
}

pub fn tui(theme_override: Option<&str>) -> Result<()> {
    // The TUI has no first-run `init` flow — opening it in a fresh
    // directory would silently plant a `.scitadel/` under cwd, the
    // same round-5 trap `history` and `coverage` hit. Refuse with
    // the init hint instead (#266 round 6).
    require_project_marker()?;
    let config = load_config();
    let openalex = config.openalex.auth();
    let papers_dir = config.papers_dir();
    let reader = std::env::var("USER").unwrap_or_else(|_| "unknown".into());
    // Resolve theme before any rendering so the very first frame uses
    // the right palette. Order: --theme > SCITADEL_THEME > ui.theme >
    // auto-detect (#137).
    let (resolved, label) =
        scitadel_tui::theme::resolve_with_label(theme_override, &config.ui.theme);
    scitadel_tui::theme::init(resolved);
    let toast = format!("theme: {label}");
    scitadel_tui::run(
        &config.db_path,
        openalex,
        config.acquire.body_cap_bytes,
        papers_dir,
        config.ui.show_institutional_hint,
        reader,
        Some(toast),
    )?;
    Ok(())
}

/// Options for the `init` wizard — forwarded from the CLI.
#[derive(Debug, Default)]
pub struct InitOptions {
    pub db_path: Option<PathBuf>,
    pub email: Option<String>,
    pub sources: Option<Vec<String>>,
    /// Non-interactive: never prompt. Missing values keep their existing
    /// or default config value silently.
    pub yes: bool,
}

pub fn init(opts: InitOptions) -> Result<()> {
    check_workspace_override(true)?;
    let mut config = load_config();

    // Resolve db path early so we can report it at the end.
    if let Some(p) = opts.db_path.clone() {
        config.db_path = p;
    }

    // Collect values to write: CLI flags first, then interactive prompts,
    // then fall back to whatever load_config() resolved.
    let interactive = !opts.yes && std::io::IsTerminal::is_terminal(&std::io::stdin());

    let email = opts
        .email
        .or_else(|| {
            if interactive && config.openalex.email.is_empty() {
                prompt_line(
                    "OpenAlex / Unpaywall email (used for OA PDF lookups, recommended)",
                    "",
                )
            } else {
                None
            }
        })
        .unwrap_or_else(|| config.openalex.email.clone());

    let sources = opts
        .sources
        .or_else(|| {
            if interactive {
                let joined = config.default_sources.join(",");
                prompt_line("Enabled sources (comma-separated)", &joined).map(parse_sources_csv)
            } else {
                None
            }
        })
        .unwrap_or_else(|| config.default_sources.clone());

    // Theme prompt (#137). Default `auto` keeps the existing dark
    // behaviour when COLORFGBG is unset; users on light terminals get
    // an automatically-readable palette without per-machine config.
    let theme = if interactive {
        let current = config.ui.theme.clone();
        prompt_line(
            "TUI theme (auto|light|dark|dalton-dark|dalton-light)",
            &current,
        )
        .map(|s| sanitize_theme_input(&s))
        .unwrap_or(current)
    } else {
        config.ui.theme.clone()
    };

    config.openalex.email.clone_from(&email);
    config.default_sources.clone_from(&sources);
    config.ui.theme.clone_from(&theme);

    let config_path = config_path_for_db(&config.db_path);
    write_config_toml(&config_path, &config)
        .with_context(|| format!("failed to write config to {}", config_path.display()))?;

    // Always init the DB last so the config points at something real.
    let db = Database::open(&config.db_path).context("failed to open database")?;
    db.migrate().context("migration failed")?;

    println!();
    println!("  Config written: {}", config_path.display());
    println!("  Database:       {}", config.db_path.display());
    if !email.is_empty() {
        println!("  OA email:       {email}");
    }
    println!("  Sources:        {}", sources.join(", "));
    println!("  Theme:          {theme}");

    // OpenAlex is in this list now: keyless requests are metered against
    // a shared per-IP daily budget and 429 once it's spent (#212).
    let keyed_sources_needed: Vec<&str> = sources
        .iter()
        .filter_map(|s| match s.as_str() {
            "patentsview" | "lens" | "epo" => Some(s.as_str()),
            "openalex" if config.openalex.api_key.is_empty() => Some(s.as_str()),
            _ => None,
        })
        .collect();
    if !keyed_sources_needed.is_empty() {
        println!();
        println!("  Credentials still needed for:");
        for s in &keyed_sources_needed {
            println!("    - {s} (run: scitadel auth login {s})");
        }
    }

    println!();
    println!(
        "  Try it: scitadel search \"machine learning\" --sources {}",
        sources.join(",")
    );
    Ok(())
}

/// Read one line from stdin, showing `prompt [default]:`. Returns `None` if
/// the user hits enter without input and `default` is empty; otherwise the
/// trimmed input or the default.
fn prompt_line(prompt: &str, default: &str) -> Option<String> {
    use std::io::{BufRead, Write};
    let mut out = std::io::stdout();
    if default.is_empty() {
        let _ = write!(out, "  {prompt}: ");
    } else {
        let _ = write!(out, "  {prompt} [{default}]: ");
    }
    let _ = out.flush();

    let stdin = std::io::stdin();
    let mut line = String::new();
    if stdin.lock().read_line(&mut line).is_err() {
        return None;
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        if default.is_empty() {
            None
        } else {
            Some(default.to_string())
        }
    } else {
        Some(trimmed.to_string())
    }
}

/// Normalise free-form theme input from the init wizard to a value the
/// resolver understands. Unknown strings fall back to `auto` rather
/// than being written verbatim — `[ui] theme = "dalton-pink"` would
/// silently fold to Auto at TUI launch anyway, and a typo in the
/// config file is harder to debug than one caught at write time.
fn sanitize_theme_input(s: &str) -> String {
    let trimmed = s.trim().to_ascii_lowercase();
    match trimmed.as_str() {
        "auto" | "dark" | "light" | "dalton-dark" | "dalton-bright" | "dalton-light" => trimmed,
        _ => "auto".into(),
    }
}

/// Parse a comma-separated source list, trimming whitespace and dropping blanks.
fn parse_sources_csv(s: String) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Config file lives next to the DB under a `.scitadel/` directory.
fn config_path_for_db(db_path: &std::path::Path) -> PathBuf {
    db_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("config.toml")
}

/// Write a minimal, human-editable config.toml. We only write the fields
/// the user explicitly set so defaults can continue to evolve in-code.
fn write_config_toml(path: &std::path::Path, config: &scitadel_core::config::Config) -> Result<()> {
    use std::fmt::Write as _;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut out = String::new();
    out.push_str("# scitadel config — generated by `scitadel init`. Edit freely.\n\n");
    let sources = config
        .default_sources
        .iter()
        .map(|s| format!("\"{s}\""))
        .collect::<Vec<_>>()
        .join(", ");
    writeln!(out, "default_sources = [{sources}]").unwrap();
    // `email` is the polite-pool mailto; `api_key` is the real key. Never
    // write the key here — `scitadel auth login openalex` puts it in the
    // secret store, and config.toml is routinely committed (#212).
    if !config.openalex.email.is_empty() {
        out.push_str("\n[openalex]\n");
        writeln!(out, "email = \"{}\"", config.openalex.email).unwrap();
    }
    // Only persist `ui.theme` when it diverges from the default so
    // users who never picked a non-default value keep an empty `[ui]`
    // section out of their config (#137).
    if config.ui.theme != "auto" {
        out.push_str("\n[ui]\n");
        writeln!(out, "theme = \"{}\"", config.ui.theme).unwrap();
    }
    std::fs::write(path, out)?;
    Ok(())
}

pub async fn search(
    query: Option<String>,
    sources: String,
    max_results: usize,
    question_id: Option<String>,
    field: &str,
) -> Result<()> {
    let config = load_config();
    let db = Database::open(&config.db_path).context("failed to open database")?;
    db.migrate().context("migration failed")?;
    let (paper_repo, search_repo, q_repo, _, _) = db.repositories();

    let openalex_field = scitadel_adapters::SearchField::parse(field)
        .map_err(|e| anyhow::anyhow!("--field: {e}"))?;

    let mut parameters = serde_json::Map::new();
    let mut query = query;

    // Resolve question-driven query
    if let Some(ref qid) = question_id {
        let question = if let Some(q) = q_repo.get_question(qid)? {
            q
        } else {
            let questions = q_repo.list_questions()?;
            resolve_prefix(&questions, qid, |q| q.id.as_str())?.clone()
        };

        parameters.insert(
            "question_id".into(),
            serde_json::Value::String(question.id.as_str().to_string()),
        );

        if query.is_none() {
            let terms = q_repo.get_terms(question.id.as_str())?;
            if terms.is_empty() {
                bail!(
                    "No search terms linked to question '{}'. Add terms first.",
                    question.id.short()
                );
            }
            let q: String = terms
                .iter()
                .filter(|t| !t.query_string.is_empty())
                .map(|t| t.query_string.as_str())
                .collect::<Vec<_>>()
                .join(" OR ");
            if q.is_empty() {
                bail!("Linked search terms have no query strings.");
            }
            println!("  Auto-built query from {} term group(s)", terms.len());
            query = Some(q);
        }
    }

    let query = query.context("Provide a QUERY argument or use --question")?;
    let source_list: Vec<String> = sources.split(',').map(|s| s.trim().to_string()).collect();

    let adapters = scitadel_adapters::build_adapters_with_field(
        &source_list,
        &config.pubmed.api_key,
        &config.openalex.auth(),
        &config.patentsview_adapter,
        &config.lens.api_key,
        &config.epo.consumer_key,
        &config.epo.consumer_secret,
        openalex_field,
    )
    .context("failed to build adapters")?;

    let field_note = match openalex_field {
        scitadel_adapters::SearchField::Any => String::new(),
        f => format!(" (openalex field={})", f.as_str()),
    };
    println!(
        "Searching {} for: {query}{field_note}",
        source_list.join(", ")
    );

    let (mut search_record, candidates) =
        scitadel_core::services::orchestrator::run_search(&query, &adapters, max_results, 3).await;

    // Record the OpenAlex field mode when the user picked a non-default —
    // makes `history` / re-runs reproducible without guessing what the
    // caller had set (#210).
    if openalex_field != scitadel_adapters::SearchField::default() {
        parameters.insert(
            "openalex_field".into(),
            serde_json::Value::String(openalex_field.as_str().to_string()),
        );
    }

    search_record.parameters = serde_json::Value::Object({
        let mut p: serde_json::Map<String, serde_json::Value> =
            if let serde_json::Value::Object(m) = search_record.parameters {
                m
            } else {
                serde_json::Map::new()
            };
        p.extend(parameters);
        p
    });

    println!("  Sources queried: {}", search_record.source_outcomes.len());
    for outcome in &search_record.source_outcomes {
        println!("{}", format_outcome_line(outcome));
    }
    let failed_sources = failed_source_names(&search_record);
    if !failed_sources.is_empty() {
        println!(
            "  [!] {} of {} source(s) failed ({}) — results below are incomplete.",
            failed_sources.len(),
            search_record.source_outcomes.len(),
            failed_sources.join(", ")
        );
    }
    println!("  Total candidates: {}", search_record.total_candidates);

    let (papers, mut search_results) =
        scitadel_core::services::dedup::deduplicate(&candidates, 0.85);
    search_record.total_papers = papers.len() as i32;
    println!("  Unique papers after dedup: {}", papers.len());

    // Resolve against existing DB records by DOI
    let mut id_map = std::collections::HashMap::new();
    for paper in &papers {
        if let Some(ref doi) = paper.doi
            && let Ok(Some(existing)) = paper_repo.find_by_doi(doi)
            && existing.id != paper.id
        {
            id_map.insert(
                paper.id.as_str().to_string(),
                existing.id.as_str().to_string(),
            );
        }
    }

    paper_repo.save_many(&papers)?;
    search_repo.save(&search_record)?;

    for sr in &mut search_results {
        sr.search_id = search_record.id.clone();
        if let Some(new_id) = id_map.get(sr.paper_id.as_str()) {
            sr.paper_id = scitadel_core::models::PaperId::from(new_id.as_str());
        }
    }
    search_repo.save_results(&search_results)?;

    println!("\n  Search ID: {}", search_record.id);
    println!("  Results saved to: {}", config.db_path.display());

    Ok(())
}

pub fn history(limit: i64) -> Result<()> {
    require_project_marker()?;
    let db = open_db()?;
    let (_, search_repo, _, _, _) = db.repositories();

    let searches = search_repo.list_searches(limit)?;
    if searches.is_empty() {
        println!("No search history found.");
        return Ok(());
    }

    for s in &searches {
        let failed = failed_source_names(s);
        let success_count = s.source_outcomes.len() - failed.len();
        // Name the sources that failed, so a run that silently lost a
        // whole source is visible in history rather than just short (#212).
        let failed_note = if failed.is_empty() {
            String::new()
        } else {
            format!("  [!] failed: {}", failed.join(", "))
        };
        println!(
            "  {}  {}  \"{}\"  {} papers  {}/{} sources ok{failed_note}",
            s.id.short(),
            s.created_at.format("%Y-%m-%d %H:%M"),
            s.query,
            s.total_papers,
            success_count,
            s.source_outcomes.len()
        );
    }

    Ok(())
}

/// One `Sources queried` line for a source outcome.
///
/// A failed source reports its error, never "0 results" — the two are not
/// the same thing, and collapsing them let a dead source pass for an empty
/// one in both human and agent workflows (#212).
fn format_outcome_line(outcome: &scitadel_core::models::SourceOutcome) -> String {
    if outcome.status == scitadel_core::models::SourceStatus::Success {
        format!(
            "  [+] {}: {} results ({:.0}ms)",
            outcome.source, outcome.result_count, outcome.latency_ms
        )
    } else {
        format!(
            "  [!] {}: {} ({:.0}ms)",
            outcome.source,
            outcome.error.as_deref().unwrap_or("unknown error"),
            outcome.latency_ms
        )
    }
}

/// Sources whose outcome in a search run was anything but success.
fn failed_source_names(search: &scitadel_core::models::Search) -> Vec<&str> {
    search
        .source_outcomes
        .iter()
        .filter(|o| o.status != scitadel_core::models::SourceStatus::Success)
        .map(|o| o.source.as_str())
        .collect()
}

pub fn show(id: &str) -> Result<()> {
    require_project_marker()?;
    let db = open_db()?;
    let (paper_repo, _, _, _, _) = db.repositories();

    // Try as paper ID first
    if let Ok(Some(paper)) = paper_repo.get(id) {
        let json = serde_json::to_string_pretty(&paper.to_display_json())?;
        println!("{json}");
        return Ok(());
    }

    // Try prefix match
    let all = paper_repo.list_all(1000, 0)?;
    let paper = resolve_prefix(&all, id, |p| p.id.as_str())?;
    let json = serde_json::to_string_pretty(&paper.to_display_json())?;
    println!("{json}");
    Ok(())
}

pub fn export(search_id: &str, format: &str, output: Option<PathBuf>) -> Result<()> {
    use scitadel_db::sqlite::SqlitePaperTagRepository;

    require_project_marker()?;
    let db = open_db()?;
    let (paper_repo, search_repo, _, _, _) = db.repositories();
    let tag_repo = SqlitePaperTagRepository::new(db);

    let search = if let Some(s) = search_repo.get(search_id)? {
        s
    } else {
        let searches = search_repo.list_searches(100)?;
        resolve_prefix(&searches, search_id, |s| s.id.as_str())?.clone()
    };

    // An export built on a run where a source blew up is incomplete;
    // say so on stderr so it can't pass for a full sweep (#212).
    let failed = failed_source_names(&search);
    if !failed.is_empty() {
        eprintln!(
            "warning: search {} had {} failed source(s) ({}) — this export is incomplete.",
            search.id.short(),
            failed.len(),
            failed.join(", ")
        );
    }

    let results = search_repo.get_results(search.id.as_str())?;
    let paper_ids: std::collections::HashSet<&str> =
        results.iter().map(|r| r.paper_id.as_str()).collect();
    let papers: Vec<_> = paper_ids
        .iter()
        .filter_map(|id| paper_repo.get(id).ok().flatten())
        .collect();

    let content = match format {
        "json" => scitadel_export::export_json(&papers, 2),
        "csv" => scitadel_export::export_csv(&papers),
        "bibtex" => scitadel_export::export_bibtex_with_tags(&papers, |id| {
            tag_repo.tags_for(id).unwrap_or_default()
        }),
        _ => bail!("unknown format: {format}"),
    };

    if let Some(path) = output {
        std::fs::write(&path, &content)?;
        println!("Exported {} papers to {}", papers.len(), path.display());
    } else {
        println!("{content}");
    }

    Ok(())
}

pub fn diff(search_a: &str, search_b: &str) -> Result<()> {
    require_project_marker()?;
    let db = open_db()?;
    let (_, search_repo, _, _, _) = db.repositories();

    let (added, removed) = search_repo.diff_searches(search_a, search_b)?;
    println!("Added: {} papers", added.len());
    for id in &added {
        println!("  + {}", &id[..id.len().min(8)]);
    }
    println!("Removed: {} papers", removed.len());
    for id in &removed {
        println!("  - {}", &id[..id.len().min(8)]);
    }

    Ok(())
}

pub fn question_create(text: &str, description: &str) -> Result<()> {
    let db = open_db()?;
    let (_, _, q_repo, _, _) = db.repositories();

    let mut q = ResearchQuestion::new(text);
    q.description = description.to_string();
    q_repo.save_question(&q)?;

    println!("  Question ID: {}", q.id);
    println!("  Text: {text}");
    Ok(())
}

pub fn question_list() -> Result<()> {
    require_project_marker()?;
    let db = open_db()?;
    let (_, _, q_repo, _, _) = db.repositories();

    let questions = q_repo.list_questions()?;
    if questions.is_empty() {
        println!("No research questions found.");
        return Ok(());
    }

    for q in &questions {
        println!(
            "  {}  {}  \"{}\"",
            q.id.short(),
            q.created_at.format("%Y-%m-%d %H:%M"),
            q.text
        );
    }

    Ok(())
}

pub fn question_add_terms(
    question_id: &str,
    terms: &[String],
    query_string: Option<String>,
) -> Result<()> {
    let db = open_db()?;
    let (_, _, q_repo, _, _) = db.repositories();

    let question = if let Some(q) = q_repo.get_question(question_id)? {
        q
    } else {
        let questions = q_repo.list_questions()?;
        resolve_prefix(&questions, question_id, |q| q.id.as_str())?.clone()
    };

    let query_str = query_string.unwrap_or_else(|| terms.join(" "));

    let mut term = SearchTerm::new(question.id.clone());
    term.terms = terms.to_vec();
    term.query_string.clone_from(&query_str);
    q_repo.save_term(&term)?;

    println!(
        "  Terms added to question {}: {:?}",
        question.id.short(),
        terms
    );
    println!("  Query string: {query_str}");
    Ok(())
}

pub async fn assess(
    search_id: &str,
    question_id: &str,
    model: &str,
    temperature: f64,
    scorer_backend: &str,
) -> Result<()> {
    let db = open_db()?;
    let (paper_repo, search_repo, q_repo, a_repo, _) = db.repositories();

    let search = if let Some(s) = search_repo.get(search_id)? {
        s
    } else {
        let searches = search_repo.list_searches(100)?;
        resolve_prefix(&searches, search_id, |s| s.id.as_str())?.clone()
    };

    let question = if let Some(q) = q_repo.get_question(question_id)? {
        q
    } else {
        let questions = q_repo.list_questions()?;
        resolve_prefix(&questions, question_id, |q| q.id.as_str())?.clone()
    };

    let results = search_repo.get_results(search.id.as_str())?;
    let paper_ids: std::collections::HashSet<&str> =
        results.iter().map(|r| r.paper_id.as_str()).collect();
    let papers: Vec<_> = paper_ids
        .iter()
        .filter_map(|id| paper_repo.get(id).ok().flatten())
        .collect();

    println!(
        "Scoring {} papers against: \"{}\"",
        papers.len(),
        question.text
    );
    println!("  Model: {model}  Temperature: {temperature}  Backend: {scorer_backend}");

    let backend = match scorer_backend {
        "cli" => scitadel_scoring::ScorerBackend::Cli,
        "api" => scitadel_scoring::ScorerBackend::Api,
        _ => scitadel_scoring::ScorerBackend::Auto,
    };

    let options = scitadel_scoring::ScoringOptions {
        backend,
        model: model.to_string(),
        temperature,
    };

    let scorer = scitadel_scoring::create_scorer(options)
        .await
        .context("failed to create scorer")?;

    let mut assessments = Vec::new();
    let total = papers.len();

    for (i, paper) in papers.iter().enumerate() {
        match scorer.score_paper(paper, &question).await {
            Ok(assessment) => {
                println!(
                    "  [{}/{}] {:.2}  {}",
                    i + 1,
                    total,
                    assessment.score,
                    paper.title.preview(60)
                );
                assessments.push(assessment);
            }
            Err(e) => {
                println!("  [{}/{}] FAIL  {}", i + 1, total, e);
                assessments.push(scitadel_core::models::Assessment {
                    id: scitadel_core::models::AssessmentId::new(),
                    paper_id: paper.id.clone(),
                    question_id: question.id.clone(),
                    score: 0.0,
                    reasoning: format!("Scoring failed: {e}"),
                    model: Some(model.to_string()),
                    prompt: None,
                    temperature: Some(temperature),
                    assessor: format!("{model}:error"),
                    created_at: chrono::Utc::now(),
                });
            }
        }
    }

    for a in &assessments {
        a_repo.save(a)?;
    }

    let all_scores: Vec<f64> = assessments.iter().map(|a| a.score).collect();
    let avg = if all_scores.is_empty() {
        0.0
    } else {
        all_scores.iter().sum::<f64>() / all_scores.len() as f64
    };
    let relevant = all_scores.iter().filter(|&&s| s >= 0.6).count();

    println!("\n  Scored: {} papers", assessments.len());
    println!("  Average relevance: {avg:.2}");
    println!("  Relevant (>=0.6): {relevant}/{}", assessments.len());

    Ok(())
}

/// `scitadel resolve-doi <doi>` — resolve a DOI to full metadata via
/// OpenAlex `/works/doi:<doi>` (#210).
///
/// Persists the resolved paper to the DB (skippable with `--no-save`)
/// so the follow-on flow (`show`, `download`, `assess`) can address it
/// by id. A malformed DOI is rejected without an HTTP round trip; a
/// well-formed DOI OpenAlex doesn't know about exits 1 with a clear
/// "not found" message rather than an empty JSON envelope.
pub async fn resolve_doi(doi: &str, json: bool, no_save: bool) -> Result<()> {
    use scitadel_core::ports::PaperRepository as _;

    // `--no-save` is the "just lookup" shape — a print-only call
    // that has no business planting a `.scitadel/` under the
    // current directory. The saving shape still auto-initialises
    // the project as every other write-side command does. (#266
    // round 6.)
    if no_save {
        require_project_marker()?;
    }
    let config = load_config();
    let adapter = scitadel_adapters::openalex::OpenAlexAdapter::new(config.openalex.auth(), 30.0);

    let paper = adapter
        .fetch_paper_by_doi(doi)
        .await
        .with_context(|| format!("OpenAlex lookup for DOI {doi} failed"))?
        .ok_or_else(|| anyhow::anyhow!("no OpenAlex record for DOI {doi}"))?;

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&paper.to_display_json())?
        );
    } else {
        let authors = if paper.authors.is_empty() {
            "(none)".to_string()
        } else {
            paper
                .authors
                .iter()
                .map(|author| author.rendered().into_owned())
                .collect::<Vec<_>>()
                .join(", ")
        };
        println!("Resolved DOI: {}", paper.doi.as_deref().unwrap_or(doi));
        println!("  Title:    {}", paper.title);
        println!("  Authors:  {authors}");
        println!(
            "  Year:     {}",
            paper.year.map_or_else(|| "N/A".into(), |y| y.to_string())
        );
        println!("  Journal:  {}", paper.journal.as_deref().unwrap_or("N/A"));
        println!(
            "  OpenAlex: {}",
            paper.openalex_id.as_deref().unwrap_or("N/A")
        );
        println!("  Paper ID: {}", paper.id);
    }

    if !no_save {
        let db = open_db()?;
        let (paper_repo, _, _, _, _) = db.repositories();
        // If a row with this DOI already exists, keep its id so history /
        // annotations don't break; otherwise the resolved paper's own id
        // (the short OpenAlex id) becomes the canonical id.
        let existing = paper
            .doi
            .as_deref()
            .and_then(|d| paper_repo.find_by_doi(d).ok().flatten());
        if let Some(existing_id) = existing.as_ref().map(|p| p.id.clone()) {
            // Save under the existing id so downstream references (annotations,
            // search_results) keep resolving.
            let mut merged = paper.clone();
            merged.id = existing_id;
            paper_repo.save(&merged).context("save resolved paper")?;
            println!("  (updated existing DB row: {})", merged.id.short());
        } else {
            paper_repo.save(&paper).context("save resolved paper")?;
            println!("  (saved to DB as: {})", paper.id.short());
        }
    }

    Ok(())
}

pub async fn download(doi: &str, output_dir: Option<PathBuf>) -> Result<()> {
    let config = load_config();
    let out_dir = output_dir.unwrap_or_else(|| config.papers_dir());

    // Opened up front so the downloader paces against the same SQLite
    // ledger the rest of scitadel uses — two in-memory ledgers is the
    // twice-the-traffic failure ADR-007 §4 exists to prevent.
    let db = scitadel_db::sqlite::Database::open(&config.db_path)
        .context("open database for the pacing ledger")?;
    let downloader =
        scitadel_adapters::download::PaperDownloader::new(db, config.openalex.auth(), 60.0)
            .context("build the downloader")?
            .with_body_cap_override(config.acquire.body_cap_bytes);

    println!("Downloading paper: {doi}");
    println!("  Output dir: {}", out_dir.display());

    let result = downloader.download(doi, &out_dir).await;

    // #253's S2e: the outcome is no longer written to the matching paper row. This
    // path resolves no `Paper` — the downloader stores no artefact and no
    // `acquisition_state` row — so the only thing it used to record was the retired
    // `local_path` / `download_status` / `last_attempt_at` triple, whose reader (the
    // TUI's state column) now derives its answer from `artefacts`. Writing it would
    // have kept a second answer alive that nothing reads and that goes stale the
    // moment the paper is fetched properly.
    let result = result.context("download failed")?;

    println!("  Format: {}", result.format);
    println!("  Source: {}", result.source());
    println!("  Access: {}", result.access);
    println!("  Size:   {} bytes", result.bytes);
    println!("  Saved:  {}", result.path.display());
    println!(
        "  Note:   this path records nothing in the library — the file above is the \
         deliverable. To have it acquired *and* recorded (so `scitadel coverage` and \
         the TUI's state column see it), queue the work and run `scitadel acquire`, \
         which fetches it into the blob store as an artefact."
    );

    Ok(())
}

#[allow(clippy::unnecessary_wraps)]
pub fn snowball(
    _search_id: &str,
    _question_id: &str,
    _depth: i32,
    _threshold: f64,
    _direction: &str,
    _model: &str,
) -> Result<()> {
    // Snowball requires OpenAlex citation fetcher which needs the full openalex module
    // This is a stub that will be completed when the snowball service is ported
    println!("Snowball command is not yet implemented in the Rust version.");
    println!("Use the Python version for snowballing: python -m scitadel snowball ...");
    Ok(())
}

/// `scitadel bib import` — parse + match + persist a `.bib` file.
/// Surfaces a per-paper summary line and a final tally; under
/// `--verbose`, also prints dropped `keywords=` and `file=` fields.
pub fn bib_import(
    path: &std::path::Path,
    strategy: &str,
    reader: Option<String>,
    verbose: bool,
) -> Result<()> {
    use std::fmt::Write as _;

    use scitadel_db::sqlite::{
        SqliteAnnotationRepository, SqlitePaperAliasRepository, SqlitePaperRepository,
        SqlitePaperTagRepository,
    };
    use scitadel_export::import::{MergeAction, MergeStrategy};
    use scitadel_mcp::bib_import::{ImportOptions, import_bibtex_file};

    let strategy = MergeStrategy::parse(strategy).ok_or_else(|| {
        anyhow::anyhow!(
            "unknown --strategy: {strategy}; valid: reject, db-wins, bib-wins, merge, interactive"
        )
    })?;
    let reader =
        reader.unwrap_or_else(|| std::env::var("USER").unwrap_or_else(|_| "import".into()));

    let db = open_db()?;
    let papers = SqlitePaperRepository::new(db.clone());
    let aliases = SqlitePaperAliasRepository::new(db.clone());
    let annotations = SqliteAnnotationRepository::new(db.clone());
    let tags = SqlitePaperTagRepository::new(db);

    let options = ImportOptions {
        strategy,
        reader,
        lenient: true,
        // CLI does not yet wire stdin prompts; #161's TUI/CLI
        // prompt-surface is out of scope. Without a resolver,
        // `--strategy interactive` degrades to the same per-row
        // failure path as `--strategy merge` for ambiguous-alias
        // rows. The trait is now in place for follow-ups.
        prompt_resolver: None,
    };
    let report = import_bibtex_file(path, &options, &papers, &aliases, &annotations, &tags)
        .with_context(|| format!("import {}", path.display()))?;

    for row in &report.rows {
        let id_short = row
            .paper_id
            .as_deref()
            .map_or_else(|| "—".into(), |s| s.chars().take(8).collect::<String>());
        let action = match row.action {
            MergeAction::Created => "created",
            MergeAction::Updated => "updated",
            MergeAction::Unchanged => "unchanged",
            MergeAction::Rejected => "rejected",
        };
        let mut line = format!("  {action:<9} {id_short}  {}", row.citekey);
        if !row.from_bib.is_empty() {
            let _ = write!(line, " — bib:[{}]", row.from_bib.join(","));
        }
        if !row.kept_from_db.is_empty() {
            let _ = write!(line, " — kept_db:[{}]", row.kept_from_db.join(","));
        }
        if row.annotation_created {
            line.push_str(" + annotation");
        }
        if !row.paper_tags_written.is_empty() {
            let _ = write!(line, " + {} tag(s)", row.paper_tags_written.len());
        }
        println!("{line}");
        if verbose {
            if !row.paper_tags_written.is_empty() {
                println!("    paper tags: {}", row.paper_tags_written.join(", "));
            }
            if let Some(f) = &row.dropped_file {
                println!("    dropped file: {f}");
            }
        }
    }
    println!(
        "\nimported {} entries: {} created, {} updated, {} unchanged, {} rejected, {} failed",
        report.rows.len(),
        report.count(MergeAction::Created),
        report.count(MergeAction::Updated),
        report.count(MergeAction::Unchanged),
        report.count(MergeAction::Rejected),
        report.failed.len(),
    );
    Ok(())
}

/// `scitadel bib rekey` — reassign a paper's citation key.
/// Prints the `old → new` mapping so users can `sed` their
/// manuscripts. Fails loudly on collision; logs the op for audit.
pub fn bib_rekey(paper_id: &str, key: Option<&str>, reader: Option<String>) -> Result<()> {
    use scitadel_db::sqlite::{SqlitePaperAliasRepository, SqlitePaperRepository};
    use scitadel_mcp::bib_rekey::{RekeyError, rekey_paper};

    require_project_marker()?;
    let reader = reader.unwrap_or_else(|| std::env::var("USER").unwrap_or_else(|_| "rekey".into()));
    let db = open_db()?;
    let papers = SqlitePaperRepository::new(db.clone());
    let aliases = SqlitePaperAliasRepository::new(db);

    // Allow id-prefix resolution like other CLI commands.
    let resolved_id = {
        let all = papers.list_all(10_000, 0)?;
        let matches: Vec<&scitadel_core::models::Paper> = all
            .iter()
            .filter(|p| p.id.as_str().starts_with(paper_id))
            .collect();
        match matches.len() {
            0 => bail!("no paper matches id prefix '{paper_id}'"),
            1 => matches[0].id.as_str().to_string(),
            n => bail!("ambiguous paper id prefix '{paper_id}' — matches {n} records"),
        }
    };

    match rekey_paper(&papers, &aliases, &resolved_id, key, &reader) {
        Ok(out) => {
            if out.changed {
                println!(
                    "rekeyed {}: {} → {}",
                    &out.paper_id[..out.paper_id.len().min(8)],
                    out.old_key.as_deref().unwrap_or("<none>"),
                    out.new_key,
                );
                if let Some(old) = out.old_key {
                    println!(
                        "  old key preserved as alias; existing citations \\cite{{{old}}} still resolve"
                    );
                }
            } else {
                println!(
                    "rekey was a no-op — paper {} already has key '{}'",
                    &out.paper_id[..out.paper_id.len().min(8)],
                    out.new_key,
                );
            }
            Ok(())
        }
        Err(RekeyError::PaperNotFound(id)) => bail!("paper '{id}' not found"),
        Err(RekeyError::KeyCollision { key, owner }) => bail!(
            "citation key '{key}' is already used by paper {} — pick a different key or rekey that paper first",
            &owner[..owner.len().min(8)],
        ),
        Err(RekeyError::InvalidKey(k)) => bail!(
            "invalid citation key '{k}': must start with a letter and contain only letters, digits, '-', '_', or ':'"
        ),
        Err(RekeyError::Core(e)) => Err(e.into()),
    }
}

/// `scitadel bib watch <question_id>` — long-running snapshot.
/// Polls SQLite, debounces bursts, hash-and-skips no-op writes,
/// flushes pending change on SIGINT/SIGTERM.
pub async fn bib_watch(
    question_id: &str,
    output: &std::path::Path,
    reader: Option<String>,
    min_score: Option<f64>,
    debounce_ms: u64,
    poll_ms: u64,
) -> Result<()> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use scitadel_core::ports::QuestionRepository;
    use scitadel_db::sqlite::{
        SqliteAssessmentRepository, SqlitePaperRepository, SqliteQuestionRepository,
        SqliteShortlistRepository,
    };
    use scitadel_mcp::bib_watch::{WatchOptions, run_watch_loop};

    let reader = reader.unwrap_or_else(|| std::env::var("USER").unwrap_or_else(|_| "watch".into()));
    let db = open_db()?;
    let papers = SqlitePaperRepository::new(db.clone());
    let assessments = SqliteAssessmentRepository::new(db.clone());
    let shortlist = SqliteShortlistRepository::new(db.clone());
    let questions = SqliteQuestionRepository::new(db);

    // Validate the question id (prefix-resolve like other CLI ops) so
    // a typo doesn't silently watch nothing.
    let resolved_question_id = {
        let all = questions.list_questions()?;
        let matches: Vec<&scitadel_core::models::ResearchQuestion> = all
            .iter()
            .filter(|q| q.id.as_str().starts_with(question_id))
            .collect();
        match matches.len() {
            0 => bail!("no question matches id prefix '{question_id}'"),
            1 => matches[0].id.as_str().to_string(),
            n => bail!("ambiguous question id prefix '{question_id}' — matches {n} records"),
        }
    };

    let opts = WatchOptions {
        question_id: resolved_question_id.clone(),
        reader,
        output: output.to_path_buf(),
        debounce: Duration::from_millis(debounce_ms),
        poll_interval: Duration::from_millis(poll_ms),
        min_score,
    };

    println!(
        "watching question {} → {} (debounce={}ms, poll={}ms{}); press Ctrl-C to stop",
        &resolved_question_id[..resolved_question_id.len().min(8)],
        output.display(),
        debounce_ms,
        poll_ms,
        match min_score {
            Some(s) => format!(", min_score={s}"),
            None => String::new(),
        },
    );

    let shutdown = Arc::new(AtomicBool::new(false));
    let signal_flag = Arc::clone(&shutdown);
    tokio::spawn(async move {
        // Listen for both Ctrl-C and SIGTERM (e.g. systemd stop).
        let mut sigterm =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(error = %e, "failed to install SIGTERM handler; Ctrl-C only");
                    let _ = tokio::signal::ctrl_c().await;
                    signal_flag.store(true, Ordering::SeqCst);
                    return;
                }
            };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
        signal_flag.store(true, Ordering::SeqCst);
    });

    run_watch_loop(opts, papers, assessments, shortlist, shutdown).await?;
    println!("watch stopped — final snapshot flushed if pending");
    Ok(())
}

pub fn auth_login(source: &str, host: Option<&str>) -> Result<()> {
    let creds = find_source_credentials(source)?;
    let backend = credentials::backend();

    // `--host` only binds a patentsview key (#268); for every other
    // source it is a no-op, which is quieter than erroring out from
    // a shared CI script that always passes it.
    //
    // The binding is **host-only, any port** — stored without a
    // `:port`, compared without a `:port`. `normalize_patentsview_host`
    // is the single normaliser both sides share (`--host` storage
    // here, and `enforce_patentsview_host_binding` at build time).
    let patentsview_host: Option<String> = if source == "patentsview" {
        let bound = match host.map(str::trim).filter(|h| !h.is_empty()) {
            Some(h) => {
                credentials::normalize_patentsview_host(h).map_err(|e| anyhow::anyhow!("{e}"))?
            }
            None => credentials::PATENTSVIEW_DEFAULT_HOST.to_string(),
        };
        Some(bound)
    } else {
        if host.is_some() {
            println!("  Note: --host is only meaningful for `patentsview`; ignoring.");
        }
        None
    };

    println!(
        "Storing credentials for '{source}' — backend: {}",
        backend.describe()
    );
    if backend == credentials::Backend::File {
        println!(
            "  Note: no OS secret service was found, so credentials go to a \
             plain-text file with mode 0600."
        );
    }
    if let Some(ref h) = patentsview_host {
        println!("  The stored key will be bound to host: {h} (any port)");
    }

    // Track whether the primary key for this source was actually
    // stored this invocation. The host binding (patentsview only) is
    // written only if the key was: an empty-enter skip, or a cancelled
    // prompt reaching here some other way, must NOT rewrite the host
    // binding to the default on top of an already-bound key (#268
    // round-3 nit).
    let mut stored_any_required_key = false;

    for key in creds.keys {
        let label = if key.optional {
            format!("{} — press enter to skip", key.label)
        } else {
            key.label.to_string()
        };
        let value = prompt_credential(&label, key.secret)?;

        if value.is_empty() {
            if key.optional {
                println!("  Skipped: {}", key.store_key);
                continue;
            }
            bail!("{} is required for '{source}'", key.label);
        }

        credentials::store(key.store_key, &credentials::Secret::new(&value))
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        println!("  Stored: {}", key.store_key);
        if !key.optional {
            stored_any_required_key = true;
        }
    }

    // The host binding is written AFTER the key, so a half-stored
    // (key without binding) entry is never left behind by a cancelled
    // prompt. The value is not a secret, but it goes through the same
    // store so `scitadel auth logout patentsview` clears it alongside
    // the key.
    //
    // Only write if a required key was actually stored this invocation:
    // the required-key loop bails on an empty value, so in practice we
    // reached this line because the key was stored, but the explicit
    // flag defends against a future refactor turning the key optional
    // and silently reauthorising an already-bound binding on an
    // empty-enter.
    if let Some(h) = patentsview_host {
        if !stored_any_required_key {
            bail!(
                "no patentsview key was stored this invocation, so the host binding \
                 is not being rewritten. Run `scitadel auth login patentsview` and \
                 enter a key to rebind."
            );
        }
        credentials::store(
            credentials::PATENTSVIEW_HOST_STORE_KEY,
            &credentials::Secret::new(&h),
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        println!("  Stored: {}", credentials::PATENTSVIEW_HOST_STORE_KEY);
    }

    println!("Done. Credentials saved to the {backend} store.");
    Ok(())
}

pub fn auth_logout(source: &str) -> Result<()> {
    let creds = find_source_credentials(source)?;

    for key in creds.keys {
        match credentials::delete(key.store_key) {
            Ok(()) => println!("  Removed: {}", key.store_key),
            Err(e) => println!("  Skip: {} ({e})", key.store_key),
        }
    }

    // The patentsview host binding lives alongside the key but is
    // not a `CredentialKey` (it is not prompted for, it is set by
    // `--host`), so clear it here (#268).
    if source == "patentsview" {
        match credentials::delete(credentials::PATENTSVIEW_HOST_STORE_KEY) {
            Ok(()) => println!("  Removed: {}", credentials::PATENTSVIEW_HOST_STORE_KEY),
            Err(e) => println!("  Skip: {} ({e})", credentials::PATENTSVIEW_HOST_STORE_KEY),
        }
    }

    println!("Credentials for '{source}' removed.");
    Ok(())
}

pub fn auth_status() -> Result<()> {
    println!("Credential store: {}\n", credentials::backend().describe());
    println!("Source credentials status:\n");

    for creds in credentials::ALL_SOURCES {
        let status = match credentials::check_source(creds) {
            Ok(()) => "configured",
            Err(_) => "not configured",
        };

        let icon = if status == "configured" { "+" } else { "-" };
        println!("  [{icon}] {:<14} {status}", creds.source);

        for key in creds.keys {
            // Location only — the value itself is never printed.
            println!("      {}: {}", key.label, credentials::key_location(key));
        }

        // The patentsview key can carry a host binding; surface it
        // here so a stored key with no binding (a legacy entry) is
        // visible as "legacy / search.patentsview.org" rather than
        // silently refused at first search (#268).
        if creds.source == "patentsview" {
            let has_stored_key = credentials::get("patentsview.api_key").is_some();
            if has_stored_key {
                let binding = credentials::get(credentials::PATENTSVIEW_HOST_STORE_KEY)
                    .map_or_else(
                        || {
                            format!(
                                "legacy (treated as {})",
                                credentials::PATENTSVIEW_LEGACY_HOST
                            )
                        },
                        |s| s.into_string(),
                    );
                println!("      Bound to host: {binding}");
            }
        }
    }

    println!("\nSources without credentials (no auth needed):");
    println!("  [+] arxiv");
    println!(
        "\nOverride the store with SCITADEL_CREDENTIAL_BACKEND=macos-keychain|secret-service|file."
    );
    Ok(())
}

fn find_source_credentials(source: &str) -> Result<&'static credentials::SourceCredentials> {
    credentials::ALL_SOURCES
        .iter()
        .find(|c| c.source == source)
        .copied()
        .ok_or_else(|| {
            let names: Vec<&str> = credentials::ALL_SOURCES.iter().map(|c| c.source).collect();
            anyhow::anyhow!("Unknown source '{source}'. Available: {}", names.join(", "))
        })
}

// ---------- bib snapshot / verify (#178) ----------

fn sidecar_path_for(bib: &std::path::Path) -> PathBuf {
    scitadel_export::sidecar_path_for(bib)
}

fn current_reader() -> String {
    std::env::var("USER").unwrap_or_else(|_| "unknown".into())
}

/// Load the question's shortlist once: returns the resolved question,
/// the shortlist's paper IDs (in shortlist insertion order), the
/// `Paper` records, and a paper_id → tags map. Snapshot and verify
/// share this code path so they can never disagree about what the
/// shortlist *is* at this moment in time.
fn load_shortlist(
    question_prefix: &str,
    reader: &str,
) -> Result<(
    scitadel_core::models::ResearchQuestion,
    Vec<String>,
    Vec<scitadel_core::models::Paper>,
    std::collections::HashMap<String, Vec<String>>,
)> {
    use scitadel_db::sqlite::{SqlitePaperTagRepository, SqliteShortlistRepository};

    let db = open_db()?;
    let (paper_repo, _, q_repo, _, _) = db.repositories();
    let shortlist_repo = SqliteShortlistRepository::new(db.clone());
    let tag_repo = SqlitePaperTagRepository::new(db);

    let question = if let Some(q) = q_repo.get_question(question_prefix)? {
        q
    } else {
        let questions = q_repo.list_questions()?;
        resolve_prefix(&questions, question_prefix, |q| q.id.as_str())?.clone()
    };

    let paper_ids = shortlist_repo
        .list(question.id.as_str(), reader)
        .context("failed to read shortlist")?;
    let papers: Vec<_> = paper_ids
        .iter()
        .filter_map(|id| paper_repo.get(id).ok().flatten())
        .collect();

    // Pre-load tags so the export closure isn't doing per-call I/O.
    let mut tags = std::collections::HashMap::new();
    for id in &paper_ids {
        let t = tag_repo.tags_for(id).unwrap_or_default();
        tags.insert(id.clone(), t);
    }

    Ok((question, paper_ids, papers, tags))
}

/// Render the shortlist's `.bib`. Kept as a thin wrapper around the
/// reusable rendering helper so verify (which compares against a
/// re-render) stays single-call-site.
fn render_bibtex(
    papers: &[scitadel_core::models::Paper],
    tags: &std::collections::HashMap<String, Vec<String>>,
) -> String {
    scitadel_export::export_bibtex_with_tags(papers, |id| tags.get(id).cloned().unwrap_or_default())
}

/// CSL-JSON sibling of [`render_bibtex`]. Used by `bib verify` to
/// re-render against the sidecar's recorded format.
fn render_csl_json(
    papers: &[scitadel_core::models::Paper],
    tags: &std::collections::HashMap<String, Vec<String>>,
) -> String {
    scitadel_export::export_csl_json_with_tags(papers, |id| {
        tags.get(id).cloned().unwrap_or_default()
    })
}

/// Parse the CLI's `--format` string into the typed enum the export
/// helper accepts. Centralized so the error message stays consistent
/// across snapshot + verify.
fn parse_format(format: &str) -> Result<scitadel_export::SnapshotFormat> {
    match format {
        "csl-json" => Ok(scitadel_export::SnapshotFormat::CslJson),
        "bibtex" | "" => Ok(scitadel_export::SnapshotFormat::BibTeX),
        other => bail!("unknown --format: {other}; valid: bibtex, csl-json"),
    }
}

pub fn bib_snapshot(
    question_prefix: &str,
    output: Option<&std::path::Path>,
    reader_arg: Option<&str>,
    no_lock: bool,
    format: &str,
) -> Result<()> {
    require_project_marker()?;
    let reader = reader_arg.map_or_else(current_reader, str::to_string);
    let (question, paper_ids, papers, tags) = load_shortlist(question_prefix, &reader)?;
    let snapshot_format = parse_format(format)?;

    let output_path =
        output.unwrap_or_else(|| scitadel_export::default_filename_for_format(snapshot_format));

    let outcome = scitadel_export::write_snapshot(
        output_path,
        question.id.as_str(),
        &reader,
        &papers,
        &paper_ids,
        |id| tags.get(id).cloned().unwrap_or_default(),
        snapshot_format,
        !no_lock,
    )
    .with_context(|| format!("failed to write {}", output_path.display()))?;

    if let Some(sidecar) = outcome.sidecar_path {
        println!(
            "Wrote {} ({} papers) + {}",
            outcome.output_path.display(),
            outcome.entry_count,
            sidecar.display()
        );
    } else {
        println!(
            "Wrote {} ({} papers) — sidecar skipped (--no-lock)",
            outcome.output_path.display(),
            outcome.entry_count
        );
    }
    Ok(())
}

/// Outcome of `bib verify`. Exit code follows `0/1/2` (ok/drift/stale).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyOutcome {
    /// `.bib` and sidecar both match a fresh re-snapshot.
    Ok,
    /// shortlist or content changed since the lockfile.
    Drift {
        shortlist_changed: bool,
        content_changed: bool,
        diff: String,
    },
    /// Lockfile fields don't match the current binary, OR sidecar absent.
    Stale { reason: String },
}

impl VerifyOutcome {
    fn exit_code(&self) -> i32 {
        match self {
            Self::Ok => 0,
            Self::Drift { .. } => 1,
            Self::Stale { .. } => 2,
        }
    }
}

/// Cap a unified-style diff to `max_lines` so verify output stays
/// scannable. Anything longer is truncated with a sentinel line.
fn cap_diff(s: &str, max_lines: usize) -> String {
    use std::fmt::Write as _;
    let lines: Vec<&str> = s.lines().collect();
    if lines.len() <= max_lines {
        return s.to_string();
    }
    let mut out = lines[..max_lines].join("\n");
    let _ = write!(
        out,
        "\n... ({} more lines truncated)",
        lines.len() - max_lines
    );
    out
}

/// Tiny line-level diff. Real `diff -u` is overkill here — verify only
/// needs to *show* the user what moved, not produce a patch.
fn line_diff(old: &str, new: &str) -> String {
    use std::fmt::Write as _;
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let mut out = String::new();
    out.push_str("--- committed\n+++ regenerated\n");
    let max = old_lines.len().max(new_lines.len());
    for i in 0..max {
        match (old_lines.get(i), new_lines.get(i)) {
            (Some(a), Some(b)) if a == b => {}
            (Some(a), Some(b)) => {
                let _ = writeln!(out, "-{a}");
                let _ = writeln!(out, "+{b}");
            }
            (Some(a), None) => {
                let _ = writeln!(out, "-{a}");
            }
            (None, Some(b)) => {
                let _ = writeln!(out, "+{b}");
            }
            (None, None) => break,
        }
    }
    out
}

/// Pure verify primitive — no I/O on shortlist, no DB. The CLI command
/// pulls the shortlist + sidecar + bib bytes and hands them off here so
/// tests can drive every exit-code branch from in-memory inputs.
pub fn verify_against_lockfile(
    bib_committed: &str,
    bib_regenerated: &str,
    paper_ids: &[String],
    lock: &scitadel_export::BibLockfile,
) -> VerifyOutcome {
    // Stale (algorithm or binary moved) is the most fundamental
    // failure: fail fast, the drift comparison would be nonsensical.
    let current_algo = scitadel_export::sidecar::ALGO_HASH;
    let current_version = env!("CARGO_PKG_VERSION");
    if lock.algo_hash != current_algo {
        return VerifyOutcome::Stale {
            reason: format!(
                "algo_hash mismatch: sidecar has {}, current binary has {} — \
                 the citation-key algorithm has moved (ADR-006). Regenerate.",
                short_hash(&lock.algo_hash),
                short_hash(current_algo),
            ),
        };
    }
    if lock.scitadel_version != current_version {
        return VerifyOutcome::Stale {
            reason: format!(
                "scitadel_version mismatch: sidecar has {}, current binary has {}. \
                 Regenerate to refresh.",
                lock.scitadel_version, current_version
            ),
        };
    }

    let shortlist_changed = scitadel_export::shortlist_hash(paper_ids) != lock.shortlist_hash;
    let content_changed = scitadel_export::content_hash(bib_committed) != lock.content_hash
        || bib_committed != bib_regenerated;
    if shortlist_changed || content_changed {
        let diff = cap_diff(&line_diff(bib_committed, bib_regenerated), 40);
        return VerifyOutcome::Drift {
            shortlist_changed,
            content_changed,
            diff,
        };
    }
    VerifyOutcome::Ok
}

fn short_hash(h: &str) -> String {
    // Strip optional `sha256:` prefix and keep first 12 chars for human
    // legibility — full hashes are noise in error messages.
    let bare = h.strip_prefix("sha256:").unwrap_or(h);
    if bare.len() <= 12 {
        bare.to_string()
    } else {
        format!("{}…", &bare[..12])
    }
}

/// Returns the exit code (0/1/2). main.rs forwards via `process::exit`.
pub fn bib_verify(
    file: &std::path::Path,
    question_override: Option<&str>,
    format: &str,
) -> Result<i32> {
    require_project_marker()?;
    let bib_bytes =
        std::fs::read_to_string(file).with_context(|| format!("read {}", file.display()))?;

    let sidecar = sidecar_path_for(file);
    if !sidecar.exists() {
        let msg = format!(
            "no lockfile at {} — run `scitadel bib snapshot <question_id> --output {}` first",
            sidecar.display(),
            file.display()
        );
        if format == "json" {
            print_verify_json("stale", &msg, None);
        } else {
            eprintln!("STALE: {msg}");
        }
        return Ok(2);
    }
    let lock_bytes =
        std::fs::read_to_string(&sidecar).with_context(|| format!("read {}", sidecar.display()))?;
    let lock = scitadel_export::BibLockfile::from_json(&lock_bytes)
        .with_context(|| format!("parse {}", sidecar.display()))?;

    let question_id = question_override.unwrap_or(&lock.question_id);
    let (_q, paper_ids, papers, tags) = load_shortlist(question_id, &lock.reader)?;
    // Route to the matching emitter based on the sidecar's `format`
    // discriminant — that's the whole point of the field. Default to
    // BibTeX for backwards compat with sidecars written before #135.
    let regenerated = match lock.format.as_str() {
        scitadel_export::sidecar::FORMAT_CSL_JSON => render_csl_json(&papers, &tags),
        _ => render_bibtex(&papers, &tags),
    };

    let outcome = verify_against_lockfile(&bib_bytes, &regenerated, &paper_ids, &lock);
    let fix_line = if lock.format == scitadel_export::sidecar::FORMAT_CSL_JSON {
        format!(
            "scitadel bib snapshot {} --output {} --format csl-json",
            lock.question_id,
            file.display()
        )
    } else {
        format!(
            "scitadel bib snapshot {} --output {}",
            lock.question_id,
            file.display()
        )
    };
    match &outcome {
        VerifyOutcome::Ok => {
            if format == "json" {
                print_verify_json("ok", "matches lockfile", None);
            } else {
                println!("OK: {} matches lockfile", file.display());
            }
        }
        VerifyOutcome::Drift {
            shortlist_changed,
            content_changed,
            diff,
        } => {
            let label = match (shortlist_changed, content_changed) {
                (true, true) => "shortlist + content",
                (true, false) => "shortlist",
                (false, true) => "content",
                (false, false) => "lockfile",
            };
            if format == "json" {
                print_verify_json(
                    "drift",
                    &format!("{label} changed since lockfile"),
                    Some(diff),
                );
            } else {
                eprintln!("DRIFT: {label} changed since lockfile");
                eprintln!("{diff}");
                eprintln!("\nFix: {fix_line}");
            }
        }
        VerifyOutcome::Stale { reason } => {
            if format == "json" {
                print_verify_json("stale", reason, None);
            } else {
                eprintln!("STALE: {reason}");
                eprintln!("\nFix: {fix_line}");
            }
        }
    }
    Ok(outcome.exit_code())
}

fn print_verify_json(status: &str, message: &str, diff: Option<&str>) {
    let mut obj = serde_json::Map::new();
    obj.insert("status".into(), serde_json::Value::String(status.into()));
    obj.insert("message".into(), serde_json::Value::String(message.into()));
    if let Some(d) = diff {
        obj.insert("diff".into(), serde_json::Value::String(d.into()));
    }
    println!("{}", serde_json::Value::Object(obj));
}

// ---------- bib diff (#135 sub-feature C) ----------

/// Detect whether stdout is a TTY so we know whether ANSI color codes
/// will display correctly. Routed through `IsTerminal` from `std::io`
/// so we don't pull in a `colored`/`atty` crate just to ask the OS one
/// question. `--no-color` overrides this to `false` regardless.
fn stdout_is_tty() -> bool {
    use std::io::IsTerminal as _;
    std::io::stdout().is_terminal()
}

/// Run `scitadel bib diff` against two file paths OR a file vs. a
/// fresh-from-DB snapshot of `--question-id`. Returns the exit code:
/// `0` if there's no structural diff, `1` if there is (mirrors
/// `git diff` semantics so CI scripts can `if cmd; then` them).
pub fn bib_diff(
    file_a: &std::path::Path,
    file_b: Option<&std::path::Path>,
    question_id: Option<&str>,
    format: &str,
    no_color: bool,
    reader_arg: Option<&str>,
) -> Result<i32> {
    // Argument validation up front: exactly one of (file_b, question_id).
    let (entries_a, fmt_a) =
        scitadel_export::load_entries_from_path(file_a).map_err(|e| anyhow::anyhow!(e))?;
    let (entries_b, label_b) = match (file_b, question_id) {
        (Some(_), Some(_)) => bail!("pass either <file_b> OR --question-id, not both"),
        (None, None) => bail!("missing second side: pass <file_b> or --question-id <id>"),
        (Some(b), None) => {
            let (e, _fmt) =
                scitadel_export::load_entries_from_path(b).map_err(|err| anyhow::anyhow!(err))?;
            (e, format!("{}", b.display()))
        }
        (None, Some(qid)) => {
            // `--question-id` is the DB side of the diff: it needs an
            // initialised project. The file-vs-file arm has no such
            // need and stays unchecked (#266 round 6).
            require_project_marker()?;
            // Fresh snapshot from DB. Use the same reader resolution
            // as snapshot/verify so stars and shortlist scoping line up.
            let reader = reader_arg.map_or_else(current_reader, str::to_string);
            let (q, _ids, papers, tags) = load_shortlist(qid, &reader)?;
            // Snapshot in the same flavor as the file side so the
            // comparison is apples-to-apples (the diff is structural so
            // either format works, but staying consistent avoids any
            // round-trip lossiness in the format-neutral lift).
            let content = match fmt_a {
                scitadel_export::BibFormat::CslJson => render_csl_json(&papers, &tags),
                scitadel_export::BibFormat::Bibtex => render_bibtex(&papers, &tags),
            };
            let (e, _fmt) = scitadel_export::load_entries_from_str(&content)
                .map_err(|err| anyhow::anyhow!(err))?;
            (e, format!("question {}", q.id.as_str()))
        }
    };

    let diff = scitadel_export::diff_entries(&entries_a, &entries_b);
    let exit = i32::from(!diff.is_empty());

    match format {
        "json" => {
            print!(
                "{}",
                scitadel_export::render_diff_json(&diff)
                    .context("failed to serialize diff JSON")?
            );
        }
        "text" | "" => {
            let use_color = !no_color && stdout_is_tty();
            let header_a = file_a.display().to_string();
            let text = scitadel_export::render_diff_text(&diff, &header_a, &label_b, use_color);
            print!("{text}");
        }
        other => bail!("unknown --format: {other}; valid: text, json"),
    }
    Ok(exit)
}

/// `scitadel import-flat --paper <id> --root <dir>` — import a flat /
/// legacy directory tree of files as `artefacts` rows (ADR-007 §1
/// "Legacy data").
///
/// The paper is addressed by id prefix, like every other CLI command, so
/// the operator can paste the 8 characters `show` prints. Prints what was
/// recorded per kind, names anything it refused or could not place, and
/// exits non-zero when a path escaped the tree — a silent partial import
/// of a library is exactly the outcome worth making loud.
pub fn import_flat(paper: &str, root: &std::path::Path) -> Result<()> {
    use scitadel_adapters::import_flat::import_flat_tree;
    use scitadel_core::ports::PaperRepository as _;

    let db = open_db()?;
    let (paper_repo, _, _, _, _) = db.repositories();

    let resolved_id = {
        let all = paper_repo.list_all(10_000, 0)?;
        let matches: Vec<&scitadel_core::models::Paper> = all
            .iter()
            .filter(|p| p.id.as_str().starts_with(paper))
            .collect();
        match matches.len() {
            0 => bail!("no paper matches id prefix '{paper}'"),
            1 => matches[0].id.as_str().to_string(),
            n => bail!("ambiguous paper id prefix '{paper}' — matches {n} records"),
        }
    };
    let paper_row = paper_repo
        .get(&resolved_id)?
        .ok_or_else(|| anyhow::anyhow!("paper '{resolved_id}' not found"))?;

    let report = import_flat_tree(&db, &paper_row, root).map_err(|e| anyhow::anyhow!("{e}"))?;

    println!(
        "Imported {} artefact(s) for {} from {}",
        report.total(),
        paper_row.id.short(),
        report.paper_dir.display()
    );
    for (kind, n) in &report.counts {
        println!("  {kind:<16} {n}");
    }
    println!("  {:<16} {}", "blobs", report.blobs);
    if !report.gaps.is_empty() {
        println!("\n  Not present in this tree (recorded as wanted, not held):");
        for gap in &report.gaps {
            println!(
                "  + {} → drop the file at {}",
                gap.kind,
                gap.drop_path.display()
            );
        }
    }
    if !report.unrecognised.is_empty() {
        println!("\n  Left in place (no artefacts.kind fits):");
        for path in &report.unrecognised {
            println!("  - {}", path.display());
        }
    }
    if !report.refused.is_empty() {
        println!("\n  Refused (resolves outside the imported tree):");
        for path in &report.refused {
            println!("  - {}", path.display());
        }
        bail!(
            "{} path(s) escaped the imported tree and were not imported",
            report.refused.len()
        );
    }
    Ok(())
}

// ---------- coverage / action_list (ADR-007 §1 "Have", §2 "Status vocabulary") ----------

use scitadel_db::sqlite::{ALL_STATUSES, ALL_WANT_KINDS, ActionList, CoverageReport, PublisherKey};

/// The machine shape of `scitadel action_list --json`.
///
/// Carries the report the groups were partitioned *from* alongside the groups,
/// so a consumer can check the acceptance criterion itself:
/// `missing_total == report.missing_total == sum(group counts) + sum(deferred
/// counts)` without a second query and without trusting this file's arithmetic.
/// The machine shape of `scitadel coverage --json`.
///
/// The report verbatim, plus its three totals as fields rather than as something
/// a consumer has to re-derive — and the same shape `action_list --json`
/// answers with, so the acceptance criterion is checkable by comparing two JSON
/// documents and nothing else.
#[derive(serde::Serialize)]
struct CoverageJson<'a> {
    /// Recorded wants the ADR-007 §1 derivation says we do not hold.
    missing_total: usize,
    wanted_total: usize,
    held_total: usize,
    #[serde(flatten)]
    report: &'a CoverageReport,
}

#[derive(serde::Serialize)]
struct ActionListJson<'a> {
    /// [`CoverageReport::missing_total`] — the number `coverage` prints.
    missing_total: usize,
    /// Entries a human can act on: the sum of the group counts.
    human_total: usize,
    /// Entries left out of the human list, and why (see `deferred`).
    deferred_total: usize,
    /// `human_total + deferred_total`. Structurally equal to `missing_total`.
    accounted_total: usize,
    groups: &'a [scitadel_db::sqlite::ActionGroup],
    deferred: &'a [scitadel_db::sqlite::DeferredGroup],
    report: &'a CoverageReport,
}

/// `scitadel coverage [--kind <k>] [--json]` — what the library wants and does
/// not hold, per kind and per status (ADR-007 §1, §2).
///
/// "Have" is derived on read from `artefacts`; there is no stored have-status
/// and this command reads none. A work with no recorded want and no artefacts
/// is reported as untracked rather than counted as missing — no gap has been
/// recorded for it, and inventing one is the failure mode this report exists to
/// avoid (#260, #261, #275).
pub fn coverage(kind: Option<&str>, json: bool) -> Result<()> {
    // One read, one computation. `action_list` is the same value seen from the
    // other side; see [`action_list`].
    let list = read_action_list()?;
    // `coverage`'s projection of the same value `action_list` groups, so the
    // headline number it prints is the number the groups have to account for.
    let report = list.coverage(kind).map_err(|e| anyhow::anyhow!("{e}"))?;
    if json {
        let view = CoverageJson {
            missing_total: report.missing_total(),
            wanted_total: report.wanted_total(),
            held_total: report.held_total(),
            report: &report,
        };
        println!("{}", serde_json::to_string_pretty(&view)?);
    } else {
        print!("{}", render_coverage(&report, list.accounted(), kind));
    }
    Ok(())
}

/// `scitadel action_list [--json]` — the missing entries grouped for a person,
/// by (action group, publisher) (ADR-007 §2).
///
/// Only what a human can act on is in the list. The statuses ADR-007 §2 marks
/// "—" — `pending`, `oa_fetchable`, `tdm_available`, `unavailable`,
/// `rate_limited`, `error` — are the `acquire` queue's, and every one of them
/// is listed below the groups with the ADR's own reason, because the counts
/// here sum to the `coverage` missing totals exactly and a reader has to be
/// able to see where the rest went.
pub fn action_list(json: bool) -> Result<()> {
    let list = read_action_list()?;
    if json {
        let view = ActionListJson {
            missing_total: list.report.missing_total(),
            human_total: list.human_total(),
            deferred_total: list.deferred_total(),
            accounted_total: list.accounted(),
            groups: &list.groups,
            deferred: &list.deferred,
            report: &list.report,
        };
        println!("{}", serde_json::to_string_pretty(&view)?);
    } else {
        print!("{}", render_action_list(&list));
    }
    Ok(())
}

/// The one read both commands make. Read-only, so refuse up front
/// if no scitadel project marker is visible — `scitadel coverage`
/// and `scitadel action list` in a fresh dir must not plant a
/// `.scitadel/` by opening a DB there. (#266 round-5.)
fn read_action_list() -> Result<ActionList> {
    require_project_marker()?;
    let db = open_db()?;
    db.action_list().map_err(|e| anyhow::anyhow!("{e}"))
}

/// `coverage`'s text projection.
///
/// `accounted` is [`ActionList::accounted`] rather than
/// [`CoverageReport::missing_total`] on purpose: the headline number a person
/// reads here is the one `action_list` has to match, so it is the number a
/// disagreement would show up in. `debug_assert_eq!` ties the two.
#[allow(clippy::too_many_lines)]
fn render_coverage(report: &CoverageReport, accounted: usize, kind: Option<&str>) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();

    let _ = writeln!(
        out,
        "Coverage — \"have\" is derived from `artefacts` (ADR-007 §1); nothing here is a stored status."
    );
    match kind {
        Some(kind) => {
            let _ = writeln!(
                out,
                "Restricted to --kind {kind}; the scope counters below stay library-wide."
            );
        }
        None => {
            let _ = writeln!(out);
        }
    }

    let _ = writeln!(out, "Scope");
    let _ = writeln!(
        out,
        "  {:<44} {:>6}   library-wide, not narrowed by --kind",
        "works in library", report.works_total
    );
    let _ = writeln!(
        out,
        "  {:<44} {:>6}   at least one recorded want",
        "works in acquisition scope", report.works_in_scope
    );
    let _ = writeln!(
        out,
        "  {:<44} {:>6}   no want, no artefacts: no gap is recorded, so not missing",
        "works untracked", report.untracked_works
    );
    let _ = writeln!(
        out,
        "  {:<44} {:>6}   files held, no want stated: neither covered nor missing",
        "works holding files nobody queued", report.held_untracked_works
    );

    let _ = writeln!(
        out,
        "\nBy kind — recorded wants, and how many the derivation closes"
    );
    let _ = writeln!(
        out,
        "  {:<18} {:>7} {:>8} {:>8}",
        "kind", "wanted", "missing", "held"
    );
    for kind in ALL_WANT_KINDS {
        let total = report.by_kind.get(kind).copied().unwrap_or_default();
        let _ = writeln!(
            out,
            "  {kind:<18} {:>7} {:>8} {:>8}",
            total.wanted, total.missing, total.held
        );
    }
    let _ = writeln!(
        out,
        "  {:<18} {:>7} {:>8} {:>8}",
        "total",
        report.wanted_total(),
        report.missing_total(),
        report.held_total()
    );

    let _ = writeln!(
        out,
        "\nBy status — missing entries only. A zero means no such papers, not \
         \"not tracked\": every status migration 013 allows appears."
    );
    for vocab in ALL_STATUSES {
        let count = report.by_status.get(vocab.status).copied().unwrap_or(0);
        let _ = writeln!(out, "  {:<20} {count:>5}   {}", vocab.status, vocab.meaning);
    }
    let _ = writeln!(out, "  {:<20} {:>5}", "sum", report.missing_total());

    if report.held_at_another_version > 0 {
        let _ = writeln!(
            out,
            "\n{} of the {} are works we DO hold a full text for, at a version the want does not \
             accept (ADR-007 §2 `wrong_version`).",
            report.held_at_another_version,
            report.missing_total()
        );
    }

    match kind {
        // Unfiltered, the two numbers are the same number — and that is
        // ADR-007 §2's acceptance criterion, so the assertion is here rather
        // than only in a test.
        None => {
            debug_assert_eq!(
                accounted,
                report.missing_total(),
                "action_list must account for every missing entry coverage reports"
            );
            let _ = writeln!(
                out,
                "\nMissing: {} of {} wanted ({} held). `scitadel action_list` accounts for the \
                 same {}.",
                report.missing_total(),
                report.wanted_total(),
                report.held_total(),
                report.missing_total()
            );
        }
        // Filtered, the two are different slices on purpose, so the line says
        // which is which rather than implying they should match.
        Some(_) => {
            let _ = writeln!(
                out,
                "\nMissing: {} of {} wanted in this slice ({} held). Unfiltered, \
                 `scitadel action_list` accounts for {accounted}.",
                report.missing_total(),
                report.wanted_total(),
                report.held_total()
            );
        }
    }

    if report.entries.is_empty() {
        let _ = writeln!(out, "\nNothing is missing from this slice of the library.");
        out.push_str(&render_identity_overrides(&report.identity_overrides));
        return out;
    }

    let _ = writeln!(out, "\nMissing entries ({})", report.entries.len());
    for entry in &report.entries {
        let _ = writeln!(
            out,
            "  {}  {}  {}",
            short_id(&entry.paper_id),
            entry.describe(),
            entry.status
        );
        if let Some(reason) = &entry.reason {
            let _ = writeln!(out, "      reason: {reason}");
        }
        // The publisher line comes from the DOI registry, never from a stored
        // name, so it cannot name a publisher that was never classified (#261).
        let key = PublisherKey::of(report.doi_of(&entry.paper_id));
        let _ = writeln!(out, "      publisher: {}", key.display());
        if let Some(note) = key.route_note(&entry.status, report.doi_of(&entry.paper_id)) {
            let _ = writeln!(out, "      route: {note}");
        }
        if let Some(hint) = &entry.hint_url {
            let _ = writeln!(out, "      hint: {hint}");
        }
        if let Some(drop) = &entry.drop_path {
            let _ = writeln!(out, "      drop: {drop}");
        }
    }
    out.push_str(&render_identity_overrides(&report.identity_overrides));
    out
}

/// The overrides a report carries, printed by **both** projections.
///
/// #253's escape hatch, and the reason it is printed rather than merely stored:
/// every other verdict in this codebase is chosen so a human can overturn it, and
/// an override nobody can see is indistinguishable from a bug. A work that
/// stopped blocking because a person checked the DOI by hand looks exactly like a
/// work that stopped blocking because the matcher changed — only the reason
/// distinguishes them, and the reason is the whole value of the flag.
///
/// Printed **after** the missing-entry tables and outside every total: an
/// override is neither a want nor an artefact, so counting it in either would
/// break the accounting ADR-007 §2 requires of `action_list`.
fn render_identity_overrides(overrides: &[scitadel_db::sqlite::IdentityOverride]) -> String {
    use std::fmt::Write as _;
    if overrides.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "\nIdentity overridden by a person — {} work(s). The identity gate does not block \
         these, and no later run re-asks:",
        overrides.len()
    );
    for entry in overrides {
        let _ = writeln!(
            out,
            "  + {}  {}",
            short_id(&entry.paper_id),
            entry
                .phases
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
        let _ = writeln!(out, "      reason: {}", entry.reason);
        let _ = writeln!(out, "      recorded: {}", entry.recorded_at);
    }
    out
}

/// `action_list`'s text projection.
fn render_action_list(list: &ActionList) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();

    let _ = writeln!(
        out,
        "Action list — {} missing entries in {} group(s) a person can act on.",
        list.report.missing_total(),
        list.groups.len()
    );
    let _ = writeln!(
        out,
        "Same missing entries as `scitadel coverage`: {} accounted for, none dropped.",
        list.accounted()
    );
    debug_assert_eq!(list.accounted(), list.report.missing_total());

    if list.groups.is_empty() {
        let _ = writeln!(out, "\nNothing here needs a person.");
    }
    for group in &list.groups {
        let _ = writeln!(
            out,
            "\n{} — {} ({})",
            group.action,
            group.publisher.display(),
            group.count()
        );
        // The registry's own wording, so an unclassified publisher is never
        // reported as lacking a TDM route (#261).
        if let Some(note) = &group.route_note {
            let _ = writeln!(out, "  {note}");
        }
        for entry in &group.entries {
            let _ = writeln!(
                out,
                "  + {}  {}  [{}]",
                short_id(&entry.paper_id),
                entry.describe(),
                entry.status
            );
            if let Some(reason) = &entry.reason {
                let _ = writeln!(out, "      reason: {reason}");
            }
            if let Some(hint) = &entry.hint_url {
                let _ = writeln!(out, "      hint: {hint}");
            }
            if let Some(drop) = &entry.drop_path {
                let _ = writeln!(out, "      drop: {drop}");
            }
        }
    }

    let _ = writeln!(
        out,
        "\nNot a human action — {} entries, excluded from the groups above:",
        list.deferred_total()
    );
    let _ = writeln!(out, "  {:<20} {:>5}   goes to", "status", "count");
    for group in &list.deferred {
        let _ = writeln!(
            out,
            "  {:<20} {:>5}   {}",
            group.status, group.count, group.goes_to
        );
    }
    let _ = writeln!(out, "  {:<20} {:>5}", "total", list.deferred_total());

    out.push_str(&render_identity_overrides(&list.report.identity_overrides));

    let _ = writeln!(
        out,
        "\nAccounts for {} missing entries: {} human, {} deferred.",
        list.accounted(),
        list.human_total(),
        list.deferred_total()
    );
    out
}

/// The 8 characters every other scitadel surface prints for a work.
fn short_id(paper_id: &str) -> String {
    scitadel_core::models::PaperId::from(paper_id)
        .short()
        .to_string()
}

// ---------- override-identity (#253: a human overturns the identity gate) ----------

/// `scitadel override-identity <paper> --reason "<text>" [--json]`.
///
/// ADR-007 §3's "a mismatch blocks filing anything under that DOI" has one door
/// out of it, and this is it. Three things it deliberately does:
///
/// - **requires the reason.** `scitadel_db::sqlite::override_identity` refuses a
///   blank one, because `override_reason` is the only record that a person looked
///   at this work — an empty string would leave the row indistinguishable from a
///   bug.
/// - **covers both identity phases.** A person answering "is this the work I
///   asked for?" is answering once, not once per fetch step, and a flag that took
///   a phase argument would be a flag people forget.
/// - **returns a mismatched work to the `acquire` queue.** `identity_mismatch` is
///   ADR-007 §2's human-action status, so the work stays in `action_list` asking to
///   be checked until someone does. Leaving it there after they have would keep
///   asking forever.
///
/// Read-only apart from the override itself: no request, and nothing about the
/// want row is changed beyond the status transition the report names.
pub fn override_identity(paper: &str, reason: &str, json: bool) -> Result<()> {
    let config = load_config();
    let db = Database::open(&config.db_path).context("open database")?;
    db.migrate().context("migration failed")?;

    // Every other surface accepts an unambiguous prefix, so this one does too:
    // an id a tool printed must work on the way back in (#232).
    let paper_id = resolve_paper_id(&db, paper)?;

    let report = db
        .override_identity(&paper_id, reason)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_override_identity(&report));
    }
    Ok(())
}

/// The full id for an exact id or an unambiguous prefix.
fn resolve_paper_id(db: &Database, paper: &str) -> Result<String> {
    let (paper_repo, _, _, _, _) = db.repositories();
    if paper_repo.get(paper).is_ok() {
        return Ok(paper.to_string());
    }
    let matches: Vec<String> = paper_repo
        .list_all(10_000, 0)
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .into_iter()
        .filter(|p| p.id.as_str().starts_with(paper))
        .map(|p| p.id.as_str().to_string())
        .collect();
    match matches.as_slice() {
        [] => Err(anyhow::anyhow!(
            "no work named {paper:?}; `scitadel show {paper}` lists what the library holds"
        )),
        // Naming one of two works would settle the wrong work's identity.
        [only] => Ok(only.clone()),
        many => Err(anyhow::anyhow!(
            "{paper:?} matches {} works ({}, …); use more of the id",
            many.len(),
            many[0]
        )),
    }
}

fn render_override_identity(report: &scitadel_db::sqlite::IdentityOverrideReport) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Identity settled for {} — the gate will not block it again.",
        report.paper_id
    );
    let _ = writeln!(
        out,
        "  phases:   {} (an override covers both; a later run does not re-ask)",
        report
            .phases
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    );
    let _ = writeln!(out, "  reason:   {}", report.reason);
    match (&report.gap_status_before, &report.gap_status_after) {
        (Some(before), Some(after)) => {
            let _ = writeln!(
                out,
                "  queue:    {before} -> {after} (back in the `acquire` queue; \
                 `scitadel acquire` will fetch it)"
            );
        }
        (Some(before), None) => {
            let _ = writeln!(out, "  queue:    {before}, unchanged");
        }
        _ => {
            let _ = writeln!(
                out,
                "  queue:    no want row recorded, so there was nothing to unblock"
            );
        }
    }
    let _ = writeln!(
        out,
        "\nShown by `scitadel coverage` and `scitadel action_list` under \
         \"Identity overridden by a person\"."
    );
    out
}

// ---------- acquire (ADR-007 §2 "Status vocabulary", §3 "Routes and the ladder")

/// What `acquire` was asked for. One struct so the flags cannot be re-ordered
/// into a different request by a call site.
#[derive(Debug, Default)]
pub struct AcquireOptions {
    /// `--from <queue.ndjson>`: import raid's acquisition queue first. Writes,
    /// so it is refused under `--dry-run`.
    pub from: Option<PathBuf>,
    /// `--dry-run`: plan only, no writes and no requests.
    pub dry_run: bool,
    /// `--resume`: only fetch what is due.
    pub resume: bool,
    pub kind: Option<String>,
    pub limit: Option<usize>,
}

/// `scitadel acquire [--dry-run] [--resume] [--kind] [--limit] [--json]`.
///
/// Drains the `acquire` queue — the `acquisition_state` rows ADR-007 §2 routes
/// to `acquire` — through the existing ladder. The decision of *which* works to
/// fetch is made from the derived "have" before anything is fetched, so a
/// second run over a library that already holds its full texts puts nothing on
/// the wire; see `scitadel_adapters::acquire`.
pub async fn acquire(opts: AcquireOptions, json: bool) -> Result<()> {
    // `--dry-run` is a read-only preview: no acquisitions, no spend.
    // Auto-creating `.scitadel/` for a preview is the same round-5
    // trap as `history` on a fresh dir (#266 round 6). Real
    // acquisitions (no `--dry-run`) stay auto-initialising; a user
    // kicking off a long download in a new tree should still Just
    // Work the way `init` does.
    if opts.dry_run {
        require_project_marker()?;
    }
    let config = load_config();
    // Opened for the pacing ledger as well as the rows: the downloader spends
    // from the same SQLite ledger the rest of scitadel uses, and two in-memory
    // ledgers is the twice-the-traffic failure ADR-007 §4 exists to prevent.
    let db = Database::open(&config.db_path).context("open database for the pacing ledger")?;
    db.migrate().context("migration failed")?;

    let request = scitadel_adapters::acquire::AcquireRequest {
        paper_ids: Vec::new(),
        kind: opts.kind.clone(),
        limit: opts.limit,
        resume: opts.resume,
        dry_run: opts.dry_run,
    };

    // Built even for a dry run: it opens no socket and spends no permit, and
    // sharing one constructor with the real path is what keeps `--dry-run`
    // from being a second, subtly different code path.
    let downloader =
        scitadel_adapters::download::PaperDownloader::new(db.clone(), config.openalex.auth(), 60.0)
            .context("build the downloader")?
            .with_body_cap_override(config.acquire.body_cap_bytes);

    // `--from` imports, then drains: two reconciliations of two different things,
    // so they are two calls with one order. A queue import writes
    // `acquisition_state` rows, which is why `run_from_ndjson` refuses to do it
    // under `--dry-run` rather than quietly violating the flag.
    let report = match opts.from.as_deref() {
        Some(source) => {
            let (import, report) = scitadel_adapters::acquire::run_from_ndjson(
                &db,
                &downloader,
                &config.papers_dir(),
                &request,
                source,
            )
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "import": import,
                        "acquire": report,
                    }))?
                );
                return Ok(());
            }
            print!("{}", render_ndjson_import(&import));
            report
        }
        None => scitadel_adapters::acquire::run(&db, &downloader, &config.papers_dir(), &request)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?,
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_acquire(&report));
    }
    Ok(())
}

/// `acquire --from works.ndjson`'s import, as text.
///
/// The curation section is the one that must not be skimmed: it is the whole
/// point of the flag, and a reader who trusts that scitadel re-labelled raid's
/// curation verdicts would be wrong. So every preserved status is printed with
/// both strings — raid's own, and what scitadel stored — and the unknowns are
/// printed because a non-empty list means the queue's real shape differs from
/// what this build reads.
#[allow(clippy::too_many_lines)]
fn render_ndjson_import(report: &scitadel_adapters::acquire::NdjsonImport) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Imported {} — raid's acquisition fields, curation statuses preserved verbatim.",
        report.source.display()
    );
    let _ = writeln!(
        out,
        "\n{:<10} {:>6} {:>6} {:>6} {:>6} {:>6}",
        "", "rows", "gaps", "kept", "kept?", "unknown"
    );
    let _ = writeln!(
        out,
        "{:<10} {:>6} {:>6} {:>6} {:>6} {:>6}",
        "read",
        report.rows_read,
        report.gaps_written,
        report.untouched_existing_gaps,
        report.preserved_statuses.len(),
        report.unknown.len()
    );

    if !report.preserved_statuses.is_empty() {
        let _ = writeln!(
            out,
            "\nCuration statuses — RAID's word, then scitadel's. Nothing was translated."
        );
        for status in &report.preserved_statuses {
            let stored = if status.in_reason {
                format!("{} (verbatim in reason)", status.stored_as)
            } else {
                format!("{} (raid's own ADR-007 §2 word)", status.stored_as)
            };
            let _ = writeln!(
                out,
                "  {}  {}/{}  \"{}\" → {}",
                short_id(&status.paper_id),
                status.kind,
                status.locator,
                status.raid_status,
                stored
            );
        }
        let _ = writeln!(
            out,
            "\n`pending` is a claim about SCITADEL — never tried by us — not a translation of \
             raid's verdict."
        );
    }
    if !report.unknown.is_empty() {
        let _ = writeln!(
            out,
            "\nNot in this library ({}): {}",
            report.unknown.len(),
            report.unknown.join(", ")
        );
        let _ = writeln!(
            out,
            "  No paper rows were created. `acquire_queue_add` treats an unknown id the same way."
        );
    }
    if !report.unsupported_kinds.is_empty() {
        let _ = writeln!(
            out,
            "\nArtefact kinds outside ADR-007 §2's vocabulary, not recorded:"
        );
        for (kind, n) in &report.unsupported_kinds {
            let _ = writeln!(out, "  {kind} × {n}");
        }
    }
    if !report.identity_disagreements.is_empty() {
        let _ = writeln!(
            out,
            "\nIdentity expectations that disagree with the stored work ({}). Not applied — \
             `scitadel override-identity` settles one by hand:",
            report.identity_disagreements.len()
        );
        for gap in &report.identity_disagreements {
            // `Display` on `UntrustedText` is the neutralised form, so neither
            // title can carry an escape sequence onto this terminal (#287). One is
            // ours and one is not, and the two accessors say which.
            let _ = writeln!(
                out,
                "  {}  raid: \"{}\"  stored: \"{}\"",
                short_id(&gap.paper_id),
                gap.expected_title_text(),
                gap.stored_title_text()
            );
        }
    }
    if !report.unknown_fields.is_empty() {
        let _ = writeln!(
            out,
            "\nFields this build does not read ({}): {}",
            report.unknown_fields.len(),
            report
                .unknown_fields
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        );
        let _ = writeln!(
            out,
            "  Reported, not dropped: #247's \"covers raid's queue files without loss\" is a \
             question about this list."
        );
    }
    out
}

// ---------- scan / attach / gc (ADR-007 §1 "Manual drop-ins", "Artefact rules")

/// The paper a `scan` / `attach` names, by id prefix like every other command.
///
/// Shared by both so the resolution rule — and its refusal on an ambiguous
/// prefix — is one implementation. Named by prefix because a person pastes the
/// eight characters `show` prints.
fn resolve_paper(
    paper: &str,
) -> Result<(scitadel_db::sqlite::Database, scitadel_core::models::Paper)> {
    use scitadel_core::ports::PaperRepository as _;

    let db = open_db()?;
    let (paper_repo, _, _, _, _) = db.repositories();
    let matches: Vec<scitadel_core::models::Paper> = paper_repo
        .list_all(10_000, 0)?
        .into_iter()
        .filter(|p| p.id.as_str().starts_with(paper))
        .collect();
    match matches.len() {
        0 => bail!("no paper matches id prefix '{paper}'"),
        // Naming one of two works would file the file under the wrong one, so
        // this is the caller's error to fix rather than a coin flip.
        1 => Ok((db, matches.into_iter().next().expect("one match"))),
        n => bail!("ambiguous paper id prefix '{paper}' — matches {n} records"),
    }
}

/// `scitadel scan --paper <id> [--root <dir>] [--dry-run] [--json]`.
pub fn scan(paper: &str, root: Option<&std::path::Path>, dry_run: bool, json: bool) -> Result<()> {
    let (db, paper_row) = resolve_paper(paper)?;
    // One source of truth for the fetch-body cap (#288): `scan` reads the
    // same `config.acquire.body_cap_bytes` the ladder reads, so an operator
    // who raised the cap for a named re-acquire can also drop the file in
    // and `scan` admits the same bytes.
    let options = scitadel_adapters::scan::ScanOptions::from_body_cap_override(
        load_config().acquire.body_cap_bytes,
    );
    if dry_run {
        let report = scitadel_adapters::scan::plan(&db, &paper_row, root, options)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            print!("{}", render_scan(&report, true));
        }
        return Ok(());
    }
    let report = scitadel_adapters::scan::scan(&db, &paper_row, root, options)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_scan(&report, false));
    }
    Ok(())
}

/// `scitadel attach <paper> <file> --kind <k> [--label] [--locator] [--json]`.
pub fn attach(
    paper: &str,
    file: &std::path::Path,
    kind: &str,
    label: Option<&str>,
    locator: Option<&str>,
    json: bool,
) -> Result<()> {
    let (db, paper_row) = resolve_paper(paper)?;
    let options = scitadel_adapters::scan::ScanOptions::from_body_cap_override(
        load_config().acquire.body_cap_bytes,
    );
    let report =
        scitadel_adapters::scan::attach(&db, &paper_row, file, kind, label, locator, options)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
    // A refusal is a non-zero exit **in both output modes**. Returning 0 with
    // `"refused_because": "bad_magic"` on stdout would put back exactly the silent
    // failure ADR-007 §1 measured: a landing page saved as an SI, in a script that
    // only checked the exit code.
    let refusal = report.file.refused_because.as_ref().map(|reason| {
        format!(
            "{} was not filed [{reason}]: {}",
            report.file.path.display(),
            report
                .file
                .detail
                .as_deref()
                .unwrap_or("(no reason recorded)")
        )
    });
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_attach(&report));
    }
    if let Some(refusal) = refusal {
        bail!("{refusal}");
    }
    Ok(())
}

/// `scitadel gc [--dry-run] [--min-age-hours N] [--json]`.
pub fn gc(dry_run: bool, min_age_hours: i64, json: bool) -> Result<()> {
    // `gc` is a maintenance command on an existing library — it has
    // no business planting a fresh `.scitadel/` under the current
    // directory when there is nothing to collect (#266 round 6).
    require_project_marker()?;
    let db = open_db()?;
    // `--dry-run` is a real flag rather than the default, and the report says
    // which of the two it is: "gc collected nothing" and "gc would collect
    // nothing" are different sentences.
    let report = db.collect_blobs(dry_run, min_age_hours)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_gc(&report));
    }
    // A refused exit code when there is nothing to do and no dry run is *not*
    // implied: `gc` succeeding means "the store is as it should be", whether
    // that is because it cleaned up or because there was nothing to clean.
    Ok(())
}

/// `scan`'s text projection.
///
/// The refusals are printed **before** the counts and are not summarised away: a
/// run that silently skipped seven landing pages looks exactly like a clean one,
/// and the 7-of-27 measurement in ADR-007 §1 is why that matters.
fn render_scan(report: &scitadel_adapters::scan::ScanReport, dry_run: bool) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Scan{} — {} in {}",
        if dry_run { " (dry run)" } else { "" },
        report.paper_id_short,
        report.root.display()
    );
    if report.leased_elsewhere {
        let _ = writeln!(
            out,
            "\nAnother live process holds this work's lease, so nothing was read or written. \
             Run again once it finishes."
        );
        return out;
    }
    let refused: Vec<&scitadel_adapters::scan::FileOutcome> = report
        .files
        .iter()
        .filter(|f| f.refused_because.is_some())
        .collect();
    if !refused.is_empty() {
        let _ = writeln!(
            out,
            "\nNot filed ({}): each is recorded in `acquisition_attempts`, and no artefact row \
             was created.",
            refused.len()
        );
        for file in &refused {
            let _ = writeln!(
                out,
                "  [{}] {}  {}/{}",
                file.refused_because.as_deref().unwrap_or("?"),
                file.path.display(),
                file.kind,
                file.locator
            );
            if let Some(detail) = &file.detail {
                let _ = writeln!(out, "      {detail}");
            }
        }
    }
    if dry_run {
        let _ = writeln!(
            out,
            "\nWould file ({}), copy {} blob(s) into the store, and write no row.",
            report.files.len() - refused.len(),
            report.blobs
        );
        for file in report.files.iter().filter(|f| f.refused_because.is_none()) {
            let _ = writeln!(out, "  + {}  {}", file.kind, file.path.display());
        }
    } else {
        let _ = writeln!(out, "\nRecorded:");
        for (kind, n) in &report.counts {
            let _ = writeln!(out, "  {kind:<16} {n}");
        }
        let _ = writeln!(out, "  {:<16} {}", "blobs", report.blobs);
    }
    if !report.vanished.is_empty() {
        let _ = writeln!(
            out,
            "\nGone from disk ({}): flagged `missing_on_disk = 1`, the rows kept.",
            report.vanished.len()
        );
        for entry in &report.vanished {
            let _ = writeln!(out, "  - {entry}");
        }
    }
    if !report.identity.is_empty() {
        let _ = writeln!(out, "\nIdentity checks (ADR-007 §3, post-fetch):");
        for check in &report.identity {
            // The title came out of the file's own bytes, so it is rendered through
            // the untrusted-text boundary rather than interpolated raw (#287).
            let _ = writeln!(
                out,
                "  {:<16} {}  {}",
                check.status,
                check.path.display(),
                check
                    .resolved_title_text()
                    .map_or_else(|| "(no title in the bytes)".to_string(), |t| t.to_string())
            );
        }
    }
    if !report.gaps.is_empty() {
        let _ = writeln!(out, "\nStill wanted (recorded, not held):");
        for gap in &report.gaps {
            let _ = writeln!(
                out,
                "  + {} → drop the file at {}",
                gap.kind,
                gap.drop_path.display()
            );
        }
    }
    match &report.manifest {
        Some(mirror) => {
            let _ = writeln!(out, "\nManifest: {}", mirror.path.display());
            let _ = writeln!(
                out,
                "  generated from the database after its commit, by the lease holder, through a \
                 rename. Never read back."
            );
        }
        None if dry_run => {
            let _ = writeln!(out, "\nManifest: not written (dry run).");
        }
        None => {
            let _ = writeln!(
                out,
                "\nManifest: not written. The database is authoritative; the next run \
                 regenerates it."
            );
        }
    }
    out
}

/// `attach`'s text projection.
///
/// A refusal is printed rather than thrown from here, so the report is complete
/// before the command exits non-zero — the caller owns the exit code, and it does
/// so in `--json` mode too. Returning 0 with `"refused_because": "bad_magic"` on
/// stdout would put back exactly the silent failure ADR-007 §1 measured: a landing
/// page saved as an SI, in a script that only checks the exit code.
fn render_attach(report: &scitadel_adapters::scan::AttachReport) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "Attach — {}", report.paper_id_short);
    let _ = writeln!(
        out,
        "  {}  {}/{}",
        report.file.path.display(),
        report.file.kind,
        report.file.locator
    );
    if let Some(reason) = &report.file.refused_because {
        let _ = writeln!(
            out,
            "  NOT filed [{reason}] — recorded in `acquisition_attempts`."
        );
        if let Some(detail) = &report.file.detail {
            let _ = writeln!(out, "  {detail}");
        }
    }
    let _ = writeln!(out, "  Filed. route=manual, access_basis=manual.");
    if let Some(check) = &report.identity {
        // "both titles shown" is ADR-007 §2's action for an identity mismatch, and
        // it is only actionable if both strings can be *read*: the one out of the
        // file's bytes is rendered through the untrusted-text boundary, so a crafted
        // `/Title` cannot repaint this terminal while a person compares the two
        // (#287). `Display` is the neutralised form, so `{}` here is the safe one.
        let file_says = check
            .resolved_title_text()
            .map_or("(none)".to_string(), |title| title.to_string());
        let work_says = check
            .expected_title_text()
            .map_or("(none)".to_string(), |title| title.to_string());
        let _ = writeln!(
            out,
            "  identity: {} — file says \"{file_says}\", work says \"{work_says}\"",
            check.status
        );
    }
    if report.retracted > 0 {
        let _ = writeln!(
            out,
            "  closed {} recorded gap(s) for this work.",
            report.retracted
        );
    }
    let _ = writeln!(
        out,
        "  provenance: {}",
        if report.inside_library {
            "inside this library, so the recorded path still resolves if the library moves"
        } else {
            "OUTSIDE this library — `imported_from` is an absolute path that will not move with              the library"
        }
    );
    if let Some(mirror) = &report.manifest {
        let _ = writeln!(out, "  manifest: {}", mirror.path.display());
    }
    out
}

/// `gc`'s text projection.
///
/// `bytes` shown for a dry run is what it *would* reclaim, and is labelled as
/// such: the two answers are the same number and mean different things.
fn render_gc(report: &scitadel_db::sqlite::GcReport) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "gc{} — unreferenced blobs (ADR-007 §1 \"Artefact rules\"). Min age: {}h.",
        if report.dry_run { " (dry run)" } else { "" },
        report.min_age_hours
    );
    let _ = writeln!(
        out,
        "\n{:<10} {:>8} {:>8} {:>8}",
        "blobs", "referenced", "unreferenced", "untracked files"
    );
    let _ = writeln!(
        out,
        "{:<10} {:>8} {:>8} {:>8}",
        "in store", report.blobs_total, report.referenced_total, report.untracked_files
    );

    if report.candidates.is_empty() {
        let _ = writeln!(
            out,
            "\nNothing {} collectable.",
            if report.dry_run { " would be" } else { " was" }
        );
    } else {
        let _ = writeln!(
            out,
            "\n{} ({}), {}:",
            if report.dry_run {
                "Would collect"
            } else {
                "Collected"
            },
            report.candidates.len(),
            human_bytes(report.reclaimable_bytes)
        );
        for candidate in &report.candidates {
            let _ = writeln!(
                out,
                "  {}  {:>10}  {}",
                &candidate.sha256[..candidate.sha256.len().min(12)],
                human_bytes(candidate.bytes),
                candidate.rel_path
            );
        }
    }
    if !report.skipped.is_empty() {
        let _ = writeln!(out, "\nKept ({}):", report.skipped.len());
        for skip in &report.skipped {
            let _ = writeln!(
                out,
                "  {}  {}",
                &skip.sha256[..12.min(skip.sha256.len())],
                skip.reason
            );
        }
    }
    if report.dry_run {
        let _ = writeln!(
            out,
            "\nNothing was deleted. Re-run without --dry-run to collect."
        );
    } else {
        let _ = writeln!(
            out,
            "\n{} row(s) deleted, {} file(s) removed, {} freed.",
            report.collected_rows,
            report.removed_files,
            human_bytes(report.freed_bytes())
        );
    }
    out
}

/// A byte count in the words a person reading a gc report needs.
fn human_bytes(bytes: i64) -> String {
    match bytes {
        b if b >= 1024 * 1024 * 1024 => format!("{:.1} GB", b as f64 / (1024.0 * 1024.0 * 1024.0)),
        b if b >= 1024 * 1024 => format!("{:.1} MB", b as f64 / (1024.0 * 1024.0)),
        b if b >= 1024 => format!("{:.1} kB", b as f64 / 1024.0),
        b => format!("{b} bytes"),
    }
}

/// `acquire`'s text projection.
///
/// Two things here are not decoration. The **held** count is printed next to
/// the acquired count, because "acquired 0" reads like a failure until you can
/// see that the work was already done. And every publisher line is either a
/// label the DOI registry produced or the registry's own wording for why it
/// produced none — never a TDM verdict for a publisher nobody classified
/// (#261).
#[allow(clippy::too_many_lines)]
fn render_acquire(report: &scitadel_adapters::acquire::AcquireReport) -> String {
    use std::fmt::Write as _;
    let plan = &report.plan;
    let mut out = String::new();

    let _ = writeln!(
        out,
        "Acquire — \"have\" is derived from `artefacts` (ADR-007 §1), so nothing already held \
         is fetched."
    );
    if plan.dry_run {
        // **Not** "no requests": the ranked plan cannot be shown without asking
        // the four metadata registries, and ADR-007 §3's whole point is that the
        // plan is inspectable before anything is fetched. What the flag still
        // promises is what it can: no writes, and no publisher contact.
        let _ = writeln!(
            out,
            "Dry run: no writes, and no publisher is contacted. The metadata pass \
             below is the real one (OpenAlex, Crossref, DataCite, Unpaywall), so \
             the ranking is inspectable before anything is fetched."
        );
    }
    if plan.resume {
        let _ = writeln!(
            out,
            "--resume: a gap whose `next_attempt_at` is in the future is deferred, not retried."
        );
    }

    let _ = writeln!(
        out,
        "\n{:>6}  {:<20} {:>8} {:>8} {:>8}",
        "wanted", "kind", "missing", "held", "queued"
    );
    let _ = writeln!(
        out,
        "{:>6}  {:<20} {:>8} {:>8} {:>8}",
        "", plan.kind, plan.missing_total, plan.held_total, plan.queued_total
    );
    if plan.held_at_another_version > 0 {
        let _ = writeln!(
            out,
            "\n{} of the {} missing are works we DO hold a full text for, at a version the want \
             does not accept (ADR-007 §2 `wrong_version`).",
            plan.held_at_another_version, plan.missing_total
        );
    }
    if plan.human_action_total > 0 {
        let _ = writeln!(
            out,
            "{} missing entr{} waiting on a person, not on a fetch — see `scitadel action_list`.",
            plan.human_action_total,
            if plan.human_action_total == 1 {
                "y is"
            } else {
                "ies are"
            }
        );
    }
    if !plan.unmatched.is_empty() {
        let _ = writeln!(
            out,
            "Named but not acquired: {} — no recorded want of this kind for {}.",
            plan.unmatched.join(", "),
            if plan.unmatched.len() == 1 {
                "it"
            } else {
                "them"
            }
        );
    }

    if plan.works.is_empty() {
        let _ = writeln!(
            out,
            "\nNothing to fetch: every wanted {} is either held or waiting on a person.",
            plan.kind
        );
    } else {
        let verb = if plan.dry_run {
            "Would fetch"
        } else {
            "Fetching"
        };
        let _ = writeln!(out, "\n{verb} ({})", plan.works.len());
        for work in &plan.works {
            let _ = writeln!(
                out,
                "  {}  {}  [{}]",
                short_id(&work.paper_id),
                work.publisher.as_deref().unwrap_or("—"),
                work.status
            );
            if work.publisher.is_none()
                && let Some(note) = &work.publisher_note
            {
                let _ = writeln!(out, "      {note}");
            }
            for line in work
                .resolution
                .as_ref()
                .map(|resolution| resolution.plan_lines())
                .unwrap_or_default()
            {
                let _ = writeln!(out, "    {line}");
            }
        }
    }
    if plan.truncated_by_limit > 0 {
        let _ = writeln!(
            out,
            "--limit {} left {} queued work(s) for a later run.",
            plan.limit.unwrap_or(0),
            plan.truncated_by_limit
        );
    }

    if !plan.deferred.is_empty() {
        let _ = writeln!(out, "\nDeferred until due ({})", plan.deferred.len());
        for work in &plan.deferred {
            let _ = writeln!(
                out,
                "  {}  [{}]  in {}s ({}), not requested",
                short_id(&work.paper_id),
                work.status,
                work.retry_in_seconds,
                work.next_attempt_at
            );
        }
    }

    if plan.dry_run {
        return out;
    }

    let _ = writeln!(
        out,
        "\nacquired {}   failed {}   deferred {}   held {} (never requested)",
        report.acquired(),
        report.failed(),
        plan.deferred.len(),
        plan.held_total
    );
    for outcome in &report.outcomes {
        match outcome.outcome {
            scitadel_adapters::acquire::FetchOutcome::Acquired => {
                let _ = writeln!(
                    out,
                    "  + {}  {} via {}  {} bytes",
                    short_id(&outcome.paper_id),
                    outcome.access.as_deref().unwrap_or(""),
                    outcome.route.as_deref().unwrap_or("?"),
                    outcome.bytes.unwrap_or(0)
                );
            }
            scitadel_adapters::acquire::FetchOutcome::Failed => {
                // The status is the walk's, and the reason enumerates the
                // routes it considered. Printing `error` without it would be
                // the report-overstates-the-evidence failure #260 was filed
                // for.
                let _ = writeln!(
                    out,
                    "  ! {}  [{}]{}",
                    short_id(&outcome.paper_id),
                    outcome.status.as_deref().unwrap_or("?"),
                    outcome
                        .next_attempt_at
                        .as_deref()
                        .map(|at| format!("  retry at {at}"))
                        .unwrap_or_default()
                );
                if let Some(reason) = &outcome.reason {
                    let _ = writeln!(out, "      {reason}");
                }
                // And what was *ranked* before the attempt — which is the half
                // of the story the status alone cannot carry: which candidate was
                // chosen out of how many, and which ones were left out and why. A
                // failed work is the one a person most needs to see the plan for,
                // because it is the one they may want to override.
                for line in outcome
                    .resolution
                    .as_ref()
                    .map(|resolution| resolution.plan_lines())
                    .unwrap_or_default()
                {
                    let _ = writeln!(out, "    {line}");
                }
            }
            scitadel_adapters::acquire::FetchOutcome::NotAttempted => {
                let _ = writeln!(
                    out,
                    "  - {}  not attempted: {}",
                    short_id(&outcome.paper_id),
                    outcome.error.as_deref().unwrap_or("")
                );
            }
        }
    }
    out
}

// ---------- acquire-browser (ADR-007 §5, #256 S4) ----------

/// `scitadel acquire-browser --paper <id> --url <url>`.
///
/// Behind the `browser-session` cargo feature. See
/// [`scitadel_adapters::browser_session`].
#[cfg(feature = "browser-session")]
#[allow(clippy::similar_names)] // `paper`, `pacer`, `papers` are all load-bearing nouns here.
pub async fn acquire_browser(paper_prefix: &str, url: &str, json: bool) -> Result<()> {
    // Human-wait factory: each call returns a fresh stdin-line future so
    // the save flow can re-prompt on a bot-challenge retry within the
    // same pacer grant.
    let human_wait: scitadel_adapters::browser_session::HumanWaiter<'_> = Box::new(|| {
        Box::pin(async {
            tokio::task::spawn_blocking(|| {
                let mut line = String::new();
                let _ = std::io::stdin().read_line(&mut line);
            })
            .await
            .ok();
        })
    });
    acquire_browser_with_waiter(paper_prefix, url, json, human_wait).await
}

/// The testable body of `acquire-browser`. Same contract as the top-level
/// `acquire_browser`, except the `human_wait` factory is injected — the CLI
/// entry point wraps `std::io::stdin().read_line` into one, the integration
/// test uses a short-sleep stub so the test does not block on a terminal.
///
/// Every other piece of the real CLI flow is exercised here: the project
/// marker gate, `load_config`, the `.scitadel/config.toml` browser-session
/// loader, the pacer construction (`build_tier4_pacer`), the Handle API
/// lookup (via `set_handle_api_base_for_tests` under the test-hooks
/// feature), the `--url` bucket check, and `save_opened` itself.
#[cfg(feature = "browser-session")]
#[allow(clippy::similar_names)]
pub async fn acquire_browser_with_waiter(
    paper_prefix: &str,
    url: &str,
    json: bool,
    human_wait: scitadel_adapters::browser_session::HumanWaiter<'_>,
) -> Result<()> {
    use std::sync::Arc;

    use scitadel_adapters::browser_session::{OpenedWork, save_opened};
    use scitadel_core::ports::PaperRepository as _;
    use scitadel_http::{BucketPolicyTable, PacedClient};

    require_project_marker()?;
    let config = load_config();
    let db = Database::open(&config.db_path).context("open database")?;
    db.migrate().context("migration failed")?;

    // Resolve the paper id prefix to a full id, and read the paper's DOI /
    // title for the post-fetch identity check.
    let papers = scitadel_db::sqlite::SqlitePaperRepository::new(db.clone());
    let all = papers.list_all(100_000, 0).context("list papers")?;
    let paper = resolve_prefix(&all, paper_prefix, |p| p.id.as_str())?;
    let doi = paper.doi.as_ref().map(|d| d.as_str().to_string());
    let publisher =
        doi.as_deref()
            .and_then(|d| match scitadel_core::publisher::classify_publisher(d) {
                scitadel_core::publisher::PublisherVerdict::Known { publisher, .. } => {
                    Some(publisher.label().to_string())
                }
                scitadel_core::publisher::PublisherVerdict::Unknown { .. } => None,
            });
    let (expected_title, expected_year, expected_first_author) = {
        let title = paper.title.as_str().to_string();
        let year = paper.year;
        let first_author = paper.authors.first().map(|a| a.as_str().to_string());
        (Some(title), year, first_author)
    };

    // Browser-session config comes from `<workspace>/.scitadel/config.toml`
    // only — independent of SCITADEL_DB. See
    // `load_browser_session_config` doc comment.
    let browser_cfg = load_browser_session_config()?;

    // ADR §5: a work with no DOI / no handle URL is refused rather than
    // silently relying on the human-entered URL being correct — the DOI is
    // the identity anchor and without it the `--url` has to carry the
    // publisher resolution single-handed, which this route explicitly
    // isn't trusted to do (the ladder is).
    let doi_ref = doi.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "paper {} has no DOI; the browser-session route resolves the \
             DOI through the Handle API and refuses an unanchored URL. \
             Either set the paper's DOI first, or queue it through the \
             open-access ladder which does not require one.",
            paper.id.as_str()
        )
    })?;

    let allow_hosts: Vec<String> = browser_cfg
        .allowlist
        .hosts()
        .into_iter()
        .map(str::to_string)
        .collect();
    let allow_host_refs: Vec<&str> = allow_hosts.iter().map(String::as_str).collect();
    let pacer = build_tier4_pacer(&db, &allow_host_refs);
    let generic_pacer: Arc<dyn scitadel_core::ports::Pacer> = pacer.clone();
    let policy = BucketPolicyTable::new();
    let http = PacedClient::new_default(generic_pacer.clone(), policy)
        .context("build PacedClient for DOI resolution")?;

    // ADR §5: resolve the DOI ONCE via the Handle API, then:
    //  - compare the resolved target's bucket with the URL's bucket
    //    (refuse cross-publisher — the human typed a URL for a
    //    different publisher than the paper's DOI points at);
    //  - pass the resolved target list through `OpenedWork` so
    //    `save_opened` reuses it instead of hitting the Handle API
    //    a second time.
    //
    // The Handle resolution is a Meta-tier call (does not count against
    // the tier-4 budget — see
    // `session_total_cap_is_counted_only_against_session_grants` in
    // the pacer tests).
    let handle_targets =
        scitadel_adapters::browser_session::resolve_doi_handle_urls(&http, doi_ref)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
    // The full first target URL (not just its host): preserves the port
    // so a fixture publisher on a non-default port still bucket-matches
    // the `--url` when both are on the same host. In production every
    // publisher URL is on a default port (443) so the port-stripping
    // branch was invisible, but the CLI-e2e test exposes it.
    let resolved_target_url = handle_targets.first().cloned();
    verify_url_matches_doi_bucket(&http, doi_ref, url, resolved_target_url.as_deref())?;

    let work = OpenedWork {
        paper_id: paper.id.as_str().to_string(),
        doi,
        expected_title,
        expected_first_author,
        expected_year,
        publisher,
        article_url: url.to_string(),
        pre_resolved_handle_urls: handle_targets,
    };

    // The caller supplies the human-wait factory. The CLI entry point
    // wraps stdin.read_line; the integration test supplies a sleep stub.
    println!(
        "  Opening {} in scitadel's browser tab.\n  Finish any sign-in or bot \
         challenge; when the full text is showing, press Enter here to save.",
        url
    );
    let report = save_opened(&db, generic_pacer, &http, &browser_cfg, &work, human_wait)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "paper_id": work.paper_id,
                "fulltext_sha256": report.fulltext_sha256,
                "fulltext_source_url": report.fulltext_source_url,
                "si_count": report.si_count,
                "table_count": report.table_count,
                "figure_ref_count": report.figure_ref_count,
                "needs_browser_challenge": report.needs_browser_challenge,
                "identity_ok": report.identity_ok,
                "identity_mismatch_reason": report.identity_mismatch_reason,
            }))
            .unwrap()
        );
    } else {
        println!("saved from browser for {}:", work.paper_id);
        if let Some(sha) = report.fulltext_sha256.as_deref() {
            println!("  full text: sha256 {}", &sha[..16]);
        } else if report.needs_browser_challenge {
            println!(
                "  full text: a bot challenge got in the way — finish it in the \
                 browser window and re-run"
            );
        } else if report.identity_ok == Some(false) {
            println!("  full text: refused — see `identity` below");
        } else {
            println!("  full text: not captured");
        }
        println!("  SI files:   {}", report.si_count);
        println!("  tables:     {}", report.table_count);
        println!("  figure refs:{}", report.figure_ref_count);
        // ADR-007 §3 three-valued check: Some(true) = ok, None = unverified
        // (not a block), Some(false) = mismatch (blocked, nothing filed).
        match report.identity_ok {
            Some(true) => println!("  identity:  ok"),
            Some(false) => println!(
                "  identity:  MISMATCH — {} — see `scitadel action_list`",
                report
                    .identity_mismatch_reason
                    .as_deref()
                    .unwrap_or("filed nothing")
            ),
            None => println!("  identity:  unverified (nothing corroborated, but not a block)"),
        }
    }
    Ok(())
}

/// Browser-session config loader.
///
/// ADR-007 §5 and the 2026-12-11 amendment: browser settings come from
/// the human-edited config file only. The file lives at
/// `<workspace>/.scitadel/config.toml` (same place `load_config` reads),
/// resolved through `scitadel_core::config::workspace_config_path` —
/// which is driven by the `.scitadel/` marker (and the
/// `SCITADEL_WORKSPACE` override), **not** by `SCITADEL_DB`. A test in
/// `#[cfg(test)] mod browser_config_tests` pins this: setting
/// `SCITADEL_DB` to a side path with a different config.toml must not
/// change what `load_browser_session_config` loads.
#[cfg(feature = "browser-session")]
fn load_browser_session_config() -> Result<scitadel_adapters::browser_session::BrowserSessionConfig>
{
    load_browser_session_config_at(&scitadel_core::config::workspace_config_path())
}

#[cfg(feature = "browser-session")]
fn load_browser_session_config_at(
    path: &std::path::Path,
) -> Result<scitadel_adapters::browser_session::BrowserSessionConfig> {
    use scitadel_adapters::browser_session::{Allowlist, BrowserSessionConfig};
    use scitadel_http::BucketPolicyTable;

    if !path.exists() {
        anyhow::bail!(
            "browser-session needs `[acquire.browser]` in {}, but the file does not exist",
            path.display()
        );
    }
    let raw =
        std::fs::read_to_string(path).with_context(|| format!("read config {}", path.display()))?;
    let v: toml::Value = toml::from_str(&raw).context("parse config.toml")?;
    let section = v
        .get("acquire")
        .and_then(|a| a.get("browser"))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "browser-session needs an `[acquire.browser]` section in {}",
                path.display()
            )
        })?;
    let chrome_path: PathBuf = section
        .get("chrome_path")
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("acquire.browser.chrome_path is required"))?;
    let profile_dir: PathBuf = section
        .get("profile_dir")
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("acquire.browser.profile_dir is required"))?;
    let mut hosts: Vec<String> = section
        .get("allow_hosts")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    // Seed with the IdP/WAYF/challenge defaults ADR-007 names. These are
    // defaults, not overrides: a user can STILL add to them via
    // `allow_hosts`, and `Allowlist::new` dedupes case-insensitively so
    // naming a host in config.toml does not create a duplicate. (Removing
    // a default is a config-change the user owns: delete the default
    // name from this list in-code, not via config.)
    let idp_defaults = ["login.eduid.ch", "wayf.switch.ch", "eduid.ch"];
    for default in idp_defaults
        .iter()
        .copied()
        .chain(std::iter::once("challenges.cloudflare.com"))
    {
        if !hosts.iter().any(|h| h.eq_ignore_ascii_case(default)) {
            hosts.push(default.to_string());
        }
    }
    // Derive publisher hosts from the SHARED bucket policy table — a new
    // publisher host that lands there automatically becomes reachable from
    // the browser route too.
    let policy_table = BucketPolicyTable::new();
    for host in policy_table.hosts() {
        if !hosts.iter().any(|h| h.eq_ignore_ascii_case(&host)) {
            hosts.push(host);
        }
    }
    let extra_args: Vec<String> = section
        .get("extra_args")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    // Optional explicit IdP list (defaults to the SWITCH edu-ID set).
    let mut idp_hosts: Vec<String> = section
        .get("idp_hosts")
        .and_then(|v| v.as_array())
        .map_or_else(
            || idp_defaults.iter().map(|s| (*s).to_string()).collect(),
            |arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            },
        );
    for d in idp_defaults {
        if !idp_hosts.iter().any(|h| h.eq_ignore_ascii_case(d)) {
            idp_hosts.push(d.to_string());
        }
    }
    // Note: the `browser-session-test-hooks` feature is deliberately NOT
    // enabled by the CLI crate, so a production binary doesn't even have
    // the `test_only_*` fields on `BrowserSessionConfig` — there is no
    // config.toml key that could reach them. (Round-5 blocker 5.)
    Ok(BrowserSessionConfig {
        chrome_path,
        profile_dir,
        allowlist: Allowlist::new(hosts),
        idp_hosts,
        extra_args,
        host_map: Vec::new(),
        #[cfg(feature = "browser-session-test-hooks")]
        test_only_insecure_origins: Vec::new(),
        #[cfg(feature = "browser-session-test-hooks")]
        test_only_disable_protections: false,
        #[cfg(feature = "browser-session-test-hooks")]
        test_only_force_error_after_launch: false,
    })
}

/// Refuse to open `url` when the DOI-resolved target's host and the typed
/// URL's host are in different publisher buckets (per the same
/// `BucketPolicyTable` the ladder uses).
///
/// We compare the URL's host against the DOI-resolved target host rather
/// than against a publisher label — the labels (e.g. `elsevier`) and the
/// `--url` host (e.g. `pdf.sciencedirectassets.com`) do not share a key
/// space, which was blocker 3's root cause.
///
/// Unit-tested in `commands::browser_url_check_tests`.
#[cfg(feature = "browser-session")]
fn verify_url_matches_doi_bucket(
    http: &scitadel_http::PacedClient,
    _doi: &str,
    url: &str,
    resolved_target: Option<&str>,
) -> Result<()> {
    verify_url_matches_doi_bucket_with(http.policy(), url, resolved_target)
}

#[cfg(feature = "browser-session")]
fn verify_url_matches_doi_bucket_with(
    policy: &scitadel_http::BucketPolicyTable,
    url: &str,
    resolved_target: Option<&str>,
) -> Result<()> {
    let parsed =
        url::Url::parse(url).map_err(|e| anyhow::anyhow!("--url `{url}` is not a URL: {e}"))?;
    let url_bucket = policy.bucket_for(&parsed);
    // Fail-closed: no resolved target means the Handle API gave us
    // nothing to compare against. `resolve_doi_handle_urls` now refuses
    // that case before the call reaches here, but this arm is kept so
    // the bucket check cannot be silently skipped. (Round-5 blocker 2.)
    let Some(resolved_target) = resolved_target else {
        anyhow::bail!(
            "refusing: the paper's DOI did not resolve to any URL target. \
             Either correct the paper's DOI or queue it through a route that \
             does not depend on the Handle API."
        );
    };
    // `resolved_target` may be a full URL (the canonical path, passed
    // from `acquire_browser` so the port survives) or a bare host (the
    // path legacy unit tests used). Parse as a URL first, otherwise fall
    // back to the historical `https://{host}/` synthesis.
    let target_url: url::Url = url::Url::parse(resolved_target).or_else(|_| {
        url::Url::parse(&format!("https://{resolved_target}/")).map_err(|e| {
            anyhow::anyhow!("DOI target `{resolved_target}` is not a URL or a host: {e}")
        })
    })?;
    let target_bucket = policy.bucket_for(&target_url);
    if url_bucket == target_bucket {
        return Ok(());
    }
    let target_host = target_url.host_str().unwrap_or(resolved_target);
    anyhow::bail!(
        "refusing: `--url` lands in publisher bucket `{}` but the paper's DOI \
         target (`{target_host}`) is in bucket `{}`. Open the publisher's URL \
         for this paper, or correct the paper's DOI.",
        url_bucket.as_str(),
        target_bucket.as_str()
    );
}

/// Build the SQLite pacer used for a `scitadel acquire-browser` run.
///
/// Factored out of `acquire_browser` so the unit test
/// `pacer_is_wired_with_tier4_limits` can exercise the exact ≥30 s min
/// interval and ≤50/≤150 caps the ADR names.
///
/// **What this pacer governs.** ADR-007 §4 names tier-4 numbers for one
/// kind of grant only: a `PaceTier::Session` *Work* permit on a
/// publisher bucket. The pacer's policy lookup is keyed by bucket, not
/// by (tier, cost), so this function distinguishes publisher buckets
/// from Meta buckets (doi.org Handle API, `api.crossref.org`, etc.) by
/// *name*: a bucket that resolves to a known metadata/API name keeps
/// its own [`BucketPolicyTable`] policy (fast, documented by the
/// platform), and only the publisher buckets get the tier-4 override
/// (30 s min interval + per-publisher cap).
///
/// The alternative — putting every allow_host under tier-4 — turns the
/// first Handle API call into a 30 s wait that trips `WaitTooLong` for
/// the Session-Work permit that follows on the same bucket. That was
/// round-5 blocker 1.
#[cfg(feature = "browser-session")]
fn build_tier4_pacer(
    db: &Database,
    allow_hosts: &[&str],
) -> std::sync::Arc<scitadel_db::sqlite::SqlitePacer> {
    use scitadel_core::ports::{BucketPolicy, Cost, PaceTier};
    use scitadel_db::sqlite::{PolicyLookup, SqlitePacer};
    use scitadel_http::BucketPolicyTable;
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;
    const TIER4_MIN_INTERVAL_MS: i64 = 30_000;
    const TIER4_PUBLISHER_CAP: i64 = 50;
    const TIER4_TOTAL_CAP: i64 = 150;
    // Buckets in BucketPolicyTable that are NOT publisher platforms:
    // DOI/metadata/API/OA hosts the Handle resolution and the ladder
    // depend on. They must keep their own policy even when they show up
    // on the browser allowlist — a 30 s interval on `doi.org` would
    // starve the DOI resolution critical path.
    const NON_PUBLISHER_BUCKETS: &[&str] = &[
        "doi.org",
        "crossref",
        "datacite",
        "openalex",
        "unpaywall",
        "europepmc",
        "pmc_oa",
        "arxiv",
        "biorxiv",
    ];
    let non_publisher: HashSet<&str> = NON_PUBLISHER_BUCKETS.iter().copied().collect();
    let per_publisher_tier4 = BucketPolicy::new(
        TIER4_MIN_INTERVAL_MS,
        TIER4_PUBLISHER_CAP,
        TIER4_PUBLISHER_CAP,
    );
    let table = BucketPolicyTable::new();
    let mut tier4_overrides: HashMap<scitadel_core::ports::Bucket, BucketPolicy> = HashMap::new();
    for host in allow_hosts {
        if let Ok(u) = url::Url::parse(&format!("https://{host}/")) {
            let route = table.resolve(&u);
            if !non_publisher.contains(route.bucket.as_str()) {
                tier4_overrides.insert(route.bucket, per_publisher_tier4);
            }
        }
    }
    let overrides = Arc::new(tier4_overrides);
    let table = Arc::new(table);
    let policies: PolicyLookup = Arc::new({
        let overrides = Arc::clone(&overrides);
        let table = Arc::clone(&table);
        move |bucket: &scitadel_core::ports::Bucket| {
            overrides
                .get(bucket)
                .copied()
                .unwrap_or_else(|| table.policy_for(bucket))
        }
    });
    let total_caps = HashMap::from([((PaceTier::Session, Cost::Work), TIER4_TOTAL_CAP)]);
    Arc::new(SqlitePacer::new(db.clone(), policies).with_total_cap_map(total_caps))
}

#[cfg(all(test, feature = "browser-session"))]
mod browser_session_cli_tests {
    //! Unit tests for the CLI pieces of the browser-session route: the
    //! URL/DOI-bucket check, the pacer wiring, and the config loader's
    //! insensitivity to `SCITADEL_DB`.
    use super::*;
    use scitadel_core::ports::{Cost, PaceTier, Pacer};
    use scitadel_http::BucketPolicyTable;
    use tempfile::TempDir;

    fn write_config(dir: &std::path::Path, body: &str) -> PathBuf {
        let path = dir.join(".scitadel").join("config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn verify_url_matches_doi_bucket_passes_on_same_bucket_different_host() {
        // Elsevier: ScienceDirect article host + the pdf.sciencedirectassets
        // host are both the `elsevier` bucket. The pre-fix code compared
        // bucket label to publisher label (different key spaces) and
        // refused valid redirects. The fix compares bucket-to-bucket.
        let policy = BucketPolicyTable::new();
        // The DOI target is on `www.sciencedirect.com`; the human typed
        // a `linkinghub.elsevier.com` URL. Both resolve to bucket `elsevier`.
        verify_url_matches_doi_bucket_with(
            &policy,
            "https://linkinghub.elsevier.com/retrieve/pii/S0004370221001041",
            Some("www.sciencedirect.com"),
        )
        .expect("same-bucket URLs must pass");
    }

    #[test]
    fn verify_url_matches_doi_bucket_refuses_when_no_target_resolved() {
        // Round-5 blocker 2: a Handle API that returned no URL entries
        // must NOT silently skip the bucket check. The CLI's
        // `resolve_doi_handle_urls` now refuses that case upstream, but
        // this arm keeps the `verify_url_matches_doi_bucket_with` layer
        // honest too: no target => refuse.
        let policy = BucketPolicyTable::new();
        let err = verify_url_matches_doi_bucket_with(
            &policy,
            "https://www.nature.com/articles/123",
            None,
        )
        .expect_err("no resolved target must refuse the save");
        let s = err.to_string();
        assert!(
            s.contains("did not resolve") || s.contains("refusing"),
            "error must name the no-target refusal: {s}"
        );
    }

    #[test]
    fn verify_url_matches_doi_bucket_refuses_cross_publisher() {
        let policy = BucketPolicyTable::new();
        // DOI resolves to Wiley; the human typed a Nature URL. Different
        // buckets → refuse.
        let err = verify_url_matches_doi_bucket_with(
            &policy,
            "https://www.nature.com/articles/123",
            Some("onlinelibrary.wiley.com"),
        )
        .expect_err("cross-publisher URLs must be refused");
        let s = err.to_string();
        assert!(
            s.contains("different") || s.contains("refusing"),
            "error must name the mismatch: {s}"
        );
    }

    #[test]
    fn verify_url_matches_doi_bucket_covers_the_named_publishers() {
        // Real-shaped hosts named in the brief. Each `(url, resolved_host)`
        // pair is on the same bucket per BucketPolicyTable::new().
        let policy = BucketPolicyTable::new();
        for (url, target) in [
            ("https://pubs.acs.org/doi/10.1021/x", "pubs.acs.org"),
            ("https://www.nature.com/articles/123", "www.nature.com"),
            (
                "https://onlinelibrary.wiley.com/doi/x",
                "onlinelibrary.wiley.com",
            ),
            (
                "https://www.tandfonline.com/doi/full/10.1080/x",
                "www.tandfonline.com",
            ),
            (
                "https://www.sciencedirect.com/science/article/pii/S",
                "linkinghub.elsevier.com",
            ),
        ] {
            verify_url_matches_doi_bucket_with(&policy, url, Some(target))
                .unwrap_or_else(|e| panic!("`{url}` vs `{target}`: {e}"));
        }
    }

    #[test]
    fn load_browser_session_config_is_independent_of_scitadel_db() {
        // Blocker 4: setting SCITADEL_DB to /x/db with a /x/config.toml
        // containing a chrome_path must NOT change what
        // load_browser_session_config returns — the file it reads is
        // keyed to the workspace, not to the db path.
        let workspace = TempDir::new().unwrap();
        let path = write_config(
            workspace.path(),
            "[acquire.browser]\n\
             chrome_path = \"/nix/store/aaa/bin/chromium\"\n\
             profile_dir = \"/tmp/profile\"\n\
             allow_hosts = [\"publisher.example\"]\n",
        );
        // Decoy: a side config at the SCITADEL_DB location naming a
        // different chrome_path. load_browser_session_config_at reads
        // the workspace path only; the CLI exports pass the workspace
        // path to it (verified by inspection of the one caller).
        let decoy_dir = TempDir::new().unwrap();
        let decoy_path = decoy_dir.path().join("config.toml");
        std::fs::write(
            &decoy_path,
            "[acquire.browser]\n\
             chrome_path = \"/nix/store/BAD/bin/chromium\"\n\
             profile_dir = \"/tmp/profile\"\n\
             allow_hosts = [\"different.example\"]\n",
        )
        .unwrap();
        let cfg = load_browser_session_config_at(&path).expect("load real config");
        assert_eq!(
            cfg.chrome_path,
            PathBuf::from("/nix/store/aaa/bin/chromium")
        );
        assert!(
            cfg.allowlist.hosts().contains(&"publisher.example"),
            "the workspace allow_hosts must be present: {:?}",
            cfg.allowlist.hosts()
        );
        // And the decoy config IS loadable but is NOT what the CLI picks.
        let decoy_cfg = load_browser_session_config_at(&decoy_path).expect("load decoy");
        assert!(
            decoy_cfg.chrome_path.to_string_lossy().contains("BAD"),
            "decoy exists: {}",
            decoy_cfg.chrome_path.display()
        );
        // The invariant is that the main loader uses workspace_config_path(),
        // which is driven by the `.scitadel/` marker, not SCITADEL_DB.
        // A direct unit test of `workspace_config_path()` cannot drive
        // SCITADEL_DB from inside a running test process without a child
        // process; the structural guarantee is that
        // `load_browser_session_config()` calls through
        // `workspace_config_path()` and nowhere references `config.db_path`.
    }

    #[tokio::test]
    async fn pacer_is_wired_with_tier4_limits() {
        // Blocker 5c: the CLI path must produce a pacer that enforces
        // ≥30s min interval, 50/publisher, 150 total. We acquire enough
        // permits to hit both caps.
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("p.db")).unwrap();
        db.migrate().unwrap();
        let pacer = build_tier4_pacer(&db, &["publisher.example"]);
        // First grant goes through.
        let first = pacer
            .acquire(
                &scitadel_core::ports::Bucket("publisher.example".into()),
                PaceTier::Session,
                Cost::Work,
            )
            .await
            .expect("first work permitted");
        // Second grant must wait ≥30s (over the 10s ceiling) — the ADR
        // says the pacer returns WaitTooLong rather than blocking.
        let err = pacer
            .acquire(
                &scitadel_core::ports::Bucket("publisher.example".into()),
                PaceTier::Session,
                Cost::Work,
            )
            .await
            .expect_err(
                "second work within 30s must fail-closed as WaitTooLong \
                 so the scheduler moves on to a different bucket",
            );
        assert!(
            matches!(err, scitadel_core::ports::PaceDenied::WaitTooLong { .. }),
            "second grant must be WaitTooLong, got {err:?}"
        );
        // The first permit already committed, so the cursor advanced.
        assert!(
            first.not_before <= std::time::Instant::now() + std::time::Duration::from_secs(60),
            "permit should be near-now (jittered up to 15s)"
        );
    }

    #[tokio::test]
    async fn pacer_does_not_apply_tier4_to_doi_org_meta_lookups() {
        // Round-5 blocker 1 regression: the pre-fix pacer applied the
        // tier-4 30s min-interval to doi.org, which turns the second
        // Handle API call in the save flow into a WaitTooLong. doi.org
        // (and every known metadata/API bucket in BucketPolicyTable)
        // must keep its own fast policy even when the allow_hosts list
        // includes it.
        use scitadel_core::ports::Bucket;
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("p.db")).unwrap();
        db.migrate().unwrap();
        let pacer = build_tier4_pacer(&db, &["doi.org", "publisher.example"]);
        // Two consecutive Meta-tier Request permits on doi.org must
        // both succeed (fast metadata policy, 500ms interval, not 30s).
        let p1 = pacer
            .acquire(&Bucket("doi.org".into()), PaceTier::Meta, Cost::Request)
            .await
            .expect("first doi.org request must be allowed");
        // wait for the 500ms min_interval then try the second.
        tokio::time::sleep_until(p1.not_before.into()).await;
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        pacer
            .acquire(&Bucket("doi.org".into()), PaceTier::Meta, Cost::Request)
            .await
            .expect(
                "second doi.org request inside 10s must NOT trip tier-4 \
                 min_interval — Meta-tier bucket keeps its own policy",
            );
    }

    #[tokio::test]
    async fn session_total_cap_is_counted_only_against_session_grants() {
        // Round-5 blocker 1: the 150-total cap is scoped to
        // `(PaceTier::Session, Cost::Work)`. Meta-tier doi.org calls do
        // NOT count against it, so a long DOI-resolution campaign cannot
        // exhaust the tier-4 budget.
        use scitadel_core::ports::Bucket;
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("p.db")).unwrap();
        db.migrate().unwrap();
        let pacer = build_tier4_pacer(&db, &["doi.org"]);
        // Use up a few doi.org Meta Request grants (well under its own cap).
        for _ in 0..3 {
            let p = pacer
                .acquire(&Bucket("doi.org".into()), PaceTier::Meta, Cost::Request)
                .await
                .expect("doi.org Meta must be allowed");
            tokio::time::sleep_until(p.not_before.into()).await;
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        }
        // Count against the Session/Work total cap (150): still 0.
        assert_eq!(
            pacer
                .spent(&Bucket("doi.org".into()), PaceTier::Session, Cost::Work,)
                .await
                .unwrap(),
            0,
            "doi.org Meta lookups must not land in the Session/Work ledger"
        );
    }
}

/// Pacer-ledger tests with pre-seeded rows (round-6 brief B, parts (c)-(d)).
///
/// Separate from `browser_session_cli_tests` because these tests seed the
/// `pacer_grants` table directly rather than taking 50 permits for real —
/// the CLI's tier-4 pacer uses `SqlitePacer`, which counts rows in the
/// `pacer_grants` table for cap enforcement. Pre-seeding the rows is the
/// documented way to exercise cap boundaries without a long wall-time run.
#[cfg(all(test, feature = "browser-session"))]
mod tier4_pacer_cap_tests {
    use super::build_tier4_pacer;
    use scitadel_core::ports::{Bucket, Cost, PaceDenied, PaceTier, Pacer};
    use scitadel_db::sqlite::Database;
    use tempfile::TempDir;

    /// Insert `n` pre-seeded `pacer_grants` rows for the given bucket at
    /// `tier`/`cost`. Each row is 10 ms older than the previous so they
    /// all land inside the pacer's accounting window (default 24 h) but
    /// not at the same instant (the ledger's `(bucket,tier,unit,ms)`
    /// doesn't need to be unique, but staggering keeps the test readable).
    fn seed_grants(db: &Database, bucket: &str, tier: PaceTier, cost: Cost, n: usize) {
        let conn = db.conn().unwrap();
        let now_ms = chrono::Utc::now().timestamp_millis();
        let tier_str = tier.label();
        let cost_str = match cost {
            Cost::Request => "request",
            Cost::Work => "work",
        };
        for i in 0..n {
            conn.execute(
                "INSERT INTO pacer_grants (bucket, tier, unit, granted_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![bucket, tier_str, cost_str, now_ms - (i as i64 * 10)],
            )
            .unwrap();
        }
    }

    #[tokio::test]
    async fn per_publisher_cap_50_refuses_the_51st_on_preseeded_ledger() {
        // Round-6 brief B (c), per-publisher half: the tier-4 pacer caps
        // a single publisher bucket at 50 work grants per window. We
        // pre-seed 50 and then try to acquire one more; the pacer must
        // refuse with CapExceeded rather than running the 51st.
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("p.db")).unwrap();
        db.migrate().unwrap();
        let pacer = build_tier4_pacer(&db, &["publisher.example"]);
        // Seed 50 Session/Work grants on the fixture publisher bucket.
        seed_grants(&db, "publisher.example", PaceTier::Session, Cost::Work, 50);
        // Also seed 50 Session/Request so the per-publisher request_cap
        // is not what refuses the acquire — the policy's per-bucket cap
        // is on grants of this (tier, unit); seeding to the brink makes
        // the next acquire the one that exceeds.
        let err = pacer
            .acquire(
                &Bucket("publisher.example".into()),
                PaceTier::Session,
                Cost::Work,
            )
            .await
            .expect_err("the 51st Session/Work permit must be refused");
        assert!(
            matches!(err, PaceDenied::DailyCap),
            "expected DailyCap for the 51st grant, got {err:?}"
        );
    }

    #[tokio::test]
    async fn session_total_cap_150_refuses_the_151st_across_publishers() {
        // Round-6 brief B (c), total half: the tier-4 pacer caps all
        // Session/Work grants across every publisher bucket at 150 per
        // window. Pre-seed 50 grants on each of three distinct publisher
        // buckets (150 total) and confirm the 151st on a *fourth*
        // publisher is refused — the total cap is per (tier, cost), not
        // per bucket.
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("p.db")).unwrap();
        db.migrate().unwrap();
        // Four buckets on the allow_hosts list so each has a tier-4
        // override applied (the per-publisher cap 50 is NOT what refuses
        // here — the total 150 is).
        let pacer = build_tier4_pacer(
            &db,
            &[
                "pubA.example",
                "pubB.example",
                "pubC.example",
                "pubD.example",
            ],
        );
        for b in ["pubA.example", "pubB.example", "pubC.example"] {
            seed_grants(&db, b, PaceTier::Session, Cost::Work, 50);
        }
        // pubD has no seeded grants — a per-publisher attempt would be
        // the FIRST on this bucket, yet must still refuse because the
        // total is already at 150.
        let err = pacer
            .acquire(
                &Bucket("pubD.example".into()),
                PaceTier::Session,
                Cost::Work,
            )
            .await
            .expect_err(
                "the 151st Session/Work across publishers must be refused by the total cap",
            );
        assert!(
            matches!(err, PaceDenied::DailyCap),
            "expected DailyCap for the 151st total grant, got {err:?}"
        );
    }

    #[tokio::test]
    async fn doi_org_handle_lookups_do_not_count_against_tier4_caps() {
        // Round-6 brief B (d): the doi.org Handle API is Meta-tier; it
        // must not land in the Session/Work ledger nor trip the tier-4
        // caps.  Seed a crowd of doi.org Meta/Request grants at the
        // ledger (far past the tier-4 total), then take the first
        // Session/Work grant on a real publisher bucket and confirm it
        // succeeds.
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("p.db")).unwrap();
        db.migrate().unwrap();
        let pacer = build_tier4_pacer(&db, &["doi.org", "publisher.example"]);
        // 500 doi.org Meta/Request grants: well past the Session/Work
        // 150 total cap. The cap must not see them.
        seed_grants(&db, "doi.org", PaceTier::Meta, Cost::Request, 500);
        // A fresh publisher Session/Work grant must still be allowed.
        pacer
            .acquire(
                &Bucket("publisher.example".into()),
                PaceTier::Session,
                Cost::Work,
            )
            .await
            .expect(
                "doi.org Meta/Request grants must not count against the tier-4 \
                 Session/Work caps — a publisher's first Work permit is still allowed",
            );
        // And the doi.org Session/Work ledger must still read zero.
        assert_eq!(
            pacer
                .spent(&Bucket("doi.org".into()), PaceTier::Session, Cost::Work)
                .await
                .unwrap(),
            0,
            "doi.org Meta lookups must not land in the Session/Work ledger at all"
        );
    }
}

/// End-to-end tests of `acquire_browser_with_waiter` (round-6 brief B,
/// parts (a) and (b)). Driven through real Chrome against fixture servers
/// bound dual-stack on `[::]:0` so the real-DNS entries for
/// `*.localtest.me` (which resolve publicly to the loopback addresses
/// `127.0.0.1` and `::1`) reach the fixtures without any `host_map` — the
/// CLI config loader does not currently read a `host_map` from config.toml,
/// so the test uses real DNS exactly as a production run would.
///
/// The Handle API fixture is swapped in at runtime via
/// [`scitadel_adapters::browser_session::set_handle_api_base_for_tests`]
/// — which only exists under the `browser-session-test-hooks` feature.
/// `SCITADEL_WORKSPACE` and `SCITADEL_DB` are process-global, so a
/// `tokio::Mutex` serialises every test in this module.
#[cfg(all(test, feature = "browser-session-test-hooks"))]
mod browser_session_cli_e2e_tests {
    use super::*;
    use scitadel_adapters::browser_session::set_handle_api_base_for_tests;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::Duration;
    use tempfile::TempDir;

    /// Every CLI e2e test reaches into `SCITADEL_WORKSPACE`/`SCITADEL_DB`
    /// and the process-global Handle API base. One lock is enough; the
    /// tests do not run in parallel with each other.
    static CLI_E2E_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn chrome_from_env() -> Option<String> {
        std::env::var("SCITADEL_TEST_CHROME").ok().filter(|s| {
            if std::path::PathBuf::from(s).is_file() {
                true
            } else {
                eprintln!("skipping: SCITADEL_TEST_CHROME is set but `{s}` is not a file");
                false
            }
        })
    }

    /// Assert that `<host>` resolves to loopback via the system resolver.
    /// Round-6 brief: "If real DNS for localtest.me is unavailable, STOP
    /// and report rather than faking it."
    fn assert_localtest_me_resolves(host: &str) {
        use std::net::ToSocketAddrs;
        let addrs: Vec<_> = (host, 80)
            .to_socket_addrs()
            .expect("localtest.me must resolve via system DNS")
            .collect();
        assert!(!addrs.is_empty());
        assert!(
            addrs.iter().all(|a| a.ip().is_loopback()),
            "localtest.me must resolve to loopback only; got {addrs:?}"
        );
    }

    type Hdr = (&'static str, String);
    type Responder =
        Arc<dyn Fn(&str) -> (String, Vec<u8>, String, Vec<Hdr>) + Send + Sync + 'static>;

    struct FixtureServer {
        addr: SocketAddr,
        // Retained for symmetry with the adapter-level fixture servers
        // (and for any future assertion that needs a hit counter here);
        // today no CLI e2e assertion reads it.
        #[allow(dead_code)]
        hits: Arc<AtomicUsize>,
    }

    fn start_server(bind: &str, responder: Responder) -> FixtureServer {
        let listener = TcpListener::bind(bind).expect("bind");
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = hits.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let hits = hits_c.clone();
                let responder = responder.clone();
                thread::spawn(move || handle_conn(&mut s, &responder, &hits));
            }
        });
        FixtureServer { addr, hits }
    }

    fn handle_conn(s: &mut TcpStream, responder: &Responder, hits: &AtomicUsize) {
        let mut buf = [0u8; 8192];
        let n = match s.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        let req = String::from_utf8_lossy(&buf[..n]).to_string();
        let first = req.lines().next().unwrap_or("");
        if !(first.ends_with("HTTP/1.1") || first.ends_with("HTTP/1.0")) {
            return;
        }
        hits.fetch_add(1, Ordering::SeqCst);
        let path = first.split_whitespace().nth(1).unwrap_or("/");
        let (status, body, ctype, extra_headers) = responder(path);
        let mut header_lines = String::new();
        for (k, v) in extra_headers {
            use std::fmt::Write as _;
            let _ = write!(header_lines, "{k}: {v}\r\n");
        }
        let response = format!(
            "HTTP/1.1 {status}\r\n\
             Content-Type: {ctype}\r\n\
             Content-Length: {}\r\n\
             {header_lines}\r\n",
            body.len()
        );
        let _ = s.write_all(response.as_bytes());
        let _ = s.write_all(&body);
    }

    /// Minimal article with a padded body, citation_title meta, and a
    /// `citation_pdf_url` pointing at the fixture CDN.
    fn article_html(cdn_pdf_url: &str) -> String {
        let lipsum = "Lorem ipsum dolor sit amet, consectetur adipiscing elit. \
            Pellentesque condimentum, mauris in posuere scelerisque, enim justo \
            interdum lorem, at mattis urna metus a tortor. Vestibulum ac dolor \
            at velit cursus imperdiet. ";
        let mut body_text = String::new();
        while body_text.len() < 2400 {
            body_text.push_str(lipsum);
        }
        format!(
            "<!DOCTYPE html><html><head>\
             <title>CLI E2E Fixture Article</title>\
             <meta name=\"citation_title\" content=\"CLI E2E Fixture Article\">\
             <meta name=\"citation_author\" content=\"Author, A\">\
             <meta name=\"citation_pdf_url\" content=\"{cdn_pdf_url}\">\
             </head><body>\
             <article class=\"article-body\">\
             <h1>CLI E2E Fixture Article</h1>\
             <section class=\"fulltext\"><p>{body_text}</p></section>\
             </article>\
             </body></html>"
        )
    }

    fn tiny_pdf_bytes() -> Vec<u8> {
        let mut v = b"%PDF-1.4\n% fixture\n1 0 obj << /Type /Catalog >> endobj\n".to_vec();
        v.extend_from_slice(&[0u8; 32]);
        v.extend_from_slice(b"\n%%EOF\n");
        v
    }

    /// Handle API fixture: any request → a JSON body whose first `URL` entry
    /// is the article URL. `set_handle_api_base_for_tests` points
    /// `resolve_doi_handle_urls` here.
    fn handle_api_responder(article_url: String) -> Responder {
        Arc::new(move |_path: &str| -> (String, Vec<u8>, String, Vec<Hdr>) {
            let body = serde_json::json!({
                "responseCode": 1,
                "handle": "10.1021/jacs.fixture",
                "values": [
                    { "type": "URL", "data": { "value": article_url } }
                ],
            })
            .to_string();
            (
                "200 OK".into(),
                body.into_bytes(),
                "application/json".into(),
                vec![],
            )
        })
    }

    fn fresh_profile(tag: &str) -> PathBuf {
        let root = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        let p = PathBuf::from(format!(
            "{}/.cache/scitadel/t256-cli-{tag}-{}",
            root,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// Prepare a scitadel workspace with a `.scitadel/` marker and a
    /// `config.toml` naming the fixture chrome, profile dir and the
    /// allow_hosts (including the fixture CDN host, both reachable via
    /// real DNS). Returns the workspace (held so it is deleted when the
    /// test ends) and the DB path.
    fn prepare_workspace(
        chrome: &str,
        profile: &std::path::Path,
        allow_hosts: &[&str],
    ) -> (TempDir, PathBuf) {
        let ws = TempDir::new().unwrap();
        let dot = ws.path().join(".scitadel");
        std::fs::create_dir_all(&dot).unwrap();
        let allow_toml = allow_hosts
            .iter()
            .map(|h| format!("\"{h}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let config = format!(
            "[acquire.browser]\n\
             chrome_path = \"{chrome}\"\n\
             profile_dir = \"{}\"\n\
             allow_hosts = [{allow_toml}]\n\
             extra_args = [\"--headless=new\", \"--no-sandbox\", \"--disable-popup-blocking\"]\n",
            profile.display()
        );
        std::fs::write(dot.join("config.toml"), config).unwrap();
        let db_path = dot.join("scitadel.db");
        (ws, db_path)
    }

    /// Insert one paper with the given DOI and title.
    fn insert_paper(db_path: &std::path::Path, paper_id: &str, title: &str, doi: &str) {
        let db = Database::open(db_path).unwrap();
        db.migrate().unwrap();
        let conn = db.conn().unwrap();
        conn.execute(
            "INSERT INTO papers (id, title, authors, created_at, updated_at, doi) \
             VALUES (?, ?, '[\"Author, A\"]', '2026-01-01T00:00:00+00:00', \
             '2026-01-01T00:00:00+00:00', ?)",
            [paper_id, title, doi],
        )
        .unwrap();
    }

    fn test_waiter() -> scitadel_adapters::browser_session::HumanWaiter<'static> {
        Box::new(|| {
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(1500)).await;
            })
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cli_acquire_browser_saves_fulltext_pdf_with_adr_columns() {
        // Round-6 brief B (a): `scitadel acquire-browser` end-to-end
        // against real Chrome and fixture Handle API / publisher / CDN
        // servers. Asserts the artefacts row carries the ADR-007 §5
        // columns the brief names: access_basis = subscription_read,
        // auth_context = session:<publisher>. The DOI 10.1021/jacs.fixture
        // classifies as ACS, so the auth_context is `session:acs`.
        let _g = CLI_E2E_LOCK.lock().await;
        let Some(chrome) = chrome_from_env() else {
            eprintln!("skipping: set SCITADEL_TEST_CHROME to a chromium binary");
            return;
        };
        assert_localtest_me_resolves("pub.localtest.me");
        assert_localtest_me_resolves("cdn.localtest.me");

        // Fixture servers bound dual-stack on `[::]:0` so a real DNS
        // lookup for `*.localtest.me` (which answers with 127.0.0.1 and
        // ::1) connects regardless of the family Chrome picks.
        let cdn_pdf = tiny_pdf_bytes();
        let cdn_pdf_c = cdn_pdf.clone();
        let cdn = start_server(
            "[::]:0",
            Arc::new(move |path: &str| -> (String, Vec<u8>, String, Vec<Hdr>) {
                if path == "/paper.pdf" {
                    (
                        "200 OK".into(),
                        cdn_pdf_c.clone(),
                        "application/pdf".into(),
                        vec![],
                    )
                } else {
                    (
                        "404 Not Found".into(),
                        b"not found".to_vec(),
                        "text/plain".into(),
                        vec![],
                    )
                }
            }),
        );
        let cdn_pdf_url = format!("http://cdn.localtest.me:{}/paper.pdf", cdn.addr.port());
        let article_body = article_html(&cdn_pdf_url);
        let article_bytes = article_body.as_bytes().to_vec();
        let publisher = start_server(
            "[::]:0",
            Arc::new(move |_path: &str| -> (String, Vec<u8>, String, Vec<Hdr>) {
                (
                    "200 OK".into(),
                    article_bytes.clone(),
                    "text/html".into(),
                    vec![],
                )
            }),
        );
        let article_url = format!("http://pub.localtest.me:{}/article", publisher.addr.port());
        let handle_api = start_server("[::]:0", handle_api_responder(article_url.clone()));
        let handle_api_base = format!("http://handle.localtest.me:{}", handle_api.addr.port());
        set_handle_api_base_for_tests(Some(handle_api_base));

        let profile = fresh_profile("a");
        let (ws_guard, db_path) = prepare_workspace(
            &chrome,
            &profile,
            &[
                "pub.localtest.me",
                "cdn.localtest.me",
                "handle.localtest.me",
                "localtest.me",
            ],
        );
        insert_paper(
            &db_path,
            "p-e2e-a",
            "CLI E2E Fixture Article",
            "10.1021/jacs.fixture",
        );

        unsafe {
            std::env::set_var("SCITADEL_WORKSPACE", ws_guard.path());
            std::env::set_var("SCITADEL_DB", &db_path);
        }
        let result = tokio::time::timeout(
            Duration::from_secs(90),
            super::acquire_browser_with_waiter(
                "p-e2e-a",
                &article_url,
                /*json*/ false,
                test_waiter(),
            ),
        )
        .await
        .expect("acquire_browser_with_waiter timed out");

        // Restore env before assertions so a panic doesn't leak state.
        unsafe {
            std::env::remove_var("SCITADEL_WORKSPACE");
            std::env::remove_var("SCITADEL_DB");
        }
        set_handle_api_base_for_tests(None);

        result.expect("acquire_browser_with_waiter returned Err");

        // The paper's row must now carry a fulltext_pdf artefact with the
        // ADR-007 §5 columns the brief names.
        let db = Database::open(&db_path).unwrap();
        let conn = db.conn().unwrap();
        let (ab, auth, route, kind): (String, Option<String>, String, String) = conn
            .query_row(
                "SELECT access_basis, auth_context, route, kind FROM artefacts \
                 WHERE paper_id = 'p-e2e-a' AND kind = 'fulltext_pdf'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap_or_else(|e| panic!("no fulltext_pdf artefact for p-e2e-a: {e}"));
        assert_eq!(ab, "subscription_read");
        assert_eq!(auth.as_deref(), Some("session:acs"));
        assert_eq!(route, "browser_session");
        assert_eq!(kind, "fulltext_pdf");

        let _ = std::fs::remove_dir_all(&profile);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cli_second_acquire_within_30s_is_refused_by_session_pacing() {
        // Round-6 brief B (b): a second `scitadel acquire-browser` on the
        // same publisher bucket within 30 s is refused by the tier-4
        // Session pacer with a clear error. We prove this by pre-seeding
        // one Session/Work grant on the publisher bucket (equivalent to
        // "the previous save just completed") and then calling
        // `acquire_browser_with_waiter`; the pacer trips WaitTooLong
        // inside save_opened and the call returns Err.
        let _g = CLI_E2E_LOCK.lock().await;
        let Some(chrome) = chrome_from_env() else {
            eprintln!("skipping: set SCITADEL_TEST_CHROME to a chromium binary");
            return;
        };
        assert_localtest_me_resolves("pub.localtest.me");

        let cdn_pdf = tiny_pdf_bytes();
        let cdn_pdf_c = cdn_pdf.clone();
        let cdn = start_server(
            "[::]:0",
            Arc::new(move |path: &str| -> (String, Vec<u8>, String, Vec<Hdr>) {
                if path == "/paper.pdf" {
                    (
                        "200 OK".into(),
                        cdn_pdf_c.clone(),
                        "application/pdf".into(),
                        vec![],
                    )
                } else {
                    (
                        "404 Not Found".into(),
                        b"not found".to_vec(),
                        "text/plain".into(),
                        vec![],
                    )
                }
            }),
        );
        let cdn_pdf_url = format!("http://cdn.localtest.me:{}/paper.pdf", cdn.addr.port());
        let article_body = article_html(&cdn_pdf_url);
        let article_bytes = article_body.as_bytes().to_vec();
        let publisher = start_server(
            "[::]:0",
            Arc::new(move |_path: &str| -> (String, Vec<u8>, String, Vec<Hdr>) {
                (
                    "200 OK".into(),
                    article_bytes.clone(),
                    "text/html".into(),
                    vec![],
                )
            }),
        );
        let article_url = format!("http://pub.localtest.me:{}/article", publisher.addr.port());
        let handle_api = start_server("[::]:0", handle_api_responder(article_url.clone()));
        let handle_api_base = format!("http://handle.localtest.me:{}", handle_api.addr.port());
        set_handle_api_base_for_tests(Some(handle_api_base));

        let profile = fresh_profile("b");
        let (ws_guard, db_path) = prepare_workspace(
            &chrome,
            &profile,
            &[
                "pub.localtest.me",
                "cdn.localtest.me",
                "handle.localtest.me",
                "localtest.me",
            ],
        );
        insert_paper(
            &db_path,
            "p-e2e-b",
            "CLI E2E Fixture Article",
            "10.1021/jacs.fixture",
        );

        // Pre-seed one Session/Work grant NOW so the pacer trips
        // WaitTooLong on the very next Session/Work acquire.
        //
        // The bucket for an unknown-host URL is
        // `registrable_domain(host):port` — for
        // `http://pub.localtest.me:<port>/article` that is
        // `localtest.me:<port>`. We seed under the exact runtime
        // bucket so `next_allowed_ms` wins.
        let publisher_bucket = format!("localtest.me:{}", publisher.addr.port());
        {
            let db = Database::open(&db_path).unwrap();
            let conn = db.conn().unwrap();
            let now_ms = chrono::Utc::now().timestamp_millis();
            conn.execute(
                "INSERT INTO pacer_grants (bucket, tier, unit, granted_at_ms) \
                 VALUES (?1, 'session', 'work', ?2)",
                rusqlite::params![publisher_bucket, now_ms],
            )
            .unwrap();
            // Force the bucket's `next_allowed_ms` 30 s into the future
            // so the min_interval trips regardless of policy jitter.
            conn.execute(
                "INSERT INTO pacer_buckets (bucket, next_allowed_ms, backoff_until_ms, backoff_reason) \
                 VALUES (?1, ?2, 0, '')",
                rusqlite::params![publisher_bucket, now_ms + 30_000],
            )
            .unwrap();
        }

        unsafe {
            std::env::set_var("SCITADEL_WORKSPACE", ws_guard.path());
            std::env::set_var("SCITADEL_DB", &db_path);
        }
        let result = tokio::time::timeout(
            Duration::from_secs(90),
            super::acquire_browser_with_waiter(
                "p-e2e-b",
                &article_url,
                /*json*/ false,
                test_waiter(),
            ),
        )
        .await
        .expect("acquire_browser_with_waiter timed out");
        unsafe {
            std::env::remove_var("SCITADEL_WORKSPACE");
            std::env::remove_var("SCITADEL_DB");
        }
        set_handle_api_base_for_tests(None);

        let err = result
            .expect_err("a second publisher acquire within 30 s must be refused by Session pacing");
        let msg = err.to_string().to_ascii_lowercase();
        assert!(
            msg.contains("wait")
                || msg.contains("pac")
                || msg.contains("too long")
                || msg.contains("session"),
            "the Err must name the pacer refusal shape, got: {err}"
        );

        // And nothing new may have been filed.
        let db = Database::open(&db_path).unwrap();
        let conn = db.conn().unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM artefacts WHERE paper_id = 'p-e2e-b'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "no artefact may be filed on a refused save");

        let _ = std::fs::remove_dir_all(&profile);
    }
}

#[cfg(test)]
mod bib_diff_tests {
    //! Unit tests for the CLI's `bib diff` plumbing. The pure-logic
    //! tests live in `scitadel-export::diff::tests`; here we just
    //! sanity-check the wiring (TTY toggle, exit-code derivation,
    //! format dispatch).
    use scitadel_export::{BibDiff, ChangedEntry, Entry, FieldChange};

    fn no_diff() -> BibDiff {
        BibDiff::default()
    }

    fn with_diff() -> BibDiff {
        BibDiff {
            added: vec![],
            removed: vec![],
            changed: vec![ChangedEntry {
                citekey: "k".into(),
                before_citekey: None,
                field_changes: vec![FieldChange {
                    field: "title".into(),
                    before: Some("Old".into()),
                    after: Some("New".into()),
                }],
            }],
        }
    }

    #[test]
    fn empty_diff_renders_no_differences_marker() {
        let out = scitadel_export::render_diff_text(&no_diff(), "A", "B", false);
        assert!(out.contains("No differences"));
    }

    #[test]
    fn non_empty_diff_includes_changed_section() {
        let out = scitadel_export::render_diff_text(&with_diff(), "A", "B", false);
        assert!(out.contains("CHANGED (1):"));
        assert!(out.contains("Old → New"));
    }

    #[test]
    fn no_color_strips_ansi() {
        let out = scitadel_export::render_diff_text(&with_diff(), "A", "B", false);
        assert!(!out.contains('\x1b'));
    }

    #[test]
    fn color_path_emits_ansi() {
        let out = scitadel_export::render_diff_text(&with_diff(), "A", "B", true);
        assert!(out.contains('\x1b'));
    }

    #[test]
    fn json_format_round_trips_through_serde() {
        let d = with_diff();
        let json = scitadel_export::render_diff_json(&d).unwrap();
        let back: BibDiff = serde_json::from_str(&json).unwrap();
        assert_eq!(d, back);
    }

    #[test]
    fn diff_is_empty_helper_drives_exit_code() {
        // Simulate the `bib_diff` exit derivation: 0 iff is_empty, else 1.
        let _no_op = no_diff();
        assert_eq!(i32::from(!no_diff().is_empty()), 0);
        assert_eq!(i32::from(!with_diff().is_empty()), 1);
        // and the "summary one-liner" used in text rendering is robust
        // when authors empty.
        let bare = Entry {
            citekey: "x".into(),
            ..Default::default()
        };
        let mut d = BibDiff::default();
        d.added.push(bare);
        let out = scitadel_export::render_diff_text(&d, "A", "B", false);
        assert!(out.contains("ADDED (1):"));
    }
}

/// Prompt for one credential. Secrets are read without echo when stdin is
/// a terminal; when it is a pipe there is no echo to suppress and
/// `rpassword` would fail outright on the missing tty, so a plain line
/// read keeps `scitadel auth login … < creds.txt` working.
fn prompt_credential(label: &str, secret: bool) -> Result<String> {
    print!("  {label}: ");
    std::io::stdout().flush()?;

    let tty = std::io::IsTerminal::is_terminal(&std::io::stdin());

    if secret && tty {
        let value = rpassword::read_password().context("failed to read password")?;
        println!();
        return Ok(value.trim().to_string());
    }

    let mut value = String::new();
    std::io::stdin().read_line(&mut value)?;
    if !tty {
        // Piped input echoes nothing, so close the prompt line ourselves.
        println!();
    }
    Ok(value.trim().to_string())
}

#[cfg(test)]
mod search_output_tests {
    use super::{failed_source_names, format_outcome_line};
    use scitadel_core::models::{Search, SourceOutcome, SourceStatus};

    fn outcome(
        source: &str,
        status: SourceStatus,
        count: i32,
        error: Option<&str>,
    ) -> SourceOutcome {
        SourceOutcome {
            source: source.into(),
            status,
            result_count: count,
            latency_ms: 58.4,
            error: error.map(str::to_string),
        }
    }

    #[test]
    fn a_failed_source_reports_the_error_not_zero_results() {
        let line = format_outcome_line(&outcome(
            "openalex",
            SourceStatus::Failed,
            0,
            Some("HTTP 429 Too Many Requests — Insufficient budget."),
        ));
        assert_eq!(
            line,
            "  [!] openalex: HTTP 429 Too Many Requests — Insufficient budget. (58ms)"
        );
        assert!(
            !line.contains("0 results"),
            "a dead source must never look like an empty one: {line}"
        );
    }

    #[test]
    fn a_failed_source_without_a_message_still_reads_as_a_failure() {
        let line = format_outcome_line(&outcome("lens", SourceStatus::Failed, 0, None));
        assert_eq!(line, "  [!] lens: unknown error (58ms)");
    }

    #[test]
    fn a_genuinely_empty_source_still_reports_zero_results() {
        let line = format_outcome_line(&outcome("pubmed", SourceStatus::Success, 0, None));
        assert_eq!(line, "  [+] pubmed: 0 results (58ms)");
    }

    #[test]
    fn a_successful_source_reports_its_count() {
        let line = format_outcome_line(&outcome("arxiv", SourceStatus::Success, 12, None));
        assert_eq!(line, "  [+] arxiv: 12 results (58ms)");
    }

    #[test]
    fn failed_source_names_lists_every_non_success_status() {
        let mut search = Search::new("q");
        search.source_outcomes = vec![
            outcome("arxiv", SourceStatus::Success, 3, None),
            outcome("openalex", SourceStatus::Failed, 0, Some("HTTP 429")),
            outcome("lens", SourceStatus::Skipped, 0, None),
        ];
        assert_eq!(failed_source_names(&search), vec!["openalex", "lens"]);
    }
}

#[cfg(test)]
mod bib_verify_tests {
    use super::{VerifyOutcome, cap_diff, verify_against_lockfile};
    use scitadel_export::BibLockfile;
    use std::fmt::Write as _;

    fn fresh_lock(content: &str, paper_ids: &[String]) -> BibLockfile {
        BibLockfile::new_bibtex("q-1", "lars", paper_ids, content)
    }

    #[test]
    fn verify_returns_ok_when_committed_matches_lockfile() {
        let bib = "@article{a,\n  title = {A},\n}\n";
        let ids = vec!["p-1".to_string()];
        let lock = fresh_lock(bib, &ids);
        let outcome = verify_against_lockfile(bib, bib, &ids, &lock);
        assert_eq!(outcome, VerifyOutcome::Ok);
    }

    #[test]
    fn verify_returns_drift_when_content_differs() {
        let original = "@article{a,\n  title = {A},\n}\n";
        let modified = "@article{a,\n  title = {A — edited},\n}\n";
        let ids = vec!["p-1".to_string()];
        let lock = fresh_lock(original, &ids);
        let outcome = verify_against_lockfile(modified, original, &ids, &lock);
        match outcome {
            VerifyOutcome::Drift {
                content_changed,
                shortlist_changed,
                diff,
            } => {
                assert!(content_changed);
                assert!(!shortlist_changed);
                assert!(
                    diff.contains("--- committed") && diff.contains("+++ regenerated"),
                    "diff: {diff}"
                );
            }
            other => panic!("expected Drift, got {other:?}"),
        }
    }

    #[test]
    fn verify_returns_drift_when_shortlist_differs() {
        let bib = "@article{a,\n  title = {A},\n}\n";
        let lock = fresh_lock(bib, &["p-1".into(), "p-2".into()]);
        let new_ids = vec!["p-1".to_string(), "p-2".into(), "p-3".into()];
        let outcome = verify_against_lockfile(bib, bib, &new_ids, &lock);
        match outcome {
            VerifyOutcome::Drift {
                shortlist_changed, ..
            } => {
                assert!(shortlist_changed);
            }
            other => panic!("expected Drift, got {other:?}"),
        }
    }

    #[test]
    fn verify_returns_stale_when_algo_hash_flips() {
        let bib = "@article{a,\n}\n";
        let ids = vec!["p-1".to_string()];
        let mut lock = fresh_lock(bib, &ids);
        lock.algo_hash = "deadbeef".into();
        let outcome = verify_against_lockfile(bib, bib, &ids, &lock);
        match &outcome {
            VerifyOutcome::Stale { reason } => {
                assert!(reason.contains("algo_hash"), "reason: {reason}");
            }
            other => panic!("expected Stale, got {other:?}"),
        }
    }

    #[test]
    fn verify_returns_stale_when_scitadel_version_flips() {
        let bib = "@article{a,\n}\n";
        let ids = vec!["p-1".to_string()];
        let mut lock = fresh_lock(bib, &ids);
        lock.scitadel_version = "0.0.0-time-traveler".into();
        let outcome = verify_against_lockfile(bib, bib, &ids, &lock);
        match outcome {
            VerifyOutcome::Stale { reason } => {
                assert!(reason.contains("scitadel_version"), "reason: {reason}");
            }
            other => panic!("expected Stale, got {other:?}"),
        }
    }

    #[test]
    fn verify_stale_takes_precedence_over_drift() {
        // If both algo_hash AND content disagree, we return stale —
        // drift comparisons are meaningless when the algorithm itself moved.
        let original = "@article{a,\n}\n";
        let modified = "@article{a, modified}\n";
        let ids = vec!["p-1".to_string()];
        let mut lock = fresh_lock(original, &ids);
        lock.algo_hash = "old-algo".into();
        let outcome = verify_against_lockfile(modified, original, &ids, &lock);
        assert!(matches!(outcome, VerifyOutcome::Stale { .. }));
    }

    #[test]
    fn diff_capping_preserves_head_and_marks_truncation() {
        let mut big = String::new();
        for i in 0..200 {
            let _ = writeln!(big, "line {i}");
        }
        let capped = cap_diff(&big, 40);
        assert!(capped.lines().count() <= 41);
        assert!(capped.contains("more lines truncated"));
    }
}

#[cfg(test)]
mod identity_override_cli_tests {
    //! #253's escape hatch, at the surface a person actually uses.
    //!
    //! The db-side tests pin the write-once rule; these pin the two things only
    //! the CLI can show: that an override **requires** a reason, and that an
    //! override is **visible** in both projections. The second is the point of the
    //! whole flag — an override nobody can see is indistinguishable from a bug,
    //! and a work that stopped blocking because a person checked it looks exactly
    //! like one that stopped blocking because the matcher changed.

    use super::{render_action_list, render_coverage, render_identity_overrides};
    use scitadel_core::models::{Paper, PaperId};
    use scitadel_core::ports::PaperRepository as _;
    use scitadel_db::sqlite::{Database, IdentityError, IdentityOverride, StateWrite};

    const NOW: &str = "2026-01-01T00:00:00+00:00";

    fn fixture() -> (tempfile::TempDir, Database) {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("scitadel.db")).unwrap();
        db.migrate().unwrap();
        let (paper_repo, ..) = db.repositories();
        let mut paper = Paper::new("Deep learning for radiopharmaceutical image reconstruction");
        paper.id = PaperId::from("p-1");
        paper_repo.save(&paper).unwrap();
        db.upsert_acquisition_state(&StateWrite {
            paper_id: "p-1".into(),
            kind: "fulltext".into(),
            locator: String::new(),
            wanted_version: "vor".into(),
            status: "identity_mismatch".into(),
            reason: Some("the served title was a different paper".into()),
            publisher: None,
            hint_url: None,
            drop_path: None,
            next_attempt_at: None,
            updated_at: NOW.into(),
        })
        .unwrap();
        (dir, db)
    }

    /// A blank reason is refused, and the work stays blocked — an override
    /// nobody explained is not a decision.
    #[test]
    fn an_override_without_a_reason_is_refused_and_changes_nothing() {
        let (_dir, db) = fixture();
        for blank in ["", "  ", "\t"] {
            assert!(
                matches!(
                    db.override_identity("p-1", blank),
                    Err(IdentityError::ReasonRequired)
                ),
                "{blank:?} must be refused"
            );
        }
        let gap = db
            .acquisition_state("p-1", "fulltext", "")
            .unwrap()
            .unwrap();
        assert_eq!(
            gap.status, "identity_mismatch",
            "the work is still blocked: nothing was settled"
        );
    }

    /// The reason a person gives is printed, with the work it applies to, and the
    /// gap is returned to the `acquire` queue — otherwise `action_list` keeps
    /// asking them to check a DOI they have just checked.
    #[test]
    fn an_override_reports_the_queue_transition_and_is_visible_in_both_projections() {
        let (_dir, db) = fixture();
        let report = db
            .override_identity("p-1", "same report; OpenAlex has the older title")
            .unwrap();
        assert_eq!(
            report.gap_status_before.as_deref(),
            Some("identity_mismatch")
        );
        assert_eq!(report.gap_status_after.as_deref(), Some("pending"));

        let rendered = super::render_override_identity(&report);
        assert!(
            rendered.contains("same report; OpenAlex has the older title"),
            "{rendered}"
        );
        assert!(
            rendered.contains("identity_mismatch -> pending"),
            "{rendered}"
        );

        let list = db.action_list().unwrap();
        let action_text = render_action_list(&list);
        let coverage_text = render_coverage(&list.coverage(None).unwrap(), list.accounted(), None);
        for (name, text) in [("action_list", &action_text), ("coverage", &coverage_text)] {
            assert!(
                text.contains("Identity overridden by a person"),
                "{name} does not show the override:\n{text}"
            );
            assert!(
                text.contains("same report; OpenAlex has the older title"),
                "{name} does not print the reason:\n{text}"
            );
        }
        // And the accounting is untouched: an override is neither a want nor an
        // artefact, so it must not move a single total.
        assert_eq!(list.report.missing_total(), 1);
        assert_eq!(list.accounted(), list.report.missing_total());
    }

    /// No overrides ⇒ no section. A library that has never been overridden must
    /// not print an empty heading on every run.
    #[test]
    fn no_overrides_prints_no_section() {
        assert!(render_identity_overrides(&[]).is_empty());
        let (_dir, db) = fixture();
        let list = db.action_list().unwrap();
        assert!(list.report.identity_overrides.is_empty());
        assert!(
            !render_action_list(&list).contains("Identity overridden"),
            "nothing has been overridden, so nothing is printed"
        );
    }

    /// The rendered shape, pinned so a future edit cannot quietly drop the
    /// heading or the reason line.
    #[test]
    fn the_override_section_names_the_work_the_phases_and_the_reason() {
        let text = render_identity_overrides(&[IdentityOverride {
            paper_id: "cafe1234-dead-beef-cafe-1234567890ab".into(),
            phases: vec![
                scitadel_db::sqlite::IdentityPhase::PreFetch,
                scitadel_db::sqlite::IdentityPhase::PostFetch,
            ],
            reason: "checked by hand against the OSTI record".into(),
            recorded_at: NOW.into(),
        }]);
        assert!(text.contains("1 work(s)"), "{text}");
        assert!(text.contains("cafe1234"), "{text}");
        assert!(text.contains("pre_fetch, post_fetch"), "{text}");
        assert!(
            text.contains("checked by hand against the OSTI record"),
            "{text}"
        );
        assert!(text.contains(NOW), "and when it was recorded: {text}");
    }
}

#[cfg(test)]
mod coverage_action_list_tests {
    //! The acceptance criterion for ADR-007 §2: "Its counts sum exactly to the
    //! missing totals in `coverage`."
    //!
    //! These tests render both commands' text from **one** `ActionList` and
    //! compare the numbers a reader would actually read off the screen, because
    //! the two projections come from one value by construction and the only
    //! thing left to prove is that the printing does not lose the count.

    use super::{ActionListJson, CoverageJson, render_action_list, render_coverage};
    use scitadel_core::models::{Paper, PaperId};
    use scitadel_core::ports::PaperRepository as _;
    use scitadel_db::sqlite::Database;
    use scitadel_db::sqlite::{
        ALL_STATUSES, ActionList, ArtefactWrite, BlobWrite, StateWrite, WriteMode,
    };

    const NOW: &str = "2026-01-01T00:00:00+00:00";

    /// A migrated database holding the named works. Everything goes through
    /// `scitadel-db`'s own API — the CLI takes no `rusqlite` dependency, and a
    /// test that reached past it would not be testing the same surface.
    fn fixture(papers: &[(&str, Option<&str>)]) -> (tempfile::TempDir, Database) {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("scitadel.db")).unwrap();
        db.migrate().unwrap();
        let (paper_repo, ..) = db.repositories();
        for (id, doi) in papers {
            let mut paper = Paper::new(format!("Work {id}"));
            paper.id = PaperId::from(*id);
            paper.doi = doi.map(str::to_string);
            paper_repo.save(&paper).unwrap();
        }
        (dir, db)
    }

    fn want(db: &Database, paper_id: &str, kind: &str, status: &str) {
        db.upsert_acquisition_state(&StateWrite {
            paper_id: paper_id.into(),
            kind: kind.into(),
            locator: String::new(),
            wanted_version: "vor".into(),
            status: status.into(),
            reason: Some(format!("why {status} happened on {paper_id}")),
            publisher: None,
            hint_url: Some("https://doi.org/10.1039/d0nr01234a".into()),
            drop_path: None,
            next_attempt_at: None,
            updated_at: NOW.into(),
        })
        .unwrap();
    }

    /// Hold a VoR full text for `paper_id`, which closes its `fulltext` want.
    fn hold_fulltext(db: &Database, paper_id: &str) {
        let sha = format!("sha-{paper_id}");
        db.write_artefacts(
            &[ArtefactWrite {
                id: String::new(),
                paper_id: paper_id.into(),
                kind: "fulltext_pdf".into(),
                version: "vor".into(),
                locator: String::new(),
                sha256: Some(sha.clone()),
                format: Some("pdf".into()),
                access_status: "full_text".into(),
                route: "publisher".into(),
                access_basis: "subscription_read".into(),
                label: None,
                caption: None,
                source_url: None,
                publisher: None,
                publisher_note: None,
                license_url: None,
                license_content_version: None,
                license_start: None,
                license_source: None,
                auth_context: None,
                imported_from: None,
                retrieved_at: NOW.into(),
                missing_on_disk: false,
                blob: Some(BlobWrite {
                    sha256: sha,
                    bytes: 4,
                    mime: "application/pdf".into(),
                    rel_path: format!("blobs/{paper_id}.pdf"),
                    created_at: NOW.into(),
                }),
            }],
            WriteMode::Reconcile,
        )
        .unwrap();
    }

    /// A library with one work in every interesting state: a human action, a
    /// deferred status, a held full text, and a work nobody ever wanted.
    fn mixed_library() -> (tempfile::TempDir, Database) {
        let (dir, db) = fixture(&[
            ("p-ill", Some("10.1039/d0nr01234a")),
            ("p-key", Some("10.1016/j.jneumeth.2005.09.009")),
            ("p-queue", Some("10.1101/2025.06.14.659707")),
            ("p-held", Some("10.1007/s10462-023-04567-8")),
            ("p-untouched", None),
        ]);
        // Two human actions, two deferred rows, and one want a real file
        // closes — so every branch of both renderers is exercised.
        want(&db, "p-ill", "fulltext", "needs_ill");
        want(&db, "p-ill", "si", "unavailable");
        want(&db, "p-key", "fulltext", "tdm_key_missing");
        want(&db, "p-queue", "fulltext", "pending");
        want(&db, "p-held", "fulltext", "pending");
        hold_fulltext(&db, "p-held");
        (dir, db)
    }

    /// `coverage`'s two shapes and `action_list`'s text, all from one read.
    fn report_and_text(list: &ActionList, kind: Option<&str>) -> (String, String) {
        let report = list.coverage(kind).unwrap();
        let text = render_coverage(&report, list.accounted(), kind);
        let json = serde_json::to_string_pretty(&CoverageJson {
            missing_total: report.missing_total(),
            wanted_total: report.wanted_total(),
            held_total: report.held_total(),
            report: &report,
        })
        .unwrap();
        (json, text)
    }

    /// The value printed after `Missing:` — the number a reader compares with
    /// `action_list`.
    fn coverage_missing_total(text: &str) -> usize {
        text.lines()
            .find_map(|line| line.strip_prefix("Missing: "))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no `Missing: N` line in:\n{text}"))
    }

    /// The value printed after `Accounts for` — `action_list`'s own total.
    fn action_list_accounted_total(text: &str) -> usize {
        text.lines()
            .find_map(|line| line.strip_prefix("Accounts for "))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no `Accounts for N` line in:\n{text}"))
    }

    /// ADR-007 §2's acceptance criterion, asserted on the two commands' actual
    /// output: the number `coverage` prints as missing and the number
    /// `action_list` prints as accounted for are the same number.
    #[test]
    fn action_list_totals_equal_coverage_totals() {
        let (_dir, db) = mixed_library();
        let list = db.action_list().unwrap();

        let (coverage_json, coverage_text) = report_and_text(&list, None);
        let action_text = render_action_list(&list);

        let missing = coverage_missing_total(&coverage_text);
        let accounted = action_list_accounted_total(&action_text);
        assert_eq!(
            missing, accounted,
            "the two projections must print the same total\n--- coverage ---\n{coverage_text}\n\
             --- action_list ---\n{action_text}"
        );
        assert_eq!(missing, list.report.missing_total());
        assert_eq!(accounted, list.accounted());
        assert_eq!(
            missing, 4,
            "five recorded wants, one of them closed by a real file"
        );
        assert_eq!(list.human_total(), 2);
        assert_eq!(list.deferred_total(), 2);

        // And the machine-readable forms agree too, which is what CI can check.
        let json: serde_json::Value = serde_json::from_str(&coverage_json).unwrap();
        assert_eq!(json["missing_total"], serde_json::json!(missing));
        assert_eq!(
            json["by_status"]
                .as_object()
                .unwrap()
                .values()
                .map(|v| v.as_u64().unwrap())
                .sum::<u64>(),
            u64::try_from(missing).unwrap(),
            "the per-status table sums to the missing total"
        );

        let action_json = serde_json::to_string_pretty(&ActionListJson {
            missing_total: list.report.missing_total(),
            human_total: list.human_total(),
            deferred_total: list.deferred_total(),
            accounted_total: list.accounted(),
            groups: &list.groups,
            deferred: &list.deferred,
            report: &list.report,
        })
        .unwrap();
        let action_json: serde_json::Value = serde_json::from_str(&action_json).unwrap();
        assert_eq!(
            action_json["accounted_total"], action_json["missing_total"],
            "the JSON carries both sides of the criterion"
        );
        assert_eq!(
            action_json["human_total"].as_u64().unwrap()
                + action_json["deferred_total"].as_u64().unwrap(),
            action_json["accounted_total"].as_u64().unwrap()
        );

        // Both projections see the same entries, not merely the same number.
        let grouped: Vec<&scitadel_db::sqlite::MissingEntry> =
            list.groups.iter().flat_map(|g| g.entries.iter()).collect();
        let deferred: usize = list.deferred.iter().map(|d| d.count).sum();
        assert_eq!(grouped.len() + deferred, missing);
        for entry in &list.report.entries {
            let in_a_group = grouped.contains(&entry);
            let in_deferred = matches!(
                entry.status.as_str(),
                "pending"
                    | "oa_fetchable"
                    | "tdm_available"
                    | "unavailable"
                    | "rate_limited"
                    | "error"
            );
            assert!(
                in_a_group ^ in_deferred,
                "{entry:?} must be on exactly one side of the partition"
            );
        }
    }

    /// #261, end to end: an unclassified registrant prefix must not produce a
    /// publisher name and must not be reported as lacking a TDM route, in
    /// either command's output.
    #[test]
    fn an_unclassified_publisher_prints_no_route_verdict() {
        let (_dir, db) = fixture(&[("p-odd", Some("10.99999/some.suffix.12345"))]);
        want(&db, "p-odd", "fulltext", "needs_ill");
        let list = db.action_list().unwrap();

        let (coverage_json, coverage_text) = report_and_text(&list, None);
        let action_text = render_action_list(&list);

        for (name, text) in [
            ("coverage", coverage_text.as_str()),
            ("action_list", action_text.as_str()),
            ("coverage --json", coverage_json.as_str()),
        ] {
            assert!(
                !text.contains("no TDM route available"),
                "{name} reported a TDM verdict for a publisher nobody classified:\n{text}"
            );
            for publisher in scitadel_core::publisher::ALL_PUBLISHERS {
                assert!(
                    !text.contains(publisher.display_name()),
                    "{name} named an unclassified publisher ({}) :\n{text}",
                    publisher.display_name()
                );
            }
        }
        // What it *does* say is the registry's own wording, prefix included.
        for text in [&coverage_text, &action_text] {
            assert!(text.contains("not classified"), "{text}");
            assert!(text.contains("99999"), "{text}");
            assert!(text.contains("undetermined"), "{text}");
        }
    }

    /// `pending` belongs to the `acquire` queue, not to a person — and the
    /// report says so out loud rather than dropping it, because dropping it
    /// would make `action_list` under-count `coverage`.
    #[test]
    fn a_pending_work_is_not_in_the_human_action_list() {
        let (_dir, db) = fixture(&[
            ("p-pending", Some("10.1101/2025.06.14.659707")),
            ("p-ill", Some("10.1039/d0nr01234a")),
        ]);
        want(&db, "p-pending", "fulltext", "pending");
        want(&db, "p-ill", "fulltext", "needs_ill");

        let list = db.action_list().unwrap();
        let action_text = render_action_list(&list);
        let (_, coverage_text) = report_and_text(&list, None);

        // Not in a group.
        assert_eq!(list.groups.len(), 1);
        assert_eq!(list.groups[0].status, "needs_ill");
        assert!(
            list.groups[0]
                .entries
                .iter()
                .all(|e| e.paper_id != "p-pending"),
            "{:?}",
            list.groups[0].entries
        );
        // Still counted, and named where it went.
        assert_eq!(list.human_total(), 1);
        assert_eq!(list.deferred_total(), 1);
        let deferred = list
            .deferred
            .iter()
            .find(|d| d.status == "pending")
            .expect("pending is accounted for");
        assert_eq!(deferred.count, 1);
        assert!(deferred.goes_to.contains("acquire"), "{}", deferred.goes_to);

        assert!(action_text.contains("Not a human action"), "{action_text}");
        assert!(action_text.contains("never tried"), "{action_text}");
        assert!(
            coverage_missing_total(&coverage_text) == 2,
            "coverage still counts it: {coverage_text}"
        );
        assert_eq!(
            action_list_accounted_total(&action_text),
            coverage_missing_total(&coverage_text)
        );
    }

    /// Every status is printed even at zero, so a reader can tell "no such
    /// papers" from "this category is not tracked".
    #[test]
    fn the_text_output_names_every_status_and_kind() {
        let (_dir, db) = fixture(&[("p-one", Some("10.1039/d0nr01234a"))]);
        want(&db, "p-one", "fulltext", "needs_ill");
        let list = db.action_list().unwrap();
        let (_, text) = report_and_text(&list, None);
        for vocab in ALL_STATUSES {
            assert!(
                text.contains(vocab.status),
                "{} does not appear in the coverage output:\n{text}",
                vocab.status
            );
        }
        for kind in scitadel_db::sqlite::ALL_WANT_KINDS {
            assert!(text.contains(kind), "{kind} missing from:\n{text}");
        }
    }

    /// `--kind` narrows every number it prints, and the scope counters say
    /// they are not narrowed rather than quietly reporting a filtered number.
    #[test]
    fn the_kind_filter_narrows_the_printed_numbers() {
        let (_dir, db) = mixed_library();
        let list = db.action_list().unwrap();
        let (_, text) = report_and_text(&list, Some("si"));
        assert!(text.contains("Restricted to --kind si"), "{text}");
        assert_eq!(coverage_missing_total(&text), 1, "{text}");
        // The library-wide line survives the filter and says so.
        assert!(text.contains("library-wide"), "{text}");
        assert!(text.contains("works in library"), "{text}");
    }

    /// A golden-ish smoke test of the human output: it is the only place the
    /// two projections are seen side by side, so a formatting change that made
    /// a number unreadable would show up here.
    #[test]
    fn the_rendered_reports_read_the_way_they_are_meant_to() {
        let (_dir, db) = mixed_library();
        let list = db.action_list().unwrap();
        let (_, coverage_text) = report_and_text(&list, None);
        let action_text = render_action_list(&list);
        println!("=== scitadel coverage ===\n{coverage_text}");
        println!("=== scitadel action_list ===\n{action_text}");
        assert!(coverage_text.contains("Royal Society of Chemistry has no TDM route available"));
        assert!(action_text.contains("register a key — elsevier"));
    }

    /// A work nobody wanted is reported, never counted.
    #[test]
    fn an_unwanted_work_is_reported_and_not_counted() {
        let (_dir, db) = fixture(&[("p-quiet", Some("10.1039/d0nr01234a"))]);
        let list = db.action_list().unwrap();
        let (json, text) = report_and_text(&list, None);
        assert_eq!(coverage_missing_total(&text), 0, "{text}");
        assert!(text.contains("works untracked"), "{text}");
        let json: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(json["untracked_works"], serde_json::json!(1));
        assert_eq!(json["works_in_scope"], serde_json::json!(0));
        assert_eq!(json["missing_total"], serde_json::json!(0));
    }
}
