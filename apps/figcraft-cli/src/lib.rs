//! `figcraft-cli`: FigCraft without a window. Inspect, export, convert and render documents, run
//! command scripts, list commands, serve MCP on stdio, publish code connect mappings to a design
//! file and measure performance. `run` is the
//! whole program, so it can be tested in-process as well as through the binary. The conventions are
//! RFC-0018's: exit 0, 1 (a command failed) or 2 (a usage error), results on stdout,
//! `error: <message>` on stderr.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

/// Writes a line to `$io.out`. A closed pipe (`figcraft-cli commands | head`) is not worth an error:
/// the rest of the output is dropped.
macro_rules! outln {
    ($io:expr) => {
        drop(writeln!($io.out))
    };
    ($io:expr, $($arg:tt)*) => {
        drop(writeln!($io.out, $($arg)*))
    };
}

/// Writes a line to `$io.err`.
macro_rules! errln {
    ($io:expr, $($arg:tt)*) => {
        drop(writeln!($io.err, $($arg)*))
    };
}

mod args;
mod files;
mod perf;

use std::ffi::OsString;
use std::io::Write;

use args::{AgentArgs, Cli, Command, ConnectCommand, RootArgs};
use serde_json::{Value, json};

/// The automation roots a file subcommand was given, if any. Omitting both leaves the run
/// unconfined, as before; giving either confines every file the subcommand touches (#833).
fn roots_of(r: &RootArgs) -> CliResult<Option<figcraft_engine::file_access::Roots>> {
    if r.automation_read_root.is_empty() && r.automation_write_root.is_empty() {
        return Ok(None);
    }
    Ok(Some(figcraft_engine::file_access::Roots::new(&r.automation_read_root, &r.automation_write_root).map_err(CliError::Failed)?))
}

/// Runs `f` confined to the roots `r` carries.
fn confined<R>(r: &RootArgs, f: impl FnOnce() -> CliResult<R>) -> CliResult<R> {
    let roots = roots_of(r)?.map(std::sync::Arc::new);
    figcraft_engine::file_access::confined(roots.as_ref(), f)
}

/// Why a command did not succeed. The variant is the exit code: a usage error is 2, a failure 1.
#[derive(Debug, thiserror::Error)]
pub enum CliError {
    /// Bad arguments found after parsing (an output extension no format writes): exit code 2.
    #[error("{0}")]
    Usage(String),
    /// The operation failed: exit code 1.
    #[error("{0}")]
    Failed(String),
}

/// The two output streams a command writes to: results to `out`, diagnostics to `err`.
pub(crate) struct Io<'a> {
    pub(crate) out: &'a mut dyn Write,
    pub(crate) err: &'a mut dyn Write,
}

impl From<String> for CliError {
    fn from(s: String) -> Self {
        CliError::Failed(s)
    }
}

pub type CliResult<T> = Result<T, CliError>;

fn dispatch(cli: Cli, io: &mut Io) -> CliResult<i32> {
    check(&cli.command)?;
    if !cli.no_system_fonts {
        // Text lays out with the installed fonts, like the desktop app, so headless renders and
        // auto layout sizes match what users see.
        figcraft_text::scan_system_fonts_on_demand();
    } else {
        // Nothing scans them then, not even a `.sketch` import matching its fonts.
        figcraft_text::opt_out_of_system_fonts();
    }
    match cli.command {
        Command::Info(a) => confined(&a.roots, || files::info(&a.file, a.json, io)),
        Command::Export(a) => {
            let target =
                files::Target { print: a.print(), vd_compat: a.vd_compat, scale: a.scale.scale, format: a.format, page: a.page, node: a.node };
            confined(&a.roots, || files::export(&a.file, &a.out, &target, io))
        }
        Command::Convert(a) => confined(&a.roots, || files::convert(&a.input, &a.output, io)),
        Command::Render(a) => confined(&a.roots, || files::render(&a.file, &a.out, a.scale.scale, a.page.as_deref(), io)),
        Command::Run(a) => confined(&a.roots, || files::run_script(&a.script, a.input.as_deref(), a.out.as_deref(), io)),
        Command::Agent(a) => confined(&a.roots, || agent(&a, io)),
        Command::Commands(a) => {
            commands(a.json, a.filter.as_deref(), io);
            Ok(0)
        }
        Command::Connect { command: ConnectCommand::Publish(a) } => {
            confined(&a.roots, || files::connect_publish(&a.file, &a.mappings, a.dry_run, io))
        }
        Command::Perf(a) => {
            let sizes: Vec<usize> = a.layers.into_iter().map(|n| n.clamp(10, 2_000_000)).collect();
            let instances: Vec<usize> = a.instances.into_iter().filter(|n| *n > 0).map(|n| n.min(100_000)).collect();
            perf::run(&sizes, &instances, !cli.no_system_fonts, io)
        }
    }
}

