use std::{
    env,
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};

use crate::{
    board::{Board, Draft, Filter, Outcome},
    hook::Payload,
    model::{AgentId, Body, Kind, Timestamp},
    workspace::{Target, Workspace},
};

const DEFAULT_TTL: Duration = Duration::from_mins(15);

const ENVIRONMENT: &str = "\
Environment:
  AGENTBOARD_DB     Database file [default: ~/.local/state/agentboard/board.db]
  AGENTBOARD_TTL    Seconds a claim outlives its holder's last activity [default: 900]
  AGENTBOARD_AGENT  Agent to act as [default: the current Claude Code or Codex session]";

/// Let your AI coding agents work side by side without stepping on each other.
#[derive(Debug, Parser)]
#[command(version, about, after_help = ENVIRONMENT, arg_required_else_help = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Post a message
    Post {
        topic: String,
        text: String,
        #[arg(long, value_enum, default_value_t)]
        kind: Kind,
        /// Reply in this thread
        #[arg(long, value_name = "ID")]
        thread: Option<i64>,
    },
    /// Show recent messages
    Read {
        #[arg(long, value_name = "ID")]
        thread: Option<i64>,
        #[arg(long)]
        topic: Option<String>,
        #[command(flatten)]
        page: Page,
    },
    /// Show messages containing some text
    Search {
        text: String,
        #[command(flatten)]
        page: Page,
    },
    /// List files currently claimed
    Claims,
    /// List agents currently active
    Agents,
    /// Claim files before changing them outside the edit tools
    Claim {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Give up a claim
    Release { path: PathBuf },
    /// Handle a hook event, given as JSON on stdin
    Hook,
}

#[derive(Debug, Args)]
struct Page {
    /// Show at most this many
    #[arg(long, value_name = "N", default_value_t = 20)]
    limit: u32,
}

pub fn run() -> Result<()> {
    let command = Cli::parse().command;
    let mut board = Board::open(&database_path()?, ttl()?)?;
    let mut out = BufWriter::new(io::stdout().lock());
    let me = current_agent();
    let cwd = env::current_dir()?;
    let here = || Workspace::containing(&cwd);
    match command {
        Command::Post { topic, text, kind, thread } => {
            let draft = Draft { thread, topic, kind, body: Body::try_from(text)? };
            let id = board.post(me.as_ref(), &here()?.repo, &draft)?;
            writeln!(out, "posted #{id}")?;
        }
        Command::Read { thread, topic, page } => {
            let filter = Filter { thread, topic, text: None };
            write_messages(&mut out, &board, &here()?.repo, &filter, &page)?;
        }
        Command::Search { text, page } => {
            let filter = Filter { text: Some(text), ..Filter::default() };
            write_messages(&mut out, &board, &here()?.repo, &filter, &page)?;
        }
        Command::Claims => {
            let now = Timestamp::now();
            for claim in board.claims(&here()?.repo)? {
                let left = claim.holder.expires.since(now).as_secs();
                let (agent, path) = (claim.holder.agent.short(), claim.holder.path);
                writeln!(out, "{agent}  {path}  ({}, {left}s left)", claim.tree)?;
            }
        }
        Command::Agents => {
            let now = Timestamp::now();
            for agent in board.agents(&here()?.repo)? {
                let ago = now.since(agent.seen).as_secs();
                writeln!(out, "{}  {}  seen {ago}s ago", agent.id.short(), agent.tree)?;
            }
        }
        Command::Claim { paths } => {
            let me = me.context("only agents hold claims; set AGENTBOARD_AGENT")?;
            let targets = paths.iter().map(|p| Target::new(&cwd, p)).collect::<Result<Vec<_>>>()?;
            let here = here()?;
            let session = board.check_in(&me, &here)?;
            let outcome = session.claim(&targets)?;
            session.commit()?;
            if let Outcome::Held(holder) = outcome {
                bail!("{} is claimed by agent {}", holder.path, holder.agent.short());
            }
            writeln!(out, "claimed")?;
        }
        Command::Release { path } => {
            if !board.release(me.as_ref(), &Target::new(&cwd, &path)?)? {
                bail!("no claim of yours on {}", path.display());
            }
            writeln!(out, "released")?;
        }
        Command::Hook => {
            let mut input = Vec::new();
            io::stdin().lock().read_to_end(&mut input)?;
            if let Some(reply) = Payload::parse(&input)?.handle(&mut board, &program())? {
                write!(out, "{reply}")?;
            }
        }
    }
    Ok(out.flush()?)
}

fn write_messages(
    out: &mut impl Write,
    board: &Board,
    repo: &str,
    filter: &Filter,
    page: &Page,
) -> Result<()> {
    for m in board.messages(repo, filter, page.limit)? {
        let (author, body) = (m.author(), &m.body);
        writeln!(out, "#{} thread {} [{}/{}] {author}\n{body}\n", m.id, m.thread, m.topic, m.kind)?;
    }
    Ok(())
}

/// `None` is the person at the keyboard.
fn current_agent() -> Option<AgentId> {
    ["AGENTBOARD_AGENT", "CLAUDE_CODE_SESSION_ID", "CODEX_THREAD_ID"]
        .into_iter()
        .filter_map(|name| env::var(name).ok())
        .find(|id| !id.is_empty())
        .map(AgentId::from)
}

fn database_path() -> Result<PathBuf> {
    let home = || env::home_dir().context("cannot find your home directory");
    match env::var_os("AGENTBOARD_DB").map(PathBuf::from) {
        Some(path) => match path.strip_prefix("~") {
            Ok(rest) => Ok(home()?.join(rest)),
            Err(_) => Ok(path),
        },
        None => Ok(home()?.join(".local/state/agentboard/board.db")),
    }
}

fn ttl() -> Result<Duration> {
    match env::var("AGENTBOARD_TTL") {
        Ok(value) => value
            .parse()
            .map(Duration::from_secs)
            .with_context(|| format!("AGENTBOARD_TTL must be whole seconds, not {value:?}")),
        Err(_) => Ok(DEFAULT_TTL),
    }
}

/// Claude Code puts the plugin's `bin` on its shell's `PATH`; Codex, which sets `PLUGIN_ROOT`,
/// needs the full path.
fn program() -> String {
    match env::var("PLUGIN_ROOT") {
        Ok(root) => {
            let path = Path::new(&root).join("bin/agentboard");
            format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
        }
        Err(_) => "agentboard".to_owned(),
    }
}
