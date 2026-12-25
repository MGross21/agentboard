//! Every step runs the board as its own process, the way agents' hooks do.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::Duration,
};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Sandbox {
    root: TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let sandbox = Self { root: tempfile::tempdir().unwrap() };
        fs::create_dir(sandbox.repo()).unwrap();
        sandbox.git(&["init", "-q"]);
        sandbox.git(&["commit", "-q", "--allow-empty", "-m", "x"]);
        sandbox
    }

    fn repo(&self) -> PathBuf {
        self.root.path().join("repo")
    }

    fn db(&self) -> PathBuf {
        self.root.path().join("state/board.db")
    }

    fn git(&self, args: &[&str]) {
        let status = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(self.repo())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn command(&self, agent: Option<&str>) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agentboard"));
        command
            .current_dir(self.repo())
            .env("AGENTBOARD_DB", self.db())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for name in [
            "AGENTBOARD_AGENT",
            "AGENTBOARD_TTL",
            "CLAUDE_CODE_SESSION_ID",
            "CODEX_THREAD_ID",
            "PLUGIN_ROOT",
        ] {
            command.env_remove(name);
        }
        if let Some(agent) = agent {
            command.env("CLAUDE_CODE_SESSION_ID", agent);
        }
        command
    }

    fn cli(&self, agent: Option<&str>, args: &[&str]) -> Output {
        self.command(agent).args(args).output().unwrap()
    }

    fn stdout(&self, agent: Option<&str>, args: &[&str]) -> String {
        let out = self.cli(agent, args);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    fn hook_with(&self, ttl: Duration, input: &Value) -> Value {
        let mut command = self.command(None);
        command.arg("hook").env("AGENTBOARD_TTL", ttl.as_secs().to_string());
        let out = pipe(command, input.to_string().as_bytes());
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        if out.stdout.is_empty() {
            return Value::Null;
        }
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["hookSpecificOutput"].take()
    }

    fn hook(&self, input: &Value) -> Value {
        self.hook_with(Duration::from_mins(15), input)
    }

    fn event(&self, agent: &str, event: &str) -> Value {
        self.hook(&json!({ "session_id": agent, "cwd": self.repo(), "hook_event_name": event }))
    }

    fn tool(&self, agent: &str, event: &str, tool: &str, input: &Value) -> Value {
        self.hook(&json!({
            "session_id": agent, "cwd": self.repo(), "hook_event_name": event,
            "tool_name": tool, "tool_input": input,
        }))
    }

    fn open(&self, agent: &str, file: &str) -> Value {
        self.tool(agent, "PostToolUse", "Read", &json!({ "file_path": file }))
    }

    fn edit(&self, agent: &str, file: impl AsRef<Path>) -> Value {
        self.hook(&edit(agent, &self.repo(), file.as_ref()))
    }
}

fn edit(agent: &str, cwd: &Path, file: &Path) -> Value {
    json!({
        "session_id": agent, "cwd": cwd, "hook_event_name": "PreToolUse",
        "tool_name": "Edit", "tool_input": { "file_path": file },
    })
}