fn commands(as_json: bool, filter: Option<&str>, io: &mut Io) {
    let f = filter.map(str::to_lowercase).unwrap_or_default();
    let list: Vec<&figcraft_engine::CommandSpec> = figcraft_engine::all_commands()
        .iter()
        .filter(|c| f.is_empty() || c.id.to_lowercase().contains(&f) || c.label.to_lowercase().contains(&f) || c.params.to_lowercase().contains(&f))
        .collect();
    if as_json {
        let v: Vec<Value> = list
            .iter()
            .map(|c| json!({"id": c.id, "label": c.label, "params": c.params, "menu": c.menu(), "shortcut": c.shortcut(), "undoable": c.history}))
            .collect();
        outln!(io, "{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return;
    }
    for c in list {
        let sc = c.shortcut().map(|s| format!(" ({s})")).unwrap_or_default();
        let undo = if c.history { "*" } else { "" };
        outln!(io, "{}{undo}  {}{sc}\n    {}", c.id, c.label, c.params);
    }
}

/// Where the CLI keeps a document's conversation: `FIGCRAFT_AGENT_HISTORY`, else the platform's
/// app-data folder for DESIGN-S (R12: history never leaves the machine).
fn agent_history_dir() -> std::path::PathBuf {
    if let Some(dir) = std::env::var_os("FIGCRAFT_AGENT_HISTORY").filter(|d| !d.is_empty()) {
        return std::path::PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default();
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/DESIGN-S/history")
    } else if let Some(data) = std::env::var_os("XDG_DATA_HOME").filter(|d| !d.is_empty()) {
        std::path::PathBuf::from(data).join("DESIGN-S/history")
    } else {
        home.join(".local/share/DESIGN-S/history")
    }
}

/// Run one agent turn on a document, then save it.
fn agent(a: &AgentArgs, io: &mut Io) -> CliResult<i32> {
    use figcraft_agent::history::{HistoryRecord, HistoryStore, document_fingerprint};
    use figcraft_agent::provider::{OpenAiProvider, Secret};
    use figcraft_agent::run::{AgentLoop, RunConfig, RunOutcome};
    use figcraft_agent::tools::{SessionHost, default_registry};

    let key = std::env::var("FIGCRAFT_AGENT_KEY").unwrap_or_default();
    if key.trim().is_empty() {
        return Err(CliError::Usage("FIGCRAFT_AGENT_KEY is not set; the key is never taken from the command line".into()));
    }
    let doc = files::load(&a.file, io)?;
    let document_path = std::path::PathBuf::from(&a.file);
    let mut host = SessionHost::new(figcraft_engine::Session::with_document(doc)).with_renderer(Box::new(figcraft_agent::render::render_png));
    if let Some(base) = &a.search_base {
        host = host.with_search_base(base.clone());
    }
    // The file the turn edits is the document's path: saves and exports default next to it, and the
    // context block names the real file.
    if let Ok(ds) = host.session_mut().ds_mut() {
        ds.path = Some(document_path.to_string_lossy().into_owned());
    }
    if let Some(folder) = document_path.parent() {
        host.file_tools().roots.add_document_folder(folder);
    }
    let provider = OpenAiProvider::new(a.base_url.clone(), Secret::new(key));
    let mut config = RunConfig { model: a.model.clone(), max_steps: a.max_steps, vision: a.vision, ..RunConfig::default() };
    config.max_result_chars = 30_000;
    let mut system = figcraft_agent::run::system_with_skills(host.skills(), &a.prompt);
    system.push_str("\n\n");
    system.push_str(figcraft_agent::run::vision_note(a.vision));
    // R28.4: the project context file is injected, and a missing one is not pretended to exist.
    if let Some(path) = figcraft_agent::project::ProjectContext::discover(&document_path)
        && let Ok(context) = figcraft_agent::project::ProjectContext::from_file(&path)
    {
        system.push_str("\n\nPROJECT CONTEXT (DESIGN-S.md; keep it a summary)\n");
        system.push_str(&context.inject());
    }
    let budget = figcraft_agent::context::Budget::for_window(a.window);
    let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), system, budget, config);

    // Continue the file's conversation when there is one (R11).
    let store = HistoryStore::new(agent_history_dir());
    let prior = store.messages(&document_path);
    let before = prior.len();
    for message in prior {
        agent.transcript_mut().push(message);
    }
    agent.transcript_mut().push(figcraft_agent::provider::Message::user(&a.prompt));

    let outcome = agent.run();
    let added = agent.transcript().messages_from(before);
    let answer: String = added
        .iter()
        .filter(|m| m.role == figcraft_agent::provider::Role::Assistant)
        .map(|m| m.text.as_str())
        .filter(|t| !t.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if !answer.trim().is_empty() {
        outln!(io, "{answer}");
    }
    if a.journal {
        for entry in agent.journal().entries() {
            errln!(
                io,
                "step {}: prompt {} (est {}) completion {} cache {}",
                entry.step,
                entry.actual_prompt_tokens.map_or("?".into(), |n| n.to_string()),
                entry.estimated_prompt_tokens,
                entry.completion_tokens.map_or("?".into(), |n| n.to_string()),
                entry.cache_hit.map_or("-".into(), |hit| if hit { "hit" } else { "miss" }.to_string())
            );
        }
    }
    let cost = agent.journal().total_cost();
    let steps = outcome.steps();
    drop(agent);

    // Save the turn only after the document is on disk, so history never claims an edit that failed.
    let session = host.into_session();
    let page = session.page().map_err(|e| CliError::Failed(e.to_string()))?;
    let fingerprint = session.doc().ok().map(document_fingerprint);
    let out = a.out.clone().unwrap_or_else(|| a.file.clone());
    let doc = session.doc().map_err(|e| CliError::Failed(e.to_string()))?;
    files::write_doc(doc, page, &out, io)?;
    let record = HistoryRecord::now(a.prompt.clone(), answer).with_messages(added).with_turn(steps, cost).with_fingerprint(fingerprint);
    if let Err(error) = store.append(&document_path, &record) {
        errln!(io, "note: the turn was saved to {out}, but its history was not: {error}");
    }
    match outcome {
        RunOutcome::Done { .. } => {}
        other => errln!(io, "the turn ended early: {other:?}"),
    }
    errln!(io, "saved {out}");
    Ok(0)
}