fn pipe(mut command: Command, input: &[u8]) -> Output {
    let mut child = command.spawn().unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

fn denied(reply: &Value) -> bool {
    reply["permissionDecision"] == "deny"
}

fn context(reply: &Value) -> &str {
    reply["additionalContext"].as_str().unwrap_or_default()
}

#[test]
fn exactly_one_of_many_racing_agents_gets_a_file() {
    let sandbox = Sandbox::new();
    for round in 0..5 {
        let file = format!("{round}.rs");
        let winners = thread::scope(|scope| {
            let racers: Vec<_> = (0..16)
                .map(|n| {
                    let (sandbox, file) = (&sandbox, &file);
                    scope.spawn(move || !denied(&sandbox.edit(&format!("race{n:04}"), file)))
                })
                .collect();
            racers.into_iter().map(|r| r.join().unwrap()).filter(|&won| won).count()
        });
        assert_eq!(winners, 1, "round {round}");
    }
}

#[test]
fn a_claim_blocks_others_until_the_session_ends() {
    let sandbox = Sandbox::new();
    assert!(sandbox.edit("alpha", "a.rs").is_null());
    assert!(sandbox.edit("alpha", "a.rs").is_null());
    let reply = sandbox.edit("beta", "a.rs");
    assert!(denied(&reply));
    assert!(
        reply["permissionDecisionReason"]
            .as_str()
            .unwrap()
            .contains("a.rs is claimed by agent alpha")
    );

    sandbox.event("alpha", "SessionEnd");
    assert!(sandbox.edit("beta", "a.rs").is_null());
}

#[test]
fn claims_end_with_the_turn() {
    let sandbox = Sandbox::new();
    sandbox.edit("alpha", "a.rs");
    assert!(sandbox.event("alpha", "Stop").is_null());
    assert!(sandbox.edit("beta", "a.rs").is_null());
    assert!(sandbox.stdout(None, &["agents"]).contains("alpha"));
}

#[test]
fn waiting_claims_the_file_once_it_is_free() {
    let sandbox = Sandbox::new();
    sandbox.edit("alpha", "a.rs");
    let waiter = sandbox.command(Some("beta")).args(["claim", "--wait", "a.rs"]).spawn().unwrap();
    thread::sleep(Duration::from_millis(700));
    assert!(sandbox.stdout(None, &["claims"]).starts_with("alpha"));

    sandbox.event("alpha", "Stop");
    let out = waiter.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(denied(&sandbox.edit("alpha", "a.rs")));
}

#[test]
fn claims_outlive_the_turn_while_background_work_runs() {
    let sandbox = Sandbox::new();
    sandbox.edit("alpha", "a.rs");
    sandbox.hook(&json!({
        "session_id": "alpha", "cwd": sandbox.repo(), "hook_event_name": "Stop",
        "background_tasks": [{ "id": "1", "type": "subagent" }],
    }));
    assert!(denied(&sandbox.edit("beta", "a.rs")));
}

#[test]
fn waiting_shows_each_new_message_once() {
    let sandbox = Sandbox::new();
    sandbox.event("asker", "SessionStart");
    sandbox.stdout(Some("asker"), &["post", "api", "which name?", "--kind", "question"]);
    let waiter = sandbox.command(Some("asker")).args(["read", "--wait"]).spawn().unwrap();
    thread::sleep(Duration::from_millis(400));
    sandbox.stdout(Some("other"), &["post", "api", "get_price", "--thread", "1"]);
    let answer = String::from_utf8(waiter.wait_with_output().unwrap().stdout).unwrap();
    assert!(answer.contains("get_price") && !answer.contains("which name?"), "{answer}");
    assert!(sandbox.event("asker", "PostToolUse").is_null());
}

#[test]
fn new_agents_are_told_about_earlier_notes() {
    let sandbox = Sandbox::new();
    assert!(!context(&sandbox.event("first", "SessionStart")).contains("earlier"));
    sandbox.stdout(Some("first"), &["post", "api", "x"]);
    assert!(context(&sandbox.event("second", "SessionStart")).contains("agentboard read"));
}

#[test]
fn only_the_boards_own_commands_skip_the_permission_prompt() {
    let sandbox = Sandbox::new();
    let run = |command: &str| {
        sandbox.hook(&json!({
            "session_id": "alpha", "cwd": sandbox.repo(), "hook_event_name": "PreToolUse",
            "tool_name": "Bash", "tool_input": { "command": command },
        }))
    };
    assert_eq!(run("agentboard read")["permissionDecision"], "allow");
    assert!(run("agentboard read; rm x").is_null());
}

#[test]
fn an_abandoned_claim_lapses() {
    let sandbox = Sandbox::new();
    let ttl = Duration::from_secs(1);
    sandbox.hook_with(ttl, &edit("crashed", &sandbox.repo(), Path::new("a.rs")));
    assert!(denied(&sandbox.edit("beta", "a.rs")));
    thread::sleep(ttl + Duration::from_millis(200));
    assert!(!denied(&sandbox.edit("beta", "a.rs")));
}

#[test]
fn another_worktree_is_warned_once_and_not_blocked() {
    let sandbox = Sandbox::new();
    sandbox.git(&["worktree", "add", "-q", "../linked"]);
    let linked = sandbox.root.path().join("linked");
    sandbox.edit("alpha", "a.rs");
    let input = edit("beta", &linked, Path::new("a.rs"));
    assert!(context(&sandbox.hook(&input)).contains("another worktree: a.rs by alpha"));
    assert!(sandbox.hook(&input).is_null());
}

#[test]
fn a_codex_patch_claims_every_file_or_none() {
    let sandbox = Sandbox::new();
    sandbox.edit("alpha", "b.rs");
    let patch = |files: [&str; 2]| {
        let command = files.map(|f| format!("*** Update File: {f}\n@@\n-x\n+y\n")).concat();
        sandbox.hook(&json!({
            "session_id": "codex", "cwd": sandbox.repo(), "hook_event_name": "PreToolUse",
            "tool_name": "apply_patch", "tool_input": { "command": command },
        }))
    };
    assert!(denied(&patch(["a.rs", "b.rs"])));
    assert!(!sandbox.stdout(None, &["claims"]).contains("a.rs"));
    assert!(!denied(&patch(["a.rs", "c.rs"])));
    assert!(denied(&sandbox.edit("beta", "c.rs")));
}

#[test]
fn files_are_recognized_from_outside_the_repository() {
    let sandbox = Sandbox::new();
    let file = Path::new("repo/new/deep/z.rs");
    sandbox.hook(&edit("alpha", sandbox.root.path(), file));
    assert!(denied(&sandbox.edit("beta", "new/deep/z.rs")));
}

#[test]
fn messages_reach_each_other_agent_once() {
    let sandbox = Sandbox::new();
    sandbox.event("reader", "SessionStart");
    thread::scope(|scope| {
        for n in 0..40 {
            let sandbox = &sandbox;
            scope.spawn(move || sandbox.stdout(Some("writer"), &["post", "api", &format!("m{n}")]));
        }
    });
    let all = sandbox.stdout(None, &["read", "--topic", "api", "--limit", "999"]);
    assert_eq!(all.matches("[api/note] writer").count(), 40);

    let reply = sandbox.event("reader", "UserPromptSubmit");
    assert!(context(&reply).contains("(35 older unread not shown)"), "{reply}");
    assert!(sandbox.event("reader", "UserPromptSubmit").is_null());

    sandbox.stdout(Some("reader"), &["post", "api", "mine"]);
    assert!(sandbox.event("reader", "PostToolUse").is_null());
    sandbox.stdout(None, &["post", "api", "from a person"]);
    let reply = sandbox.event("reader", "PostToolUse");
    assert!(context(&reply).contains("human, just now, "), "{reply}");
    assert!(context(&reply).contains(": from a person"), "{reply}");
}

#[test]
fn a_subagent_does_not_swallow_its_parents_messages() {
    let sandbox = Sandbox::new();
    sandbox.event("reader", "SessionStart");
    sandbox.stdout(Some("writer"), &["post", "api", "hello"]);
    let from_subagent = json!({
        "session_id": "reader", "agent_id": "sub", "cwd": sandbox.repo(),
        "hook_event_name": "PostToolUse",
    });
    assert!(sandbox.hook(&from_subagent).is_null());
    assert!(context(&sandbox.event("reader", "PostToolUse")).contains("hello"));
}

#[test]
fn replies_join_the_thread_they_answer() {
    let sandbox = Sandbox::new();
    sandbox.stdout(None, &["post", "api", "opener"]);
    sandbox.stdout(None, &["post", "api", "first reply", "--thread", "1"]);
    sandbox.stdout(None, &["post", "api", "reply to reply", "--thread", "2"]);
    sandbox.stdout(None, &["post", "api", "unrelated", "--kind", "dead-end"]);
    let thread = sandbox.stdout(None, &["read", "--thread", "1"]);
    assert_eq!(thread.matches(" thread 1 ").count(), 3, "{thread}");
    assert!(sandbox.stdout(None, &["search", "UNRELATED"]).contains("[api/dead-end]"));
    assert!(!sandbox.cli(None, &["post", "api", "x", "--thread", "99"]).status.success());
}

#[test]
fn notes_record_the_branch_and_commit() {
    let sandbox = Sandbox::new();
    sandbox.git(&["checkout", "-q", "-b", "feat/x"]);
    sandbox.stdout(None, &["post", "api", "x"]);
    let shown = sandbox.stdout(None, &["read"]);
    let id = shown.split_once("feat/x@").unwrap().1.lines().next().unwrap();
    sandbox.git(&["cat-file", "-e", id]);
}

#[test]
fn notes_about_a_file_appear_once_when_it_is_opened() {
    let sandbox = Sandbox::new();
    for n in 0..5 {
        sandbox.stdout(Some("writer"), &["post", "api", &format!("m{n}"), "--file", "src/a.rs"]);
    }
    sandbox.event("late", "SessionStart");
    assert!(sandbox.open("late", "src/b.rs").is_null());
    let reply = sandbox.open("late", "src/a.rs");
    let text = context(&reply);
    assert!(
        text.contains("notes about src/a.rs") && text.contains("(2 older not shown)"),
        "{text}"
    );
    assert!(text.contains("m4") && text.contains("m2") && !text.contains("m1"), "{text}");
    assert!(sandbox.open("late", "src/a.rs").is_null());
    assert!(sandbox.open("writer", "src/a.rs").is_null());

    let from_subagent = json!({
        "session_id": "late", "agent_id": "sub", "cwd": sandbox.repo(),
        "hook_event_name": "PostToolUse", "tool_name": "Read",
        "tool_input": { "file_path": "src/a.rs" },
    });
    assert!(context(&sandbox.hook(&from_subagent)).contains("m4"));
    assert!(sandbox.hook(&from_subagent).is_null());

    assert_eq!(sandbox.stdout(None, &["read", "--file", "src/a.rs"]).matches('#').count(), 5);
    assert_eq!(sandbox.stdout(None, &["read", "--file", "src/b.rs"]), "");
    assert!(!sandbox.cli(None, &["post", "api", "x", "--file", "../out.rs"]).status.success());
    assert!(!sandbox.cli(None, &["post", "api", "x", "--file", "."]).status.success());
}

#[test]
fn a_note_already_delivered_is_not_repeated_when_its_file_is_opened() {
    let sandbox = Sandbox::new();
    sandbox.event("reader", "SessionStart");
    sandbox.stdout(Some("writer"), &["post", "api", "hello", "--file", "a.rs"]);
    let reply = sandbox.open("reader", "a.rs");
    assert_eq!(context(&reply).matches("hello").count(), 1, "{reply}");
    assert!(sandbox.open("reader", "a.rs").is_null());
}

#[test]
fn a_replaced_note_shows_only_in_its_thread() {
    let sandbox = Sandbox::new();
    sandbox.event("reader", "SessionStart");
    sandbox.stdout(Some("writer"), &["post", "api", "use cents", "--file", "a.rs"]);
    sandbox.stdout(Some("other"), &["post", "api", "use euros", "--replaces", "1"]);

    for reply in [sandbox.event("reader", "PostToolUse"), sandbox.open("late", "a.rs")] {
        let text = context(&reply);
        assert!(text.contains("use euros") && !text.contains("use cents"), "{text}");
    }
    assert!(!sandbox.stdout(None, &["read"]).contains("use cents"));
    assert_eq!(sandbox.stdout(None, &["search", "cents"]), "");
    let thread = sandbox.stdout(None, &["read", "--thread", "1"]);
    assert!(thread.contains("replaced by #2") && thread.contains("use euros"), "{thread}");

    let again = sandbox.cli(Some("other"), &["post", "api", "x", "--replaces", "1"]);
    assert!(String::from_utf8_lossy(&again.stderr).contains("already replaced by #2"));
    sandbox.stdout(None, &["post", "api", "from a person"]);
    assert!(!sandbox.cli(Some("other"), &["post", "api", "x", "--replaces", "3"]).status.success());
}

#[test]
fn edit_tools_from_other_servers_claim_local_files() {
    let sandbox = Sandbox::new();
    fs::write(sandbox.repo().join("a.rs"), "").unwrap();
    sandbox.edit("alpha", "a.rs");
    let edit = |tool, input: Value| sandbox.tool("beta", "PreToolUse", tool, &input);
    assert!(denied(&edit("mcp__filesystem__edit_file", json!({ "path": "a.rs" }))));
    assert!(denied(&edit("mcp__serena__replace_symbol_body", json!({ "relative_path": "a.rs" }))));
    assert!(edit("mcp__plugin_region-edit_region-edit__edit", json!({ "path": "a.rs" })).is_null());
    assert!(edit("mcp__remote__write_page", json!({ "path": "wiki/home" })).is_null());
    assert!(!sandbox.stdout(None, &["claims"]).contains("wiki"));
}

#[test]
fn only_the_holder_or_a_person_can_release_a_claim() {
    let sandbox = Sandbox::new();
    sandbox.stdout(Some("alpha"), &["claim", "a.rs", "b.rs", "c.rs"]);
    assert!(!sandbox.cli(Some("beta"), &["claim", "a.rs"]).status.success());
    assert!(!sandbox.cli(Some("beta"), &["release", "a.rs"]).status.success());
    sandbox.stdout(Some("alpha"), &["release", "a.rs", "c.rs"]);
    sandbox.stdout(None, &["release", "b.rs"]);
    assert_eq!(sandbox.stdout(None, &["claims"]), "");
}

#[test]
fn bad_input_never_blocks_an_edit() {
    let sandbox = Sandbox::new();
    let mut command = sandbox.command(None);
    command.arg("hook");
    assert_eq!(pipe(command, b"not json").status.code(), Some(1));
    assert!(sandbox.event("alpha", "SomethingNew").is_null());
    let odd = json!({
        "session_id": "alpha", "cwd": sandbox.repo(), "hook_event_name": "PostToolUse",
        "tool_name": "mcp__x__y", "tool_input": { "file_path": ["a"], "command": 1 },
    });
    assert!(sandbox.hook(&odd).is_null());
}

#[cfg(unix)]
#[test]
fn the_database_is_private() {
    use std::os::unix::fs::PermissionsExt;

    let sandbox = Sandbox::new();
    sandbox.event("alpha", "SessionStart");
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&sandbox.db()), mode(sandbox.db().parent().unwrap())), (0o600, 0o700));
}