/// What the arguments can't say alone: an output that would replace its input needs `--in-place`.
fn check(command: &Command) -> CliResult<()> {
    let refuse = |flag: &str, path: &str, input: &str, allowed: bool| -> CliResult<()> {
        if !same_file(path, input) {
            return Ok(());
        }
        if allowed {
            return Ok(());
        }
        Err(CliError::Usage(format!("{flag} {path} is the input, which it would replace: choose another file, or pass --in-place")))
    };
    match command {
        Command::Convert(a) => refuse("OUT", &a.output, &a.input, a.in_place)?,
        Command::Run(a) => {
            if let (Some(out), Some(input)) = (&a.out, &a.input) {
                refuse("--out", out, input, a.in_place)?;
            }
        }
        Command::Export(a) => refuse("--out", &a.out, &a.file, false)?,
        Command::Render(a) => refuse("--out", &a.out, &a.file, false)?,
        _ => {}
    }
    if let Command::Convert(a) = command
        && a.in_place
        && !same_file(&a.output, &a.input)
    {
        return Err(CliError::Usage("--in-place is for an OUT that is the IN, and this is another file".into()));
    }
    if let Command::Run(a) = command
        && a.in_place
        && !matches!((&a.out, &a.input), (Some(out), Some(input)) if same_file(out, input))
    {
        return Err(CliError::Usage("--in-place is for an --out that is the --in file, and this is another file".into()));
    }
    Ok(())
}

/// Whether two paths name the same existing file, through links and `.` and `..`.
fn same_file(a: &str, b: &str) -> bool {
    matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

/// Run the CLI on its arguments (without the program name), writing results to `out` and
/// diagnostics to `err`. Returns the process exit code: 0 on success, 1 on failure, 2 for a usage
/// error. Help and the version go to `out`, exit 0.
pub fn run<I, T>(args: I, out: &mut dyn Write, err: &mut dyn Write) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let argv: Vec<OsString> = std::iter::once(OsString::from("figcraft-cli")).chain(args.into_iter().map(Into::into)).collect();
    let cli = match args::parse(argv) {
        Ok(cli) => cli,
        Err(e) => {
            // Help and `--version` on stdout with 0, usage errors on stderr with 2.
            let to: &mut dyn Write = if e.use_stderr() { err } else { out };
            let _ = write!(to, "{}", e.render());
            return e.exit_code();
        }
    };
    let mut io = Io { out, err };
    // Paths and import errors may carry terminal controls; keep diagnostics printable.
    match dispatch(cli, &mut io) {
        Ok(code) => code,
        Err(e @ CliError::Usage(_)) => {
            errln!(io, "error: {}\n\nFor more information, try '--help'.", files::plain(&e.to_string()).replace("FigCraft", "DESIGN-S"));
            2
        }
        Err(e @ CliError::Failed(_)) => {
            errln!(io, "error: {}", files::plain(&e.to_string()).replace("FigCraft", "DESIGN-S"));
            1
        }
    }
}
